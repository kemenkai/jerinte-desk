//! The target's half of a symmetric punch, and the KCP accept on the socket that was hit.
//!
//! * `serve`: the target is the cone end (T): the spray socket and its mapping, the answer, the
//!   hints that come back by the server, the T engine. The answer is sent by a callback and the
//!   hints are fed by `HINT_ROUTES`.
//! * `serve_s`: the target is the symmetric end (S) of a cone controller: the S engine probing
//!   the controller's declared port, its answer and hints written on one connection to the server.
//!
//! Both run against a stand-in for the server.

use super::{
    classify::NatClass,
    s_side::{
        self, default_stun_query, punch_s_side_with_stun, HintSender, RoundHint, StunQuery,
        SymPunchConfig,
    },
    registered::Outgoing,
    stun,
    t_side::{self, Hint, Outcome, Params},
    wire::{self, SymAnswer, SymHole},
};
use hbb_common::{
    anyhow::{anyhow, bail},
    bytes::Bytes,
    log,
    rendezvous_proto::{IceCandidate, PunchHoleSent, RendezvousMessage},
    tokio::{self, net::UdpSocket, sync::mpsc, task::JoinHandle},
    ResultType, Stream,
};
use std::{
    collections::HashMap,
    future::Future,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

/// The whole target-side session, from the request's arrival to the hit: STUN, the answer and
/// the engine. The controller's leg may take `plan::SYM_LEG_OVERALL_MS` (5 s) from its start;
/// its request reaches us a hop later, and the last of its hints a hop after that, so the session
/// is 5.5 s: past it nobody is left to hit, and the session holds one of the few `SYM_PUNCHES`
/// slots, so nothing in it may wait longer.
pub const OVERALL_DEADLINE: Duration = Duration::from_millis(5500);
/// What the STUN step may take of it: a few servers are tried one after the other, a slow or
/// dead one must fail the session at once and not use its time.
pub const STUN_BUDGET: Duration = s_side::STUN_BUDGET;
/// The KCP accept after a hit, with the slot still held.
pub const KCP_ACCEPT: Duration = Duration::from_secs(5);

/// Hints a session's channel holds; the engine takes `t_side::MAX_HINTS` of them and drops more.
const HINT_QUEUE: usize = 8;

/// The sessions waiting for hints, by tid. Bounded by the answer slots, which a session holds
/// for as long as it is in here.
pub static HINT_ROUTES: HintRoutes = HintRoutes(Mutex::new(None));

pub struct HintRoutes(Mutex<Option<HashMap<u64, mpsc::Sender<Hint>>>>);

/// Takes a session's route away when dropped.
pub struct RouteGuard(u64);

impl Drop for RouteGuard {
    fn drop(&mut self) {
        if let Some(routes) = HINT_ROUTES.0.lock().unwrap().as_mut() {
            routes.remove(&self.0);
        }
    }
}

impl HintRoutes {
    /// Start taking hints for `tid`; each hint carries the window its sender wants sprayed.
    pub fn register(&self, tid: u64) -> (mpsc::Receiver<Hint>, RouteGuard) {
        let (tx, rx) = mpsc::channel(HINT_QUEUE);
        self.0
            .lock()
            .unwrap()
            .get_or_insert_with(Default::default)
            .insert(tid, tx);
        (rx, RouteGuard(tid))
    }

    /// Hand a `sym` hint (an `IceCandidate`'s text) to its session. False for anything that is
    /// not a well-formed hint of a session waiting for one.
    pub fn route(&self, candidate: &str) -> bool {
        let Some(hint) = wire::Hint::parse(candidate) else {
            return false;
        };
        let routes = self.0.lock().unwrap();
        let Some(tx) = routes
            .as_ref()
            .and_then(|r| r.get(&u64::from_be_bytes(hint.tid)))
        else {
            return false;
        };
        tx.try_send(super::leg::engine_hint(&hint)).is_ok()
    }
}

/// Whether `ip` is one to spray at on a server's word: a public IPv4 one.
pub fn sprayable(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        // 100.64.0.0/10: carrier-grade NAT space
        || (o[0] == 100 && (o[1] & 0xc0) == 0x40)
        // 192.0.0.0/24 and 240.0.0.0/4
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || o[0] >= 240)
}

/// The socket a hit was made on and the controller's address as it saw it.
pub struct Served {
    pub socket: Arc<UdpSocket>,
    pub peer: SocketAddr,
    pub outcome: Outcome,
}

/// Everything but the request: the answer's carrier and the hooks a test replaces.
pub struct TargetEnv {
    /// STUN servers; empty for the configured ones.
    pub servers: Vec<String>,
    /// STUN hook; `None` for the real one.
    pub stun: Option<StunQuery>,
    /// How long the whole session (STUN, answer, engine) may take, from the call.
    pub session: Duration,
    /// How long the STUN step may take.
    pub stun_budget: Duration,
}

impl Default for TargetEnv {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            stun: None,
            session: OVERALL_DEADLINE,
            stun_budget: STUN_BUDGET,
        }
    }
}

/// Bind the spray socket, learn its mapping (we are a cone: one answer says it), register for
/// the hints, send the answer, and run the engine on `controller` (the IP the server vouched
/// for). `Ok` only on a hit. All of it is within `env.session`: the STUN step within
/// `env.stun_budget`, the engine with what is left.
///
/// `out` is the way the answer leaves (see `registered::Outgoing`): the registration stream when
/// there is one, else a connection of its own, begun with the session, beside the STUN step. It
/// is held to the end of the session: closing a connection right after the write let a gateway in
/// between drop the frame in one field run, and the controller never got its answer. `answer`
/// builds the `PunchHoleSent` for the mapping that STUN found.
pub async fn serve<F>(
    hole: &SymHole,
    controller: IpAddr,
    env: TargetEnv,
    mut out: Outgoing,
    answer: F,
) -> ResultType<Served>
where
    F: FnOnce(SymAnswer) -> RendezvousMessage,
{
    let peer_class = wire::class_from_wire(hole.class)
        .filter(|c| matches!(c, NatClass::EasyInc | NatClass::EasyDec))
        .ok_or_else(|| anyhow!("the controller is not an easy symmetric NAT"))?;
    let session = env.session;
    let begun = tokio::time::Instant::now();
    let end = begun + session;
    log::info!(
        "sym punch: request received (controller class {peer_class:?}, window {})",
        hole.window
    );
    tokio::time::timeout_at(end, async move {
        let socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
        let servers = if env.servers.is_empty() {
            stun::stun_servers()
        } else {
            env.servers
        };
        let stun_query = env.stun.unwrap_or_else(default_stun_query);
        let mapped =
            tokio::time::timeout(env.stun_budget, stun_query(Arc::clone(&socket), servers))
                .await
                .map_err(|_| {
                    log::info!("sym punch: STUN took more than {:?}", env.stun_budget);
                    anyhow!("sym punch: STUN took more than {:?}", env.stun_budget)
                })?
                .map_err(|e| {
                    log::info!("sym punch: STUN failed after {:?}: {e}", begun.elapsed());
                    e
                })?;
        log::info!("sym punch: STUN done in {:?}", begun.elapsed());
        let SocketAddr::V4(mapped) = mapped else {
            bail!("the spray socket's mapping is not an IPv4 one");
        };
        let answer_field = SymAnswer::new(NatClass::Cone, *mapped.ip(), mapped.port())
            .ok_or_else(|| anyhow!("no usable mapping"))?;
        let tid = u64::from_be_bytes(hole.tid);
        // The route first: the controller's first hint may be on its way before the answer is
        // out.
        let (hints, _route) = HINT_ROUTES.register(tid);
        log::info!(
            "sym punch: answering by {}",
            if out.is_registered() { "the registration stream" } else { "a connection of its own" }
        );
        out.send_answer(answer(answer_field)).await?;
        log::info!("sym punch: answer sent after {:?}", begun.elapsed());
        let mut params = Params::new(controller, tid, peer_class);
        // the engine gets what is left of the session, not the engine's own default
        params.deadline = end.saturating_duration_since(tokio::time::Instant::now());
        let outcome = {
            let engine = t_side::run(&socket, &params, hints);
            tokio::pin!(engine);
            let mut open = true;
            loop {
                tokio::select! {
                    r = &mut engine => break r?,
                    // The answer's connection is only held; what comes on it, or its end, is
                    // news worth a line (a server that refuses an answer closes it).
                    _ = out.closed(), if open => {
                        open = false;
                        log::info!(
                            "sym punch: the answer's connection was closed after {:?}",
                            begun.elapsed()
                        );
                    }
                }
            }
        };
        match outcome.hit {
            Some(peer) => {
                log::info!(
                    "sym punch: hit after {} hint(s), {} spray packets ({:?} in all)",
                    outcome.hints_accepted,
                    outcome.spray_sent,
                    begun.elapsed()
                );
                Ok(Served {
                    socket,
                    peer,
                    outcome,
                })
            }
            None => {
                log::info!(
                    "sym punch: miss, {} hint(s) received, {} spray packets",
                    outcome.hints_accepted,
                    outcome.spray_sent
                );
                bail!(
                    "sym punch: no hit, {} hint(s), {} spray packets",
                    outcome.hints_accepted,
                    outcome.spray_sent
                )
            }
        }
    })
    .await
    .map_err(|_| anyhow!("sym punch: session exceeded {session:?}"))?
}

/// What the S role of the target needs besides the request.
pub struct SEnv {
    /// STUN servers; empty for the configured ones.
    pub servers: Vec<String>,
    /// STUN hook; `None` for the real one.
    pub stun: Option<StunQuery>,
    /// The S engine's rounds and deadline; the window is the request's.
    pub config: SymPunchConfig,
    /// The whole session, from the call: STUN, the answer's connection, the engine.
    pub session: Duration,
}

impl Default for SEnv {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            stun: None,
            config: SymPunchConfig::default(),
            session: OVERALL_DEADLINE,
        }
    }
}

/// The socket a hit was made on, as the S end sees it.
pub struct SServed {
    pub socket: Arc<UdpSocket>,
    pub peer: SocketAddr,
    pub round: u8,
}

/// Owns the connection to the server the answer and the hints go on, and ends it when dropped.
/// The answer goes out with the first hint (its port is the answer's, which says nothing a hint
/// does not), and every hint, the first included, follows as an `IceCandidate` that names no
/// device but quotes the forward's address, which is what the server routes it back by.
struct SWriter {
    tx: mpsc::UnboundedSender<RoundHint>,
    task: JoinHandle<()>,
}

impl SWriter {
    fn spawn<A>(
        mut conn: Outgoing,
        quote: Bytes,
        tid: wire::Tid,
        near: bool,
        answer_for: A,
    ) -> Self
    where
        A: Fn(u16) -> PunchHoleSent + Send + 'static,
    {
        let (tx, mut rx) = mpsc::unbounded_channel::<RoundHint>();
        // `conn`'s own connection, if it needs one, is being made already, while the engine opens
        // its sockets and asks STUN.
        let started = std::time::Instant::now();
        let task = tokio::spawn(async move {
            let mut answered = false;
            while let Some(h) = rx.recv().await {
                if !answered {
                    let mut msg = RendezvousMessage::new();
                    msg.set_punch_hole_sent(answer_for(h.port));
                    let path = if conn.is_registered() {
                        "the registration stream"
                    } else {
                        "a connection of its own"
                    };
                    if let Err(e) = conn.send_answer(msg).await {
                        log::info!("sym punch: the answer could not be sent: {e}");
                        return;
                    }
                    log::info!("sym punch: answer sent over {path} after {:?}", started.elapsed());
                    answered = true;
                }
                let mut msg = RendezvousMessage::new();
                msg.set_ice_candidate(IceCandidate {
                    socket_addr: quote.clone(),
                    session_key: wire::HINT_SESSION_KEY.to_owned(),
                    candidate: wire::Hint {
                        tid,
                        round: h.round,
                        port: if near {
                            s_side::near_hint_port(h.port, h.window)
                        } else {
                            h.port
                        },
                        window: h.window.clamp(1, wire::MAX_WINDOW.into()) as u8,
                    }
                    .to_candidate(),
                    ..Default::default()
                });
                if conn.send_hint(msg).await.is_err() {
                    return;
                }
            }
        });
        Self { tx, task }
    }
}

impl Drop for SWriter {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The S end of a cone controller's request: probe the controller's declared port (`controller`,
/// the IP the server vouched for and the port the request declared), publish each round's hint
/// with `answer_for` (the answer, built from the first hint's port) over the connection
/// `connect` makes, and `Ok` on a hit. `class` is this end's own (`EasyInc` / `EasyDec`).
pub async fn serve_s<A>(
    hole: &SymHole,
    controller: SocketAddr,
    class: NatClass,
    near: bool,
    env: SEnv,
    quote: Bytes,
    answer_for: A,
    out: Outgoing,
) -> ResultType<SServed>
where
    A: Fn(u16) -> PunchHoleSent + Send + 'static,
{
    log::info!(
        "sym punch: request from a cone controller at {controller}, own class {class:?}{}, {} socket(s) per round, window {}",
        if near { " (near)" } else { "" },
        hole.sockets,
        hole.window
    );
    let writer = SWriter::spawn(out, quote, hole.tid, near, answer_for);
    let publish: HintSender = {
        let tx = writer.tx.clone();
        Arc::new(move |h: RoundHint| {
            let sent = tx
                .send(h)
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "writer is gone"));
            Box::pin(async move { sent })
        })
    };
    let mut config = env.config;
    config.window = u16::from(hole.window);
    config.sockets_per_round = usize::from(hole.sockets);
    // STUN runs inside the engine, each query within `STUN_BUDGET`; the engine's deadline is
    // the session's, if that is shorter.
    config.deadline = config.deadline.min(env.session);
    let stun_query = env.stun.unwrap_or_else(default_stun_query);
    let hit = tokio::time::timeout(
        env.session,
        punch_s_side_with_stun(
            controller,
            u64::from_be_bytes(hole.tid),
            &env.servers,
            class,
            config,
            publish,
            stun_query,
        ),
    )
    .await;
    drop(writer);
    let hit = hit
        .map_err(|_| anyhow!("sym punch: session exceeded {:?}", env.session))?
        .map_err(|e| anyhow!("sym punch: no hit: {e}"))?;
    log::info!(
        "sym punch: hit in round {}, the winner socket is {} and the peer {}",
        hit.round,
        hit.socket.local_addr().map(|a| a.to_string()).unwrap_or_default(),
        hit.peer
    );
    Ok(SServed {
        socket: hit.socket,
        peer: hit.peer,
        round: hit.round,
    })
}

/// How long the T end looks for the S end's own traffic before it takes the hit's address.
pub const LEARN_PEER_WAIT: Duration = Duration::from_millis(600);

/// The address the S end's KCP session comes from. The S end has up to three sockets, each with
/// a mapping of its own, and the T end's spray can reach any of them: the T end's hit says which
/// one it heard first, the S end's says which one it heard first, and the two need not be the
/// same one. The S end's win is the one its punch handshake (`punch_udp`) and KCP session run on,
/// so the T end, which is yet to connect its socket, takes the source of that handshake's first
/// probe, and falls back on its own hit's address if none comes from the IP within `wait`. (One
/// field run: the S end hit on one socket and the T end connected to another, the handshake
/// never met, `sym_kcp_fail`.)
pub async fn learn_peer(
    socket: &UdpSocket,
    ip: IpAddr,
    hit: SocketAddr,
    wait: Duration,
) -> SocketAddr {
    let end = tokio::time::Instant::now() + wait;
    let mut buf = [0u8; 1500];
    loop {
        match tokio::time::timeout_at(end, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, from)))
                if super::canonical_ip(from.ip()) == super::canonical_ip(ip)
                    && crate::common::punch_ack_for(&buf[..n]).is_some() =>
            {
                // the probe is answered here, not left to the handshake that follows
                if let Some(ack) = crate::common::punch_ack_for(&buf[..n]) {
                    let _ = socket.send_to(&ack, from).await;
                }
                if from != hit {
                    log::info!("sym punch: the KCP traffic comes from another mapping than the hit's");
                }
                return from;
            }
            // the symmetric punch's own packets, or an error of an earlier send: not it
            Ok(_) => {}
            Err(_) => return hit,
        }
    }
}

/// The KCP session over a hit socket, as the classic UDP target does it: connect to the peer, the
/// punch handshake as the listener, then accept.
pub async fn accept_kcp(
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    timeout: Duration,
) -> ResultType<(crate::kcp_stream::KcpStream, hbb_common::Stream)> {
    socket.connect(peer).await?;
    let init_packet = crate::punch_udp(Arc::clone(&socket), true).await?;
    crate::kcp_stream::KcpStream::accept(socket, timeout, init_packet).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The punch's own packets still in flight when a hit is made (the other end's duplicate
    /// SPRAYs and ACKs) reach the acceptor's `punch_udp` after the hit: they are not the peer's
    /// KCP, and must not end the listener's handshake (field: `KCP accept failed ... deadline
    /// has elapsed`, the controller's connect failing with it).
    #[tokio::test]
    async fn stray_punch_packets_do_not_end_the_acceptors_handshake() {
        use super::super::packet::Packet;
        let a = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let b = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        a.connect(b.local_addr().unwrap()).await.unwrap();
        b.connect(a.local_addr().unwrap()).await.unwrap();
        let mut listener = tokio::spawn(crate::punch_udp(a.clone(), true));
        for round in 0..4u8 {
            b.send(&Packet::Spray { round, tid: 7 }.encode()).await.unwrap();
            b.send(&Packet::Ack { round, tid: 7, port: 1 }.encode()).await.unwrap();
            b.send(&Packet::Probe { round, tid: 7 }.encode()).await.unwrap();
        }
        // nothing a stray packet does ends it (a missed end shows as a finished task)
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut listener).await.is_err(),
            "a stray punch packet ended the listener's handshake"
        );
        // the peer's real traffic still does, and is handed on
        let kcp = [9u8; 40];
        b.send(&kcp).await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(2), listener)
            .await
            .expect("the listener ends on the peer's data")
            .unwrap()
            .unwrap();
        assert_eq!(first.as_deref(), Some(&kcp[..]));
    }

    #[test]
    fn only_public_ipv4_is_sprayed_at() {
        for ip in [
            [10, 0, 0, 1],
            [172, 16, 0, 1],
            [192, 168, 1, 1],
            [127, 0, 0, 1],
            [169, 254, 1, 1],
            [0, 0, 0, 0],
            [255, 255, 255, 255],
            [224, 0, 0, 1],
            [100, 64, 0, 1],
            [100, 127, 255, 254],
            [198, 51, 100, 1],
            [192, 0, 0, 1],
            [240, 0, 0, 1],
        ] {
            assert!(!sprayable(Ipv4Addr::from(ip)), "{ip:?}");
        }
        for ip in [
            [8, 8, 8, 8],
            [100, 63, 0, 1],
            [100, 128, 0, 1],
            [1, 1, 1, 1],
            [223, 255, 0, 1],
        ] {
            assert!(sprayable(Ipv4Addr::from(ip)), "{ip:?}");
        }
    }

    #[tokio::test]
    async fn the_t_end_follows_the_mapping_the_s_ends_session_comes_from() {
        use super::super::packet::Packet;
        let t = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let t_addr = t.local_addr().unwrap();
        let (s1, s2) = (
            UdpSocket::bind("127.0.0.1:0").await.unwrap(),
            Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        );
        let s2_sends = Arc::clone(&s2);
        let (a1, a2) = (s1.local_addr().unwrap(), s2.local_addr().unwrap());
        let ip = a1.ip();
        let mut probe = b"RDP?".to_vec();
        probe.extend_from_slice(&7u64.to_le_bytes());
        let sender = tokio::spawn(async move {
            // what the hit was heard from, with the symmetric punch's own packets; then the
            // session's handshake, from the other mapping
            s1.send_to(&Packet::Probe { round: 1, tid: 9 }.encode(), t_addr).await.unwrap();
            tokio::time::sleep(Duration::from_millis(60)).await;
            s2_sends.send_to(&probe, t_addr).await.unwrap();
        });
        let got = learn_peer(&t, ip, a1, Duration::from_secs(2)).await;
        assert_eq!(got, a2, "the handshake's source, not the hit's");
        // and it was answered at once
        let mut buf = [0u8; 64];
        let (n, from) = tokio::time::timeout(Duration::from_secs(1), s2.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!((&buf[..4], n, from), (&b"RDP!"[..], 12, t_addr));
        sender.await.unwrap();
        // nothing of the kind within the wait: the hit's address, after the wait
        let t0 = std::time::Instant::now();
        let got = learn_peer(&t, ip, a1, Duration::from_millis(200)).await;
        assert_eq!(got, a1);
        assert!(t0.elapsed() >= Duration::from_millis(190));
        // a probe from another IP is not the S end's
        let other: IpAddr = "127.0.0.9".parse().unwrap();
        let got = learn_peer(&t, other, a1, Duration::from_millis(100)).await;
        assert_eq!(got, a1);
    }

    #[tokio::test]
    async fn hints_reach_their_session_only() {
        let routes = &HINT_ROUTES;
        let tid = 0x7a11_0000_0000_0001u64;
        let cand = |tid: u64, round: u8, port: u16, window: u8| {
            wire::Hint {
                tid: tid.to_be_bytes(),
                round,
                port,
                window,
            }
            .to_candidate()
        };
        assert!(!routes.route(&cand(tid, 1, 5000, 16)), "no session yet");
        let (mut rx, guard) = routes.register(tid);
        assert!(routes.route(&cand(tid, 1, 5000, 16)));
        assert!(routes.route(&cand(tid, 2, 5100, 32)));
        assert!(!routes.route(&cand(tid ^ 0xff00, 1, 5000, 16)), "another session's");
        assert!(!routes.route("sym1 nonsense"), "not a hint");
        assert!(!routes.route(&format!("sym1 {tid:016x} 1 5000")), "no window");
        assert_eq!(
            rx.recv().await,
            Some(Hint {
                port: 5000,
                round: 1,
                window: 16
            })
        );
        // the window is the hint's own
        assert_eq!(
            rx.recv().await,
            Some(Hint {
                port: 5100,
                round: 2,
                window: 32
            })
        );
        drop(guard);
        assert!(
            !routes.route(&cand(tid, 3, 5200, 16)),
            "route is gone with its guard"
        );
    }

    #[tokio::test]
    async fn hint_queue_is_bounded() {
        let tid = 0x7a11_0000_0000_0002u64;
        let (_rx, _guard) = HINT_ROUTES.register(tid);
        let sent = (0..20)
            .filter(|i| {
                HINT_ROUTES.route(
                    &wire::Hint {
                        tid: tid.to_be_bytes(),
                        round: 1 + (i % 4) as u8,
                        port: 6000 + *i as u16,
                        window: 16,
                    }
                    .to_candidate(),
                )
            })
            .count();
        assert_eq!(sent, HINT_QUEUE);
    }

    fn hole(tid: u8) -> SymHole {
        SymHole { version: 1, class: wire::CLASS_EASY_INC, window: 16, sockets: 3, tid: [tid; 8], port: None }
    }

    fn never_stun() -> StunQuery {
        Arc::new(|_, _| Box::pin(std::future::pending()))
    }

    #[tokio::test]
    async fn a_stun_that_never_answers_fails_the_cone_target_fast() {
        let started = std::time::Instant::now();
        let env = TargetEnv {
            stun: Some(never_stun()),
            stun_budget: Duration::from_millis(150),
            ..Default::default()
        };
        let r = serve(
            &hole(0x31),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            env,
            Outgoing::with(|| std::future::pending::<ResultType<Stream>>(), false, false, false),
            |_| RendezvousMessage::new(),
        )
        .await;
        assert!(r.is_err());
        assert!(started.elapsed() < Duration::from_millis(1000), "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn the_whole_cone_session_is_bounded_even_when_the_answers_connection_hangs() {
        let started = std::time::Instant::now();
        let hole = hole(0x32);
        let env = TargetEnv {
            stun: Some(Arc::new(|_, _| {
                Box::pin(async { Ok(SocketAddr::from(([203, 0, 113, 5], 40000))) })
            })),
            session: Duration::from_millis(300),
            ..Default::default()
        };
        // the answer's connection never comes up: the session ends all the same
        let r = serve(
            &hole,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            env,
            Outgoing::with(|| std::future::pending::<ResultType<Stream>>(), false, false, false),
            |_| RendezvousMessage::new(),
        )
        .await;
        assert!(r.is_err());
        assert!(started.elapsed() < Duration::from_millis(1000), "{:?}", started.elapsed());
        // the session's route went with it, so its place is free for the next
        let cand = wire::Hint { tid: hole.tid, round: 1, port: 5000, window: 16 }.to_candidate();
        assert!(!HINT_ROUTES.route(&cand));
    }

    #[tokio::test]
    async fn the_symmetric_target_is_bounded_by_its_session() {
        let started = std::time::Instant::now();
        let env = SEnv {
            stun: Some(never_stun()),
            session: Duration::from_millis(400),
            ..Default::default()
        };
        let r = serve_s(
            &hole(0x33),
            SocketAddr::from(([127, 0, 0, 1], 9)),
            NatClass::EasyInc,
            false,
            env,
            Bytes::new(),
            |port| PunchHoleSent { id: port.to_string(), ..Default::default() },
            Outgoing::with(|| async { Err(anyhow!("no server")) }, false, false, true),
        )
        .await;
        assert!(r.is_err());
        assert!(started.elapsed() < Duration::from_millis(1500), "{:?}", started.elapsed());
    }
}
