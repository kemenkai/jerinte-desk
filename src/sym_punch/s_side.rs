//! The symmetric side of the predictable symmetric-to-cone UDP punch.
//!
//! A round opens fresh sockets, sends probes before querying STUN on the last socket, and
//! publishes the observed STUN port. Sockets from previous rounds remain available until the
//! leg finishes so a delayed spray can still win.

use super::{classify::NatClass, packet::Packet, stun};
use hbb_common::{
    log,
    tokio::{self, net::UdpSocket, sync::mpsc},
};
use std::{future::Future, io, net::SocketAddr, pin::Pin, sync::Arc, time::Duration};

const MAX_SOCKETS_PER_ROUND: usize = 3;
const MAX_ROUNDS: u8 = 3;
const MAX_SOCKETS: usize = MAX_SOCKETS_PER_ROUND * MAX_ROUNDS as usize;
const MAX_PROBES: u32 = 150;
const MAX_SESSION: Duration = Duration::from_secs(4);

// Field data (T0b, office egress, 2026-12-02): the NAT hands out ports in blocks of 64 and 10 of
// 10 block changes happened within the last 5 positions of a block, to a random new block. When
// the observed `P` sits at the very start of a block, the probes sent just before the STUN query
// (`X_i < P`) most likely still belong to the previous block, at a position the T side cannot
// derive from `P`: this round's window is a long shot, so the next round starts at once.
/// Size of the NAT's port blocks.
pub const BLOCK_SIZE: u16 = 64;
/// `P % BLOCK_SIZE <= BLOCK_START_SLACK` counts as "just entered a new block".
pub const BLOCK_START_SLACK: u16 = 3;
// Field data: other hosts consume 2.3 ports/s idle and 6.9/s (P90 17/s) in office hours; with the
// STUN answer within ~300 ms of the probes a window of 16 covers the gap, with more delay 32
// covers ~97% of the observations.
/// A STUN answer later than this after the round's first probe is "slow".
pub const SLOW_STUN: Duration = Duration::from_millis(300);
/// Minimum window of a hint whose STUN answer was slow.
pub const SLOW_STUN_WINDOW: u16 = 32;
/// Upper bound of any hint window (the T side clamps to the same value).
pub const MAX_WINDOW: u16 = 40;

/// What one STUN query may take: a slow or dead server must fail the round fast, not use up the
/// session (which holds one of the target's few punch slots).
pub const STUN_BUDGET: Duration = Duration::from_millis(1200);

/// Whether `port` is at the start of a 64-port block (see `BLOCK_START_SLACK`).
pub fn at_block_start(port: u16) -> bool {
    port % BLOCK_SIZE <= BLOCK_START_SLACK
}

/// Window of the hint of `round` (1-based): `base` doubled per round, at least
/// `SLOW_STUN_WINDOW` after a slow STUN answer, never above `MAX_WINDOW`.
pub fn hint_window(base: u16, round: u8, slow_stun: bool) -> u16 {
    let w = base.saturating_mul(1u16 << u32::from(round.saturating_sub(1).min(8)));
    let w = if slow_stun { w.max(SLOW_STUN_WINDOW) } else { w };
    w.min(MAX_WINDOW)
}

/// The hint port of a "near" exit (`Classification::near`): ports that are a few apart in no one
/// direction. The T side sprays `P'-W .. P'-1` for a hint `P'` (an increasing exit), so a hint
/// moved up by half the window covers `P-W/2 .. P+W/2-1` around the measured port: both sides of
/// it, with the wire protocol as it is.
pub fn near_hint_port(port: u16, window: u16) -> u16 {
    port.saturating_add(window.div_ceil(2))
}

/// The default interval between probe retransmissions.
pub const PROBE_INTERVAL: Duration = Duration::from_millis(150);
/// The default amount of time spent waiting in a round.
pub const ROUND_TIMEOUT: Duration = Duration::from_millis(600);
/// The default overall deadline for the racing leg.
pub const OVERALL_DEADLINE: Duration = Duration::from_millis(2400);

/// The value sent through signaling after a successful STUN query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundHint {
    pub port: u16,
    pub round: u8,
    pub window: u16,
}

/// The socket and address to hand to the following UDP/KCP handshake.
#[derive(Debug)]
pub struct SymPunchResult {
    pub socket: Arc<UdpSocket>,
    pub peer: SocketAddr,
    pub round: u8,
    /// The source port of the SPRAY packet, copied into the ACK.
    pub observed_peer_port: u16,
}

/// A signaling callback. The boxed future keeps this module independent of the signaling
/// transport; an `mpsc::Sender<RoundHint>` can be adapted at the call site.
pub type HintSender =
    Arc<dyn Fn(RoundHint) -> Pin<Box<dyn Future<Output = io::Result<()>> + Send>> + Send + Sync>;

/// A STUN query hook. Tests can return a mapped address without starting a STUN server.
pub type StunQuery = Arc<
    dyn Fn(
            Arc<UdpSocket>,
            Vec<String>,
        ) -> Pin<Box<dyn Future<Output = io::Result<SocketAddr>> + Send>>
        + Send
        + Sync,
>;

/// Parameters bounded by the first-version packet and rate limits in the design.
#[derive(Debug, Clone)]
pub struct SymPunchConfig {
    pub sockets_per_round: usize,
    pub window: u16,
    pub round_timeout: Duration,
    pub max_rounds: u8,
    pub deadline: Duration,
    pub probe_interval: Duration,
}

impl Default for SymPunchConfig {
    fn default() -> Self {
        Self {
            sockets_per_round: MAX_SOCKETS_PER_ROUND,
            window: 16,
            round_timeout: ROUND_TIMEOUT,
            max_rounds: MAX_ROUNDS,
            deadline: OVERALL_DEADLINE,
            probe_interval: PROBE_INTERVAL,
        }
    }
}

impl SymPunchConfig {
    fn validate(&self) -> io::Result<()> {
        if self.sockets_per_round == 0 || self.sockets_per_round > MAX_SOCKETS_PER_ROUND {
            return Err(invalid_input("sockets_per_round must be between 1 and 3"));
        }
        if self.window == 0 || self.window > MAX_WINDOW {
            return Err(invalid_input("window must be between 1 and 40"));
        }
        if self.round_timeout.is_zero() || self.deadline.is_zero() || self.probe_interval.is_zero()
        {
            return Err(invalid_input(
                "timeouts and probe_interval must be non-zero",
            ));
        }
        if self.max_rounds == 0 || self.max_rounds > MAX_ROUNDS {
            return Err(invalid_input("max_rounds must be between 1 and 3"));
        }
        if self.deadline > MAX_SESSION {
            return Err(invalid_input("deadline exceeds the symmetric punch limit"));
        }
        if self.sockets_per_round * usize::from(self.max_rounds) > MAX_SOCKETS {
            return Err(invalid_input("too many sockets for one symmetric punch"));
        }
        Ok(())
    }
}

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn timed_out(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, message)
}

/// The real STUN hook: the first of a few servers, asked back to back, to answer (see
/// `stun::first_answer`). One server after the other let a silent one use up the round.
pub fn default_stun_query() -> StunQuery {
    Arc::new(|socket, servers| {
        Box::pin(async move {
            stun::first_answer(
                &socket,
                &servers,
                stun::FIRST_ANSWER_SERVERS,
                stun::FIRST_ANSWER_WINDOW,
            )
            .await
        })
    })
}

/// Run the S role with the repository's STUN implementation.
pub async fn punch_s_side(
    peer: SocketAddr,
    tid: u64,
    stun_servers: &[String],
    nat_class: NatClass,
    config: SymPunchConfig,
    publish: HintSender,
) -> io::Result<SymPunchResult> {
    punch_s_side_with_stun(
        peer,
        tid,
        stun_servers,
        nat_class,
        config,
        publish,
        default_stun_query(),
    )
    .await
}

/// Variant with an injected STUN hook, used by loopback tests and by callers that already own a
/// STUN selection policy. Every listener task is aborted and joined before this returns.
pub async fn punch_s_side_with_stun(
    peer: SocketAddr,
    tid: u64,
    stun_servers: &[String],
    nat_class: NatClass,
    config: SymPunchConfig,
    publish: HintSender,
    stun_query: StunQuery,
) -> io::Result<SymPunchResult> {
    if !matches!(nat_class, NatClass::EasyInc | NatClass::EasyDec) {
        return Err(invalid_input("the S role requires an easy symmetric NAT"));
    }
    config.validate()?;
    let servers = if stun_servers.is_empty() {
        stun::stun_servers()
    } else {
        stun_servers.to_vec()
    };
    let mut listeners = tokio::task::JoinSet::new();
    let result = run_rounds(
        peer,
        tid,
        &servers,
        &config,
        &publish,
        &stun_query,
        &mut listeners,
    )
    .await;
    stop_listeners(&mut listeners).await;
    result
}

async fn run_rounds(
    peer: SocketAddr,
    tid: u64,
    servers: &[String],
    config: &SymPunchConfig,
    publish: &HintSender,
    stun_query: &StunQuery,
    listeners: &mut tokio::task::JoinSet<()>,
) -> io::Result<SymPunchResult> {
    let bind_ip: std::net::IpAddr = if peer.is_ipv4() { "0.0.0.0" } else { "::" }
        .parse()
        .map_err(|_| invalid_input("invalid bind address"))?;
    let bind_addr = SocketAddr::new(bind_ip, 0);
    let deadline = tokio::time::Instant::now() + config.deadline;
    let mut sockets: Vec<SocketState> = Vec::with_capacity(MAX_SOCKETS);
    let (events_tx, mut events_rx) = mpsc::channel::<ReceiveEvent>(128);
    let mut total_probes = 0u32;
    let mut last_error = None;

    for round in 1..=config.max_rounds {
        if tokio::time::Instant::now() >= deadline {
            break;
        }

        // 1. New sockets, one PROBE each right away (their mappings are allocated now).
        let round_start = tokio::time::Instant::now();
        let first_new = sockets.len();
        for _ in 0..config.sockets_per_round {
            let socket = Arc::new(UdpSocket::bind(bind_addr).await?);
            sockets.push(SocketState { socket, round });
            send_probe(&sockets[sockets.len() - 1], peer, tid, &mut total_probes).await?;
        }
        // The last socket is the STUN socket: its listener starts after STUN, otherwise it
        // would swallow the STUN answer.
        let last = sockets.len() - 1;
        for index in first_new..last {
            spawn_listener(listeners, index, Arc::clone(&sockets[index].socket), events_tx.clone());
        }

        // 2. STUN on the last socket, still serving the earlier sockets meanwhile.
        let stun = tokio::time::timeout_at(
            deadline.min(tokio::time::Instant::now() + STUN_BUDGET),
            stun_query(Arc::clone(&sockets[last].socket), servers.to_vec()),
        );
        tokio::pin!(stun);
        let stun_result = loop {
            tokio::select! {
                r = &mut stun => break r,
                Some(event) = events_rx.recv() => {
                    if let Some(found) = on_event(event, &sockets, peer, tid).await? {
                        return Ok(found);
                    }
                }
            }
        };
        let slow_stun = round_start.elapsed() > SLOW_STUN;
        match &stun_result {
            Ok(Ok(mapped)) => log::info!(
                "sym punch: round {round} STUN answered {mapped} after {:?}",
                round_start.elapsed()
            ),
            Ok(Err(e)) => log::info!("sym punch: round {round} STUN failed: {e}"),
            Err(_) => log::info!("sym punch: round {round} STUN timed out"),
        }
        spawn_listener(listeners, last, Arc::clone(&sockets[last].socket), events_tx.clone());

        // 3. One hint per round.
        let mut skip_wait = false;
        match stun_result {
            Ok(Ok(mapped)) if mapped.port() != 0 => {
                last_error = None;
                let hint = RoundHint {
                    port: mapped.port(),
                    round,
                    window: hint_window(config.window, round, slow_stun),
                };
                // The probes before `P` are probably in the previous, unknowable block.
                skip_wait = at_block_start(hint.port) || slow_stun;
                log::info!(
                    "sym punch: round {round} hint P={} W={}{}",
                    hint.port,
                    hint.window,
                    if skip_wait { " (next round at once)" } else { "" }
                );
                match tokio::time::timeout_at(deadline, publish(hint)).await {
                    Ok(result) => result?,
                    Err(_) => {
                        return Err(timed_out("hint publication exceeded the punch deadline"))
                    }
                }
            }
            Ok(Ok(_)) => {
                last_error = Some(invalid_input("STUN returned port zero"));
                skip_wait = true;
            }
            Ok(Err(error)) => {
                last_error = Some(error);
                skip_wait = true;
            }
            Err(_) => {
                last_error = Some(timed_out("STUN query exceeded its budget or the deadline"));
                skip_wait = true;
            }
        }
        // Nothing to wait for: try again with fresh sockets. (The last round still waits for
        // late sprays, and old sockets keep listening in the next round.)
        if skip_wait && round < config.max_rounds {
            continue;
        }

        // 4. Wait for a SPRAY / ACK while retransmitting PROBEs on every open socket.
        let round_deadline =
            std::cmp::min(deadline, tokio::time::Instant::now() + config.round_timeout);
        let mut next_probe = tokio::time::Instant::now() + config.probe_interval;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(round_deadline) => break,
                _ = tokio::time::sleep_until(next_probe), if total_probes < MAX_PROBES => {
                    for state in &sockets {
                        send_probe(state, peer, tid, &mut total_probes).await?;
                    }
                    next_probe = tokio::time::Instant::now() + config.probe_interval;
                }
                Some(event) = events_rx.recv() => {
                    if let Some(found) = on_event(event, &sockets, peer, tid).await? {
                        return Ok(found);
                    }
                }
            }
        }
    }

    Err(last_error.unwrap_or_else(|| timed_out("symmetric punch deadline expired")))
}

/// A datagram counts when it comes from the vouched IP, carries our `tid`, and is a SPRAY (we
/// answer it with an ACK) or an ACK (the T side hit one of our PROBEs).
async fn on_event(
    event: ReceiveEvent,
    sockets: &[SocketState],
    peer: SocketAddr,
    tid: u64,
) -> io::Result<Option<SymPunchResult>> {
    let (index, data, from) = match event {
        ReceiveEvent::Datagram { index, data, from } => (index, data, from),
        ReceiveEvent::Error(error) => return Err(error),
    };
    if super::canonical_ip(from.ip()) != super::canonical_ip(peer.ip()) {
        return Ok(None);
    }
    match Packet::decode(&data) {
        Some(Packet::Spray { round, tid: t }) if t == tid => {
            let ack = Packet::Ack {
                round,
                tid,
                port: from.port(),
            }
            .encode();
            sockets[index].socket.send_to(&ack, from).await?;
        }
        Some(Packet::Ack { tid: t, .. }) if t == tid => {}
        _ => return Ok(None),
    }
    log::info!(
        "sym punch: hit on socket {} of {} (round {}) from {from}",
        index + 1,
        sockets.len(),
        sockets[index].round
    );
    Ok(Some(SymPunchResult {
        socket: Arc::clone(&sockets[index].socket),
        // The datagram's real source: the peer's mapped address as seen by this NAT.
        peer: from,
        round: sockets[index].round,
        observed_peer_port: from.port(),
    }))
}

struct SocketState {
    socket: Arc<UdpSocket>,
    round: u8,
}

enum ReceiveEvent {
    Datagram {
        index: usize,
        data: Vec<u8>,
        from: SocketAddr,
    },
    Error(io::Error),
}

/// Windows reports ICMP errors of earlier sends as errors of the next receive on an unconnected
/// socket; they carry no information here.
fn ignorable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
    )
}

fn spawn_listener(
    listeners: &mut tokio::task::JoinSet<()>,
    index: usize,
    socket: Arc<UdpSocket>,
    events: mpsc::Sender<ReceiveEvent>,
) {
    listeners.spawn(async move {
        let mut data = [0u8; 2048];
        loop {
            match socket.recv_from(&mut data).await {
                Ok((size, from)) => {
                    match events.try_send(ReceiveEvent::Datagram {
                        index,
                        data: data[..size].to_vec(),
                        from,
                    }) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => continue,
                        Err(mpsc::error::TrySendError::Closed(_)) => return,
                    }
                }
                Err(error) if ignorable(&error) => {}
                Err(error) => {
                    let _ = events.send(ReceiveEvent::Error(error)).await;
                    return;
                }
            }
        }
    });
}

async fn stop_listeners(listeners: &mut tokio::task::JoinSet<()>) {
    listeners.abort_all();
    while listeners.join_next().await.is_some() {}
}

async fn send_probe(
    state: &SocketState,
    peer: SocketAddr,
    tid: u64,
    total_probes: &mut u32,
) -> io::Result<()> {
    if *total_probes >= MAX_PROBES {
        return Ok(());
    }
    let packet = Packet::Probe {
        round: state.round,
        tid,
    }
    .encode();
    match state.socket.send_to(&packet, peer).await {
        Ok(_) => {}
        Err(error) if ignorable(&error) => {}
        Err(error) => return Err(error),
    }
    *total_probes += 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sym_punch::{packet::Packet, t_side};
    use hbb_common::tokio::time;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };

    fn query_from_socket() -> StunQuery {
        Arc::new(|socket, _| Box::pin(async move { socket.local_addr() }))
    }

    fn publish_to(peer: Arc<UdpSocket>, tid: u64, mode: Arc<Mutex<PublishMode>>) -> HintSender {
        Arc::new(move |hint| {
            let peer = Arc::clone(&peer);
            let mode = Arc::clone(&mode);
            Box::pin(async move {
                let target = loop {
                    let mut probe = [0u8; 2048];
                    let (size, target) = peer.recv_from(&mut probe).await?;
                    if matches!(Packet::decode(&probe[..size]), Some(Packet::Probe { round, .. }) if round == hint.round)
                    {
                        break target;
                    }
                };
                let action = *mode.lock().unwrap();
                if action == PublishMode::WaitForSecond && hint.round == 1 {
                    return Ok(());
                }
                let spray = Packet::Spray {
                    round: hint.round,
                    tid,
                }
                .encode();
                peer.send_to(&spray, target).await?;
                Ok(())
            })
        })
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PublishMode {
        Hit,
        WaitForSecond,
    }

    fn config() -> SymPunchConfig {
        SymPunchConfig {
            round_timeout: Duration::from_millis(50),
            deadline: Duration::from_millis(250),
            probe_interval: Duration::from_millis(10),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn loopback_probe_and_spray_returns_winner() {
        let peer = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer_addr = peer.local_addr().unwrap();
        let result = punch_s_side_with_stun(
            peer_addr,
            7,
            &[],
            NatClass::EasyInc,
            config(),
            publish_to(Arc::clone(&peer), 7, Arc::new(Mutex::new(PublishMode::Hit))),
            query_from_socket(),
        )
        .await
        .unwrap();
        assert_eq!(result.peer, peer_addr);
        assert_eq!(result.round, 1);
    }

    #[tokio::test]
    async fn wrong_tid_and_wrong_source_ip_are_ignored() {
        let peer = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer_addr = peer.local_addr().unwrap();
        let sender = Arc::clone(&peer);
        // macOS only has 127.0.0.1 on lo0: without a second loopback IP only the tid is tested.
        let wrong_ip = UdpSocket::bind("127.0.0.2:0").await.ok().map(Arc::new);
        let target = Arc::new(Mutex::new(None));
        let target_for_query = Arc::clone(&target);
        let query: StunQuery = Arc::new(move |socket, _| {
            let target_for_query = Arc::clone(&target_for_query);
            Box::pin(async move {
                // A wildcard-bound socket reports 0.0.0.0, which is not a destination.
                let local = SocketAddr::from(([127, 0, 0, 1], socket.local_addr()?.port()));
                *target_for_query.lock().unwrap() = Some(local);
                Ok(local)
            })
        });
        let publish = Arc::new(move |hint: RoundHint| {
            let sender = Arc::clone(&sender);
            let wrong_ip = wrong_ip.clone();
            let target = Arc::clone(&target);
            Box::pin(async move {
                let wrong_tid = Packet::Spray {
                    round: hint.round,
                    tid: 8,
                }
                .encode();
                let target = target
                    .lock()
                    .unwrap()
                    .ok_or_else(|| invalid_input("missing test target"))?;
                sender.send_to(&wrong_tid, target).await?;
                let wrong_source = Packet::Spray {
                    round: hint.round,
                    tid: 7,
                }
                .encode();
                if let Some(wrong_ip) = wrong_ip {
                    wrong_ip.send_to(&wrong_source, target).await?;
                }
                Ok(())
            }) as Pin<Box<dyn Future<Output = io::Result<()>> + Send>>
        });
        let result = punch_s_side_with_stun(
            peer_addr,
            7,
            &[],
            NatClass::EasyInc,
            SymPunchConfig {
                max_rounds: 1,
                ..config()
            },
            publish,
            query,
        )
        .await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn escalates_to_the_second_round() {
        let peer = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let mode = Arc::new(Mutex::new(PublishMode::WaitForSecond));
        let result = punch_s_side_with_stun(
            peer.local_addr().unwrap(),
            9,
            &[],
            NatClass::EasyDec,
            config(),
            publish_to(Arc::clone(&peer), 9, mode),
            query_from_socket(),
        )
        .await
        .unwrap();
        assert_eq!(result.round, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_stops_without_background_tasks() {
        let peer = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let starts = Arc::new(AtomicUsize::new(0));
        let starts_for_query = Arc::clone(&starts);
        let query: StunQuery = Arc::new(move |socket, _| {
            starts_for_query.fetch_add(1, Ordering::SeqCst);
            // A fixed port outside a block start, so the round always waits.
            Box::pin(async move {
                let _ = socket;
                Ok(SocketAddr::from(([127, 0, 0, 1], 4100)))
            })
        });
        let task = tokio::spawn(punch_s_side_with_stun(
            peer.local_addr().unwrap(),
            11,
            &[],
            NatClass::EasyInc,
            SymPunchConfig {
                deadline: Duration::from_millis(10),
                round_timeout: Duration::from_secs(1),
                ..config()
            },
            Arc::new(|_| Box::pin(async { Ok(()) })),
            query,
        ));
        time::advance(Duration::from_millis(20)).await;
        assert_eq!(
            task.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn block_start_rule_and_window() {
        assert!(at_block_start(4096));
        assert!(at_block_start(4096 + 3));
        assert!(!at_block_start(4096 + 4));
        assert!(!at_block_start(4096 + 63));
        assert_eq!(hint_window(16, 1, false), 16);
        assert_eq!(hint_window(16, 2, false), 32);
        assert_eq!(hint_window(16, 3, false), 40);
        assert_eq!(hint_window(16, 1, true), 32);
        assert_eq!(hint_window(16, 3, true), 40);
    }

    /// STUN stand-in for a sequential NAT: `P` = the STUN socket's port + 1, except for the
    /// calls listed in `wrong_calls` (1-based), which answer a far-away port.
    fn sequential_query(wrong_calls: &'static [usize], delay: Duration) -> StunQuery {
        let calls = Arc::new(AtomicUsize::new(0));
        Arc::new(move |socket, _| {
            let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
            Box::pin(async move {
                time::sleep(delay).await;
                let port = if wrong_calls.contains(&call) {
                    1000
                } else {
                    socket.local_addr()?.port() + 1
                };
                Ok(SocketAddr::from(([127, 0, 0, 1], port)))
            })
        })
    }

    fn hint_channel() -> (HintSender, mpsc::Receiver<t_side::Hint>, Arc<Mutex<Vec<RoundHint>>>) {
        let (tx, rx) = mpsc::channel(8);
        let log = Arc::new(Mutex::new(Vec::new()));
        let log_for_sender = Arc::clone(&log);
        let sender: HintSender = Arc::new(move |hint| {
            let tx = tx.clone();
            log_for_sender.lock().unwrap().push(hint);
            Box::pin(async move {
                let _ = tx
                    .send(t_side::Hint {
                        port: hint.port,
                        round: hint.round,
                        window: hint.window,
                    })
                    .await;
                Ok(())
            })
        });
        (sender, rx, log)
    }

    /// S and T engines against each other on loopback; returns both outcomes.
    ///
    /// Loopback has no NAT, so T's PROBE reception would complete the leg in round 1 and the
    /// predicted spray would never matter. A real cone NAT drops S's PROBEs until T has sent to
    /// that port. This is emulated by pointing S's PROBEs at a silent socket: only T's SPRAY (from
    /// T's own address) can reach S, exactly the path that needs the right hint.
    async fn run_pair(
        query: StunQuery,
        s_config: SymPunchConfig,
    ) -> (SymPunchResult, t_side::Outcome, Vec<RoundHint>, SocketAddr) {
        // Each pair gets its own tid: the pairs run in parallel on loopback, and with ports handed
        // out in sequence (Windows) one pair's spray window can cover another pair's sockets.
        let tid = hbb_common::rand::random();
        let t_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let t_addr = t_sock.local_addr().unwrap();
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let silent_addr = silent.local_addr().unwrap();
        let (sender, rx, log) = hint_channel();
        let params = t_side::Params::new(t_addr.ip(), tid, NatClass::EasyInc);
        let t = tokio::spawn(async move { t_side::run(&t_sock, &params, rx).await });
        let s = punch_s_side_with_stun(silent_addr, tid, &[], NatClass::EasyInc, s_config, sender, query)
            .await
            .unwrap();
        drop(silent);
        let outcome = t.await.unwrap().unwrap();
        let hints = log.lock().unwrap().clone();
        (s, outcome, hints, t_addr)
    }

    fn e2e_config() -> SymPunchConfig {
        SymPunchConfig {
            round_timeout: Duration::from_millis(400),
            deadline: Duration::from_millis(2400),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn s_and_t_engines_meet_in_round_one() {
        let (s, t, hints, t_addr) = run_pair(sequential_query(&[], Duration::ZERO), e2e_config()).await;
        let hit = t.hit.expect("T reports the hit");
        assert_eq!(s.peer, t_addr);
        assert_eq!(hit.port(), s.socket.local_addr().unwrap().port());
        assert_eq!(hit.ip(), t_addr.ip());
        assert_eq!(s.observed_peer_port, t_addr.port());
        assert_eq!(s.round, 1);
        assert_eq!(hints[0].round, 1);
        assert_eq!(hints[0].port, s.socket.local_addr().unwrap().port() + 1);
    }

    #[tokio::test]
    async fn s_and_t_engines_meet_in_round_two_after_a_wrong_hint() {
        let (s, t, hints, t_addr) =
            run_pair(sequential_query(&[1], Duration::ZERO), e2e_config()).await;
        let hit = t.hit.expect("T reports the hit");
        // Round 2 hits, unless round 2's (random) port sits at a 64-block start: the block-start
        // rule then opens round 3 at once and that one hits.
        assert!(matches!(s.round, 2 | 3), "hit in round {}", s.round);
        assert_eq!(s.peer, t_addr);
        assert_eq!(hit.port(), s.socket.local_addr().unwrap().port());
        assert_eq!(hints[0].round, 1);
        assert_eq!(hints[0].port, 1000);
        assert_eq!(hints[1].round, 2);
        assert_eq!(hints[1].window, 32);
        assert!(matches!(t.hints_accepted, 2 | 3));
    }

    #[tokio::test]
    async fn slow_stun_widens_the_window_and_starts_the_next_round_at_once() {
        // Round 1: STUN answers after 350 ms with a wrong port. A 400 ms round timeout would
        // not have allowed round 2 to finish inside the 800 ms deadline; the early start does.
        let config = SymPunchConfig {
            round_timeout: Duration::from_millis(400),
            deadline: Duration::from_millis(800),
            ..Default::default()
        };
        let query: StunQuery = {
            let calls = Arc::new(AtomicUsize::new(0));
            Arc::new(move |socket, _| {
                let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
                Box::pin(async move {
                    if call == 1 {
                        time::sleep(Duration::from_millis(350)).await;
                        return Ok(SocketAddr::from(([127, 0, 0, 1], 1000)));
                    }
                    Ok(SocketAddr::from(([127, 0, 0, 1], socket.local_addr()?.port() + 1)))
                })
            })
        };
        let (s, t, hints, _) = run_pair(query, config).await;
        assert!(t.hit.is_some());
        // As above: a block-start port in round 2 moves the hit to round 3.
        assert!(matches!(s.round, 2 | 3), "hit in round {}", s.round);
        assert_eq!(hints[0].window, 32, "slow STUN widens the window");
    }

    #[tokio::test]
    async fn ack_from_the_cone_side_completes_the_leg() {
        // T answers a PROBE with an ACK instead of spraying the right port.
        let peer = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer_addr = peer.local_addr().unwrap();
        let responder = Arc::clone(&peer);
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            loop {
                let (n, from) = responder.recv_from(&mut buf).await.unwrap();
                if let Some(Packet::Probe { round, tid }) = Packet::decode(&buf[..n]) {
                    let ack = Packet::Ack { round, tid, port: from.port() }.encode();
                    responder.send_to(&ack, from).await.unwrap();
                    return;
                }
            }
        });
        let result = punch_s_side_with_stun(
            peer_addr,
            3,
            &[],
            NatClass::EasyInc,
            config(),
            Arc::new(|_| Box::pin(async { Ok(()) })),
            query_from_socket(),
        )
        .await
        .unwrap();
        assert_eq!(result.observed_peer_port, peer_addr.port());
        task.await.unwrap();
    }
}
