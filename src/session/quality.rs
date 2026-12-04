//! Path quality for protocol v2: what a path's probes say about it (`ProbeTracker`), and the
//! choice of the path to send on (`PathSelector`, below). Pure: time is passed in, nothing here
//! owns a timer, a socket or a task; the actor drives it.
//!
//! The probes travel the same queue as the session's data on purpose, so a path with a standing
//! queue shows it in its RTT. What they measure is therefore not the bare network RTT, and a
//! probe that goes unanswered is a timeout of the probe, not a lost packet and not a dead path
//! (death stays the actor's liveness rule, which counts bytes arriving).

use std::{collections::VecDeque, time::Duration};

use hbb_common::tokio::time::Instant;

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
}
