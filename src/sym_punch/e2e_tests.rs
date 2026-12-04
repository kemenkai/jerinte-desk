//! The controller's leg and the target's handler against each other through a stand-in for the
//! server, on loopback, with a sequential-port NAT simulated by the STUN hooks.
//!
//! Loopback has no NAT, so the cone target's mapping the controller is told is a silent socket's:
//! the controller's probes to it vanish, as a cone NAT's do until the target has sent to them, and
//! only the target's spray, from its real socket and at the port the hint predicts, reaches the
//! controller. The stand-in does what hbbs does with a symmetric punch: it rebuilds the request's
//! field for the target, vouches for the IP in the answer, and routes the hints by the
//! negotiation's connection. The secure handshake of a connection is not part of it (it needs an
//! identity on both sides); the test ends with data over the KCP session both ends accepted.
//!
//! The reverse case (a cone controller, an easy symmetric target) is the same the other way
//! around: the controller's spray socket has a silent socket's mapping, the target's STUN is the
//! sequential one, and the target's hints come back to the controller on its request's
//! connection, quoting the address of the forward.

use super::{
    classify::NatClass,
    leg::{self, ConeParams, LegParams},
    plan::detail,
    registered::Outgoing,
    s_side::{StunQuery, SymPunchConfig},
    target::{self, SEnv, TargetEnv, HINT_ROUTES},
    wire::{self, SymAnswer, SymHole, SymRequest},
};
use hbb_common::{
    bytes::Bytes,
    protobuf::{Message, UnknownValueRef},
    rendezvous_proto::{
        rendezvous_message, NatType, PunchHole, PunchHoleRequest, PunchHoleResponse,
        RendezvousMessage,
    },
    tcp::FramedStream,
    tokio::{
        self,
        net::{TcpListener, UdpSocket},
        sync::mpsc,
    },
    AddrMangle, Stream,
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

/// What the stand-in does with the target's answer.
#[derive(Clone, Copy, PartialEq)]
enum Answer {
    /// As hbbs: its own observed IP, the declared port.
    Vouch,
    /// Without the field (a server that dropped it).
    Strip,
    /// With the target's class as a symmetric one.
    Symmetric,
    /// With the target's class as a cone one.
    Cone,
    /// As hbbs, but a moment late: the target's hints overtake it.
    Late,
    /// As `Vouch`, but a relay answer comes first (the target's classic handling).
    RelayFirst,
}

#[derive(Default)]
struct State {
    requester: Option<mpsc::UnboundedSender<RendezvousMessage>>,
    proof: Option<Bytes>,
    hints_seen: usize,
    hints_routed: usize,
    /// The target's hints that came with the forward's address, and those the stand-in routed.
    target_hints_seen: usize,
    target_hints_routed: usize,
    /// The candidates of the target's hints as the stand-in forwarded them.
    target_hint_texts: Vec<String>,
    direct_only_seen: bool,
    /// A connection that held a registration was closed by the stand-in, as an older hbbs does
    /// after a `PunchHoleSent` on it.
    registration_dropped: bool,
    /// Connections the stand-in closed after a `PunchHoleSent` on them.
    answer_connections_closed: usize,
}

struct FakeHbbs {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    holes: mpsc::UnboundedReceiver<PunchHole>,
}

fn field(fields: &hbb_common::protobuf::UnknownFields, number: u32) -> Option<Vec<u8>> {
    match fields.get(number) {
        Some(UnknownValueRef::LengthDelimited(b)) => Some(b.to_vec()),
        _ => None,
    }
}

async fn fake_hbbs(answer: Answer) -> FakeHbbs {
    fake_hbbs_ver(answer, true).await
}

/// The stand-in server. `ver2` is the newer hbbs: its `PunchHole` field is version 2, and it keeps
/// a connection open after a `PunchHoleSent` when that connection holds a registration or the
/// answer is a valid symmetric one. The older one (`ver2` false) closes the connection after any
/// `PunchHoleSent`, as hbbs's one-shot answer connections always were.
async fn fake_hbbs_ver(answer: Answer, ver2: bool) -> FakeHbbs {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Mutex::new(State::default()));
    let (holes_tx, holes) = mpsc::unbounded_channel();
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let Ok((tcp, from)) = listener.accept().await else {
                return;
            };
            let conn = Stream::Tcp(FramedStream::from(tcp, from));
            tokio::spawn(serve_conn(
                conn,
                from,
                Arc::clone(&shared),
                holes_tx.clone(),
                answer,
                ver2,
            ));
        }
    });
    FakeHbbs { addr, state, holes }
}

async fn serve_conn(
    mut conn: Stream,
    from: SocketAddr,
    state: Arc<Mutex<State>>,
    holes: mpsc::UnboundedSender<PunchHole>,
    answer: Answer,
    ver2: bool,
) {
    // whether this connection is the device's registration
    let mut registered = false;
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<RendezvousMessage>();
    loop {
        tokio::select! {
            incoming = conn.next() => {
                let Some(Ok(bytes)) = incoming else { return };
                let Ok(msg) = Message::parse_from_bytes(&bytes) else { return };
                let msg: RendezvousMessage = msg;
                match msg.union {
                    Some(rendezvous_message::Union::PunchHoleRequest(req)) => {
                        let Some(req_field) = field(req.unknown_fields(), crate::PUNCH_SYM)
                            .and_then(|b| SymRequest::parse(&b))
                        else {
                            return;
                        };
                        // the exit IP it declares is the one seen
                        assert_eq!(std::net::IpAddr::V4(req_field.ip), from.ip());
                        let socket_addr: Bytes = AddrMangle::encode(from).into();
                        let mut ph = PunchHole { socket_addr: socket_addr.clone(), ..Default::default() };
                        let rebuilt = SymHole {
                            version: if ver2 { wire::HOLE_VERSION_KEEP_OPEN } else { wire::VERSION },
                            class: req_field.class,
                            window: req_field.window,
                            sockets: req_field.sockets,
                            tid: req_field.tid,
                            port: req_field.port,
                        };
                        ph.mut_unknown_fields().add_length_delimited(crate::PUNCH_SYM, rebuilt.encode());
                        let mut s = state.lock().unwrap();
                        s.direct_only_seen =
                            req.unknown_fields().get(crate::PUNCH_HOLE_REQUEST_DIRECT_ONLY).is_some();
                        s.requester = Some(out_tx.clone());
                        s.proof = Some(socket_addr);
                        drop(s);
                        if answer == Answer::RelayFirst {
                            let mut relay = RendezvousMessage::new();
                            relay.set_relay_response(Default::default());
                            let _ = out_tx.send(relay);
                        }
                        let _ = holes.send(ph);
                    }
                    Some(rendezvous_message::Union::PunchHoleSent(sent)) => 'answer: {
                        // the read loop of an older hbbs ends after any answer, closing the
                        // connection; a newer one keeps a registration, and a valid answer's
                        let valid = Some(&sent.socket_addr) == state.lock().unwrap().proof.as_ref()
                            && SymAnswer::from_sent(&sent).is_some();
                        let keep = ver2 && (registered || valid);
                        if !keep {
                            let mut s = state.lock().unwrap();
                            s.answer_connections_closed += 1;
                            s.registration_dropped |= registered;
                            drop(s);
                        }
                        let (requester, proof) = {
                            let s = state.lock().unwrap();
                            (s.requester.clone(), s.proof.clone())
                        };
                        // only an answer that quotes the request's address is believed
                        if Some(&sent.socket_addr) != proof.as_ref() {
                            if !keep {
                                return;
                            }
                            break 'answer;
                        }
                        let Some(declared) = SymAnswer::from_sent(&sent) else {
                            if !keep {
                                return;
                            }
                            break 'answer;
                        };
                        // and one that declares the IP it comes from
                        assert_eq!(std::net::IpAddr::V4(declared.ip), from.ip());
                        let mut resp = PunchHoleResponse {
                            socket_addr: AddrMangle::encode(from).into(),
                            ..Default::default()
                        };
                        resp.set_nat_type(NatType::ASYMMETRIC);
                        let class = match answer {
                            Answer::Symmetric => wire::CLASS_EASY_INC,
                            Answer::Cone => wire::CLASS_CONE,
                            _ => declared.class,
                        };
                        if answer != Answer::Strip {
                            let observed = SymAnswer { class, ip: declared.ip, port: declared.port };
                            resp.mut_unknown_fields()
                                .add_length_delimited(crate::PUNCH_SYM, observed.encode());
                        }
                        let mut out = RendezvousMessage::new();
                        out.set_punch_hole_response(resp);
                        if let Some(requester) = requester {
                            if answer == Answer::Late {
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_millis(300)).await;
                                    let _ = requester.send(out);
                                });
                            } else {
                                let _ = requester.send(out);
                            }
                        }
                        if !keep {
                            return;
                        }
                    }
                    Some(rendezvous_message::Union::RegisterPeer(_)) => registered = true,
                    Some(rendezvous_message::Union::IceCandidate(ice)) if ice.id.is_empty() => {
                        // the target's hint: it names no device, it quotes the forward's address
                        assert_eq!(ice.session_key, wire::HINT_SESSION_KEY);
                        let (requester, proof) = {
                            let mut s = state.lock().unwrap();
                            s.target_hints_seen += 1;
                            (s.requester.clone(), s.proof.clone())
                        };
                        if Some(&ice.socket_addr) != proof.as_ref() {
                            continue;
                        }
                        // only the candidate and its session key go on
                        let out_candidate = ice.candidate.clone();
                        let mut out = RendezvousMessage::new();
                        out.set_ice_candidate(hbb_common::rendezvous_proto::IceCandidate {
                            session_key: ice.session_key,
                            candidate: ice.candidate,
                            ..Default::default()
                        });
                        if let Some(requester) = requester {
                            let mut s = state.lock().unwrap();
                            s.target_hints_routed += 1;
                            s.target_hint_texts.push(out_candidate.clone());
                            let _ = requester.send(out);
                        }
                    }
                    Some(rendezvous_message::Union::IceCandidate(ice)) => {
                        // the requester's hint: it names the device, never an address
                        assert_eq!(ice.session_key, wire::HINT_SESSION_KEY);
                        assert!(!ice.id.is_empty() && ice.socket_addr.is_empty());
                        let mut s = state.lock().unwrap();
                        s.hints_seen += 1;
                        // at most 8 per direction, and only the candidate goes on
                        // (the target's registration is where hints are delivered: gone once it is dropped)
                        if s.hints_seen <= 8 && !s.registration_dropped && HINT_ROUTES.route(&ice.candidate) {
                            s.hints_routed += 1;
                        }
                    }
                    _ => {}
                }
            }
            out = out_rx.recv() => {
                let Some(out) = out else { return };
                if conn.send(&out).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// STUN stand-in for a sequential NAT: the answer is the STUN socket's port + 1, except for the
/// calls listed (1-based), which get a port far away.
fn sequential_stun(wrong_calls: &'static [usize]) -> StunQuery {
    let calls = Arc::new(AtomicUsize::new(0));
    Arc::new(move |socket, _| {
        let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            let port = if wrong_calls.contains(&call) {
                1000
            } else {
                socket.local_addr()?.port() + 1
            };
            Ok(SocketAddr::from(([127, 0, 0, 1], port)))
        })
    })
}

/// `sequential_stun` whose first answer takes `delay`: a slow STUN server.
fn slow_first_stun(delay: Duration) -> StunQuery {
    let inner = sequential_stun(&[]);
    let calls = Arc::new(AtomicUsize::new(0));
    Arc::new(move |socket, servers| {
        let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
        let fut = inner(socket, servers);
        Box::pin(async move {
            if first {
                tokio::time::sleep(delay).await;
            }
            fut.await
        })
    })
}

fn cfg() -> SymPunchConfig {
    SymPunchConfig {
        round_timeout: Duration::from_millis(400),
        deadline: Duration::from_millis(2400),
        ..Default::default()
    }
}

/// When each target-side answer connection was begun (the tests run one at a time on it).
static CONNECT_STARTED: Mutex<Vec<std::time::Instant>> = Mutex::new(Vec::new());

struct Run {
    leg: hbb_common::ResultType<leg::LegHit>,
    served: hbb_common::ResultType<target::Served>,
    state: Arc<Mutex<State>>,
    /// The mapping the target declared (the silent socket's).
    declared: SocketAddr,
}

/// One controller leg and one target session against the stand-in.
async fn run(answer: Answer, s_wrong_stun: &'static [usize]) -> Run {
    run_timed(
        answer,
        sequential_stun(s_wrong_stun),
        false,
        Duration::ZERO,
        Duration::from_millis(5000),
        Duration::from_millis(2400),
    )
    .await
}

async fn dial_hbbs(addr: SocketAddr) -> hbb_common::ResultType<Stream> {
    CONNECT_STARTED.lock().unwrap().push(std::time::Instant::now());
    Ok(Stream::Tcp(FramedStream::new(addr, None, 3000).await?))
}

/// `run` with the target's STUN taking `target_stun`, the leg's whole budget `overall` and the
/// target's session `session`.
async fn run_timed(
    answer: Answer,
    s_stun: StunQuery,
    near: bool,
    target_stun: Duration,
    overall: Duration,
    session: Duration,
) -> Run {
    run_timed_v(answer, s_stun, near, target_stun, overall, session, true).await
}

/// `run_timed` against the newer (`ver2`) or the older hbbs.
async fn run_timed_v(
    answer: Answer,
    s_stun: StunQuery,
    near: bool,
    target_stun: Duration,
    overall: Duration,
    session: Duration,
    ver2: bool,
) -> Run {
    let mut hbbs = fake_hbbs_ver(answer, ver2).await;
    let hbbs_addr = hbbs.addr;
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let declared = silent.local_addr().unwrap();

    // the target: waits for the forwarded request, answers, sprays
    let target_task = tokio::spawn(async move {
        let ph = hbbs.holes.recv().await.expect("a forwarded request");
        let hole = SymHole::from_punch_hole(&ph).expect("the rebuilt field");
        let controller = AddrMangle::decode(&ph.socket_addr).ip();
        let env = TargetEnv {
            stun: Some(Arc::new(move |_, _| {
                Box::pin(async move {
                    tokio::time::sleep(target_stun).await;
                    Ok(declared)
                })
            })),
            session,
            stun_budget: Duration::from_secs(3),
            ..Default::default()
        };
        let keeps_open = hole.version >= wire::HOLE_VERSION_KEEP_OPEN;
        let out = Outgoing::with(move || dial_hbbs(hbbs_addr), false, keeps_open, false);
        let served = target::serve(&hole, controller, env, out, |answer| {
            let sent = crate::rendezvous_mediator::sym_answer_sent(
                &ph,
                String::new(),
                NatType::ASYMMETRIC,
                &answer,
            );
            let mut msg = RendezvousMessage::new();
            msg.set_punch_hole_sent(sent);
            msg
        })
        .await;
        (served, hbbs.state)
    });

    let conn = Stream::Tcp(FramedStream::new(hbbs_addr, None, 3000).await.unwrap());
    let request = SymRequest::new(
        NatClass::EasyInc,
        16,
        3,
        Ipv4Addr::LOCALHOST,
        wire::new_tid(),
        None,
    )
    .unwrap();
    let mut punch = PunchHoleRequest {
        id: "target".to_owned(),
        ..Default::default()
    };
    leg::mark_request(&mut punch, &request);
    let mut msg = RendezvousMessage::new();
    msg.set_punch_hole_request(punch);
    let leg_result = leg::run(
        conn,
        msg,
        LegParams {
            peer_id: "target".to_owned(),
            request,
            class: NatClass::EasyInc,
            cfg: cfg(),
            overall,
            servers: Vec::new(),
            stun: Some(s_stun),
            near,
            progress: None,
        },
    )
    .await;
    let (served, state) = target_task.await.unwrap();
    drop(silent);
    Run {
        leg: leg_result,
        served,
        state,
        declared,
    }
}

/// The KCP session over what both ends hit on (the controller's socket and its peer, the
/// target's), and a message each way.
async fn kcp_both_ways(
    ctl_socket: Arc<UdpSocket>,
    ctl_peer: SocketAddr,
    tgt_socket: Arc<UdpSocket>,
    tgt_peer: SocketAddr,
) {
    let ctl = async {
        ctl_socket.connect(ctl_peer).await.unwrap();
        crate::client::udp_nat_connect(ctl_socket.clone(), "UDP", 3000).await
    };
    let tgt = target::accept_kcp(tgt_socket, tgt_peer, Duration::from_millis(3000));
    let (ctl, tgt) = tokio::join!(ctl, tgt);
    // the sessions end with their KcpStream handles: keep them for the exchange
    let (ctl, kcp_ctl, typ) = ctl.expect("the controller's KCP connect");
    let (kcp_tgt, tgt) = tgt.expect("the target's KCP accept");
    let (mut ctl, mut tgt) = (ctl, tgt);
    assert_eq!(typ, "UDP");
    ctl.send_raw(b"from the controller".to_vec()).await.unwrap();
    let got = tgt.next_timeout(2000).await.expect("data").expect("read");
    assert_eq!(&got[..], b"from the controller");
    tgt.send_raw(b"from the target".to_vec()).await.unwrap();
    let got = ctl.next_timeout(2000).await.expect("data").expect("read");
    assert_eq!(&got[..], b"from the target");
    drop((kcp_ctl, kcp_tgt));
}

#[tokio::test]
async fn controller_and_target_meet_in_round_one_and_speak_kcp() {
    let r = run(Answer::Vouch, &[]).await;
    let hit = r.leg.expect("the leg hits");
    let served = r.served.expect("the target is hit");
    {
        let s = r.state.lock().unwrap();
        assert!(
            s.direct_only_seen,
            "the request is a direct-only one as well"
        );
        // the hint, its repeat if the leg lived to send it, and a second round's when the first
        // hint's port opened a 64-port block (the next round then starts at once)
        assert!((1..=4).contains(&s.hints_seen), "{} hints", s.hints_seen);
        assert_eq!(s.hints_routed, s.hints_seen);
    }
    assert_eq!(hit.round, 1);
    // the target's mapping as told to the controller is the one declared, the IP vouched for
    let answer = SymAnswer::from_response(&hit.response).expect("the answer's field");
    assert_eq!(
        (answer.class, SocketAddr::new(answer.ip.into(), answer.port)),
        (wire::CLASS_CONE, r.declared)
    );
    // what won is the target's real socket, not its (silent) mapping
    assert_eq!(hit.peer.port(), served.socket.local_addr().unwrap().port());
    assert_ne!(hit.peer, r.declared);
    assert_eq!(served.peer.port(), hit.socket.local_addr().unwrap().port());
    assert!(
        (1..=2).contains(&served.outcome.hints_accepted),
        "a repeat is dropped as a repeat"
    );
    kcp_both_ways(hit.socket, hit.peer, served.socket, served.peer).await;
}

#[tokio::test]
async fn a_wrong_first_hint_costs_a_round_and_the_second_wins() {
    let r = run(Answer::Vouch, &[1]).await;
    let hit = r.leg.expect("the leg hits");
    let served = r.served.expect("the target is hit");
    // a third round when the second hint's port opened a 64-port block
    assert!((2..=3).contains(&hit.round), "round {}", hit.round);
    assert!((2..=3).contains(&served.outcome.hints_accepted));
    assert!(r.state.lock().unwrap().hints_routed >= 2);
    kcp_both_ways(hit.socket, hit.peer, served.socket, served.peer).await;
}

#[tokio::test]
async fn hints_that_never_land_end_the_leg_with_the_round_it_reached() {
    let r = run(Answer::Vouch, &[1, 2, 3]).await;
    let err = r.leg.err().expect("no hit");
    assert_eq!(err.to_string(), detail::miss(3).unwrap());
    assert_eq!(
        leg::fail_kind(&err),
        crate::sym_punch::plan::FailKind::Other
    );
    assert!(r.served.is_err(), "the target ends without a hit as well");
    // at most 8 hints a direction are carried: 3 rounds, each sent twice, is within
    assert!(r.state.lock().unwrap().hints_seen <= 8);
}

#[tokio::test]
async fn an_answer_without_the_field_is_an_old_target() {
    let r = run(Answer::Strip, &[]).await;
    let err = r.leg.err().expect("no leg");
    assert_eq!(err.to_string(), detail::PEER_OLD);
    assert_eq!(
        leg::fail_kind(&err),
        crate::sym_punch::plan::FailKind::PeerOld
    );
}

#[tokio::test]
async fn a_symmetric_target_is_not_punched() {
    let r = run(Answer::Symmetric, &[]).await;
    let err = r.leg.err().expect("no leg");
    assert_eq!(err.to_string(), detail::PEER_NOT_CONE);
    assert_eq!(
        leg::fail_kind(&err),
        crate::sym_punch::plan::FailKind::PeerNotCone
    );
}

// ----------------------------------------------------------------------- the reverse case

struct RunReverse {
    leg: hbb_common::ResultType<leg::LegHit>,
    served: hbb_common::ResultType<target::SServed>,
    state: Arc<Mutex<State>>,
    /// The mapping the controller declared (the silent socket's).
    declared: SocketAddr,
}

/// One cone controller and one easy symmetric target against the stand-in. `s_wrong_stun` are
/// the target's STUN calls (1-based) that answer a wrong port.
async fn run_reverse(answer: Answer, s_wrong_stun: &'static [usize]) -> RunReverse {
    run_reverse_with(answer, sequential_stun(s_wrong_stun), false).await
}

async fn run_reverse_with(answer: Answer, s_stun: StunQuery, near: bool) -> RunReverse {
    run_reverse_v(answer, s_stun, near, true).await
}

async fn run_reverse_v(answer: Answer, s_stun: StunQuery, near: bool, ver2: bool) -> RunReverse {
    let mut hbbs = fake_hbbs_ver(answer, ver2).await;
    let hbbs_addr = hbbs.addr;
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let declared = silent.local_addr().unwrap();

    // the target: waits for the forwarded request, probes the port it declares, answers and hints
    let target_task = tokio::spawn(async move {
        let ph = hbbs.holes.recv().await.expect("a forwarded request");
        let hole = SymHole::from_punch_hole(&ph).expect("the rebuilt field");
        assert_eq!(hole.class, wire::CLASS_CONE);
        let ip = AddrMangle::decode(&ph.socket_addr).ip();
        let controller = SocketAddr::new(ip, hole.port.expect("the port the controller declared"));
        let quote = ph.socket_addr.clone();
        let env = SEnv {
            stun: Some(s_stun),
            config: cfg(),
            ..Default::default()
        };
        let served = target::serve_s(
            &hole,
            controller,
            NatClass::EasyInc,
            near,
            env,
            quote,
            move |port| {
                let answer = SymAnswer {
                    class: wire::CLASS_EASY_INC,
                    ip: Ipv4Addr::LOCALHOST,
                    port,
                };
                crate::rendezvous_mediator::sym_answer_sent(
                    &ph,
                    String::new(),
                    NatType::ASYMMETRIC,
                    &answer,
                )
            },
            // hints too: an older server has closed the answer's connection by then
            Outgoing::with(
                move || dial_hbbs(hbbs_addr),
                false,
                hole.version >= wire::HOLE_VERSION_KEEP_OPEN,
                true,
            ),
        )
        .await;
        (served, hbbs.state)
    });

    // the controller: a spray socket whose mapping is the silent one
    let mapping: StunQuery = Arc::new(move |_, _| Box::pin(async move { Ok(declared) }));
    let (spray, mapped) = leg::bind_spray(Vec::new(), Some(mapping)).await.unwrap();
    assert_eq!(SocketAddr::V4(mapped), declared);
    let conn = Stream::Tcp(FramedStream::new(hbbs_addr, None, 3000).await.unwrap());
    let request = SymRequest::new(
        NatClass::Cone,
        16,
        3,
        Ipv4Addr::LOCALHOST,
        wire::new_tid(),
        Some(mapped.port()),
    )
    .unwrap();
    let mut punch = PunchHoleRequest {
        id: "target".to_owned(),
        ..Default::default()
    };
    leg::mark_request(&mut punch, &request);
    let mut msg = RendezvousMessage::new();
    msg.set_punch_hole_request(punch);
    let leg_result = leg::run_cone(
        conn,
        msg,
        ConeParams {
            peer_id: "target".to_owned(),
            request,
            socket: spray,
            deadline: Duration::from_millis(2400),
            public_only: false,
            progress: None,
        },
    )
    .await;
    let (served, state) = target_task.await.unwrap();
    drop(silent);
    RunReverse {
        leg: leg_result,
        served,
        state,
        declared,
    }
}

#[tokio::test]
async fn a_cone_controller_and_a_symmetric_target_meet_in_round_one_and_speak_kcp() {
    let r = run_reverse(Answer::Vouch, &[]).await;
    let hit = r.leg.expect("the leg hits");
    let served = r.served.expect("the target is hit");
    {
        let s = r.state.lock().unwrap();
        assert!(
            s.direct_only_seen,
            "the request is a direct-only one as well"
        );
        // a hint per round published, a second round's when the first hint's port opened a
        // 64-port block (the next round then starts at once); the request's own hints: none
        assert!(
            (1..=3).contains(&s.target_hints_seen),
            "{} hints",
            s.target_hints_seen
        );
        assert_eq!(s.target_hints_routed, s.target_hints_seen);
        assert_eq!(s.hints_seen, 0, "the controller has no hint to give");
    }
    assert!(served.round <= 2);
    assert!((1..=2).contains(&hit.round));
    // the answer says what the target is, with the IP vouched for; its port is the first hint's
    let answer = SymAnswer::from_response(&hit.response).expect("the answer's field");
    assert_eq!(answer.class, wire::CLASS_EASY_INC);
    assert_eq!(std::net::IpAddr::V4(answer.ip), hit.peer.ip());
    // what won is the controller's real spray socket, not its (silent) mapping
    assert_eq!(served.peer.port(), hit.socket.local_addr().unwrap().port());
    assert_ne!(served.peer, r.declared);
    // and the target's own socket, one of the round's, answered it
    assert_eq!(hit.peer.port(), served.socket.local_addr().unwrap().port());
    kcp_both_ways(hit.socket, hit.peer, served.socket, served.peer).await;
}

#[tokio::test]
async fn a_wrong_first_hint_costs_the_cone_controller_a_round_and_the_second_wins() {
    let r = run_reverse(Answer::Vouch, &[1]).await;
    let hit = r.leg.expect("the leg hits");
    let served = r.served.expect("the target is hit");
    // a third round when the second hint's port opened a 64-port block
    assert!((2..=3).contains(&hit.round), "round {}", hit.round);
    assert!((2..=3).contains(&served.round), "round {}", served.round);
    assert!(r.state.lock().unwrap().target_hints_routed >= 2);
    kcp_both_ways(hit.socket, hit.peer, served.socket, served.peer).await;
}

#[tokio::test]
async fn hints_that_overtake_a_late_answer_are_kept() {
    let r = run_reverse(Answer::Late, &[]).await;
    let hit = r.leg.expect("the leg hits");
    let served = r.served.expect("the target is hit");
    kcp_both_ways(hit.socket, hit.peer, served.socket, served.peer).await;
}

#[tokio::test]
async fn hints_that_never_land_end_the_cone_leg_with_the_round_it_reached() {
    let r = run_reverse(Answer::Vouch, &[1, 2, 3]).await;
    let err = r.leg.err().expect("no hit");
    assert_eq!(err.to_string(), detail::miss(3).unwrap());
    assert_eq!(
        leg::fail_kind(&err),
        crate::sym_punch::plan::FailKind::Other
    );
    assert!(r.served.is_err(), "the target ends without a hit as well");
    // at most 8 hints a direction are carried
    assert!(r.state.lock().unwrap().target_hints_seen <= 8);
}

#[tokio::test]
async fn a_relay_answer_before_the_sym_answer_does_not_end_either_leg() {
    let r = run(Answer::RelayFirst, &[]).await;
    r.leg.expect("the leg waits on and hits");
    r.served.expect("the target is hit");
    let r = run_reverse(Answer::RelayFirst, &[]).await;
    r.leg.expect("the cone leg waits on and hits");
    r.served.expect("the target is hit");
}

/// A server that answers every request with a relay and nothing else.
async fn relay_only_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, from)) = listener.accept().await {
            tokio::spawn(async move {
                let mut conn = Stream::Tcp(FramedStream::from(tcp, from));
                while let Some(Ok(_)) = conn.next().await {
                    let mut relay = RendezvousMessage::new();
                    relay.set_relay_response(Default::default());
                    let _ = conn.send(&relay).await;
                }
            });
        }
    });
    addr
}

#[tokio::test]
async fn a_relay_answer_alone_is_a_transient_failure_not_an_old_peer() {
    use crate::sym_punch::plan::FailKind;
    let addr = relay_only_server().await;
    let request_for = |class, port| {
        let request =
            SymRequest::new(class, 16, 3, Ipv4Addr::LOCALHOST, wire::new_tid(), port).unwrap();
        let mut punch = PunchHoleRequest { id: "target".to_owned(), ..Default::default() };
        leg::mark_request(&mut punch, &request);
        let mut msg = RendezvousMessage::new();
        msg.set_punch_hole_request(punch);
        (request, msg)
    };
    let conn = Stream::Tcp(FramedStream::new(addr, None, 3000).await.unwrap());
    let (request, msg) = request_for(NatClass::EasyInc, None);
    let err = leg::run(
        conn,
        msg,
        LegParams {
            peer_id: "target".to_owned(),
            request,
            class: NatClass::EasyInc,
            cfg: cfg(),
            overall: Duration::from_millis(500),
            servers: Vec::new(),
            stun: Some(sequential_stun(&[])),
            near: false,
            progress: None,
        },
    )
    .await
    .err()
    .expect("no answer");
    assert_eq!(err.to_string(), detail::RELAY_ONLY);
    assert_eq!(leg::fail_kind(&err), FailKind::Other);

    let mapping: StunQuery =
        Arc::new(|_, _| Box::pin(async { Ok(SocketAddr::from(([127, 0, 0, 1], 40000))) }));
    let (spray, mapped) = leg::bind_spray(Vec::new(), Some(mapping)).await.unwrap();
    let conn = Stream::Tcp(FramedStream::new(addr, None, 3000).await.unwrap());
    let (request, msg) = request_for(NatClass::Cone, Some(mapped.port()));
    let err = leg::run_cone(
        conn,
        msg,
        ConeParams {
            peer_id: "target".to_owned(),
            request,
            socket: spray,
            deadline: Duration::from_millis(500),
            public_only: false,
            progress: None,
        },
    )
    .await
    .err()
    .expect("no answer");
    assert_eq!(err.to_string(), detail::RELAY_ONLY);
    assert_eq!(leg::fail_kind(&err), FailKind::Other);
}

#[tokio::test]
async fn a_cone_target_is_left_to_the_classic_legs() {
    let r = run_reverse(Answer::Cone, &[]).await;
    let err = r.leg.err().expect("no leg");
    assert_eq!(err.to_string(), detail::PEER_NOT_SYM);
    assert_eq!(
        leg::fail_kind(&err),
        crate::sym_punch::plan::FailKind::PeerNotSym
    );
}

#[tokio::test]
async fn a_cone_controllers_answer_without_the_field_is_an_old_target() {
    let r = run_reverse(Answer::Strip, &[]).await;
    let err = r.leg.err().expect("no leg");
    assert_eq!(err.to_string(), detail::PEER_OLD);
    assert_eq!(
        leg::fail_kind(&err),
        crate::sym_punch::plan::FailKind::PeerOld
    );
}

#[tokio::test]
async fn a_slow_stun_round_makes_the_cone_controller_spray_32_ports() {
    use crate::sym_punch::t_side::plan_hint;
    let r = run_reverse_with(Answer::Vouch, slow_first_stun(Duration::from_millis(380)), false).await;
    let hit = r.leg.expect("the leg hits");
    let served = r.served.expect("the target is hit");
    let texts = r.state.lock().unwrap().target_hint_texts.clone();
    let first = wire::Hint::parse(texts.first().expect("a hint was forwarded")).unwrap();
    assert_eq!(first.round, 1);
    assert_eq!(first.window, 32, "the S side's widened window is on the wire: {texts:?}");
    // what the controller's T engine sprays for that hint, with the leg's own conversion
    let plan = plan_hint(NatClass::EasyInc, &leg::engine_hint(&first));
    let ports: std::collections::BTreeSet<u16> = plan.iter().map(|&(_, p)| p).collect();
    assert_eq!(ports.len(), 32);
    assert_eq!(plan.len(), 2 * 32);
    assert_eq!(ports.iter().next_back().copied(), Some(first.port - 1));
    kcp_both_ways(hit.socket, hit.peer, served.socket, served.peer).await;
}

#[tokio::test]
async fn the_punch_budget_is_counted_from_the_answer_not_from_the_start() {
    // The target's STUN takes 1.8 s (seen in the field with a far target): the answer comes
    // after that, and the rounds still have their full 2.4 s, which a budget counted from the
    // start (0.6 s left) could not give; round 1 wins, round 2 needs the second STUN.
    let r = run_timed(
        Answer::Vouch,
        sequential_stun(&[1]),
        false,
        Duration::from_millis(1800),
        Duration::from_millis(5000),
        Duration::from_millis(5500),
    )
    .await;
    let hit = r.leg.expect("the leg hits though the answer took 1.8 s");
    assert_eq!(hit.round, 2, "the first hint was wrong, the second round needed its time");
    r.served.expect("the target is hit");
}

#[tokio::test]
async fn an_answer_past_the_overall_limit_ends_the_leg() {
    let r = run_timed(
        Answer::Vouch,
        sequential_stun(&[]),
        false,
        Duration::from_millis(1500),
        Duration::from_millis(1000),
        Duration::from_millis(2000),
    )
    .await;
    let err = r.leg.err().expect("no answer in time");
    assert_eq!(err.to_string(), detail::DEADLINE);
}

#[tokio::test]
async fn an_answer_that_leaves_less_than_a_round_ends_the_leg_at_once() {
    // answers at ~1.0 s of a 1.1 s leg: 0.1 s is not a round
    let r = run_timed(
        Answer::Vouch,
        sequential_stun(&[]),
        false,
        Duration::from_millis(1000),
        Duration::from_millis(1100),
        Duration::from_millis(2000),
    )
    .await;
    let err = r.leg.err().expect("too late for a round");
    assert_eq!(err.to_string(), detail::DEADLINE);
}

/// STUN stand-in for an exit whose neighbouring mappings are a few ports apart in no one
/// direction: the STUN socket's mapping is `below` ports under the probing sockets'.
fn scattered_stun(below: u16) -> StunQuery {
    Arc::new(move |socket, _| {
        Box::pin(async move {
            Ok(SocketAddr::from(([127, 0, 0, 1], socket.local_addr()?.port() - below)))
        })
    })
}

#[tokio::test]
async fn a_near_exit_is_hit_by_a_hint_moved_up_and_missed_without_it() {
    // P is 3 below the last probing socket's port: a hint at P sprays P-16..P-1, which stops
    // short of it; moved up by half the window it covers both sides of P.
    let hit = run_timed(
        Answer::Vouch,
        scattered_stun(3),
        true,
        Duration::ZERO,
        Duration::from_millis(5000),
        Duration::from_millis(2400),
    )
    .await;
    hit.leg.expect("the near leg hits");
    hit.served.expect("the target is hit");
    // The miss without the move is checked on the plan, not by a second run: that run keeps
    // every round's sockets open, and the OS may hand an earlier round a port that a later,
    // wider round happens to spray.
    let sprayed = |port: u16| {
        let hint = super::t_side::Hint { port, round: 1, window: 16 };
        super::t_side::plan_hint(NatClass::EasyInc, &hint)
            .into_iter()
            .map(|(_, p)| p)
            .collect::<std::collections::HashSet<_>>()
    };
    let (p, socket) = (40_000u16, 40_003u16);
    assert!(!sprayed(p).contains(&socket), "the easy hint at P misses a socket 3 above it");
    assert!(
        sprayed(super::s_side::near_hint_port(p, 16)).contains(&socket),
        "moved up by half the window it is hit"
    );
}

#[tokio::test]
async fn the_target_opens_its_answer_connection_beside_its_stun_step() {
    CONNECT_STARTED.lock().unwrap().clear();
    let begun = std::time::Instant::now();
    // STUN takes 0.6 s; the connection must not wait for it
    let r = run_timed(
        Answer::Vouch,
        sequential_stun(&[]),
        false,
        Duration::from_millis(600),
        Duration::from_millis(5000),
        Duration::from_millis(5500),
    )
    .await;
    r.leg.expect("the leg hits");
    let started = CONNECT_STARTED.lock().unwrap().first().copied().expect("connected");
    assert!(
        started.duration_since(begun) < Duration::from_millis(400),
        "begun {:?} into a 0.6 s STUN step",
        started.duration_since(begun)
    );
}

#[tokio::test]
async fn a_near_exit_is_hit_in_the_reverse_direction_too() {
    let r = run_reverse_with(Answer::Vouch, scattered_stun(3), true).await;
    r.leg.expect("the cone controller is hit");
}

/// One leg against a target that has a registration stream (a stand-in for the registration
/// loop writes the queue on it, after registering as a device does). `old_behaviour` is the
/// target as it was before the server's version told it: the answer on the registration stream
/// whatever the server.
struct RegRun {
    leg: hbb_common::ResultType<leg::LegHit>,
    served: hbb_common::ResultType<target::Served>,
    state: Arc<Mutex<State>>,
    own_connections: usize,
}

async fn run_with_registration(ver2: bool, old_behaviour: bool) -> RegRun {
    let _turn = super::registered::TEST_LOCK.lock().await;
    let (tx, mut queue) = tokio::sync::mpsc::channel(super::registered::QUEUE);
    let registration = super::registered::install(tx);
    let mut hbbs = fake_hbbs_ver(Answer::Vouch, ver2).await;
    let hbbs_addr = hbbs.addr;
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let declared = silent.local_addr().unwrap();
    // the registration loop: the device's stream to the server, the queue written on it
    let loop_task = tokio::spawn(async move {
        let mut stream = Stream::Tcp(FramedStream::new(hbbs_addr, None, 3000).await.unwrap());
        let mut register = RendezvousMessage::new();
        register.set_register_peer(Default::default());
        stream.send(&register).await.unwrap();
        while let Some(msg) = queue.recv().await {
            if super::registered::forward_queued(&mut stream, msg).await.is_err() {
                return;
            }
        }
    });
    let own_connections = Arc::new(AtomicUsize::new(0));
    let counted = own_connections.clone();
    let state = hbbs.state.clone();
    let target_task = tokio::spawn(async move {
        let ph = hbbs.holes.recv().await.expect("a forwarded request");
        let hole = SymHole::from_punch_hole(&ph).expect("the rebuilt field");
        let controller = AddrMangle::decode(&ph.socket_addr).ip();
        let env = TargetEnv {
            stun: Some(Arc::new(move |_, _| Box::pin(async move { Ok(declared) }))),
            session: Duration::from_millis(2400),
            ..Default::default()
        };
        // what the mediator does with the field's version
        let keeps_open = old_behaviour || hole.version >= wire::HOLE_VERSION_KEEP_OPEN;
        let out = Outgoing::with(
            move || {
                counted.fetch_add(1, Ordering::SeqCst);
                dial_hbbs(hbbs_addr)
            },
            true,
            keeps_open,
            false,
        );
        target::serve(&hole, controller, env, out, |answer| {
            let sent = crate::rendezvous_mediator::sym_answer_sent(
                &ph,
                String::new(),
                NatType::ASYMMETRIC,
                &answer,
            );
            let mut msg = RendezvousMessage::new();
            msg.set_punch_hole_sent(sent);
            msg
        })
        .await
    });
    let conn = Stream::Tcp(FramedStream::new(hbbs_addr, None, 3000).await.unwrap());
    let request = SymRequest::new(NatClass::EasyInc, 16, 3, Ipv4Addr::LOCALHOST, wire::new_tid(), None)
        .unwrap();
    let mut punch = PunchHoleRequest { id: "target".to_owned(), ..Default::default() };
    leg::mark_request(&mut punch, &request);
    let mut msg = RendezvousMessage::new();
    msg.set_punch_hole_request(punch);
    let leg_result = leg::run(
        conn,
        msg,
        LegParams {
            peer_id: "target".to_owned(),
            request,
            class: NatClass::EasyInc,
            cfg: cfg(),
            overall: Duration::from_millis(5000),
            servers: Vec::new(),
            stun: Some(sequential_stun(&[])),
            near: false,
            progress: None,
        },
    )
    .await;
    let served = target_task.await.unwrap();
    let state_after = state;
    drop(registration);
    loop_task.abort();
    drop(silent);
    RegRun {
        leg: leg_result,
        served,
        state: state_after,
        own_connections: own_connections.load(Ordering::SeqCst),
    }
}

#[tokio::test]
async fn a_newer_server_takes_the_answer_on_the_registration_stream_and_keeps_it() {
    let r = run_with_registration(true, false).await;
    assert_eq!(r.leg.expect("the leg hits").round, 1);
    r.served.expect("the target is hit");
    assert_eq!(r.own_connections, 0, "no connection of the answer's own");
    assert!(!r.state.lock().unwrap().registration_dropped);
}

#[tokio::test]
async fn an_older_server_gets_the_answer_on_a_connection_and_keeps_the_registration() {
    // The older hbbs closes the connection any PunchHoleSent came on: the registration stream
    // must not carry it, whatever the stream is for.
    let r = run_with_registration(false, false).await;
    assert_eq!(r.leg.expect("the leg hits").round, 1);
    r.served.expect("the target is hit");
    assert_eq!(r.own_connections, 1, "the answer's own connection");
    let s = r.state.lock().unwrap();
    assert!(!s.registration_dropped, "the registration stream is left alone");
    assert_eq!(s.answer_connections_closed, 1, "the answer's connection is the one closed");
}

#[tokio::test]
async fn an_answer_on_the_registration_stream_of_an_older_server_drops_the_registration() {
    // what the target did before it knew the server's version (1ef716a78): the stand-in models
    // the server's rule, so this is the failure the field run showed
    let r = run_with_registration(false, true).await;
    assert!(r.state.lock().unwrap().registration_dropped);
    assert!(r.leg.is_err() || r.served.is_err(), "and the hints of the leg cannot be delivered");
}

#[tokio::test]
async fn the_symmetric_target_hints_on_a_connection_the_older_server_has_not_closed() {
    // S role against each server: the older one closes the answer's connection, so the hints
    // cannot follow on it
    for ver2 in [true, false] {
        let r = run_reverse_v(Answer::Vouch, sequential_stun(&[]), false, ver2).await;
        r.leg.unwrap_or_else(|e| panic!("ver2={ver2}: the cone controller is hit: {e}"));
        r.served.unwrap_or_else(|e| panic!("ver2={ver2}: the symmetric target is hit: {e}"));
    }
}

#[tokio::test]
async fn the_cone_target_works_against_both_servers() {
    for ver2 in [true, false] {
        let r = run_timed_v(
            Answer::Vouch,
            sequential_stun(&[]),
            false,
            Duration::ZERO,
            Duration::from_millis(5000),
            Duration::from_millis(2400),
            ver2,
        )
        .await;
        assert_eq!(r.leg.unwrap_or_else(|e| panic!("ver2={ver2}: {e}")).round, 1);
        r.served.expect("the target is hit");
        let closed = r.state.lock().unwrap().answer_connections_closed;
        assert_eq!(closed, usize::from(!ver2), "ver2={ver2}");
    }
}
