//! The controller's half of a symmetric punch: one request on a rendezvous connection, the
//! target's answer, and the socket that won. Everything after the win (KCP, the secure handshake)
//! is the caller's, so this can run against a stand-in for the server.
//!
//! * `run`: this end is the symmetric one (S): the S engine, its hints published over the
//!   connection the request went on.
//! * `run_cone`: this end is a cone NAT (T) and the target answers as the symmetric one: a spray
//!   socket whose mapping the request declared, the target's hints read from the same connection,
//!   the T engine.

use super::{
    classify::NatClass,
    plan::{detail, FailKind},
    s_side::{
        default_stun_query, near_hint_port, punch_s_side_with_stun, HintSender, RoundHint,
        StunQuery, SymPunchConfig,
    },
    stun,
    t_side::{self, Params as TParams},
    target::sprayable,
    wire::{self, SymAnswer, SymRequest},
};
use hbb_common::{
    anyhow::{anyhow, bail},
    log,
    protobuf::Message,
    rendezvous_proto::{
        punch_hole_response, rendezvous_message, IceCandidate, PunchHoleRequest, PunchHoleResponse,
        RendezvousMessage,
    },
    tokio::{
        self,
        net::UdpSocket,
        sync::mpsc,
        task::JoinHandle,
        time::{sleep_until, Instant},
    },
    ResultType, Stream,
};
use std::{
    io,
    net::{IpAddr, SocketAddr, SocketAddrV4},
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc,
    },
    time::Duration,
};

/// A failure that says why, for the failure memory and the quality monitor: `code` is the
/// monitor's detail code (and the error's text, so it is what the branch shows).
#[derive(Debug)]
pub struct LegFail {
    pub kind: FailKind,
    pub code: &'static str,
}

impl std::fmt::Display for LegFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code)
    }
}

impl std::error::Error for LegFail {}

fn fail(kind: FailKind, code: &'static str) -> hbb_common::anyhow::Error {
    anyhow!(LegFail { kind, code })
}

/// What kind of failure `err` is for the failure memory: its own if it is a `LegFail`.
pub fn fail_kind(err: &hbb_common::anyhow::Error) -> FailKind {
    err.downcast_ref::<LegFail>()
        .map_or(FailKind::Other, |f| f.kind)
}

/// A repeat of each hint, once, in case the hop from the server to the target is a datagram.
const HINT_RESEND: Duration = Duration::from_millis(150);
/// A hint's write may take this long at most, so a stalled connection cannot hold the leg.
const SEND_TIMEOUT_MS: u64 = 3000;

/// How far a leg is, for the connection that holds a relay back for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymState {
    /// No answer from the target yet (or the leg is over).
    Idle,
    /// The target's answer is in and the rounds are running.
    Answered,
    /// The punch has hit, this long ago: its KCP session and handshake are being made.
    Hit(Duration),
}

/// What a running leg has reached: `answered` is set when the target's answer is in and the
/// rounds can begin, `hit` when a round has hit.
#[derive(Default)]
pub struct Progress {
    answered: AtomicBool,
    hit_at: std::sync::Mutex<Option<std::time::Instant>>,
}

impl Progress {
    pub fn state(&self) -> SymState {
        match *self.hit_at.lock().unwrap() {
            Some(at) => SymState::Hit(at.elapsed()),
            None if self.answered.load(Ordering::Acquire) => SymState::Answered,
            None => SymState::Idle,
        }
    }

    fn answered(&self) {
        self.answered.store(true, Ordering::Release);
    }

    fn hit(&self) {
        self.hit_at
            .lock()
            .unwrap()
            .get_or_insert_with(std::time::Instant::now);
    }
}

pub struct LegParams {
    pub peer_id: String,
    /// What the request declares; its tid names the negotiation.
    pub request: SymRequest,
    /// Our class (`EasyInc` / `EasyDec`).
    pub class: NatClass,
    /// `cfg.deadline` is the punch phase's budget, counted from the moment the target's answer is
    /// in: a slow answer (the target's STUN, the server's hops) does not eat into it.
    pub cfg: SymPunchConfig,
    /// The whole leg from the start of `run`, the wait for the answer included: the punch phase
    /// is cut to what is left of it, and an answer that comes with less than `MIN_ROUNDS_BUDGET`
    /// left is not worth a round.
    pub overall: Duration,
    /// STUN servers; empty for the configured ones.
    pub servers: Vec<String>,
    /// STUN hook; `None` for the real one.
    pub stun: Option<StunQuery>,
    /// This end's exit is a "near" one: the hints are moved up (see `near_hint_port`).
    pub near: bool,
    pub progress: Option<Arc<Progress>>,
}

/// The least the rounds get, whatever the answer took.
const MIN_ROUNDS_BUDGET: Duration = Duration::from_millis(300);

/// The socket that won and what the server said of the target.
pub struct LegHit {
    pub socket: Arc<UdpSocket>,
    /// The target's address as this socket saw it (`connect` the socket to it).
    pub peer: SocketAddr,
    pub round: u8,
    pub response: PunchHoleResponse,
}

/// The message to send for `request`: a request for `peer_id`'s symmetric punch. Which of
/// `PunchHoleRequest`'s own fields it carries is the caller's business (token, licence key...).
pub fn mark_request(msg: &mut PunchHoleRequest, request: &SymRequest) {
    request.mark(msg);
    crate::mark_punch_direct_only(msg);
}

fn failure_message(ph: &PunchHoleResponse) -> String {
    if !ph.other_failure.is_empty() {
        return ph.other_failure.clone();
    }
    match ph.failure.enum_value() {
        Ok(punch_hole_response::Failure::ID_NOT_EXIST) => "ID does not exist".to_owned(),
        Ok(punch_hole_response::Failure::OFFLINE) => "Remote desktop is offline".to_owned(),
        Ok(punch_hole_response::Failure::LICENSE_MISMATCH) => "Key mismatch".to_owned(),
        Ok(punch_hole_response::Failure::LICENSE_OVERUSE) => "Key overuse".to_owned(),
        _ => "other punch hole failure".to_owned(),
    }
}

/// The wait for the answer ran out: transient either way, `sym_relay_only` when only a relay
/// answer came.
fn no_answer(relay_seen: bool) -> hbb_common::anyhow::Error {
    let code = if relay_seen { detail::RELAY_ONLY } else { detail::DEADLINE };
    fail(FailKind::Other, code)
}

/// The target's answer in `ph`: its 1006, or why there is none.
fn answer_of(ph: &PunchHoleResponse) -> ResultType<SymAnswer> {
    if ph.socket_addr.is_empty() {
        bail!(failure_message(ph));
    }
    // No 1006 in the answer: an older target, one that is not capable, or a server that dropped it.
    SymAnswer::from_response(ph).ok_or_else(|| fail(FailKind::PeerOld, detail::PEER_OLD))
}

/// The target's answer in `ph`: its mapped address, when it is one a symmetric punch can use.
fn target_mapping(ph: &PunchHoleResponse) -> ResultType<SocketAddr> {
    let answer = answer_of(ph)?;
    if answer.class != wire::CLASS_CONE {
        return Err(fail(FailKind::PeerNotCone, detail::PEER_NOT_CONE));
    }
    Ok(SocketAddr::new(IpAddr::V4(answer.ip), answer.port))
}

fn hint_message(peer_id: &str, candidate: String) -> RendezvousMessage {
    let mut msg = RendezvousMessage::new();
    msg.set_ice_candidate(IceCandidate {
        id: peer_id.to_owned(),
        session_key: wire::HINT_SESSION_KEY.to_owned(),
        candidate,
        ..Default::default()
    });
    msg
}

/// Owns the rendezvous connection after the answer and writes the hints on it; gone when dropped,
/// which closes the connection.
struct HintWriter {
    tx: mpsc::UnboundedSender<String>,
    task: JoinHandle<()>,
}

impl HintWriter {
    fn spawn(mut conn: Stream, peer_id: String) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let task = tokio::spawn(async move {
            let mut resend: Vec<(Instant, RendezvousMessage)> = Vec::new();
            loop {
                let next = resend.iter().map(|(at, _)| *at).min();
                tokio::select! {
                    c = rx.recv() => {
                        let Some(c) = c else { return };
                        let msg = hint_message(&peer_id, c);
                        if write(&mut conn, &msg).await.is_err() {
                            return;
                        }
                        resend.push((Instant::now() + HINT_RESEND, msg));
                    }
                    _ = async { sleep_until(next.unwrap_or_else(Instant::now)).await }, if next.is_some() => {
                        let now = Instant::now();
                        let (due, rest): (Vec<_>, Vec<_>) =
                            std::mem::take(&mut resend).into_iter().partition(|(at, _)| *at <= now);
                        resend = rest;
                        for (_, msg) in due {
                            if write(&mut conn, &msg).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });
        Self { tx, task }
    }
}

impl Drop for HintWriter {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn write(conn: &mut Stream, msg: &RendezvousMessage) -> ResultType<()> {
    match hbb_common::timeout(SEND_TIMEOUT_MS, conn.send(msg)).await {
        Ok(r) => r,
        Err(_) => bail!("hint write timed out"),
    }
}

/// Run the leg on `conn`, the connection the request goes on and the hints follow on (the server
/// routes them by it). `request` is the complete `PunchHoleRequest` message with the symmetric
/// field already in it (`mark_request`).
pub async fn run(mut conn: Stream, request: RendezvousMessage, p: LegParams) -> ResultType<LegHit> {
    conn.send(&request).await?;
    super::plan::note_sent(&p.peer_id);
    let started = Instant::now();
    log::info!(
        "sym punch: request sent (class {:?}, window {}), waiting for the answer for up to {:?}",
        p.class,
        p.request.window,
        p.overall
    );
    let mut relay_seen = false;
    let response = loop {
        let left = p.overall.saturating_sub(started.elapsed());
        if left.is_zero() {
            log::info!("sym punch: no answer within {:?}", p.overall);
            return Err(no_answer(relay_seen));
        }
        let ms = (left.as_millis() as u64).max(1);
        let Some(msg) = crate::get_next_nonkeyexchange_msg(&mut conn, Some(ms)).await else {
            log::info!("sym punch: no answer within {:?}", p.overall);
            return Err(no_answer(relay_seen));
        };
        match msg.union {
            Some(rendezvous_message::Union::PunchHoleResponse(ph)) => break ph,
            // An older target's classic handling answered with a relay. It says nothing about
            // this target's capability, and its sym answer may still come: keep waiting.
            Some(rendezvous_message::Union::RelayResponse(_)) => {
                log::info!(
                    "sym punch: the target also answered with a relay, still waiting for the symmetric answer"
                );
                relay_seen = true;
            }
            _ => {}
        }
    };
    let answer_after = started.elapsed();
    let target = target_mapping(&response)?;
    log::info!("sym punch: answer received after {answer_after:?}");
    log::debug!("sym punch: target mapped at {target}");
    if let Some(progress) = &p.progress {
        progress.answered();
    }

    let p_progress = p.progress.clone();
    let mut cfg = p.cfg;
    let left = p.overall.saturating_sub(answer_after);
    if left < MIN_ROUNDS_BUDGET {
        log::info!("sym punch: the answer came too late ({answer_after:?}) for a round");
        return Err(fail(FailKind::Other, detail::DEADLINE));
    }
    cfg.deadline = cfg.deadline.min(left);
    let writer = HintWriter::spawn(conn, p.peer_id);
    let top_round = Arc::new(AtomicU8::new(0));
    let publish: HintSender = {
        let (tx, top, tid, near) = (
            writer.tx.clone(),
            Arc::clone(&top_round),
            p.request.tid,
            p.near,
        );
        Arc::new(move |h: RoundHint| {
            top.fetch_max(h.round, Ordering::Relaxed);
            log::info!(
                "sym punch: round {} hint P={} W={}{}",
                h.round,
                h.port,
                h.window,
                if near {
                    " (near: sent moved up by half the window)"
                } else {
                    ""
                }
            );
            let sent = tx
                .send(
                    wire::Hint {
                        tid,
                        round: h.round,
                        port: if near {
                            near_hint_port(h.port, h.window)
                        } else {
                            h.port
                        },
                        window: h.window.clamp(1, wire::MAX_WINDOW.into()) as u8,
                    }
                    .to_candidate(),
                )
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "hint writer is gone"));
            Box::pin(async move { sent })
        })
    };
    let stun = p.stun.unwrap_or_else(default_stun_query);
    let hit = punch_s_side_with_stun(
        target,
        u64::from_be_bytes(p.request.tid),
        &p.servers,
        p.class,
        cfg,
        publish,
        stun,
    )
    .await;
    drop(writer);
    match hit {
        Ok(r) => {
            if let Some(progress) = &p_progress {
                progress.hit();
            }
            log::info!(
                "sym punch: hit in round {} ({:?} after the answer)",
                r.round,
                started.elapsed().saturating_sub(answer_after)
            );
            Ok(LegHit {
                socket: r.socket,
                peer: r.peer,
                round: r.round,
                response,
            })
        }
        Err(e) => {
            let code = match top_round.load(Ordering::Relaxed) {
                0 => detail::STUN_FAIL,
                round => detail::miss(round).unwrap_or(detail::DEADLINE),
            };
            log::info!("sym punch: miss ({code}): {e}");
            Err(fail(FailKind::Other, code))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The cone controller (T role) of a symmetric target.

/// Hints kept from before the answer, and read from the connection after it: the engine takes
/// `t_side::MAX_HINTS` of them, and a server carries at most 8 a direction.
const HINT_BACKLOG: usize = 8;

pub struct ConeParams {
    pub peer_id: String,
    /// What the request declares: class cone, the spray socket's mapped port, its tid.
    pub request: SymRequest,
    /// The spray socket whose mapping the request declared (`bind_spray`).
    pub socket: Arc<UdpSocket>,
    /// The whole leg's budget from the start of `run_cone`: the answer's wait comes off it, and
    /// the engine gets what is left, the punch phase's own budget at most.
    pub deadline: Duration,
    /// Spray only at a public IPv4 address the server vouched for (always, but in a test on
    /// loopback).
    pub public_only: bool,
    pub progress: Option<Arc<Progress>>,
}

/// Bind the spray socket and learn its mapping, as a cone NAT gives one for every destination:
/// the controller's declared port. `stun` is the hook; `None` for the real one.
pub async fn bind_spray(
    servers: Vec<String>,
    stun_query: Option<StunQuery>,
) -> ResultType<(Arc<UdpSocket>, SocketAddrV4)> {
    let socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
    let servers = if servers.is_empty() {
        stun::stun_servers()
    } else {
        servers
    };
    let query = stun_query.unwrap_or_else(default_stun_query);
    let mapped = query(Arc::clone(&socket), servers)
        .await
        .map_err(|_| fail(FailKind::Other, detail::STUN_FAIL))?;
    match mapped {
        SocketAddr::V4(m) if m.port() != 0 => Ok((socket, m)),
        _ => Err(fail(FailKind::Other, detail::STUN_FAIL)),
    }
}

/// The hint `ice` carries for the negotiation `tid`, if it is one.
fn hint_of(ice: &IceCandidate, tid: wire::Tid) -> Option<wire::Hint> {
    if ice.session_key != wire::HINT_SESSION_KEY {
        return None;
    }
    wire::Hint::parse(&ice.candidate).filter(|h| h.tid == tid)
}

/// The T engine's hint for a wire hint: the sender's window, which the engine clamps to its own
/// 8..=40.
pub fn engine_hint(h: &wire::Hint) -> t_side::Hint {
    t_side::Hint {
        port: h.port,
        round: h.round,
        window: u16::from(h.window),
    }
}

/// Run the T role of the leg on `conn`, the connection the request goes on and the target's
/// hints come back on. `request` is the complete `PunchHoleRequest` message with the symmetric
/// field already in it (`mark_request`). The target's hints can overtake its answer, so those
/// are kept until the answer says which way its ports run. The hit's `round` is the number of
/// hints the engine took.
pub async fn run_cone(
    mut conn: Stream,
    request: RendezvousMessage,
    p: ConeParams,
) -> ResultType<LegHit> {
    conn.send(&request).await?;
    super::plan::note_sent(&p.peer_id);
    let started = Instant::now();
    log::info!(
        "sym punch: request sent as a cone end, waiting for the answer for up to {:?}",
        p.deadline
    );
    let tid = p.request.tid;
    let mut backlog: Vec<wire::Hint> = Vec::new();
    let mut relay_seen = false;
    let response = loop {
        let left = p.deadline.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err(no_answer(relay_seen));
        }
        let ms = (left.as_millis() as u64).max(1);
        let Some(msg) = crate::get_next_nonkeyexchange_msg(&mut conn, Some(ms)).await else {
            return Err(no_answer(relay_seen));
        };
        match msg.union {
            Some(rendezvous_message::Union::PunchHoleResponse(ph)) => break ph,
            // See `run`: a relay answer is not a verdict on the target.
            Some(rendezvous_message::Union::RelayResponse(_)) => relay_seen = true,
            Some(rendezvous_message::Union::IceCandidate(ice)) => {
                if let Some(h) = hint_of(&ice, tid) {
                    if backlog.len() < HINT_BACKLOG {
                        backlog.push(h);
                    }
                }
            }
            _ => {}
        }
    };
    let answer = answer_of(&response)?;
    // The target answers as the symmetric end: any other class is one the classic legs cover.
    let peer_class = match wire::class_from_wire(answer.class) {
        Some(c @ (NatClass::EasyInc | NatClass::EasyDec)) => c,
        _ => return Err(fail(FailKind::PeerNotSym, detail::PEER_NOT_SYM)),
    };
    if p.public_only && !sprayable(answer.ip) {
        return Err(fail(FailKind::PeerOld, detail::PEER_ADDR));
    }
    log::info!(
        "sym punch: answer received after {:?}, the target is {peer_class:?}",
        started.elapsed()
    );
    if let Some(progress) = &p.progress {
        progress.answered();
    }

    let (tx, rx) = mpsc::channel(HINT_BACKLOG);
    for h in &backlog {
        let _ = tx.try_send(engine_hint(h));
    }
    let mut params = TParams::new(IpAddr::V4(answer.ip), u64::from_be_bytes(tid), peer_class);
    params.deadline = p
        .deadline
        .saturating_sub(started.elapsed())
        .min(Duration::from_millis(
            crate::sym_punch::plan::SYM_LEG_DEADLINE_MS,
        ))
        .max(MIN_ROUNDS_BUDGET);
    let mut conn_open = true;
    let mut top_round = backlog.iter().map(|h| h.round).max().unwrap_or(0);
    // In a block of its own: the engine borrows the socket, which the hit takes along.
    let outcome = {
        let engine = t_side::run(&p.socket, &params, rx);
        tokio::pin!(engine);
        loop {
            tokio::select! {
                r = &mut engine => break r?,
                incoming = conn.next(), if conn_open => {
                    let Some(Ok(bytes)) = incoming else {
                        conn_open = false;
                        continue;
                    };
                    let Ok(RendezvousMessage { union: Some(rendezvous_message::Union::IceCandidate(ice)), .. }) =
                        RendezvousMessage::parse_from_bytes(&bytes)
                    else {
                        continue;
                    };
                    if let Some(h) = hint_of(&ice, tid) {
                        top_round = top_round.max(h.round);
                        let _ = tx.try_send(engine_hint(&h));
                    }
                }
            }
        }
    };
    drop(tx);
    match outcome.hit {
        Some(peer) => {
            if let Some(progress) = &p.progress {
                progress.hit();
            }
            let round = u8::try_from(outcome.hints_accepted)
                .unwrap_or(u8::MAX)
                .max(1);
            log::info!(
                "sym punch: hit after {} hint(s) ({:?} in all)",
                outcome.hints_accepted,
                started.elapsed()
            );
            // the target's session comes from the mapping its own win is on, which need not be
            // the one heard first here (see `learn_peer`)
            let peer = super::target::learn_peer(
                &p.socket,
                IpAddr::V4(answer.ip),
                peer,
                super::target::LEARN_PEER_WAIT,
            )
            .await;
            Ok(LegHit {
                socket: p.socket,
                peer,
                round,
                response,
            })
        }
        None => {
            log::info!(
                "sym punch: miss, {} hint(s) taken, {} spray packets",
                outcome.hints_accepted,
                outcome.spray_sent
            );
            let code = match top_round {
                0 => detail::DEADLINE,
                round => detail::miss(round).unwrap_or(detail::DEADLINE),
            };
            Err(fail(FailKind::Other, code))
        }
    }
}
