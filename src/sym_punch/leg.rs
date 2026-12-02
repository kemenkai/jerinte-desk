//! The controller's (S role) half of a symmetric punch: one request on a rendezvous connection,
//! the target's answer, the S engine with its hints published over that same connection, and the
//! socket that won. Everything after the win (KCP, the secure handshake) is the caller's, so
//! this can run against a stand-in for the server.

use super::{
    classify::NatClass,
    plan::{detail, FailKind},
    s_side::{
        default_stun_query, punch_s_side_with_stun, HintSender, RoundHint, StunQuery,
        SymPunchConfig,
    },
    wire::{self, SymAnswer, SymRequest},
};
use hbb_common::{
    anyhow::{anyhow, bail},
    log,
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
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicU8, Ordering},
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

pub struct LegParams {
    pub peer_id: String,
    /// What the request declares; its tid names the negotiation.
    pub request: SymRequest,
    /// Our class (`EasyInc` / `EasyDec`).
    pub class: NatClass,
    /// `cfg.deadline` is the whole leg's budget from the start of `run`: the answer's wait comes
    /// off it, and the rounds get what is left.
    pub cfg: SymPunchConfig,
    /// STUN servers; empty for the configured ones.
    pub servers: Vec<String>,
    /// STUN hook; `None` for the real one.
    pub stun: Option<StunQuery>,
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

/// The target's answer in `ph`: its mapped address, when it is one a symmetric punch can use.
fn target_mapping(ph: &PunchHoleResponse) -> ResultType<SocketAddr> {
    if ph.socket_addr.is_empty() {
        bail!(failure_message(ph));
    }
    // No 1006 in the answer: an older target, one that is not capable, or a server that dropped it.
    let Some(answer) = SymAnswer::from_response(ph) else {
        return Err(fail(FailKind::PeerOld, detail::PEER_OLD));
    };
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
    let started = Instant::now();
    let response = loop {
        let left = p.cfg.deadline.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err(fail(FailKind::Other, detail::DEADLINE));
        }
        let ms = (left.as_millis() as u64).max(1);
        let Some(msg) = crate::get_next_nonkeyexchange_msg(&mut conn, Some(ms)).await else {
            return Err(fail(FailKind::Other, detail::DEADLINE));
        };
        match msg.union {
            Some(rendezvous_message::Union::PunchHoleResponse(ph)) => break ph,
            // The target wants a relay: that is for the other legs.
            Some(rendezvous_message::Union::RelayResponse(_)) => {
                return Err(fail(FailKind::PeerOld, detail::PEER_OLD))
            }
            _ => {}
        }
    };
    let target = target_mapping(&response)?;
    log::debug!("sym punch: target mapped at {target}");

    let mut cfg = p.cfg;
    cfg.deadline = cfg
        .deadline
        .saturating_sub(started.elapsed())
        .max(MIN_ROUNDS_BUDGET);
    let writer = HintWriter::spawn(conn, p.peer_id);
    let top_round = Arc::new(AtomicU8::new(0));
    let publish: HintSender = {
        let (tx, top, tid) = (writer.tx.clone(), Arc::clone(&top_round), p.request.tid);
        Arc::new(move |h: RoundHint| {
            top.fetch_max(h.round, Ordering::Relaxed);
            let sent = tx
                .send(
                    wire::Hint {
                        tid,
                        round: h.round,
                        port: h.port,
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
            log::info!("sym punch: hit in round {}", r.round);
            Ok(LegHit {
                socket: r.socket,
                peer: r.peer,
                round: r.round,
                response,
            })
        }
        Err(e) => {
            log::debug!("sym punch: {e}");
            let code = match top_round.load(Ordering::Relaxed) {
                0 => detail::STUN_FAIL,
                round => detail::miss(round).unwrap_or(detail::DEADLINE),
            };
            Err(fail(FailKind::Other, code))
        }
    }
}
