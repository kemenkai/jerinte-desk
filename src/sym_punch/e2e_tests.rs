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

use super::{
    classify::NatClass,
    leg::{self, LegParams},
    plan::detail,
    s_side::{StunQuery, SymPunchConfig},
    target::{self, TargetEnv, HINT_ROUTES},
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
}

#[derive(Default)]
struct State {
    requester: Option<mpsc::UnboundedSender<RendezvousMessage>>,
    proof: Option<Bytes>,
    hints_seen: usize,
    hints_routed: usize,
    direct_only_seen: bool,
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
) {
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
                        let _ = holes.send(ph);
                    }
                    Some(rendezvous_message::Union::PunchHoleSent(sent)) => {
                        let (requester, proof) = {
                            let s = state.lock().unwrap();
                            (s.requester.clone(), s.proof.clone())
                        };
                        // only an answer that quotes the request's address is believed
                        if Some(&sent.socket_addr) != proof.as_ref() {
                            continue;
                        }
                        let Some(declared) = SymAnswer::from_sent(&sent) else { continue };
                        // and one that declares the IP it comes from
                        assert_eq!(std::net::IpAddr::V4(declared.ip), from.ip());
                        let mut resp = PunchHoleResponse {
                            socket_addr: AddrMangle::encode(from).into(),
                            ..Default::default()
                        };
                        resp.set_nat_type(NatType::ASYMMETRIC);
                        let class = if answer == Answer::Symmetric { wire::CLASS_EASY_INC } else { declared.class };
                        if answer != Answer::Strip {
                            let observed = SymAnswer { class, ip: declared.ip, port: declared.port };
                            resp.mut_unknown_fields()
                                .add_length_delimited(crate::PUNCH_SYM, observed.encode());
                        }
                        let mut out = RendezvousMessage::new();
                        out.set_punch_hole_response(resp);
                        if let Some(requester) = requester {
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
                        if s.hints_seen <= 8 && HINT_ROUTES.route(&ice.candidate) {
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

fn cfg() -> SymPunchConfig {
    SymPunchConfig {
        round_timeout: Duration::from_millis(400),
        deadline: Duration::from_millis(2400),
        ..Default::default()
    }
}

struct Run {
    leg: hbb_common::ResultType<leg::LegHit>,
    served: hbb_common::ResultType<target::Served>,
    state: Arc<Mutex<State>>,
    /// The mapping the target declared (the silent socket's).
    declared: SocketAddr,
}

/// One controller leg and one target session against the stand-in.
async fn run(answer: Answer, s_wrong_stun: &'static [usize]) -> Run {
    let mut hbbs = fake_hbbs(answer).await;
    let hbbs_addr = hbbs.addr;
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let declared = silent.local_addr().unwrap();

    // the target: waits for the forwarded request, answers, sprays
    let target_task = tokio::spawn(async move {
        let ph = hbbs.holes.recv().await.expect("a forwarded request");
        let hole = SymHole::from_punch_hole(&ph).expect("the rebuilt field");
        let controller = AddrMangle::decode(&ph.socket_addr).ip();
        let env = TargetEnv {
            stun: Some(Arc::new(move |_, _| Box::pin(async move { Ok(declared) }))),
            session: Duration::from_millis(2400),
            ..Default::default()
        };
        let served = target::serve(&hole, controller, env, |answer| async move {
            let sent = crate::rendezvous_mediator::sym_answer_sent(
                &ph,
                String::new(),
                NatType::ASYMMETRIC,
                &answer,
            );
            let mut conn = Stream::Tcp(FramedStream::new(hbbs_addr, None, 3000).await?);
            let mut msg = RendezvousMessage::new();
            msg.set_punch_hole_sent(sent);
            conn.send(&msg).await?;
            // the connection stays until the answer is read, as the real one would
            tokio::time::sleep(Duration::from_millis(200)).await;
            Ok(())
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
            servers: Vec::new(),
            stun: Some(sequential_stun(s_wrong_stun)),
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

/// The KCP session over what both ends hit on, and a message each way.
async fn kcp_both_ways(hit: leg::LegHit, served: target::Served) {
    let ctl = async {
        hit.socket.connect(hit.peer).await.unwrap();
        crate::client::udp_nat_connect(hit.socket.clone(), "UDP", 3000).await
    };
    let tgt = target::accept_kcp(served.socket, served.peer, Duration::from_millis(3000));
    let (ctl, tgt) = tokio::join!(ctl, tgt);
    // the sessions end with their KcpStream handles: keep them for the exchange
    let (ctl, kcp_ctl, typ) = ctl.expect("the controller's KCP connect");
    let (kcp_tgt, tgt) = tgt.expect("the target's KCP accept");
    let (mut ctl, mut tgt) = (ctl, tgt);
    assert_eq!(typ, "UDP");
    ctl.send_raw(b"from the symmetric end".to_vec())
        .await
        .unwrap();
    let got = tgt.next_timeout(2000).await.expect("data").expect("read");
    assert_eq!(&got[..], b"from the symmetric end");
    tgt.send_raw(b"from the cone end".to_vec()).await.unwrap();
    let got = ctl.next_timeout(2000).await.expect("data").expect("read");
    assert_eq!(&got[..], b"from the cone end");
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
    kcp_both_ways(hit, served).await;
}

#[tokio::test]
async fn a_wrong_first_hint_costs_a_round_and_the_second_wins() {
    let r = run(Answer::Vouch, &[1]).await;
    let hit = r.leg.expect("the leg hits");
    let served = r.served.expect("the target is hit");
    assert_eq!(hit.round, 2);
    assert_eq!(served.outcome.hints_accepted, 2);
    assert!(r.state.lock().unwrap().hints_routed >= 2);
    kcp_both_ways(hit, served).await;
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
