//! Path quality for protocol v2: what a path's probes say about it (`ProbeTracker`), and the
//! choice of the path to send on (`PathSelector`, below). Pure: time is passed in, nothing here
//! owns a timer, a socket or a task; the actor drives it.
//!
//! The probes travel the same queue as the session's data on purpose, so a path with a standing
//! queue shows it in its RTT. What they measure is therefore not the bare network RTT, and a
//! probe that goes unanswered is a timeout of the probe, not a lost packet and not a dead path
//! (death stays the actor's liveness rule, which counts bytes arriving).
//!
//! A queue on the current path is not by itself a reason to leave it. Where every path goes
//! through the same narrow link, the path that carries the session queues and an idle standby
//! does not, though moving the session there moves the queue with it. So a candidate that
//! queues itself is no way out, and a current path whose queue has gone is judged by what it
//! takes now, not by averages that still remember the queue.

use std::{collections::VecDeque, time::Duration};

use hbb_common::{log, tokio::time::Instant};

use super::path::PathId;

/// Probes of one path that may be unanswered at once. At the cap no further probe is sent, so a
/// path whose writer is stuck does not collect an endless queue of pings.
pub const MAX_OUTSTANDING: usize = 4;
/// A probe unanswered this long counts as timed out (once).
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// How many finished probes the timeout ratio looks at.
pub const RESULT_WINDOW: usize = 8;
/// How many RTT samples the baseline (the least RTT seen lately) looks at.
const BASELINE_WINDOW: usize = 16;
/// Weight of a new sample in the RTT average: 1/8.
const EWMA_DIV: f64 = 8.0;
/// What a probe timeout ratio of 1.0 adds to a score, in milliseconds.
pub const TIMEOUT_PENALTY_MS: f64 = 1000.0;

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// The probes of one path.
#[derive(Debug)]
pub struct ProbeTracker {
    id: PathId,
    next_seq: u64,
    /// Sent and not answered: (seq, when).
    outstanding: VecDeque<(u64, Instant)>,
    /// The last finished probes, true for answered.
    results: VecDeque<bool>,
    rtts: VecDeque<Duration>,
    /// The last answer's RTT.
    last_rtt: Option<Duration>,
    ewma_ms: Option<f64>,
    /// Answers taken (matched ones only).
    samples: u64,
    last_pong: Option<Instant>,
}

impl ProbeTracker {
    pub fn new(id: PathId) -> Self {
        Self {
            id,
            next_seq: 1, // 0 is what a v1 ping carries: never a probe of ours
            outstanding: VecDeque::new(),
            results: VecDeque::new(),
            rtts: VecDeque::new(),
            last_rtt: None,
            ewma_ms: None,
            samples: 0,
            last_pong: None,
        }
    }

    /// The seq of a probe to send now, or `None` when too many are unanswered.
    pub fn sent(&mut self, now: Instant) -> Option<u64> {
        if self.outstanding.len() >= MAX_OUTSTANDING {
            return None;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.outstanding.push_back((seq, now));
        Some(seq)
    }

    /// A pong came in: on path `arrived_on`, naming `pong_path`, for `seq`. Only an answer to an
    /// outstanding probe of this path counts, once; a repeated, late (already timed out), unknown
    /// or misrouted one changes nothing. Returns the RTT it gave.
    pub fn pong(&mut self, arrived_on: PathId, pong_path: u32, seq: u64, now: Instant) -> Option<Duration> {
        if arrived_on != self.id || pong_path != self.id.0 {
            return None;
        }
        let i = self.outstanding.iter().position(|(s, _)| *s == seq)?;
        let (_, at) = self.outstanding.remove(i)?;
        let rtt = now.saturating_duration_since(at);
        push_capped(&mut self.results, true, RESULT_WINDOW);
        push_capped(&mut self.rtts, rtt, BASELINE_WINDOW);
        self.last_rtt = Some(rtt);
        self.ewma_ms = Some(match self.ewma_ms {
            None => ms(rtt),
            Some(e) => e + (ms(rtt) - e) / EWMA_DIV,
        });
        self.samples += 1;
        self.last_pong = Some(now);
        Some(rtt)
    }

    /// Lets the probes that waited too long time out, each once. Returns how many did.
    pub fn tick(&mut self, now: Instant) -> usize {
        let mut n = 0;
        while let Some((_, at)) = self.outstanding.front() {
            if now.saturating_duration_since(*at) < PROBE_TIMEOUT {
                break;
            }
            self.outstanding.pop_front();
            push_capped(&mut self.results, false, RESULT_WINDOW);
            n += 1;
        }
        n
    }

    /// Averaged RTT (weight 1/8 for a new sample); `None` before the first answer.
    pub fn rtt(&self) -> Option<Duration> {
        self.ewma_ms.map(|e| Duration::from_secs_f64(e / 1000.0))
    }

    /// The least RTT among the last samples: what the path takes with an empty queue, roughly.
    pub fn baseline(&self) -> Option<Duration> {
        self.rtts.iter().min().copied()
    }

    /// How much the averaged RTT is above the baseline: the queue, as far as one number says.
    pub fn queueing(&self) -> Option<Duration> {
        Some(self.rtt()?.saturating_sub(self.baseline()?))
    }

    /// What the path takes now: the last answer's RTT, or the age of the oldest unanswered probe
    /// when that is longer (a path that stopped answering is not taken at its last answer).
    /// `None` before the first answer.
    pub fn rtt_now(&self, now: Instant) -> Option<Duration> {
        let last = self.last_rtt?;
        Some(last.max(self.oldest_age(now).unwrap_or_default()))
    }

    /// How far `rtt_now` is above the baseline: the queue the path has now. Unlike `queueing`,
    /// which averages, this follows a queue as it comes and as it goes. The baseline is the least
    /// RTT of the last samples, as for `queueing`: what the path takes with an empty queue,
    /// measured on that path (a relay's longer way round is not a queue), and following a path
    /// whose route changed once its old samples are out of the window.
    pub fn queue_now(&self, now: Instant) -> Option<Duration> {
        Some(self.rtt_now(now)?.saturating_sub(self.baseline()?))
    }

    /// Share of the last finished probes that timed out (0 with none finished).
    pub fn timeout_ratio(&self) -> f64 {
        if self.results.is_empty() {
            return 0.0;
        }
        self.results.iter().filter(|ok| !**ok).count() as f64 / self.results.len() as f64
    }

    /// How long the oldest unanswered probe has waited. It grows while the path says nothing,
    /// whatever else arrives on it.
    pub fn oldest_age(&self, now: Instant) -> Option<Duration> {
        self.outstanding.front().map(|(_, at)| now.saturating_duration_since(*at))
    }

    pub fn outstanding(&self) -> usize {
        self.outstanding.len()
    }

    /// Answers taken so far.
    pub fn samples(&self) -> u64 {
        self.samples
    }

    pub fn last_pong(&self) -> Option<Instant> {
        self.last_pong
    }

    /// Lower is better, in milliseconds: the worse of the averaged RTT and the age of the oldest
    /// unanswered probe, plus a penalty for timed-out probes. `None` while nothing is known.
    /// A path that stops answering cannot keep a low score: the age term rises, and after the
    /// probes time out the ratio does.
    pub fn score(&self, now: Instant) -> Option<f64> {
        let age = self.oldest_age(now).map(ms);
        if self.ewma_ms.is_none() && age.is_none() && self.results.is_empty() {
            return None;
        }
        let worst = self.ewma_ms.unwrap_or(0.0).max(age.unwrap_or(0.0));
        Some(worst + TIMEOUT_PENALTY_MS * self.timeout_ratio())
    }
}

/// What the selector knows of one live path.
#[derive(Debug, Clone, Copy)]
pub struct Candidate {
    pub id: PathId,
    /// Not a relay: preferred when scores are close.
    pub direct: bool,
    /// `ProbeTracker::score`; lower is better.
    pub score: Option<f64>,
    /// Answers the path's probes have got.
    pub samples: u64,
    pub last_pong: Option<Instant>,
    /// `ProbeTracker::rtt_now`, ms.
    pub rtt_now: Option<f64>,
    /// `ProbeTracker::queue_now`, ms.
    pub queue_now: Option<f64>,
}

impl Candidate {
    pub fn of(t: &ProbeTracker, direct: bool, now: Instant) -> Self {
        Self {
            id: t.id,
            direct,
            score: t.score(now),
            samples: t.samples(),
            last_pong: t.last_pong(),
            rtt_now: t.rtt_now(now).map(ms),
            queue_now: t.queue_now(now).map(ms),
        }
    }

    /// Queues itself (`queue_now` at `queue_ms` or more).
    fn queues(&self, queue_ms: f64) -> bool {
        self.queue_now.map_or(false, |q| q >= queue_ms)
    }
}

/// When a path may take over from the current one.
#[derive(Debug, Clone, Copy)]
pub struct SelectorConfig {
    /// The candidate must be this much better (ms) ...
    pub min_gain_ms: f64,
    /// ... or this share of the current score, whichever is more.
    pub min_gain_frac: f64,
    /// ... continuously for this long.
    pub sustain: Duration,
    /// After the current path changed, no quality switch for this long.
    pub dwell: Duration,
    /// A candidate needs this many answers ...
    pub min_samples: u64,
    /// ... the last one not older than this.
    pub fresh: Duration,
    /// Scores this close (ms) are a tie, which a direct path wins.
    pub tie_ms: f64,
    /// A path whose `queue_now` is this much (ms) or more queues. A candidate that queues is no
    /// way out of the current path's queue (the queue it shows is likely the same narrow link,
    /// which a switch only moves the session's load onto); a current path that queues less has
    /// recovered and is judged by its `rtt_now`.
    pub queue_ms: f64,
}

impl Default for SelectorConfig {
    fn default() -> Self {
        Self {
            min_gain_ms: 100.0,
            min_gain_frac: 0.25,
            sustain: Duration::from_secs(3),
            dwell: Duration::from_secs(15),
            min_samples: 3,
            fresh: Duration::from_secs(3),
            tie_ms: 20.0,
            queue_ms: 100.0,
        }
    }
}

impl SelectorConfig {
    /// How much better than `current` (a score, ms) a path has to be to count as clearly better.
    pub fn gain_needed(&self, current: f64) -> f64 {
        self.min_gain_ms.max(current * self.min_gain_frac)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Stay,
    Switch(PathId),
}

/// How often a pending candidate or a held one is logged at most (a switch always is).
const NOTE_EVERY: Duration = Duration::from_secs(5);

/// Chooses the path to send on, with hysteresis: a candidate has to be clearly better, for a
/// while, with fresh samples, and not soon after the last change; a path that died is replaced
/// at once. A candidate that queues itself is not better, and a current path that no longer
/// queues is taken at what it takes now. It is told the current path on every call and notices
/// a change by itself.
#[derive(Debug)]
pub struct PathSelector {
    cfg: SelectorConfig,
    current: Option<PathId>,
    /// When `current` last changed (not set for the first one seen).
    changed_at: Option<Instant>,
    /// The candidate that has been clearly better, and since when.
    pending: Option<(PathId, Instant)>,
    /// When a pending or held candidate was last logged.
    noted: Option<Instant>,
}

impl PathSelector {
    pub fn new(cfg: SelectorConfig) -> Self {
        Self {
            cfg,
            current: None,
            changed_at: None,
            pending: None,
            noted: None,
        }
    }

    pub fn cfg(&self) -> &SelectorConfig {
        &self.cfg
    }

    /// `current` is the path the session sends on now (`None` when it has none); `paths` are the
    /// live ones, the current one among them.
    pub fn decide(&mut self, now: Instant, current: Option<PathId>, paths: &[Candidate]) -> Decision {
        if current != self.current {
            if self.current.is_some() {
                self.changed_at = Some(now);
            }
            self.current = current;
            self.pending = None;
        }
        let cur = current.and_then(|c| paths.iter().find(|p| p.id == c));
        let Some(cur) = cur else {
            // The current path is gone (or there was none): no sustain, no dwell.
            self.pending = None;
            return self.best(now, paths, false).map_or(Decision::Stay, Decision::Switch);
        };
        let queue_ms = self.cfg.queue_ms;
        let mut held = false;
        let better = cur.score.and_then(|score| {
            // Its queue gone, the current path is taken at what it takes now: the average and
            // the timeout penalty still remember the queue, and a switch on them would follow the
            // past. A path that is only slower than another still loses to it.
            let cs = match (cur.queue_now, cur.rtt_now) {
                (Some(q), Some(r)) if q <= queue_ms => score.min(r),
                _ => score,
            };
            let need = self.cfg.gain_needed(cs);
            let others: Vec<Candidate> = paths
                .iter()
                .filter(|p| {
                    p.id != cur.id
                        && p.score.map_or(false, |s| {
                            // Clearly better; or, for a direct path against a relay, as good
                            // (within a tie): else a session that began on the relay never
                            // leaves it, since a new path is as quick as an idle one.
                            s <= cs - need || (p.direct && !cur.direct && s <= cs + self.cfg.tie_ms)
                        })
                })
                // Either way not while it queues itself: its own queue says the narrow link is
                // likely the one the current path is on too, and the tie is no exception (a
                // direct path that queues is not "as good" as anything; it can wait until the
                // queue is gone).
                .filter(|p| {
                    let queues = p.queues(queue_ms);
                    held |= queues;
                    !queues
                })
                .copied()
                .collect();
            self.best(now, &others, true)
        });
        let Some(to) = better else {
            self.pending = None;
            if held {
                self.note(now, "a better path queues too, held", cur.id, paths);
            }
            return Decision::Stay;
        };
        let since = match self.pending {
            Some((id, since)) if id == to => since,
            _ => {
                self.pending = Some((to, now));
                self.note(now, &format!("path {} pending", to.0), cur.id, paths);
                now
            }
        };
        let sustained = now.saturating_duration_since(since) >= self.cfg.sustain;
        let settled = self
            .changed_at
            .map_or(true, |at| now.saturating_duration_since(at) >= self.cfg.dwell);
        if sustained && settled {
            self.pending = None;
            log::info!(
                "[CONN-MP] selector: switch to path {}; {}",
                to.0,
                describe(cur.id, paths)
            );
            Decision::Switch(to)
        } else {
            Decision::Stay
        }
    }

    /// Logs `what` with every path's numbers, once per `NOTE_EVERY` at most.
    fn note(&mut self, now: Instant, what: &str, current: PathId, paths: &[Candidate]) {
        if self
            .noted
            .map_or(false, |at| now.saturating_duration_since(at) < NOTE_EVERY)
        {
            return;
        }
        self.noted = Some(now);
        log::info!("[CONN-MP] selector: {what}; {}", describe(current, paths));
    }

    /// The best of `paths`; `measured` demands samples that are enough and fresh. Without
    /// that (the current path is gone) any path will do, one with a score first, then a direct
    /// one, then the lowest id.
    fn best(&self, now: Instant, paths: &[Candidate], measured: bool) -> Option<PathId> {
        let usable = |p: &&Candidate| {
            !measured
                || (p.samples >= self.cfg.min_samples
                    && p.last_pong.map_or(false, |t| now.saturating_duration_since(t) <= self.cfg.fresh))
        };
        let pool: Vec<&Candidate> = paths.iter().filter(usable).collect();
        let top = pool.iter().filter_map(|p| p.score).fold(f64::INFINITY, f64::min);
        pool.into_iter()
            .min_by_key(|p| {
                let tied = p.score.map_or(false, |s| s <= top + self.cfg.tie_ms);
                (!tied, !p.direct, p.id)
            })
            .map(|p| p.id)
    }
}

/// Each path's numbers, ms, the current one marked: "path 1* score 2512 rtt 2500 queue 2490".
fn describe(current: PathId, paths: &[Candidate]) -> String {
    let n = |v: Option<f64>| v.map_or("-".to_owned(), |v| format!("{v:.0}"));
    paths
        .iter()
        .map(|p| {
            format!(
                "path {}{} score {} rtt {} queue {}",
                p.id.0,
                if p.id == current { "*" } else { "" },
                n(p.score),
                n(p.rtt_now),
                n(p.queue_now)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn push_capped<T>(q: &mut VecDeque<T>, v: T, cap: usize) {
    if q.len() == cap {
        q.pop_front();
    }
    q.push_back(v);
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio::{self, time::advance};

    const P: PathId = PathId(2);

    fn answer(t: &mut ProbeTracker, seq: u64, now: Instant) -> Option<Duration> {
        t.pong(P, P.0, seq, now)
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_probe_matching_and_bounds() {
        let mut t = ProbeTracker::new(P);
        // Seqs are non-zero and rise.
        let s1 = t.sent(Instant::now()).unwrap();
        assert_eq!(s1, 1);
        advance(Duration::from_millis(40)).await;
        // The first sample is the RTT as it is; later ones move the average by 1/8.
        assert_eq!(answer(&mut t, s1, Instant::now()), Some(Duration::from_millis(40)));
        assert_eq!(t.rtt(), Some(Duration::from_millis(40)));
        let s2 = t.sent(Instant::now()).unwrap();
        advance(Duration::from_millis(120)).await;
        assert!(answer(&mut t, s2, Instant::now()).is_some());
        let want = 40.0 + (120.0 - 40.0) / 8.0;
        assert!((ms(t.rtt().unwrap()) - want).abs() < 0.01, "{:?}", t.rtt());
        assert_eq!(t.baseline(), Some(Duration::from_millis(40)));
        assert_eq!(t.queueing().map(|q| q.as_millis()), Some(10));

        // Not counted: the same answer again, an unknown seq, the wrong path (arrival or naming).
        let s3 = t.sent(Instant::now()).unwrap();
        advance(Duration::from_millis(10)).await;
        let now = Instant::now();
        assert_eq!(t.pong(PathId(3), P.0, s3, now), None, "came on another path");
        assert_eq!(t.pong(P, 3, s3, now), None, "names another path");
        assert_eq!(t.pong(P, P.0, s3 + 100, now), None, "unknown seq");
        assert_eq!(t.pong(P, P.0, 0, now), None, "seq 0 is a v1 pong");
        assert_eq!(t.samples(), 2);
        assert!(answer(&mut t, s3, now).is_some());
        assert_eq!(answer(&mut t, s3, now), None, "repeated");
        assert_eq!(t.samples(), 3);

        // At most MAX_OUTSTANDING unanswered at once.
        let mut sent = 0;
        while t.sent(Instant::now()).is_some() {
            sent += 1;
            assert!(sent <= MAX_OUTSTANDING);
        }
        assert_eq!(sent, MAX_OUTSTANDING);
        assert_eq!(t.outstanding(), MAX_OUTSTANDING);
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_probe_timeout_is_not_transport_death() {
        let mut t = ProbeTracker::new(P);
        // A healthy start: 20 ms.
        for _ in 0..4 {
            let s = t.sent(Instant::now()).unwrap();
            advance(Duration::from_millis(20)).await;
            answer(&mut t, s, Instant::now()).unwrap();
        }
        let healthy = t.score(Instant::now()).unwrap();
        assert!(healthy < 30.0, "{healthy}");

        // Then it stops answering (the path may well be alive: bytes can still arrive).
        let first = t.sent(Instant::now()).unwrap();
        let mut last_score = healthy;
        for _ in 0..2 {
            advance(Duration::from_secs(1)).await;
            let s = t.score(Instant::now()).unwrap();
            assert!(s > last_score, "the unanswered probe's age raises the score: {s} <= {last_score}");
            last_score = s;
            t.sent(Instant::now()).unwrap();
        }
        // The first times out, once; a late answer to it changes nothing.
        advance(Duration::from_secs(1)).await;
        assert_eq!(t.tick(Instant::now()), 1);
        assert_eq!(t.tick(Instant::now()), 0, "a timeout is recorded once");
        assert_eq!(answer(&mut t, first, Instant::now()), None, "a late pong is not a sample");
        assert_eq!(t.samples(), 4);
        let ratio = t.timeout_ratio();
        assert!(ratio > 0.0 && ratio < 1.0, "{ratio}");
        // The path is still a path (nothing here kills it) but never scores like the healthy one.
        assert!(t.score(Instant::now()).unwrap() > 1000.0 * ratio);
        // All the window's probes time out: the penalty is the whole of it, whatever the old RTT.
        for _ in 0..RESULT_WINDOW {
            t.sent(Instant::now());
            advance(PROBE_TIMEOUT).await;
            t.tick(Instant::now());
        }
        assert_eq!(t.timeout_ratio(), 1.0);
        assert!(t.score(Instant::now()).unwrap() >= TIMEOUT_PENALTY_MS);
        // An answer on time brings it back down step by step.
        let s = t.sent(Instant::now()).unwrap();
        advance(Duration::from_millis(20)).await;
        answer(&mut t, s, Instant::now()).unwrap();
        assert!(t.timeout_ratio() < 1.0);
    }

    fn cand(id: u32, direct: bool, score: f64, now: Instant) -> Candidate {
        Candidate {
            id: PathId(id),
            direct,
            score: Some(score),
            samples: 5,
            last_pong: Some(now),
            rtt_now: None,
            queue_now: None,
        }
    }

    /// A candidate whose last answer took `rtt` ms, `queue` of them above its baseline.
    fn cq(id: u32, direct: bool, score: f64, rtt: f64, queue: f64, now: Instant) -> Candidate {
        Candidate {
            rtt_now: Some(rtt),
            queue_now: Some(queue),
            ..cand(id, direct, score, now)
        }
    }

    const R: PathId = PathId(1);
    const D: PathId = PathId(2);

    /// The relay (1) and a direct path (2) with these scores, both freshly answered.
    fn two(r: f64, d: f64) -> [Candidate; 2] {
        let now = Instant::now();
        [cand(1, false, r, now), cand(2, true, d, now)]
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_sustain_dwell_and_death() {
        let mut sel = PathSelector::new(SelectorConfig::default());
        let step = |ms: u64| advance(Duration::from_millis(ms));
        // A live relay at 300 ms, a direct path at 100 ms: better by 200 (the need is 100).
        assert_eq!(sel.decide(Instant::now(), Some(R), &two(300.0, 100.0)), Decision::Stay);
        step(1000).await;
        // One spike: the sustain starts over.
        assert_eq!(sel.decide(Instant::now(), Some(R), &two(300.0, 400.0)), Decision::Stay);
        step(1000).await;
        assert_eq!(sel.decide(Instant::now(), Some(R), &two(300.0, 100.0)), Decision::Stay);
        step(2900).await;
        assert_eq!(sel.decide(Instant::now(), Some(R), &two(300.0, 100.0)), Decision::Stay, "2.9 s is not 3 s");
        step(200).await;
        assert_eq!(sel.decide(Instant::now(), Some(R), &two(300.0, 100.0)), Decision::Switch(D));

        // The session is on the direct path now (the selector notices). It turns bad and the
        // relay is better, for as long as you like: not within the dwell.
        let t0 = Instant::now();
        assert_eq!(sel.decide(t0, Some(D), &two(100.0, 500.0)), Decision::Stay);
        for _ in 0..14 {
            step(1000).await;
            assert_eq!(sel.decide(Instant::now(), Some(D), &two(100.0, 500.0)), Decision::Stay, "dwell");
        }
        step(1000).await;
        assert!(Instant::now().saturating_duration_since(t0) >= Duration::from_secs(15));
        // A live relay can beat a live direct path.
        assert_eq!(sel.decide(Instant::now(), Some(D), &two(100.0, 500.0)), Decision::Switch(R));

        // Moved to the relay (a fresh dwell). The direct path, though dead, is replaced at once,
        // dwell and sustain notwithstanding, by what is left.
        let now = Instant::now();
        assert_eq!(sel.decide(now, Some(R), &two(100.0, 100.0)), Decision::Stay);
        step(500).await;
        let only_d = [Candidate {
            id: D,
            direct: true,
            score: None,
            samples: 0,
            last_pong: None,
            rtt_now: None,
            queue_now: None,
        }];
        assert_eq!(sel.decide(Instant::now(), Some(R), &only_d), Decision::Switch(D), "R is gone: death bypasses dwell");
        // And with nothing at all there is nothing to switch to.
        assert_eq!(sel.decide(Instant::now(), Some(D), &[]), Decision::Stay);
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_selector_needs_a_clear_gain_and_trusted_samples() {
        let mut sel = PathSelector::new(SelectorConfig::default());
        // Another relay (no preference for direct) better by 50 ms only (the need is 100): never.
        let relays = |r: f64, d: f64| {
            let now = Instant::now();
            [cand(1, false, r, now), cand(2, false, d, now)]
        };
        for _ in 0..10 {
            assert_eq!(sel.decide(Instant::now(), Some(R), &relays(300.0, 250.0)), Decision::Stay);
            advance(Duration::from_secs(1)).await;
        }
        // 25 % of a big score is the need: 1000 vs 800 is not enough, 1000 vs 700 is.
        for _ in 0..5 {
            assert_eq!(sel.decide(Instant::now(), Some(R), &relays(1000.0, 800.0)), Decision::Stay);
            advance(Duration::from_secs(1)).await;
        }
        let mut fresh = PathSelector::new(SelectorConfig::default());
        // A new direct path with too few answers does not take over, however good it looks.
        let few = |now| {
            [cand(1, false, 300.0, now), Candidate { samples: 2, ..cand(2, true, 10.0, now) }]
        };
        for _ in 0..10 {
            assert_eq!(fresh.decide(Instant::now(), Some(R), &few(Instant::now())), Decision::Stay);
            advance(Duration::from_secs(1)).await;
        }
        // A candidate whose last answer is old loses its sustain.
        let mut sel = PathSelector::new(SelectorConfig::default());
        let seen = Instant::now();
        let stale = |now: Instant| [cand(1, false, 300.0, now), cand(2, true, 100.0, seen)];
        assert_eq!(sel.decide(Instant::now(), Some(R), &two(300.0, 100.0)), Decision::Stay);
        advance(Duration::from_secs(2)).await;
        assert_eq!(sel.decide(Instant::now(), Some(R), &two(300.0, 100.0)), Decision::Stay);
        advance(Duration::from_millis(1500)).await; // 3.5 s since `seen`
        assert_eq!(sel.decide(Instant::now(), Some(R), &stale(Instant::now())), Decision::Stay);
        advance(Duration::from_secs(1)).await;
        // Answering again does not count the time it was stale.
        assert_eq!(sel.decide(Instant::now(), Some(R), &two(300.0, 100.0)), Decision::Stay);
        advance(Duration::from_millis(2900)).await;
        assert_eq!(sel.decide(Instant::now(), Some(R), &two(300.0, 100.0)), Decision::Stay);
        advance(Duration::from_millis(200)).await;
        assert_eq!(sel.decide(Instant::now(), Some(R), &two(300.0, 100.0)), Decision::Switch(D));
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_selector_leaves_the_relay_for_a_direct_path_that_is_as_good() {
        let mut sel = PathSelector::new(SelectorConfig::default());
        // Tied (the direct one is 10 ms worse, within 20): after the sustain, it goes direct.
        for i in 0..3 {
            assert_eq!(sel.decide(Instant::now(), Some(R), &two(300.0, 310.0)), Decision::Stay, "{i}");
            advance(Duration::from_secs(1)).await;
        }
        assert_eq!(sel.decide(Instant::now(), Some(R), &two(300.0, 310.0)), Decision::Switch(D));
        // 30 ms worse is not a tie.
        let mut sel = PathSelector::new(SelectorConfig::default());
        for _ in 0..8 {
            assert_eq!(sel.decide(Instant::now(), Some(R), &two(300.0, 330.0)), Decision::Stay);
            advance(Duration::from_secs(1)).await;
        }
        // The other way round the tie keeps the direct path: a relay must be clearly better.
        let mut sel = PathSelector::new(SelectorConfig::default());
        for _ in 0..8 {
            assert_eq!(sel.decide(Instant::now(), Some(D), &two(290.0, 300.0)), Decision::Stay);
            advance(Duration::from_secs(1)).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_selector_prefers_a_direct_path_on_a_tie() {
        let mut sel = PathSelector::new(SelectorConfig::default());
        let now = Instant::now();
        // The current path is gone: the relay at 100 and a direct one at 110 tie, direct wins.
        let left = [cand(1, false, 100.0, now), cand(3, true, 110.0, now)];
        assert_eq!(sel.decide(now, Some(PathId(2)), &left), Decision::Switch(PathId(3)));
        // Clearly better wins over the preference.
        let left = [cand(1, false, 100.0, now), cand(3, true, 200.0, now)];
        assert_eq!(sel.decide(now, Some(PathId(2)), &left), Decision::Switch(PathId(1)));
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_queue_now_follows_the_queue_as_it_comes_and_goes() {
        let mut t = ProbeTracker::new(P);
        assert_eq!(t.queue_now(Instant::now()), None, "nothing known yet");
        for _ in 0..3 {
            let s = t.sent(Instant::now()).unwrap();
            advance(Duration::from_millis(20)).await;
            answer(&mut t, s, Instant::now()).unwrap();
        }
        assert_eq!(t.queue_now(Instant::now()), Some(Duration::ZERO));
        // One answer behind a queue: the whole of it at once (the average moves by an eighth).
        let s = t.sent(Instant::now()).unwrap();
        advance(Duration::from_millis(520)).await;
        answer(&mut t, s, Instant::now()).unwrap();
        assert_eq!(
            t.queue_now(Instant::now()),
            Some(Duration::from_millis(500))
        );
        assert!(
            t.queueing().unwrap() < Duration::from_millis(100),
            "{:?}",
            t.queueing()
        );
        // A probe that is not answered: its age is what the path takes now.
        t.sent(Instant::now()).unwrap();
        advance(Duration::from_secs(2)).await;
        assert_eq!(t.rtt_now(Instant::now()), Some(Duration::from_secs(2)));
        assert_eq!(
            t.queue_now(Instant::now()),
            Some(Duration::from_millis(1980))
        );
        // The queue gone, the next answer says so at once, the late one answered with it.
        let s = t.sent(Instant::now()).unwrap();
        advance(Duration::from_millis(30)).await;
        answer(&mut t, s - 1, Instant::now()).unwrap();
        answer(&mut t, s, Instant::now()).unwrap();
        assert_eq!(t.queue_now(Instant::now()), Some(Duration::from_millis(10)));
        assert!(
            t.score(Instant::now()).unwrap() > 200.0,
            "the score still remembers the queue"
        );
    }

    /// Calls `decide` every 500 ms for `ms` with the paths `at` gives; every answer must be Stay.
    async fn stays(
        sel: &mut PathSelector,
        current: PathId,
        ms: u64,
        at: impl Fn(Instant) -> Vec<Candidate>,
    ) {
        for i in 0..ms / 500 {
            let now = Instant::now();
            assert_eq!(
                sel.decide(now, Some(current), &at(now)),
                Decision::Stay,
                "at {} ms",
                i * 500
            );
            advance(Duration::from_millis(500)).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_selector_stays_when_the_candidate_queues_too() {
        // On the direct path, behind a queue of 2.5 s; the idle relay's probes meet a queue of
        // 460 ms: the same narrow link, most likely. Clearly better by score, and never taken.
        let mut sel = PathSelector::new(SelectorConfig::default());
        let dip = |now| {
            vec![
                cq(1, false, 470.0, 470.0, 460.0, now),
                cq(2, true, 2500.0, 2500.0, 2490.0, now),
            ]
        };
        stays(&mut sel, D, 10_000, dip).await;
        // The relay's queue gone while the direct path's stays: now it is a way out.
        let alone = |now| {
            vec![
                cq(1, false, 470.0, 10.0, 0.0, now),
                cq(2, true, 2500.0, 2500.0, 2490.0, now),
            ]
        };
        stays(&mut sel, D, 3000, alone).await;
        assert_eq!(
            sel.decide(Instant::now(), Some(D), &alone(Instant::now())),
            Decision::Switch(R)
        );

        // On the relay, both queueing: a direct path that is as good (the tie) or clearly better
        // by score is not taken while it queues itself.
        for d in [810.0, 300.0] {
            let mut sel = PathSelector::new(SelectorConfig::default());
            stays(&mut sel, R, 10_000, |now| {
                vec![
                    cq(1, false, 800.0, 800.0, 790.0, now),
                    cq(2, true, d, d, 290.0, now),
                ]
            })
            .await;
        }
        // Under 100 ms is no queue: the tie still takes the direct path.
        let mut sel = PathSelector::new(SelectorConfig::default());
        let tie = |now| {
            vec![
                cq(1, false, 300.0, 300.0, 0.0, now),
                cq(2, true, 310.0, 310.0, 90.0, now),
            ]
        };
        stays(&mut sel, R, 3000, tie).await;
        assert_eq!(
            sel.decide(Instant::now(), Some(R), &tie(Instant::now())),
            Decision::Switch(D)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_selector_drops_pending_when_current_answers_clean() {
        let mut sel = PathSelector::new(SelectorConfig::default());
        let congested = |now| {
            vec![
                cq(1, false, 50.0, 50.0, 0.0, now),
                cq(2, true, 1500.0, 1500.0, 1490.0, now),
            ]
        };
        // The direct path congested, the relay clean: the relay is pending.
        stays(&mut sel, D, 2000, congested).await;
        // The direct path answers at its baseline again; its score still remembers the queue
        // (1200 against 50) but it is taken at the 10 ms it takes now: the pending ends, and no
        // switch comes of the past, however long.
        let clean = |now| {
            vec![
                cq(1, false, 50.0, 50.0, 0.0, now),
                cq(2, true, 1200.0, 10.0, 0.0, now),
            ]
        };
        stays(&mut sel, D, 10_000, clean).await;
        // Congested again: the sustain starts over from now, it was not kept.
        stays(&mut sel, D, 3000, congested).await;
        assert_eq!(
            sel.decide(Instant::now(), Some(D), &congested(Instant::now())),
            Decision::Switch(R)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_selector_still_leaves_a_path_congested_alone() {
        // The direct path queues, the relay does not: after the sustain, the relay.
        let mut sel = PathSelector::new(SelectorConfig::default());
        let alone = |now| {
            vec![
                cq(1, false, 50.0, 50.0, 2.0, now),
                cq(2, true, 1500.0, 1500.0, 1490.0, now),
            ]
        };
        stays(&mut sel, D, 3000, alone).await;
        assert_eq!(
            sel.decide(Instant::now(), Some(D), &alone(Instant::now())),
            Decision::Switch(R)
        );
        // A relay that does not queue, only takes longer, still loses to a direct path that is
        // clearly quicker: being taken at what it takes now is no shield for a slower path.
        let mut sel = PathSelector::new(SelectorConfig::default());
        let slower = |now| {
            vec![
                cq(1, false, 130.0, 120.0, 0.0, now),
                cq(2, true, 10.0, 10.0, 0.0, now),
            ]
        };
        stays(&mut sel, R, 3000, slower).await;
        assert_eq!(
            sel.decide(Instant::now(), Some(R), &slower(Instant::now())),
            Decision::Switch(D)
        );
    }
}
