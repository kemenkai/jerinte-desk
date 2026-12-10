//! Cone side (T) of the symmetric punch: spray predicted ports, wait for the symmetric peer.
//!
//! The symmetric side (S) opens its sockets and sends PROBEs first, then learns a port `P` from
//! STUN, taken right after those sockets were mapped. Its probe ports `X_i` therefore lie just
//! *behind* `P` in allocation order (design 3.2): for an increasing allocator `P-W .. P-1`, for a
//! decreasing one `P+1 .. P+W`. T sprays those ports on the peer's IP so that its own NAT lets the
//! peer's PROBEs in, and takes the first PROBE/ACK that carries the session `tid` and comes from
//! the vouched peer IP as the hit; the source port of that datagram is the peer's real address.
//!
//! Independent of signaling: hints come in on a channel, the vouched IP is a parameter. The
//! caller must only pass a public peer IP (design 3.7); this module does not judge that.

use super::{
    classify::NatClass,
    packet::{Packet, PACKET_LEN},
};
use hbb_common::{
    log,
    tokio::{
        self,
        net::UdpSocket,
        sync::mpsc,
        time::{sleep_until, Instant},
    },
};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

/// Hints taken per session; later ones are dropped.
pub const MAX_HINTS: usize = 4;
pub const MIN_WINDOW: u16 = 8;
pub const MAX_WINDOW: u16 = 40;
/// Packets per predicted port: one per pass.
pub const PASSES: usize = 2;
pub const PASS_GAP: Duration = Duration::from_millis(100);
/// One packet per slot, so the rate is 500 packets/s at most.
pub const SLOT: Duration = Duration::from_millis(2);
/// Packets that may go back to back when the task wakes late and finds several due. A sleep
/// ends on the OS timer tick, 15.6 ms on Windows by default (7.8 slots): without catching up the
/// rate there is one packet per tick, 64/s, and the clamped windows (320 packets) outlast the
/// session. 16 covers two ticks, so one late wake-up loses no credit either; the average rate
/// stays one per SLOT, and any 100 ms hold at most 50 + 16 packets.
pub const MAX_BURST: u32 = 16;
/// Spray packets per session.
pub const MAX_SPRAY_PACKETS: usize = 400;
/// Whole session, counted from the start of `run`.
pub const SESSION_DEADLINE: Duration = Duration::from_secs(4);
/// ACK copies sent back to a PROBE that hit (they are not spray and not counted against the cap).
const HIT_ACKS: usize = 2;

/// `P` as measured by S, the round it belongs to, and the window S asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hint {
    pub port: u16,
    pub round: u8,
    pub window: u16,
}

#[derive(Debug, Clone)]
pub struct Params {
    /// The peer's IP as vouched for by signaling.
    pub peer_ip: IpAddr,
    pub tid: u64,
    /// The peer's NAT class; only `EasyInc` / `EasyDec` are sprayed, other classes just listen.
    pub peer_class: NatClass,
    pub deadline: Duration,
    /// Spray packets for the session; `MAX_SPRAY_PACKETS` unless a test lowers it.
    pub max_packets: usize,
}

impl Params {
    pub fn new(peer_ip: IpAddr, tid: u64, peer_class: NatClass) -> Self {
        Self { peer_ip, tid, peer_class, deadline: SESSION_DEADLINE, max_packets: MAX_SPRAY_PACKETS }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The peer's address as seen by the spray socket.
    pub hit: Option<SocketAddr>,
    pub hints_accepted: usize,
    pub spray_sent: usize,
}

/// The `(offset from now, port)` schedule of one hint: pass 1 over the ports nearest to `P` first,
/// then pass 2 `PASS_GAP` later; ports are `SLOT` apart. Ports outside 1..=65535 are dropped.
pub fn plan_hint(class: NatClass, hint: &Hint) -> Vec<(Duration, u16)> {
    let w = hint.window.clamp(MIN_WINDOW, MAX_WINDOW) as i32;
    let p = hint.port as i32;
    let ports: Vec<u16> = (1..=w)
        .filter_map(|d| match class {
            NatClass::EasyInc => Some(p - d),
            NatClass::EasyDec => Some(p + d),
            _ => None,
        })
        .filter(|q| (1..=65535).contains(q))
        .map(|q| q as u16)
        .collect();
    (0..PASSES)
        .flat_map(|pass| {
            let base = PASS_GAP * pass as u32;
            ports.iter().enumerate().map(move |(i, &q)| (base + SLOT * i as u32, q))
        })
        .collect()
}

/// Is this datagram the peer answering our session? Only PROBE and ACK count (our own SPRAY
/// reflected must not), and both tid and source IP have to match.
pub fn is_hit(src: SocketAddr, data: &[u8], peer_ip: IpAddr, tid: u64) -> Option<Packet> {
    if super::canonical_ip(src.ip()) != super::canonical_ip(peer_ip) {
        return None;
    }
    match Packet::decode(data)? {
        p @ (Packet::Probe { .. } | Packet::Ack { .. }) if p.tid() == tid => Some(p),
        _ => None,
    }
}

/// Windows reports ICMP errors of earlier sends as errors of the next receive on an unconnected
/// socket (WSAECONNRESET); they carry no information here.
fn ignorable(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused)
}

/// Run until a hit, the deadline, or a fatal socket error. `sock` must be the unconnected socket
/// whose mapped address the peer knows.
pub async fn run(
    sock: &UdpSocket,
    params: &Params,
    mut hints: mpsc::Receiver<Hint>,
) -> io::Result<Outcome> {
    let deadline = Instant::now() + params.deadline;
    let mut out = Outcome::default();
    let mut last_round: Option<u8> = None;
    let mut hints_open = true;
    // Sorted by due time and at least SLOT apart.
    let mut pending: Vec<(Instant, SocketAddr)> = Vec::new();
    let mut scheduled = 0usize; // packets sent or pending, against max_packets
    let mut buf = [0u8; PACKET_LEN * 4];
    let mut pacer = Pacer::new(Instant::now());
    loop {
        let next_due = pending.first().map(|p| p.0.max(pacer.ready_at()));
        tokio::select! {
            biased;
            _ = sleep_until(deadline) => return Ok(out),
            r = sock.recv_from(&mut buf) => match r {
                Ok((n, src)) => {
                    if let Some(p) = is_hit(src, &buf[..n], params.peer_ip, params.tid) {
                        if let Packet::Probe { round, tid } = p {
                            let ack = Packet::Ack { round, tid, port: src.port() }.encode();
                            for _ in 0..HIT_ACKS {
                                let _ = sock.send_to(&ack, src).await;
                            }
                        }
                        out.hit = Some(src);
                        return Ok(out);
                    }
                }
                Err(e) if ignorable(&e) => log::trace!("sym t: recv: {e}"),
                Err(e) => return Err(e),
            },
            h = hints.recv(), if hints_open => match h {
                None => hints_open = false,
                Some(h) => {
                    if out.hints_accepted >= MAX_HINTS || last_round.is_some_and(|r| h.round <= r) {
                        log::trace!("sym t: hint dropped: {h:?}");
                        continue;
                    }
                    last_round = Some(h.round);
                    out.hints_accepted += 1;
                    let now = Instant::now();
                    let room = params.max_packets.saturating_sub(scheduled);
                    let plan = plan_hint(params.peer_class, &h);
                    scheduled += plan.len().min(room);
                    pending.extend(
                        plan.into_iter()
                            .take(room)
                            .map(|(off, port)| (now + off, SocketAddr::new(params.peer_ip, port))),
                    );
                    pending.sort_by_key(|p| p.0);
                    respace(&mut pending);
                }
            },
            _ = sleep_until(next_due.unwrap_or(deadline)), if next_due.is_some() => {
                let (_, dst) = pending.remove(0);
                let spray = Packet::Spray { round: last_round.unwrap_or(0), tid: params.tid }.encode();
                match sock.send_to(&spray, dst).await {
                    Ok(_) => {}
                    Err(e) if ignorable(&e) => {}
                    Err(e) => log::trace!("sym t: send: {e}"),
                }
                out.spray_sent += 1;
                // A late wake-up (a coarse timer, a stall) finds the next packets overdue: they
                // catch up as far as the pacer allows.
                pacer.sent(Instant::now());
            }
        }
    }
}

/// Keep `pending` (sorted by due time) at least `SLOT` apart.
fn respace(pending: &mut [(Instant, SocketAddr)]) {
    let mut earliest: Option<Instant> = None;
    for p in pending.iter_mut() {
        if let Some(e) = earliest {
            p.0 = p.0.max(e);
        }
        earliest = Some(p.0 + SLOT);
    }
}

/// Rate limit on real send times (GCRA): one packet per `SLOT` on average, and at most
/// `MAX_BURST` back to back, however late the task wakes.
struct Pacer {
    /// The earliest a packet may go.
    next: Instant,
}

impl Pacer {
    fn new(now: Instant) -> Self {
        Self { next: now }
    }

    fn ready_at(&self) -> Instant {
        self.next
    }

    /// A packet went at `now`. Credit older than `MAX_BURST` slots is dropped.
    fn sent(&mut self, now: Instant) {
        let oldest = now.checked_sub(SLOT * (MAX_BURST - 1)).unwrap_or(now);
        self.next = self.next.max(oldest) + SLOT;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    const LO: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    /// Only for tests that open no socket.
    const TID: u64 = 0xabcd_1234;

    /// A tid of its own for every test that sprays or answers on loopback. The tests run in
    /// parallel on one IP, and Windows hands out ephemeral ports in sequence, so one test's port
    /// block often lies inside another test's spray window: with a shared tid that test's PROBEs
    /// are a valid hit here (in production that takes a 64-bit tid collision).
    fn fresh_tid() -> u64 {
        hbb_common::rand::random()
    }

    /// `n` consecutive loopback ports, retrying over new bases.
    async fn bind_block(n: u16) -> Vec<UdpSocket> {
        for _ in 0..200 {
            let first = UdpSocket::bind((LO, 0)).await.unwrap();
            let base = first.local_addr().unwrap().port();
            if base > 65000 {
                continue;
            }
            let mut v = vec![first];
            for i in 1..n {
                match UdpSocket::bind((LO, base + i)).await {
                    Ok(s) => v.push(s),
                    Err(_) => break,
                }
            }
            if v.len() == n as usize {
                return v;
            }
        }
        panic!("no free port block");
    }

    /// Fake S: every socket answers a SPRAY of `spray_tid` with a PROBE carrying `probe_tid`.
    /// Returns the number of SPRAY packets seen.
    fn spawn_peer(socks: Vec<UdpSocket>, spray_tid: u64, probe_tid: u64) -> Arc<AtomicUsize> {
        let seen = Arc::new(AtomicUsize::new(0));
        for s in socks {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut b = [0u8; 64];
                while let Ok((n, from)) = s.recv_from(&mut b).await {
                    if let Some(Packet::Spray { round, tid }) = Packet::decode(&b[..n]) {
                        if tid == spray_tid {
                            seen.fetch_add(1, Ordering::SeqCst);
                            let _ = s
                                .send_to(&Packet::Probe { round, tid: probe_tid }.encode(), from)
                                .await;
                        }
                    }
                }
            });
        }
        seen
    }

    async fn t_run(class: NatClass, tid: u64, deadline_ms: u64, hints: Vec<Hint>) -> Outcome {
        let sock = UdpSocket::bind((LO, 0)).await.unwrap();
        let (tx, rx) = mpsc::channel(16);
        for h in hints {
            tx.send(h).await.unwrap();
        }
        let mut p = Params::new(LO, tid, class);
        p.deadline = Duration::from_millis(deadline_ms);
        let out = run(&sock, &p, rx).await.unwrap();
        drop(tx);
        out
    }

    fn hint(port: u16, round: u8) -> Hint {
        Hint { port, round, window: 16 }
    }

    #[tokio::test]
    async fn finds_peer_behind_p_for_increasing() {
        let socks = bind_block(4).await;
        let ports: Vec<u16> = socks.iter().map(|s| s.local_addr().unwrap().port()).collect();
        let p = ports[3] + 1; // STUN's P lies just past the probe sockets
        let tid = fresh_tid();
        spawn_peer(socks, tid, tid);
        let out = t_run(NatClass::EasyInc, tid, 3000, vec![hint(p, 1)]).await;
        let hit = out.hit.expect("hit");
        assert_eq!(hit.ip(), LO);
        assert!(ports.contains(&hit.port()));
    }

    #[tokio::test]
    async fn finds_peer_ahead_of_p_for_decreasing() {
        let socks = bind_block(4).await;
        let ports: Vec<u16> = socks.iter().map(|s| s.local_addr().unwrap().port()).collect();
        let p = ports[0] - 1;
        let tid = fresh_tid();
        spawn_peer(socks, tid, tid);
        let out = t_run(NatClass::EasyDec, tid, 3000, vec![hint(p, 1)]).await;
        assert!(ports.contains(&out.hit.expect("hit").port()));
    }

    #[tokio::test]
    async fn wrong_direction_does_not_find() {
        let socks = bind_block(4).await;
        let p = socks[3].local_addr().unwrap().port() + 1;
        let tid = fresh_tid();
        let seen = spawn_peer(socks, tid, tid);
        let out = t_run(NatClass::EasyDec, tid, 600, vec![hint(p, 1)]).await;
        assert_eq!(out.hit, None);
        assert_eq!(seen.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn wrong_tid_ignored() {
        let socks = bind_block(3).await;
        let p = socks[2].local_addr().unwrap().port() + 1;
        let tid = fresh_tid();
        spawn_peer(socks, tid, tid ^ 1);
        let out = t_run(NatClass::EasyInc, tid, 700, vec![hint(p, 1)]).await;
        assert_eq!(out.hit, None);
        assert!(out.spray_sent > 0);
    }

    #[test]
    fn filter_checks_ip_tid_and_kind() {
        let src: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let other: SocketAddr = "127.0.0.2:5000".parse().unwrap();
        let probe = Packet::Probe { round: 1, tid: TID }.encode();
        let ack = Packet::Ack { round: 1, tid: TID, port: 9 }.encode();
        let spray = Packet::Spray { round: 1, tid: TID }.encode();
        let bad_tid = Packet::Probe { round: 1, tid: TID + 1 }.encode();
        assert!(is_hit(src, &probe, LO, TID).is_some());
        assert!(is_hit(src, &ack, LO, TID).is_some());
        assert!(is_hit(other, &probe, LO, TID).is_none());
        assert!(is_hit(src, &bad_tid, LO, TID).is_none());
        assert!(is_hit(src, &spray, LO, TID).is_none());
        assert!(is_hit(src, b"garbage", LO, TID).is_none());
        // a v4-mapped v6 source is the same peer
        let mapped: SocketAddr = "[::ffff:127.0.0.1]:5000".parse().unwrap();
        assert!(is_hit(mapped, &probe, LO, TID).is_some());
    }

    #[tokio::test]
    async fn fifth_hint_and_stale_rounds_ignored() {
        let socks = bind_block(3).await;
        let real = socks[2].local_addr().unwrap().port() + 1;
        let tid = fresh_tid();
        spawn_peer(socks, tid, tid);
        let hints = vec![
            hint(20000, 1),
            hint(real, 1), // same round: stale
            hint(20100, 2),
            hint(real, 0), // older: stale
            hint(20200, 3),
            hint(20300, 4),
            hint(real, 5), // fifth accepted candidate: over the limit
        ];
        let out = t_run(NatClass::EasyInc, tid, 1200, hints).await;
        assert_eq!(out.hints_accepted, 4);
        assert_eq!(out.hit, None);
    }

    #[test]
    fn plan_window_is_clamped_and_directional() {
        let p = |class, window| plan_hint(class, &Hint { port: 1000, round: 1, window });
        let ports = |v: Vec<(Duration, u16)>| -> Vec<u16> {
            let mut q: Vec<u16> = v.iter().map(|x| x.1).collect();
            q.sort();
            q.dedup();
            q
        };
        assert_eq!(ports(p(NatClass::EasyInc, 1)), (992..=999).collect::<Vec<_>>());
        assert_eq!(ports(p(NatClass::EasyInc, 500)), (960..=999).collect::<Vec<_>>());
        assert_eq!(ports(p(NatClass::EasyDec, 16)), (1001..=1016).collect::<Vec<_>>());
        assert!(p(NatClass::Cone, 16).is_empty());
        assert!(p(NatClass::Hard, 16).is_empty());
        // nearest to P first
        assert_eq!(p(NatClass::EasyInc, 16)[0].1, 999);
        assert_eq!(p(NatClass::EasyDec, 16)[0].1, 1001);
        // edges of the port space are dropped, not wrapped
        let low = plan_hint(NatClass::EasyInc, &Hint { port: 3, round: 1, window: 16 });
        assert_eq!(low.iter().map(|x| x.1).max(), Some(2));
        let high = plan_hint(NatClass::EasyDec, &Hint { port: 65534, round: 1, window: 16 });
        assert_eq!(high.iter().map(|x| x.1).max(), Some(65535));
    }

    #[test]
    fn plan_two_packets_per_port_and_rate_bounded() {
        let plan = plan_hint(NatClass::EasyInc, &hint(30000, 1));
        assert_eq!(plan.len(), 16 * PASSES);
        let mut count = std::collections::HashMap::new();
        for (_, q) in &plan {
            *count.entry(*q).or_insert(0) += 1;
        }
        assert!(count.values().all(|&c| c == PASSES));
        let mut offs: Vec<Duration> = plan.iter().map(|x| x.0).collect();
        offs.sort();
        for w in offs.windows(2) {
            assert!(w[1] - w[0] >= SLOT, "slots must be spaced");
        }
        assert!(SLOT * 16 < PASS_GAP, "passes must not overlap");
    }

    fn four_full_hints() -> Vec<Hint> {
        (1..=4u8).map(|r| Hint { port: 20000 + r as u16 * 100, round: r, window: 40 }).collect()
    }

    // The cap and rate tests run on tokio's paused clock: a sleep of one SLOT takes a whole
    // timer tick on Windows (15.6 ms by default), so on the real clock the count reached before
    // the deadline depends on the platform, not on the code under test.
    #[tokio::test(start_paused = true)]
    async fn packet_cap_and_rate_enforced() {
        // The clamped windows give at most 4 x 40 x 2 = 320 packets, below the 400 cap.
        assert!(MAX_HINTS * MAX_WINDOW as usize * PASSES <= MAX_SPRAY_PACKETS);
        let out = t_run(NatClass::EasyInc, fresh_tid(), 3500, four_full_hints()).await;
        assert_eq!(out.hit, None);
        assert_eq!(out.spray_sent, 320);
        // 300 ms hold at most one packet per SLOT, the first at 0: 150, not the 320 queued.
        let out = t_run(NatClass::EasyInc, fresh_tid(), 300, four_full_hints()).await;
        let most = (Duration::from_millis(300).as_micros() / SLOT.as_micros()) as usize;
        assert!((most - 5..=most).contains(&out.spray_sent), "{} in 300 ms", out.spray_sent);
    }

    #[tokio::test(start_paused = true)]
    async fn lowered_packet_cap_is_enforced() {
        let sock = UdpSocket::bind((LO, 0)).await.unwrap();
        let (tx, rx) = mpsc::channel(4);
        tx.send(Hint { port: 20000, round: 1, window: 40 }).await.unwrap();
        tx.send(Hint { port: 20100, round: 2, window: 40 }).await.unwrap();
        let mut p = Params::new(LO, fresh_tid(), NatClass::EasyInc);
        p.deadline = Duration::from_millis(1500);
        p.max_packets = 100;
        let out = run(&sock, &p, rx).await.unwrap();
        assert_eq!(out.spray_sent, 100);
        drop(tx);
    }

    #[tokio::test]
    async fn deadline_stops_session() {
        let (tx, rx) = mpsc::channel::<Hint>(1);
        let sock = UdpSocket::bind((LO, 0)).await.unwrap();
        let mut p = Params::new(LO, fresh_tid(), NatClass::EasyInc);
        p.deadline = Duration::from_millis(150);
        let t0 = std::time::Instant::now();
        let out = run(&sock, &p, rx).await.unwrap();
        assert_eq!(out, Outcome::default());
        assert!(t0.elapsed() < Duration::from_millis(1000));
        drop(tx);
    }

    #[tokio::test]
    async fn probe_before_any_hint_is_a_hit_and_gets_acked() {
        // an open-internet or full-cone T: S's probe arrives without spraying
        let sock = UdpSocket::bind((LO, 0)).await.unwrap();
        let t_addr = sock.local_addr().unwrap();
        let peer = UdpSocket::bind((LO, 0)).await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let (_tx, rx) = mpsc::channel::<Hint>(1);
        let tid = fresh_tid();
        let mut p = Params::new(LO, tid, NatClass::EasyInc);
        p.deadline = Duration::from_secs(2);
        peer.send_to(&Packet::Probe { round: 1, tid }.encode(), t_addr).await.unwrap();
        let out = run(&sock, &p, rx).await.unwrap();
        assert_eq!(out.hit, Some(peer_addr));
        // A parallel test's spray may land on this port too; only T's answer matters.
        let ack = tokio::time::timeout(Duration::from_secs(1), async {
            let mut b = [0u8; 64];
            loop {
                let (n, from) = peer.recv_from(&mut b).await.unwrap();
                if from == t_addr {
                    return Packet::decode(&b[..n]);
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(ack, Some(Packet::Ack { round: 1, tid, port: peer_addr.port() }));
    }

    #[test]
    fn respace_keeps_the_schedule_slot_apart() {
        let dst = SocketAddr::new(LO, 9);
        let t0 = Instant::now();
        // ports stay SLOT apart, nothing moves earlier
        let mut p: Vec<(Instant, SocketAddr)> = vec![(t0, dst), (t0, dst), (t0 + SLOT * 5, dst)];
        respace(&mut p);
        assert_eq!(p.iter().map(|x| x.0).collect::<Vec<_>>(), vec![t0, t0 + SLOT, t0 + SLOT * 5]);
    }

    /// Send times of `n` packets, all due from `t0` on, when the timer only fires every `tick`.
    fn paced(n: usize, tick: Duration) -> Vec<Instant> {
        let t0 = Instant::now();
        let mut pacer = Pacer::new(t0);
        let (mut now, mut sent) = (t0, Vec::new());
        while sent.len() < n {
            while sent.len() < n && pacer.ready_at() <= now {
                sent.push(now);
                pacer.sent(now);
            }
            now += tick;
        }
        sent
    }

    /// Most packets in any window of `len`, and most at one instant.
    fn peaks(sent: &[Instant], len: Duration) -> (usize, usize) {
        let window = |i: usize, len| sent[i..].iter().take_while(|&&b| b - sent[i] < len).count();
        let in_len = (0..sent.len()).map(|i| window(i, len)).max().unwrap_or(0);
        let at_once =
            (0..sent.len()).map(|i| window(i, Duration::from_nanos(1))).max().unwrap_or(0);
        (in_len, at_once)
    }

    #[test]
    fn pacer_catches_up_on_a_coarse_timer_without_passing_the_rate() {
        let burst = MAX_BURST as usize;
        let per_100ms = (Duration::from_millis(100).as_micros() / SLOT.as_micros()) as usize;
        // a fine timer: one packet per SLOT, never two at once
        let fine = paced(320, SLOT);
        assert_eq!(fine[319] - fine[0], SLOT * 319);
        assert_eq!(peaks(&fine, Duration::from_millis(100)), (per_100ms, 1));
        // the Windows default tick: still about 500/s, not one packet per tick
        let coarse = paced(320, WIN_TICK);
        assert!(coarse[319] - coarse[0] <= Duration::from_millis(660), "{:?}", coarse[319]);
        let (in_100ms, at_once) = peaks(&coarse, Duration::from_millis(100));
        assert!(in_100ms <= per_100ms + burst, "{in_100ms} in 100 ms");
        assert!(at_once <= burst);
        // a stall of 50 ms: the backlog goes out MAX_BURST at a time, not all at once
        let stalled = paced(100, Duration::from_millis(50));
        assert_eq!(peaks(&stalled, Duration::from_nanos(1)).1, burst);
        assert!(peaks(&stalled, Duration::from_millis(100)).0 <= per_100ms + burst);
    }

    /// The default Windows timer tick: tokio's sleeps end on it there.
    const WIN_TICK: Duration = Duration::from_micros(15_625);

    /// Moves the paused clock by `stall`, then in steps of `step`: a timer fires on a step only,
    /// like a coarse OS timer. Never idle, so tokio does not auto-advance in between.
    fn step_clock(stall: Duration, step: Duration) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            tokio::time::advance(stall).await;
            loop {
                tokio::time::advance(step).await;
            }
        })
    }

    #[tokio::test(start_paused = true)]
    async fn coarse_timer_still_sprays_at_the_design_pace() {
        // 320 packets take 0.64 s at one per SLOT; one per tick would take 5 s.
        let clock = step_clock(Duration::ZERO, WIN_TICK);
        let out = t_run(NatClass::EasyInc, fresh_tid(), 800, four_full_hints()).await;
        clock.abort();
        assert_eq!(out.spray_sent, 320);
    }

    #[tokio::test(start_paused = true)]
    async fn stall_is_followed_by_one_burst_at_most() {
        // One packet at 0, a 200 ms stall with 100 packets overdue, then a 1 ms timer up to
        // the deadline at 310 ms: the catch-up is MAX_BURST, the rest goes one per SLOT.
        let clock = step_clock(Duration::from_millis(200), Duration::from_millis(1));
        let out = t_run(NatClass::EasyInc, fresh_tid(), 310, four_full_hints()).await;
        clock.abort();
        let most = 1 + MAX_BURST as usize + 110 / 2;
        assert!((most - 3..=most).contains(&out.spray_sent), "{} sent", out.spray_sent);
    }
}
