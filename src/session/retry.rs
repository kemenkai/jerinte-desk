//! Policy of the in-session direct retries (protocol v2, controlling side). Pure: the caller
//! supplies `now` and the jitter, owns the timer and runs the one attempt this decides on.
//!
//! A relay-carried session tries to get a direct path again: after the bind (a grace period that
//! lets the initial legs finish) and after a direct path died. One attempt is in flight at a time;
//! every attempt picks one transport, rotating. Failures back off; the number of punch requests
//! per rolling hour is capped, and a spent quota only pauses.

use std::{collections::VecDeque, time::Duration};

use hbb_common::tokio::time::Instant;

/// Transport of one attempt. Rotation order is the declaration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryKind {
    Udp,
    Tcp,
    WebRtc,
    Sym,
}

const KINDS: [RetryKind; 4] = [RetryKind::Udp, RetryKind::Tcp, RetryKind::WebRtc, RetryKind::Sym];

/// What a retry may be of. TCP and WebRTC punch requests can make the controlled side set up a
/// relay of its own (WebRTC under ws even asks for one), and only the UDP request carries a
/// direct-only declaration. Their builders exist (`client::direct_retry`), but they are not
/// scheduled until the protocol has such a declaration for them too.
const SCHEDULED: [bool; 4] = [true, false, false, true];

impl RetryKind {
    fn index(self) -> usize {
        KINDS.iter().position(|k| *k == self).unwrap_or(0)
    }
}

/// Why the retries ended for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    SessionEnded,
    BindRejected,
    /// Negotiated v1, or the feature is switched off.
    NotV2,
    /// Forced relay / proxy: direct paths are not allowed.
    PolicyForbidden,
    /// The server or the secure handshake refused us; trying again would not help.
    AuthFailed,
}

/// How an attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A direct stream was built (its attach is the caller's business).
    Success,
    /// Timeout, refused by the peer, or a relay answer: back off and try later.
    Failed,
    /// Cancelled by the caller; not a network failure.
    Cancelled,
    Forbidden,
    AuthFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Nothing to do before `at`.
    Wait(Instant),
    /// Start an attempt of this kind now. It is counted as a punch request already.
    Start(RetryKind),
    /// An attempt is running, or a direct path is active: nothing to schedule.
    Idle,
    Stopped(StopReason),
}

#[derive(Debug, Clone)]
pub struct RetryConfig {
    pub grace: Duration,
    /// Longest wait for the initial legs before the first attempt.
    pub legs_grace: Duration,
    pub backoff: [Duration; 6],
    /// Jitter is `1 +- jitter_pct / 100`.
    pub jitter_pct: u32,
    pub quota_window: Duration,
    pub quota_total: usize,
    pub quota_sym: usize,
    /// A direct path must carry traffic this long before the backoff restarts.
    pub stable_after: Duration,
    /// Least time between two symmetric punch requests: the target takes one per source per
    /// `sym_punch::plan::SOURCE_COOLDOWN` and answers one that comes sooner with nothing.
    pub sym_spacing: Duration,
}

impl Default for RetryConfig {
    fn default() -> Self {
        let s = Duration::from_secs;
        Self {
            grace: s(5),
            legs_grace: s(20),
            backoff: [s(5), s(15), s(30), s(60), s(120), s(300)],
            jitter_pct: 20,
            quota_window: s(3600),
            quota_total: 24,
            // As many as the backoff's steady state (one per 300 s) gives in an hour: with the
            // other kinds not allowed every slot is a symmetric punch, and a smaller cap would
            // stop a session behind a symmetric NAT from retrying after its first minutes.
            quota_sym: 12,
            stable_after: s(60),
            // The cooldown is counted from when the target got the last one; this end counts
            // from when it sent it, so a margin for the way there.
            sym_spacing: crate::sym_punch::plan::SOURCE_COOLDOWN + s(2),
        }
    }
}

pub struct DirectRetry {
    cfg: RetryConfig,
    allowed: [bool; 4],
    next_kind: usize,
    /// Kinds that turned out `NotAllowed` in the slot being run: skipped until it ends.
    skipped: [bool; 4],
    step: usize,
    due: Option<Instant>,
    in_flight: bool,
    direct_since: Option<Instant>,
    requests: VecDeque<(Instant, RetryKind)>,
    /// The bind, standing for the symmetric punch the initial connect may have sent just before.
    sym_since_bind: Option<Instant>,
    stopped: Option<StopReason>,
}

impl DirectRetry {
    pub fn new(cfg: RetryConfig) -> Self {
        Self {
            cfg,
            // Sym is enabled by its own wiring.
            allowed: [true, false, false, false],
            next_kind: 0,
            skipped: [false; 4],
            step: 0,
            due: None,
            in_flight: false,
            direct_since: None,
            requests: VecDeque::new(),
            sym_since_bind: None,
            stopped: None,
        }
    }

    /// Allow or forbid a transport (policy, platform, feature).
    /// Allow or forbid a transport. TCP and WebRTC are never scheduled (`SCHEDULED`).
    pub fn set_allowed(&mut self, kind: RetryKind, allowed: bool) {
        self.allowed[kind.index()] = allowed && SCHEDULED[kind.index()];
    }

    /// The v2 bind succeeded. With initial legs still running the first attempt waits for them
    /// (at most `legs_grace`); `legs_finished` shortens that.
    pub fn bound(&mut self, now: Instant, legs_running: bool) {
        let wait = if legs_running { self.cfg.legs_grace } else { self.cfg.grace };
        self.due = Some(now + wait);
        self.sym_since_bind = Some(now);
    }

    /// The initial legs are all done.
    pub fn legs_finished(&mut self, now: Instant) {
        self.sooner(now + self.cfg.grace);
    }

    /// A direct path now carries traffic (true), or the last one is gone (false).
    pub fn set_direct(&mut self, now: Instant, active: bool) {
        if active {
            if self.direct_since.is_none() {
                self.direct_since = Some(now);
            }
        } else if let Some(since) = self.direct_since.take() {
            // A direct path that carried the session long enough has earned a fresh backoff, and
            // `poll` (which would reset it) does not run while a direct path is there.
            if now >= since + self.cfg.stable_after {
                self.step = 0;
            }
            // Fell back to the relay: look for a direct path again soon (whatever was due
            // before is long past or made for another situation).
            if !self.in_flight {
                self.due = Some(now + self.cfg.grace);
            }
        }
    }

    pub fn stop(&mut self, reason: StopReason) {
        self.stopped.get_or_insert(reason);
    }

    pub fn poll(&mut self, now: Instant) -> Decision {
        if let Some(r) = self.stopped {
            return Decision::Stopped(r);
        }
        if let Some(since) = self.direct_since {
            if now >= since + self.cfg.stable_after {
                self.step = 0;
            }
            return Decision::Idle;
        }
        if self.in_flight {
            return Decision::Idle;
        }
        let due = match self.due {
            Some(d) => d,
            None => return Decision::Idle,
        };
        if now < due {
            return Decision::Wait(due);
        }
        self.expire(now);
        let kind = match self.pick() {
            Some(k) => k,
            None if self.requests.is_empty() => {
                // Nothing allowed at all: look again at the slowest pace.
                self.due = Some(now + self.cfg.backoff[self.cfg.backoff.len() - 1]);
                return Decision::Idle;
            }
            // Quota spent: pause until the oldest request leaves the window.
            None => {
                let at = self.requests[0].0 + self.cfg.quota_window;
                self.due = Some(at);
                return Decision::Wait(at);
            }
        };
        // One sent sooner than the target's cooldown allows would be answered with nothing: wait
        // for its turn rather than spend the slot and the request on it.
        if let Some(at) = self.sym_ready_at().filter(|at| kind == RetryKind::Sym && now < *at) {
            self.due = Some(at);
            return Decision::Wait(at);
        }
        self.requests.push_back((now, kind));
        self.next_kind = kind.index() + 1;
        self.in_flight = true;
        self.due = None;
        Decision::Start(kind)
    }

    /// The attempt `poll` started ended. `jitter` is uniform in [0, 1).
    pub fn finished(&mut self, now: Instant, outcome: Outcome, jitter: f64) {
        self.in_flight = false;
        self.skipped = [false; 4];
        match outcome {
            // The caller attaches the stream; if that comes to nothing, look again soon.
            Outcome::Success => self.due = Some(now + self.cfg.grace),
            Outcome::Cancelled => self.due = Some(now + self.cfg.grace),
            Outcome::Failed => {
                let base = self.cfg.backoff[self.step.min(self.cfg.backoff.len() - 1)];
                self.step = (self.step + 1).min(self.cfg.backoff.len() - 1);
                let j = jitter.max(0.0).min(1.0);
                let pct = 100 - self.cfg.jitter_pct as i64 + (2.0 * self.cfg.jitter_pct as f64 * j) as i64;
                self.due = Some(now + base * pct as u32 / 100);
            }
            Outcome::Forbidden => self.stop(StopReason::PolicyForbidden),
            Outcome::AuthFailed => self.stop(StopReason::AuthFailed),
        }
    }

    pub fn stopped(&self) -> Option<StopReason> {
        self.stopped
    }

    /// The attempt `poll` started was turned away before anything was sent (`NotAllowed`): the
    /// request is refunded and the next scheduled kind starts in the same slot, at once and with
    /// no backoff step. Once every kind that could still run has been turned away in this slot,
    /// the slot ends as a failure (the normal backoff), so this never spins.
    pub fn not_allowed(&mut self, now: Instant, kind: RetryKind, jitter: f64) {
        self.refund(kind);
        self.skipped[kind.index()] = true;
        if self.pick().is_some() {
            self.in_flight = false;
            self.due = Some(now);
        } else {
            self.finished(now, Outcome::Failed, jitter);
        }
    }

    /// The attempt `poll` started turned out not to have been tried (`NotAllowed`): its request
    /// was never sent, so it does not count against the quota. Other ends of an attempt may come
    /// after the request went out, and are not refunded.
    pub fn refund(&mut self, kind: RetryKind) {
        if let Some(i) = self.requests.iter().rposition(|(_, k)| *k == kind) {
            self.requests.remove(i);
        }
    }

    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// When `poll` next has something to say; `None` while an attempt runs, a direct path is
    /// active, or the retries are over.
    pub fn deadline(&self) -> Option<Instant> {
        if self.stopped.is_some() || self.in_flight || self.direct_since.is_some() {
            return None;
        }
        self.due
    }

    fn sooner(&mut self, at: Instant) {
        if !self.in_flight && self.due.map_or(true, |d| at < d) {
            self.due = Some(at);
        }
    }

    fn expire(&mut self, now: Instant) {
        while let Some((t, _)) = self.requests.front() {
            if now >= *t + self.cfg.quota_window {
                self.requests.pop_front();
            } else {
                break;
            }
        }
    }

    /// The next allowed transport in rotation whose quota is not spent.
    /// When a symmetric punch may go out again: `sym_spacing` after the last one sent (a
    /// refunded one was not), or after the bind.
    fn sym_ready_at(&self) -> Option<Instant> {
        let last = self.requests.iter().rev().find(|(_, k)| *k == RetryKind::Sym).map(|(at, _)| *at);
        last.max(self.sym_since_bind).map(|at| at + self.cfg.sym_spacing)
    }

    fn pick(&self) -> Option<RetryKind> {
        if self.requests.len() >= self.cfg.quota_total {
            return None;
        }
        (0..KINDS.len())
            .map(|i| KINDS[(self.next_kind + i) % KINDS.len()])
            .find(|k| {
                self.allowed[k.index()]
                    && !self.skipped[k.index()]
                    && (*k != RetryKind::Sym
                        || self.requests.iter().filter(|(_, r)| *r == RetryKind::Sym).count()
                            < self.cfg.quota_sym)
            })
    }
}

/// What the client's session loop does with `DirectRetry`: when attempts may start, and the
/// attach pipeline that the late legs of the initial connect and the retries' streams share.
/// Pure (no network, no clock of its own): the loop feeds it the session's paths and results.
///
/// One candidate attaches at a time, so the initial legs and a retry never fill the 4-path limit
/// together; the others wait in a short queue.
pub struct RetryDriver<L> {
    retry: DirectRetry,
    /// A direct path is among the session's paths (carrying or not).
    direct_present: bool,
    free_slots: usize,
    /// The attach in progress, and whether it is a retry's stream.
    attaching: Option<bool>,
    queue: VecDeque<(L, bool)>,
}

const QUEUE_MAX: usize = 4;

fn is_direct(kind: super::path::PathKind) -> bool {
    use super::path::PathKind;
    !matches!(kind, PathKind::Relay | PathKind::WebSocket)
}

impl<L> RetryDriver<L> {
    /// For a session whose v2 bind has just succeeded. `primary_direct`: the login path is a
    /// direct one (nothing to look for until it is lost).
    pub fn new(now: Instant, legs_running: bool, primary_direct: bool, sym: bool) -> Self {
        let mut retry = DirectRetry::new(RetryConfig::default());
        retry.set_allowed(RetryKind::Sym, sym);
        retry.bound(now, legs_running);
        if primary_direct {
            retry.set_direct(now, true);
        }
        Self {
            retry,
            direct_present: primary_direct,
            free_slots: usize::MAX,
            attaching: None,
            queue: VecDeque::new(),
        }
    }

    pub fn legs_finished(&mut self, now: Instant) {
        self.retry.legs_finished(now);
    }

    /// The session's paths as the mux reports them. A direct path that carries traffic keeps the
    /// retries off (and, after 60 s, resets their backoff); losing it brings them back.
    pub fn paths(&mut self, now: Instant, snap: &super::mux::PathSnapshot) {
        // A mux that has just been made reports an empty table with no free slots until its actor
        // has published the first real one; a live session always has a path. Taking that for the
        // truth would drop a candidate for want of room.
        if snap.paths.is_empty() {
            return;
        }
        self.free_slots = snap.free_slots;
        self.direct_present = snap.paths.iter().any(|p| is_direct(p.kind));
        let carrying = snap.paths.iter().any(|p| is_direct(p.kind) && (p.out || p.inbound));
        self.retry.set_direct(now, carrying);
    }

    pub fn set_allowed(&mut self, kind: RetryKind, allowed: bool) {
        self.retry.set_allowed(kind, allowed);
    }

    /// An attempt is running that is not needed any more: a direct path came back.
    pub fn attempt_obsolete(&self) -> bool {
        self.retry.in_flight() && self.direct_present && self.attaching.is_none()
    }

    fn gated(&self) -> bool {
        self.attaching.is_some() || self.free_slots == 0 || self.direct_present
    }

    pub fn deadline(&self) -> Option<Instant> {
        if self.gated() {
            return None;
        }
        self.retry.deadline()
    }

    /// Starts the next attempt when it is due.
    pub fn poll(&mut self, now: Instant) -> Decision {
        if self.gated() {
            return match self.retry.stopped() {
                Some(r) => Decision::Stopped(r),
                None => Decision::Idle,
            };
        }
        self.retry.poll(now)
    }

    /// The attempt failed. `not_allowed`: this transport could not be tried at the moment; that is
    /// no failure of the network, and it does not turn the transport off for the session.
    pub fn attempt_failed(
        &mut self,
        now: Instant,
        outcome: Outcome,
        not_allowed: Option<RetryKind>,
        jitter: f64,
    ) {
        match not_allowed {
            // Nothing was tried. The transport may be usable again later (the NAT class, the
            // failure memory, an option), so it stays enabled; the slot goes on to the next
            // scheduled kind at once, and only when none is left does it back off.
            Some(kind) => self.retry.not_allowed(now, kind, jitter),
            None => self.retry.finished(now, outcome, jitter),
        }
    }

    pub fn attempt_cancelled(&mut self, now: Instant) {
        self.retry.finished(now, Outcome::Cancelled, 0.5);
    }

    /// The attempt built a stream: it goes to the attach pipeline. Returns it when it can attach
    /// now.
    pub fn attempt_built(&mut self, now: Instant, leg: L, jitter: f64) -> Option<L> {
        self.offer(now, leg, true, jitter)
    }

    /// A leg of the initial connect that came in late.
    pub fn late_leg(&mut self, now: Instant, leg: L) -> Option<L> {
        self.offer(now, leg, false, 0.5)
    }

    fn offer(&mut self, now: Instant, leg: L, from_retry: bool, jitter: f64) -> Option<L> {
        if self.free_slots == 0 || (self.attaching.is_some() && self.queue.len() >= QUEUE_MAX) {
            if from_retry {
                self.retry.finished(now, Outcome::Failed, jitter);
            }
            return None;
        }
        if self.attaching.is_some() {
            self.queue.push_back((leg, from_retry));
            return None;
        }
        self.attaching = Some(from_retry);
        Some(leg)
    }

    /// The attach in progress ended (the path is on its way to the mux if `ok`). Returns the next
    /// candidate to attach.
    pub fn attach_ended(&mut self, now: Instant, ok: bool, jitter: f64) -> Option<L> {
        if let Some(true) = self.attaching.take() {
            let outcome = if ok { Outcome::Success } else { Outcome::Failed };
            self.retry.finished(now, outcome, jitter);
        }
        let (leg, from_retry) = self.queue.pop_front()?;
        self.attaching = Some(from_retry);
        Some(leg)
    }

    pub fn stop(&mut self, reason: StopReason) {
        self.retry.stop(reason);
    }

    pub fn stopped(&self) -> Option<StopReason> {
        self.retry.stopped()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio::{self, time::advance};

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// Runs one attempt that fails, at the moment it is due; returns the wait that follows.
    async fn fail_round(r: &mut DirectRetry, jitter: f64) -> (RetryKind, Duration) {
        let due = match r.poll(Instant::now()) {
            Decision::Wait(at) => at,
            d => panic!("{d:?}"),
        };
        advance(due - Instant::now()).await;
        let kind = match r.poll(Instant::now()) {
            Decision::Start(k) => k,
            d => panic!("{d:?}"),
        };
        r.finished(Instant::now(), Outcome::Failed, jitter);
        match r.poll(Instant::now()) {
            Decision::Wait(at) => (kind, at - Instant::now()),
            d => panic!("{d:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_retry_backoff_caps_and_resume() {
        let mut r = DirectRetry::new(RetryConfig::default());
        r.bound(Instant::now(), false);
        // Grace first; the waits then follow the table, capped at 300 s. Jitter 0.5 is neutral.
        assert_eq!(r.poll(Instant::now()), Decision::Wait(Instant::now() + secs(5)));
        let mut waits = vec![];
        let mut kinds = vec![];
        for _ in 0..8 {
            let (k, w) = fail_round(&mut r, 0.5).await;
            kinds.push(k);
            waits.push(w.as_secs());
        }
        assert_eq!(waits, vec![5, 15, 30, 60, 120, 300, 300, 300]);
        // Only UDP is scheduled by default (see `SCHEDULED`).
        use RetryKind::*;
        assert_eq!(kinds, vec![Udp; 8]);

        // Jitter bounds: +-20%.
        let mut lo = DirectRetry::new(RetryConfig::default());
        lo.bound(Instant::now(), false);
        assert_eq!(fail_round(&mut lo, 0.0).await.1, secs(4));
        let mut hi = DirectRetry::new(RetryConfig::default());
        hi.bound(Instant::now(), false);
        assert_eq!(fail_round(&mut hi, 1.0).await.1, secs(6));

        // A direct path that has not carried traffic for 60 s keeps the backoff; a stable one
        // resets it.
        r.set_direct(Instant::now(), true);
        assert_eq!(r.poll(Instant::now()), Decision::Idle);
        advance(secs(59)).await;
        r.set_direct(Instant::now(), false);
        let (_, w) = fail_round(&mut r, 0.5).await;
        assert_eq!(w, secs(300));
        r.set_direct(Instant::now(), true);
        advance(secs(61)).await;
        assert_eq!(r.poll(Instant::now()), Decision::Idle);
        r.set_direct(Instant::now(), false);
        let (_, w) = fail_round(&mut r, 0.5).await;
        assert_eq!(w, secs(5));

        // The quota only pauses: 24 requests are spent, the 25th waits for the window, then runs.
        // (With the default backoff 24 requests take over an hour; short waits reach the cap.)
        let mut q = DirectRetry::new(RetryConfig { backoff: [secs(1); 6], ..Default::default() });
        q.bound(Instant::now(), false);
        let first = Instant::now() + secs(5);
        for _ in 0..24 {
            let at = match q.poll(Instant::now()) {
                Decision::Wait(at) => at,
                d => panic!("{d:?}"),
            };
            advance(at - Instant::now()).await;
            assert!(matches!(q.poll(Instant::now()), Decision::Start(_)));
            q.finished(Instant::now(), Outcome::Failed, 0.5);
        }
        let at = match q.poll(Instant::now()) {
            Decision::Wait(at) => at,
            d => panic!("{d:?}"),
        };
        advance(at - Instant::now()).await;
        // Due now, but the window of the first request has not passed.
        assert_eq!(q.poll(Instant::now()), Decision::Wait(first + secs(3600)));
        advance(first + secs(3600) - Instant::now()).await;
        assert!(matches!(q.poll(Instant::now()), Decision::Start(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_retry_rotation_never_yields_tcp_or_webrtc() {
        // (No sym spacing: the rotation is what is looked at.)
        let mut r = DirectRetry::new(RetryConfig {
            backoff: [secs(1); 6],
            sym_spacing: Duration::ZERO,
            ..Default::default()
        });
        // Asking for everything changes nothing for TCP and WebRTC.
        for k in [RetryKind::Udp, RetryKind::Tcp, RetryKind::WebRtc, RetryKind::Sym] {
            r.set_allowed(k, true);
        }
        r.bound(Instant::now(), false);
        let mut kinds = vec![];
        for _ in 0..8 {
            kinds.push(fail_round(&mut r, 0.5).await.0);
        }
        assert!(kinds.iter().all(|k| matches!(k, RetryKind::Udp | RetryKind::Sym)), "{kinds:?}");
        assert!(kinds.contains(&RetryKind::Udp) && kinds.contains(&RetryKind::Sym));
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_retry_stop_and_single_flight() {
        let mut r = DirectRetry::new(RetryConfig::default());
        // Not bound yet: nothing scheduled.
        assert_eq!(r.poll(Instant::now()), Decision::Idle);
        // Initial legs running: wait for them, up to 20 s; finishing earlier brings it to 5 s.
        r.bound(Instant::now(), true);
        assert_eq!(r.poll(Instant::now()), Decision::Wait(Instant::now() + secs(20)));
        advance(secs(3)).await;
        r.legs_finished(Instant::now());
        assert_eq!(r.poll(Instant::now()), Decision::Wait(Instant::now() + secs(5)));
        advance(secs(5)).await;
        assert!(matches!(r.poll(Instant::now()), Decision::Start(RetryKind::Udp)));
        // Single flight: nothing else starts, whatever happens around it.
        r.legs_finished(Instant::now());
        r.set_direct(Instant::now(), false);
        advance(secs(600)).await;
        assert_eq!(r.poll(Instant::now()), Decision::Idle);
        // A cancel is not a network failure: no backoff step, retry after the grace.
        r.finished(Instant::now(), Outcome::Cancelled, 0.5);
        assert_eq!(r.poll(Instant::now()), Decision::Wait(Instant::now() + secs(5)));
        advance(secs(5)).await;
        assert!(matches!(r.poll(Instant::now()), Decision::Start(RetryKind::Udp)));
        r.finished(Instant::now(), Outcome::Failed, 0.5);
        assert_eq!(r.poll(Instant::now()), Decision::Wait(Instant::now() + secs(5)));

        // Stop conditions, sticky, also while an attempt runs.
        for (o, why) in [
            (Outcome::Forbidden, StopReason::PolicyForbidden),
            (Outcome::AuthFailed, StopReason::AuthFailed),
        ] {
            let mut s = DirectRetry::new(RetryConfig::default());
            s.bound(Instant::now(), false);
            advance(secs(5)).await;
            assert!(matches!(s.poll(Instant::now()), Decision::Start(_)));
            s.finished(Instant::now(), o, 0.5);
            advance(secs(1000)).await;
            assert_eq!(s.poll(Instant::now()), Decision::Stopped(why));
            s.bound(Instant::now(), false);
            assert_eq!(s.poll(Instant::now()), Decision::Stopped(why));
        }
        for why in [StopReason::SessionEnded, StopReason::BindRejected, StopReason::NotV2] {
            let mut s = DirectRetry::new(RetryConfig::default());
            s.bound(Instant::now(), false);
            s.stop(why);
            s.stop(StopReason::AuthFailed); // the first reason stays
            advance(secs(100)).await;
            assert_eq!(s.poll(Instant::now()), Decision::Stopped(why));
        }

        // A forbidden transport is skipped; sym is capped per window (4 here).
        let mut s = DirectRetry::new(RetryConfig { quota_sym: 4, ..Default::default() });
        s.set_allowed(RetryKind::Udp, false);
        s.set_allowed(RetryKind::Tcp, false);
        s.set_allowed(RetryKind::WebRtc, false);
        s.set_allowed(RetryKind::Sym, true);
        s.bound(Instant::now(), false);
        for _ in 0..4 {
            advance(secs(300)).await;
            assert!(matches!(s.poll(Instant::now()), Decision::Start(RetryKind::Sym)));
            s.finished(Instant::now(), Outcome::Failed, 0.5);
        }
        advance(secs(300)).await;
        assert!(matches!(s.poll(Instant::now()), Decision::Wait(_)));
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_sym_retries_keep_the_targets_source_cooldown() {
        use RetryKind::*;
        let spacing = RetryConfig::default().sym_spacing;
        assert!(spacing > crate::sym_punch::plan::SOURCE_COOLDOWN);
        let mut s = DirectRetry::new(RetryConfig { backoff: [secs(1); 6], ..Default::default() });
        s.set_allowed(Udp, false);
        s.set_allowed(Sym, true);
        let bound = Instant::now();
        s.bound(bound, false);
        // The grace is up, but the initial connect's own punch went out around the bind.
        advance(secs(5)).await;
        assert_eq!(s.poll(Instant::now()), Decision::Wait(bound + spacing));
        advance(bound + spacing - Instant::now()).await;
        assert_eq!(s.poll(Instant::now()), Decision::Start(Sym));
        let sent = Instant::now();
        s.finished(Instant::now(), Outcome::Failed, 0.5);
        // The backoff (1 s) is shorter than the spacing: the next one waits for the spacing.
        advance(secs(1)).await;
        assert_eq!(s.poll(Instant::now()), Decision::Wait(sent + spacing));
        advance(sent + spacing - Instant::now()).await;
        assert_eq!(s.poll(Instant::now()), Decision::Start(Sym));
        // Turned away before it was sent: it does not count, the one before still does.
        s.not_allowed(Instant::now(), Sym, 0.5);
        advance(secs(1)).await;
        assert_eq!(s.poll(Instant::now()), Decision::Start(Sym));
        // UDP is not held back by it.
        let mut u = DirectRetry::new(RetryConfig::default());
        u.bound(Instant::now(), false);
        advance(secs(5)).await;
        assert_eq!(u.poll(Instant::now()), Decision::Start(Udp));

        // Behind a symmetric NAT (UDP turned away in every slot): the slot's Sym turn waits for
        // the spacing, and no backoff step is spent on the wait.
        let t0 = Instant::now();
        let mut d = RetryDriver::<u32>::new(t0, false, false, true);
        assert_eq!(start_when_due(&mut d).await, Udp);
        assert_eq!(Instant::now(), t0 + secs(5));
        d.attempt_failed(Instant::now(), Outcome::Failed, Some(Udp), 0.5);
        assert_eq!(start_when_due(&mut d).await, Sym);
        assert_eq!(Instant::now(), t0 + spacing);
        d.attempt_failed(Instant::now(), Outcome::Failed, None, 0.5);
        // The first backoff step (5 s) would come sooner than the spacing allows.
        assert_eq!(start_when_due(&mut d).await, Udp);
        d.attempt_failed(Instant::now(), Outcome::Failed, Some(Udp), 0.5);
        assert_eq!(start_when_due(&mut d).await, Sym);
        assert_eq!(Instant::now(), t0 + spacing * 2);
        d.attempt_failed(Instant::now(), Outcome::Failed, None, 0.5);
        // The second step (15 s) is longer than the spacing: as before.
        assert_eq!(start_when_due(&mut d).await, Udp);
        d.attempt_failed(Instant::now(), Outcome::Failed, Some(Udp), 0.5);
        assert_eq!(start_when_due(&mut d).await, Sym);
        assert_eq!(Instant::now(), t0 + spacing * 2 + secs(15));
    }

    use super::super::{
        mux::{PathInfo, PathSnapshot},
        path::{PathId, PathKind},
    };

    fn snap(paths: &[(u32, PathKind, bool)], free_slots: usize) -> PathSnapshot {
        PathSnapshot {
            paths: paths
                .iter()
                .map(|&(id, kind, active)| PathInfo { id: PathId(id), kind, out: active, inbound: active })
                .collect(),
            free_slots,
        }
    }

    /// Advances to the driver's deadline and starts the attempt due there.
    async fn start(d: &mut RetryDriver<u32>) -> RetryKind {
        let at = d.deadline().expect("a deadline");
        advance(at - Instant::now()).await;
        match d.poll(Instant::now()) {
            Decision::Start(k) => k,
            x => panic!("{x:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_relay_only_bound_session_reacquires_direct() {
        // Bound on the relay with nothing else: no mux, no event, no direct path ever seen. The
        // first attempt is due after the grace.
        let mut d = RetryDriver::<u32>::new(Instant::now(), false, false, false);
        assert_eq!(d.deadline(), Some(Instant::now() + secs(5)));
        assert_eq!(start(&mut d).await, RetryKind::Udp);
        // Single flight: nothing else is due while it runs.
        assert_eq!(d.deadline(), None);
        // Built: it attaches at once, and when that is done the mux reports a direct path.
        assert_eq!(d.attempt_built(Instant::now(), 11, 0.5), Some(11));
        assert!(d.attach_ended(Instant::now(), true, 0.5).is_none());
        d.paths(
            Instant::now(),
            &snap(&[(1, PathKind::Relay, false), (2, PathKind::Udp, true)], 2),
        );
        assert_eq!(d.deadline(), None);
        assert_eq!(d.poll(Instant::now()), Decision::Idle);
        // The direct path carries for 60 s: the backoff would restart (it had not advanced).
        advance(secs(61)).await;
        assert_eq!(d.poll(Instant::now()), Decision::Idle);
        // It dies and the session is on the relay again: wanted again after the grace, with the
        // next transport.
        d.paths(Instant::now(), &snap(&[(1, PathKind::Relay, true)], 3));
        assert_eq!(d.deadline(), Some(Instant::now() + secs(5)));
        assert_eq!(start(&mut d).await, RetryKind::Udp);

        // A failed attempt backs off; the session that started on a direct path waits for its loss.
        d.attempt_failed(Instant::now(), Outcome::Failed, None, 0.5);
        assert_eq!(d.deadline(), Some(Instant::now() + secs(5)));
        let mut d = RetryDriver::<u32>::new(Instant::now(), false, true, false);
        assert_eq!(d.deadline(), None);
        d.paths(Instant::now(), &snap(&[(1, PathKind::Tcp, true), (2, PathKind::Relay, false)], 2));
        assert_eq!(d.deadline(), None);
        d.paths(Instant::now(), &snap(&[(2, PathKind::Relay, true)], 3));
        assert!(d.deadline().is_some());

        // Initial legs still running: up to 20 s for them, 5 s once they are done.
        let mut d = RetryDriver::<u32>::new(Instant::now(), true, false, false);
        assert_eq!(d.deadline(), Some(Instant::now() + secs(20)));
        d.legs_finished(Instant::now());
        assert_eq!(d.deadline(), Some(Instant::now() + secs(5)));

        // A transport that could not be tried is not a failure of the network; a policy ban ends it.
        let mut d = RetryDriver::<u32>::new(Instant::now(), false, false, true);
        d.retry.cfg.sym_spacing = Duration::ZERO;
        assert_eq!(start(&mut d).await, RetryKind::Udp);
        d.attempt_failed(Instant::now(), Outcome::Failed, Some(RetryKind::Udp), 0.5);
        assert_eq!(start(&mut d).await, RetryKind::Sym);
        // Not tried is no stop and no switch-off: both transports come round again.
        d.attempt_failed(Instant::now(), Outcome::Failed, Some(RetryKind::Sym), 0.5);
        assert_eq!(start(&mut d).await, RetryKind::Udp);
        d.attempt_failed(Instant::now(), Outcome::Failed, Some(RetryKind::Udp), 0.5);
        assert_eq!(start(&mut d).await, RetryKind::Sym);
        d.attempt_failed(Instant::now(), Outcome::Forbidden, None, 0.5);
        assert_eq!(d.poll(Instant::now()), Decision::Stopped(StopReason::PolicyForbidden));
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_late_leg_and_retry_do_not_duplicate_candidates() {
        let mut d = RetryDriver::<u32>::new(Instant::now(), true, false, false);
        // A late leg of the initial connect attaches; nothing else starts meanwhile, though the
        // retry is due.
        assert_eq!(d.late_leg(Instant::now(), 1), Some(1));
        advance(secs(30)).await;
        assert_eq!(d.deadline(), None);
        assert_eq!(d.poll(Instant::now()), Decision::Idle);
        // It ended without a path: the retry goes on.
        assert!(d.attach_ended(Instant::now(), false, 0.5).is_none());
        let Decision::Start(_) = d.poll(Instant::now()) else { panic!() };
        // The attempt is built while another late leg attaches: it waits its turn.
        assert_eq!(d.late_leg(Instant::now(), 2), Some(2));
        assert_eq!(d.attempt_built(Instant::now(), 3, 0.5), None);
        assert_eq!(d.late_leg(Instant::now(), 4), None);
        // Strictly one at a time, in arrival order.
        assert_eq!(d.attach_ended(Instant::now(), true, 0.5), Some(3));
        assert_eq!(d.attach_ended(Instant::now(), true, 0.5), Some(4));
        assert_eq!(d.attach_ended(Instant::now(), true, 0.5), None);
        // The attempt's attach is over (ok): the retry is not in flight any more.
        assert!(!d.retry.in_flight());

        // The 4-path limit: no room, the stream is dropped and counted as a failure.
        let mut d = RetryDriver::<u32>::new(Instant::now(), false, false, false);
        d.paths(Instant::now(), &snap(&[(1, PathKind::Relay, true)], 0));
        assert_eq!(d.deadline(), None, "no slot, no attempt");
        d.paths(Instant::now(), &snap(&[(1, PathKind::Relay, true)], 1));
        assert_eq!(start(&mut d).await, RetryKind::Udp);
        d.paths(Instant::now(), &snap(&[(1, PathKind::Relay, true), (2, PathKind::Tcp, false)], 0));
        assert_eq!(d.attempt_built(Instant::now(), 9, 0.5), None);
        assert!(!d.retry.in_flight());

        // A direct path that came in by another way while an attempt runs makes it obsolete.
        let mut d = RetryDriver::<u32>::new(Instant::now(), false, false, false);
        start(&mut d).await;
        assert!(!d.attempt_obsolete());
        d.paths(Instant::now(), &snap(&[(1, PathKind::Relay, true), (2, PathKind::Udp, true)], 2));
        assert!(d.attempt_obsolete());
        d.attempt_cancelled(Instant::now());
        assert!(!d.retry.in_flight());
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_not_allowed_costs_no_quota() {
        // A symmetric punch in its cooldown is turned away before anything is sent, again and
        // again: the sym quota and the total stay whole.
        let cfg = RetryConfig { backoff: [secs(1); 6], sym_spacing: Duration::ZERO, ..Default::default() };
        let mut d = RetryDriver::<u32>::new(Instant::now(), false, false, true);
        d.retry.cfg = cfg;
        for _ in 0..30 {
            let k = start(&mut d).await;
            d.attempt_failed(Instant::now(), Outcome::Failed, Some(k), 0.5);
        }
        assert!(d.retry.requests.is_empty(), "{:?}", d.retry.requests);
        // A cancel is not refunded: its request may have gone out.
        let k = start(&mut d).await;
        d.attempt_cancelled(Instant::now());
        assert_eq!(d.retry.requests.len(), 1, "{k:?}");
        // The other kind's record stays when one kind is refunded.
        let at = d.deadline().unwrap();
        advance(at - Instant::now()).await;
        let k2 = match d.poll(Instant::now()) {
            Decision::Start(k) => k,
            x => panic!("{x:?}"),
        };
        assert_ne!(k, k2);
        d.attempt_failed(Instant::now(), Outcome::Failed, Some(k2), 0.5);
        assert_eq!(d.retry.requests.len(), 1);
    }

    /// Starts at the driver's deadline, following it where it moves (a `Wait`), as the session
    /// loop does.
    async fn start_when_due(d: &mut RetryDriver<u32>) -> RetryKind {
        for _ in 0..3 {
            if let Some(at) = d.deadline() {
                advance(at.saturating_duration_since(Instant::now())).await;
            }
            match d.poll(Instant::now()) {
                Decision::Start(k) => return k,
                Decision::Wait(_) => {}
                x => panic!("{x:?}"),
            }
        }
        panic!("never started");
    }

    /// Starts at the driver's deadline, at the current instant or after waiting for it.
    async fn start_any(d: &mut RetryDriver<u32>) -> RetryKind {
        if let Some(at) = d.deadline() {
            advance(at.saturating_duration_since(Instant::now())).await;
        }
        match d.poll(Instant::now()) {
            Decision::Start(k) => k,
            x => panic!("{x:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_not_allowed_kind_does_not_waste_the_slot() {
        // UDP is never allowed (a symmetric NAT); Sym is. Every backoff slot ends in a Sym
        // attempt: the turned-away UDP turn moves on to it at the same instant.
        // (No sym spacing here: `mp2_sym_retries_keep_the_targets_source_cooldown` has it.)
        let t0 = Instant::now();
        let mut d = RetryDriver::<u32>::new(t0, false, false, true);
        d.retry.cfg.sym_spacing = Duration::ZERO;
        let mut sym_at = vec![];
        for _ in 0..4 {
            let mut k = start_any(&mut d).await;
            let slot_at = Instant::now();
            let mut turned_away = 0;
            while k == RetryKind::Udp {
                turned_away += 1;
                assert!(turned_away <= 1, "UDP comes round once per slot");
                d.attempt_failed(Instant::now(), Outcome::Failed, Some(RetryKind::Udp), 0.5);
                k = start_any(&mut d).await;
                assert_eq!(Instant::now(), slot_at, "no wait between the kinds of one slot");
            }
            assert_eq!(k, RetryKind::Sym);
            sym_at.push(Instant::now() - t0);
            d.attempt_failed(Instant::now(), Outcome::Failed, None, 0.5);
        }
        // Grace, then the backoff table: a Sym attempt at every slot, not at every second one.
        let gaps: Vec<u64> = sym_at.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
        assert_eq!(sym_at[0], secs(5));
        assert_eq!(gaps, vec![5, 15, 30]);
        // Nothing was sent for the turned-away turns: the quota holds the Sym attempts only.
        assert_eq!(d.retry.requests.len(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_all_kinds_not_allowed_falls_back_to_backoff() {
        let t0 = Instant::now();
        let mut d = RetryDriver::<u32>::new(t0, false, false, true);
        d.retry.cfg.sym_spacing = Duration::ZERO;
        let mut slots = vec![];
        for _ in 0..5 {
            let at = d.deadline().expect("a deadline");
            advance(at - Instant::now()).await;
            slots.push(Instant::now() - t0);
            // One pass: each scheduled kind once, at the same instant, then the backoff wait.
            let mut tried = vec![];
            while let Decision::Start(k) = d.poll(Instant::now()) {
                assert!(tried.len() < 2, "a tight loop: {tried:?}");
                tried.push(k);
                d.attempt_failed(Instant::now(), Outcome::Failed, Some(k), 0.5);
            }
            assert_eq!(tried.len(), 2, "{tried:?}");
            assert!(tried.contains(&RetryKind::Udp) && tried.contains(&RetryKind::Sym));
            assert!(d.deadline().unwrap() > Instant::now(), "backs off");
            assert!(matches!(d.poll(Instant::now()), Decision::Wait(_)));
        }
        let gaps: Vec<u64> = slots.windows(2).map(|w| (w[1] - w[0]).as_secs()).collect();
        assert_eq!(slots[0], secs(5));
        assert_eq!(gaps, vec![5, 15, 30, 60], "the normal backoff steps");
        // Nothing counted against the quota.
        assert!(d.retry.requests.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_the_first_empty_snapshot_is_ignored() {
        let mut d = RetryDriver::<u32>::new(Instant::now(), false, false, false);
        // `add_path` made the mux; its watch still holds the default value.
        d.paths(Instant::now(), &PathSnapshot::default());
        assert_eq!(d.late_leg(Instant::now(), 1), Some(1), "room is not 0");
        assert!(d.attach_ended(Instant::now(), true, 0.5).is_none());
        assert!(d.deadline().is_some());
        // The real one counts, a full table included.
        d.paths(Instant::now(), &snap(&[(1, PathKind::Relay, true), (2, PathKind::Udp, false)], 0));
        assert_eq!(d.late_leg(Instant::now(), 2), None);
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_backoff_resets_when_a_stable_direct_path_drops() {
        let mut r = DirectRetry::new(RetryConfig::default());
        r.bound(Instant::now(), false);
        // Run the backoff up.
        for _ in 0..4 {
            fail_round(&mut r, 0.5).await;
        }
        let (_, w) = fail_round(&mut r, 0.5).await;
        assert_eq!(w, secs(120));
        // A direct path carries 61 s and then drops, with no `poll` in between (it was gated).
        r.set_direct(Instant::now(), true);
        advance(secs(61)).await;
        r.set_direct(Instant::now(), false);
        let (_, w) = fail_round(&mut r, 0.5).await;
        assert_eq!(w, secs(5), "the backoff starts over");
        // One that dropped early (59 s) does not earn it.
        r.set_direct(Instant::now(), true);
        advance(secs(59)).await;
        r.set_direct(Instant::now(), false);
        let (_, w) = fail_round(&mut r, 0.5).await;
        assert_eq!(w, secs(15));
    }
}
