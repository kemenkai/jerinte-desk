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
            quota_sym: 4,
            stable_after: s(60),
        }
    }
}

pub struct DirectRetry {
    cfg: RetryConfig,
    allowed: [bool; 4],
    next_kind: usize,
    step: usize,
    due: Option<Instant>,
    in_flight: bool,
    direct_since: Option<Instant>,
    requests: VecDeque<(Instant, RetryKind)>,
    stopped: Option<StopReason>,
}

impl DirectRetry {
    pub fn new(cfg: RetryConfig) -> Self {
        Self {
            cfg,
            // Sym is enabled by its own wiring.
            allowed: [true, true, true, false],
            next_kind: 0,
            step: 0,
            due: None,
            in_flight: false,
            direct_since: None,
            requests: VecDeque::new(),
            stopped: None,
        }
    }

    /// Allow or forbid a transport (policy, platform, feature).
    pub fn set_allowed(&mut self, kind: RetryKind, allowed: bool) {
        self.allowed[kind.index()] = allowed;
    }

    /// The v2 bind succeeded. With initial legs still running the first attempt waits for them
    /// (at most `legs_grace`); `legs_finished` shortens that.
    pub fn bound(&mut self, now: Instant, legs_running: bool) {
        let wait = if legs_running { self.cfg.legs_grace } else { self.cfg.grace };
        self.due = Some(now + wait);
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
        } else if self.direct_since.take().is_some() {
            // Fell back to the relay: look for a direct path again soon.
            self.sooner(now + self.cfg.grace);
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
            None if self.requests.is_empty() => return Decision::Idle, // nothing allowed at all
            // Quota spent: pause until the oldest request leaves the window.
            None => return Decision::Wait(self.requests[0].0 + self.cfg.quota_window),
        };
        self.requests.push_back((now, kind));
        self.next_kind = kind.index() + 1;
        self.in_flight = true;
        self.due = None;
        Decision::Start(kind)
    }

    /// The attempt `poll` started ended. `jitter` is uniform in [0, 1).
    pub fn finished(&mut self, now: Instant, outcome: Outcome, jitter: f64) {
        self.in_flight = false;
        match outcome {
            Outcome::Success => {}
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
    fn pick(&self) -> Option<RetryKind> {
        if self.requests.len() >= self.cfg.quota_total {
            return None;
        }
        (0..KINDS.len())
            .map(|i| KINDS[(self.next_kind + i) % KINDS.len()])
            .find(|k| {
                self.allowed[k.index()]
                    && (*k != RetryKind::Sym
                        || self.requests.iter().filter(|(_, r)| *r == RetryKind::Sym).count()
                            < self.cfg.quota_sym)
            })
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
        // Quota-free rotation over the allowed transports; sym is not enabled.
        use RetryKind::*;
        assert_eq!(kinds, vec![Udp, Tcp, WebRtc, Udp, Tcp, WebRtc, Udp, Tcp]);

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
        assert!(matches!(r.poll(Instant::now()), Decision::Start(RetryKind::Tcp)));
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

        // A forbidden transport is skipped; sym is capped at 4 per window.
        let mut s = DirectRetry::new(RetryConfig::default());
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
}
