//! In-session direct retries (multipath v2, controlling side): builds ONE new direct stream of a
//! given transport while the session already runs on its relay.
//!
//! Not the initial connect: no relay request or fallback, no login, nothing of the session's UI
//! state, connection round, `direct_failures` or channel monitor is touched, and every attempt
//! uses a fresh rendezvous connection, UDP socket and ICE identity. The result is a stream that
//! has done its transport's secure handshake; the caller attaches it through the existing attach
//! path. Cancelling is dropping the future: the guards below close what was opened.
//!
//! The network sits behind `DirectNet` so the policy (what is asked, what answer is accepted, what
//! is cleaned up) is tested with a fake; `RealNet` composes the low-level pieces of `client.rs`.
//!
//! Not wired into the session loop yet.
#![allow(dead_code)]

use super::*;
use crate::{
    session::{path::PathKind, retry::{Outcome, RetryKind}},
    sym_punch::plan::FailKind,
};

/// Whole attempt, from the first socket to the secured stream.
pub(crate) const ATTEMPT_BUDGET: Duration = Duration::from_secs(20);
/// The rendezvous answer: one request per attempt, no 3/6/9 s loop.
const ASK_WAIT: Duration = Duration::from_secs(10);
const CONNECT_MS: u64 = 6_000;
const SYM_POST_HIT_MS: u64 = Client::SYM_POST_HIT_MS;
/// How long the UDP NAT test may take to name the mapped port.
const UDP_NAT_WAIT: Duration = Duration::from_millis(1_500);

#[derive(Debug)]
pub(crate) enum DirectRetryError {
    /// No answer, or the connect timed out.
    Timeout,
    /// The peer or server declined, or answered for something else (a relay, another transport).
    Refused(String),
    /// Policy forbids direct paths altogether (forced relay, proxy): stop retrying.
    Forbidden(&'static str),
    /// This one transport is switched off or unusable now.
    NotAllowed(RetryKind),
    /// Key mismatch or overuse: trying again would not help.
    Auth(String),
    Failed(String),
    /// The symmetric punch failed; the kind goes to its failure memory.
    SymFailed(FailKind, String),
}

impl std::fmt::Display for DirectRetryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "direct retry timed out"),
            Self::Refused(s) => write!(f, "direct retry refused: {s}"),
            Self::Forbidden(s) => write!(f, "direct paths are not allowed: {s}"),
            Self::NotAllowed(k) => write!(f, "{k:?} is not allowed for a retry"),
            Self::Auth(s) => write!(f, "direct retry rejected: {s}"),
            Self::Failed(s) => write!(f, "direct retry failed: {s}"),
            Self::SymFailed(_, s) => write!(f, "symmetric punch failed: {s}"),
        }
    }
}

impl std::error::Error for DirectRetryError {}

impl DirectRetryError {
    /// What the retry policy makes of it.
    pub(crate) fn outcome(&self) -> Outcome {
        match self {
            Self::Forbidden(_) => Outcome::Forbidden,
            Self::Auth(_) => Outcome::AuthFailed,
            _ => Outcome::Failed,
        }
    }
}

fn failed(e: impl std::fmt::Display) -> DirectRetryError {
    DirectRetryError::Failed(e.to_string())
}

/// A direct stream, secured, ready for the attach handshake.
pub(crate) struct DirectLeg<C> {
    pub conn: C,
    pub pk: Option<Vec<u8>>,
    /// Keeps a UDP stream's KCP session alive.
    pub kcp: Option<KcpStream>,
    pub kind: PathKind,
}

impl DirectLeg<Stream> {
    /// As the initial connect's legs are, for `spawn_attach`: a direct stream and its label.
    pub(crate) fn into_leg(self) -> super::Leg {
        let label = path_label(self.kind);
        ((self.conn, true, self.pk, self.kcp, label), (0, String::new()), false)
    }
}

/// The stream type `leg_kind` maps back to this path kind.
fn path_label(kind: PathKind) -> &'static str {
    match kind {
        PathKind::Tcp => "TCP",
        PathKind::Udp => "UDP",
        PathKind::WebRtc => "WebRTC",
        PathKind::Relay | PathKind::WebSocket => "",
    }
}

/// What the rendezvous server (or the peer through it) answered.
pub(crate) enum Reply {
    Punch(PunchHoleResponse, Vec<String>),
    Relay,
    Timeout,
}

/// Which transports may be tried now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Allowed {
    pub udp: bool,
    pub tcp: bool,
    pub webrtc: bool,
    /// The symmetric punch: its own option and gates (`sym_punch::plan::decide_for_retry`).
    pub sym: bool,
}

impl Allowed {
    pub(crate) fn any(&self) -> bool {
        self.udp || self.tcp || self.webrtc || self.sym
    }

    pub(crate) fn has(&self, kind: RetryKind) -> bool {
        match kind {
            RetryKind::Udp => self.udp,
            RetryKind::Tcp => self.tcp,
            RetryKind::WebRtc => self.webrtc,
            RetryKind::Sym => self.sym,
        }
    }
}

/// The initial connect's gates, for a retry. Relay by policy (peer option, proxy) allows nothing
/// direct: relay-only ICE has no advantage over the relay we are on. A forced relay without it is
/// the ws case, where only WebRTC's own ICE can still go direct.
pub(crate) fn allowed_transports(
    force_relay: bool,
    policy_relay: bool,
    udp_enabled: bool,
    tcp_allowed: bool,
    webrtc_ok: bool,
    symmetric_nat: bool,
    sym_wanted: bool,
) -> Allowed {
    if policy_relay {
        return Allowed::default();
    }
    Allowed {
        udp: !force_relay && udp_enabled && !symmetric_nat,
        tcp: !force_relay && tcp_allowed,
        webrtc: webrtc_ok,
        // Allowed under a ws forced relay too, as in the initial connect.
        sym: sym_wanted,
    }
}

/// The session's identity towards the rendezvous server, copied once.
#[derive(Clone)]
pub(crate) struct DirectRetryCtx {
    pub peer: String,
    pub key: String,
    pub token: String,
    pub conn_type: ConnType,
    pub switch_code: String,
    pub force_relay: bool,
    pub policy_relay: bool,
}

/// This end's NAT type as the request declares it, like the initial connect.
fn request_nat_type(force_relay: bool, my_nat_type: i32) -> NatType {
    use hbb_common::protobuf::Enum;
    if force_relay {
        NatType::SYMMETRIC
    } else {
        NatType::from_i32(my_nat_type).unwrap_or(NatType::UNKNOWN_NAT)
    }
}

/// The one request of an attempt. UDP carries its mapped port and the direct-only mark (never a
/// relay answer); WebRTC its offer; TCP neither.
fn build_request(
    kind: RetryKind,
    ctx: &DirectRetryCtx,
    my_nat_type: i32,
    udp_port: u16,
    sdp_offer: &str,
) -> PunchHoleRequest {
    let mut req = PunchHoleRequest {
        id: ctx.peer.clone(),
        token: ctx.token.clone(),
        nat_type: request_nat_type(ctx.force_relay, my_nat_type).into(),
        licence_key: ctx.key.clone(),
        conn_type: ctx.conn_type.into(),
        version: crate::VERSION.to_owned(),
        force_relay: ctx.force_relay,
        switch_code: ctx.switch_code.clone(),
        ..Default::default()
    };
    match kind {
        RetryKind::Udp => {
            req.udp_port = udp_port as _;
            crate::mark_punch_direct_only(&mut req);
        }
        RetryKind::WebRtc => req.webrtc_sdp_offer = sdp_offer.to_owned(),
        // No direct-only mark here: it is the UDP leg's (it also forbids a TCP answer). So the
        // controlled side may still set up a relay for this request, which we then refuse (a
        // relay answer is `Refused`); that is bounded by the hourly request quota of
        // `DirectRetry`, and shows as unused hbbr sessions.
        RetryKind::Tcp | RetryKind::Sym => {}
    }
    req
}

/// The answer a direct retry may use. A relay answer or a failure is never turned into anything.
fn interpret(
    kind: RetryKind,
    reply: Reply,
) -> Result<(PunchHoleResponse, Vec<String>), DirectRetryError> {
    let (ph, ice) = match reply {
        Reply::Timeout => return Err(DirectRetryError::Timeout),
        Reply::Relay => return Err(DirectRetryError::Refused("peer asked for a relay".into())),
        Reply::Punch(ph, ice) => (ph, ice),
    };
    if ph.socket_addr.is_empty() {
        if !ph.other_failure.is_empty() {
            return Err(DirectRetryError::Refused(ph.other_failure));
        }
        return Err(match ph.failure.enum_value() {
            Ok(punch_hole_response::Failure::LICENSE_MISMATCH) => {
                DirectRetryError::Auth("key mismatch".into())
            }
            Ok(punch_hole_response::Failure::LICENSE_OVERUSE) => {
                DirectRetryError::Auth("key overuse".into())
            }
            Ok(punch_hole_response::Failure::ID_NOT_EXIST) => {
                DirectRetryError::Refused("ID does not exist".into())
            }
            Ok(punch_hole_response::Failure::OFFLINE) => {
                DirectRetryError::Refused("remote is offline".into())
            }
            _ => DirectRetryError::Refused("other punch hole failure".into()),
        });
    }
    match kind {
        RetryKind::Udp if !udp_answer_usable(ph.is_udp, ph.is_local()) => {
            Err(DirectRetryError::Refused("peer did not answer for UDP".into()))
        }
        RetryKind::WebRtc if ph.webrtc_sdp_answer.is_empty() => {
            Err(DirectRetryError::Refused("no WebRTC answer".into()))
        }
        RetryKind::Tcp if AddrMangle::decode(&ph.socket_addr).port() == 0 => {
            Err(DirectRetryError::Refused("no TCP address in the answer".into()))
        }
        _ => Ok((ph, ice)),
    }
}

/// What the symmetric punch won: its socket, already connected to the peer, and the identity
/// the target's answer carried.
pub(crate) struct SymHit<U> {
    pub udp: U,
    pub peer: SocketAddr,
    pub pk: Vec<u8>,
}

/// The network of an attempt. Everything an attempt opens is a fresh value of one of these types;
/// dropping it releases it (`Offer` closes its peer connection on drop).
#[async_trait]
pub(crate) trait DirectNet: Send + Sync {
    /// Rendezvous connection.
    type Rv: Send;
    type Udp: Send;
    /// A transport stream.
    type Conn: Send;
    /// A WebRTC offerer.
    type Offer: Send;

    /// The transports usable now. Asked before anything is opened, on every attempt, since a
    /// proxy can be switched on in the middle of a session: while it is on, nothing is.
    fn allowed(&self) -> Allowed;
    /// The session's own relay policy (the peer's option, or a proxy that was on at login): no
    /// direct path at all, for the rest of the session.
    fn policy_forbids_direct(&self) -> bool;
    fn ctx(&self) -> &DirectRetryCtx;
    fn my_nat_type(&self) -> i32;
    /// A new connection to the rendezvous server, end-to-end keyed when `encrypted`; its local
    /// address is the one a TCP punch binds.
    async fn open_rendezvous(&self, encrypted: bool) -> ResultType<(Self::Rv, SocketAddr)>;
    /// Sends the request and waits up to `wait` for the answer. `session_key` names the ICE
    /// candidates to keep.
    async fn ask(
        &self,
        rv: &mut Self::Rv,
        req: PunchHoleRequest,
        wait: Duration,
        session_key: &str,
    ) -> ResultType<Reply>;
    /// A new UDP socket and the port the server's NAT test saw it on (0: unanswered).
    async fn udp_nat(&self) -> ResultType<(Self::Udp, u16)>;
    async fn connect_udp(
        &self,
        udp: Self::Udp,
        peer: SocketAddr,
        ms: u64,
    ) -> ResultType<(Self::Conn, Option<KcpStream>)>;
    async fn connect_tcp(&self, local: SocketAddr, peer: SocketAddr, ms: u64)
        -> ResultType<Self::Conn>;
    /// A new offerer: new ICE sockets and session key.
    async fn new_offer(&self) -> ResultType<Self::Offer>;
    /// `(sdp offer, session key)`
    fn offer_ids(&self, offer: &Self::Offer) -> (String, String);
    /// Applies the answer, bridges the ICE candidates over `rv`, waits for the connection.
    /// The flag tells whether ICE ended on a TURN relay. Failure closes the offerer.
    async fn connect_webrtc(
        &self,
        offer: Self::Offer,
        rv: Self::Rv,
        answer: &str,
        pending_ice: Vec<String>,
        ms: u64,
    ) -> ResultType<(Self::Conn, bool)>;
    async fn secure(
        &self,
        conn: &mut Self::Conn,
        signed_pk: Vec<u8>,
    ) -> ResultType<Option<Vec<u8>>>;
    /// The symmetric punch on a new rendezvous connection and a new tid, up to its hit.
    async fn sym_hit(&self) -> ResultType<SymHit<Self::Udp>>;
    /// The symmetric punch's failure memory: one call per attempt that ended.
    fn sym_note(&self, result: Result<(), FailKind>);
    /// Whether the stream finished its handshake secured (the peer's identity verified).
    fn is_secured(&self, conn: &Self::Conn) -> bool;
    /// A built stream that will not be used: release everything behind it.
    fn discard(&self, conn: Self::Conn);
}

/// Builds one direct stream of `kind`, within `budget`.
pub(crate) async fn run_direct_retry<N: DirectNet>(
    net: &N,
    kind: RetryKind,
    budget: Duration,
) -> Result<DirectLeg<N::Conn>, DirectRetryError> {
    if net.policy_forbids_direct() {
        return Err(DirectRetryError::Forbidden("relay policy"));
    }
    // Not `Forbidden` when no transport is usable right now (the NAT class is not known yet, the
    // symmetric punch is in its cooldown): that passes, and `Forbidden` ends the retries for good.
    if !net.allowed().has(kind) {
        return Err(DirectRetryError::NotAllowed(kind));
    }
    let res = match hbb_common::tokio::time::timeout(budget, attempt(net, kind)).await {
        Ok(r) => r,
        Err(_) => Err(DirectRetryError::Timeout),
    };
    if kind == RetryKind::Sym {
        // Once per attempt that ran to its end, here and nowhere else. A cancel drops this
        // future before it gets here: that is not a failure of the punch.
        net.sym_note(match &res {
            Ok(_) => Ok(()),
            Err(DirectRetryError::SymFailed(kind, _)) => Err(*kind),
            Err(_) => Err(FailKind::Other),
        });
    }
    res
}

async fn attempt<N: DirectNet>(
    net: &N,
    kind: RetryKind,
) -> Result<DirectLeg<N::Conn>, DirectRetryError> {
    let mut udp = None;
    let mut udp_port = 0;
    let mut offer = None;
    let (mut sdp, mut session_key) = (String::new(), String::new());
    match kind {
        RetryKind::Udp => {
            let (s, port) = net.udp_nat().await.map_err(failed)?;
            if port == 0 {
                return Err(DirectRetryError::Refused("the UDP NAT test was not answered".into()));
            }
            udp = Some(s);
            udp_port = port;
        }
        RetryKind::WebRtc => {
            let o = net.new_offer().await.map_err(failed)?;
            (sdp, session_key) = net.offer_ids(&o);
            offer = Some(o);
        }
        RetryKind::Tcp => {}
        RetryKind::Sym => return attempt_sym(net).await,
    }
    let (mut rv, local_addr) =
        net.open_rendezvous(kind == RetryKind::WebRtc).await.map_err(failed)?;
    let req = build_request(kind, net.ctx(), net.my_nat_type(), udp_port, &sdp);
    let reply = net.ask(&mut rv, req, ASK_WAIT, &session_key).await.map_err(failed)?;
    let (ph, pending_ice) = interpret(kind, reply)?;
    let peer_addr = AddrMangle::decode(&ph.socket_addr);
    let signed_pk: Vec<u8> = ph.pk.into();
    let (mut conn, kcp) = match kind {
        RetryKind::Udp => {
            drop(rv);
            let udp = udp.take().ok_or_else(|| failed("no UDP socket"))?;
            net.connect_udp(udp, peer_addr, CONNECT_MS).await.map_err(failed)?
        }
        RetryKind::Tcp => {
            // The punch reuses the rendezvous socket's local address: that socket goes first.
            drop(rv);
            (net.connect_tcp(local_addr, peer_addr, CONNECT_MS).await.map_err(failed)?, None)
        }
        RetryKind::WebRtc => {
            let offer = offer.take().ok_or_else(|| failed("no offerer"))?;
            let (conn, relayed) = net
                .connect_webrtc(offer, rv, &ph.webrtc_sdp_answer, pending_ice, CONNECT_MS * 2)
                .await
                .map_err(failed)?;
            if relayed {
                // A TURN pair is the relay again, not a direct path.
                net.discard(conn);
                return Err(DirectRetryError::Refused("WebRTC ended on a TURN relay".into()));
            }
            (conn, None)
        }
        RetryKind::Sym => unreachable!(),
    };
    match net.secure(&mut conn, signed_pk).await {
        Ok(pk) => verified(net, conn, pk, kcp, path_kind(kind)),
        Err(e) => {
            net.discard(conn);
            Err(failed(format!("secure handshake: {e}")))
        }
    }
}

/// Only a stream that is secured and whose peer identity was verified may be attached: the
/// handshake also "succeeds" without it (no signed id, or one that does not verify), which would
/// let whoever sits on the path strip the signature and relay the attach proof.
fn verified<N: DirectNet>(
    net: &N,
    conn: N::Conn,
    pk: Option<Vec<u8>>,
    kcp: Option<KcpStream>,
    kind: PathKind,
) -> Result<DirectLeg<N::Conn>, DirectRetryError> {
    if pk.is_none() || !net.is_secured(&conn) {
        net.discard(conn);
        return Err(DirectRetryError::Auth("the peer's identity is not verified".into()));
    }
    Ok(DirectLeg { conn, pk, kcp, kind })
}

/// The symmetric punch has its own request, its own rendezvous connection and its own answer
/// handling (`sym_punch`); what follows the hit is the UDP leg's connect and secure handshake.
async fn attempt_sym<N: DirectNet>(net: &N) -> Result<DirectLeg<N::Conn>, DirectRetryError> {
    let sym_failed = |e: hbb_common::anyhow::Error| {
        // The server's key errors come as the plain text `sym_punch` made of the answer.
        match e.to_string().as_str() {
            "Key mismatch" | "Key overuse" => DirectRetryError::Auth(e.to_string()),
            _ => DirectRetryError::SymFailed(crate::sym_punch::leg::fail_kind(&e), e.to_string()),
        }
    };
    let hit = net.sym_hit().await.map_err(sym_failed)?;
    let other = |e: hbb_common::anyhow::Error| DirectRetryError::SymFailed(FailKind::Other, e.to_string());
    let (mut conn, kcp) = net
        .connect_udp(hit.udp, hit.peer, SYM_POST_HIT_MS)
        .await
        .map_err(other)?;
    match net.secure(&mut conn, hit.pk).await {
        Ok(pk) => verified(net, conn, pk, kcp, PathKind::Udp),
        Err(e) => {
            net.discard(conn);
            Err(other(e))
        }
    }
}

fn path_kind(kind: RetryKind) -> PathKind {
    match kind {
        RetryKind::Udp | RetryKind::Sym => PathKind::Udp,
        RetryKind::Tcp => PathKind::Tcp,
        RetryKind::WebRtc => PathKind::WebRtc,
    }
}

/// The real network: the low-level pieces the initial connect uses.
pub(crate) struct RealNet {
    ctx: DirectRetryCtx,
    rendezvous_server: String,
    servers: Vec<String>,
}

impl RealNet {
    /// `None`: this session did not come from a rendezvous server (a direct address), so there
    /// is nothing to retry.
    pub(crate) async fn new(
        peer: &str,
        key: &str,
        token: &str,
        conn_type: ConnType,
        interface: &impl Interface,
    ) -> Result<Self, DirectRetryError> {
        if hbb_common::is_ip_str(peer) || hbb_common::is_domain_port_str(peer) {
            return Err(DirectRetryError::Forbidden("connected by address"));
        }
        let other_server = interface.get_lch().read().unwrap().other_server.clone();
        let (peer, other_server, key, token) = if let Some((a, b, c)) = other_server.as_ref() {
            (a.as_ref(), b.as_ref(), c.as_ref(), "")
        } else {
            (peer, "", key, token)
        };
        let (rendezvous_server, servers) = if other_server.is_empty() {
            let (rs, servers, _) = crate::get_rendezvous_server(1_000).await;
            (rs, servers)
        } else if other_server == PUBLIC_SERVER {
            (
                check_port(RENDEZVOUS_SERVERS[0], RENDEZVOUS_PORT),
                RENDEZVOUS_SERVERS[1..].iter().map(|x| x.to_string()).collect(),
            )
        } else {
            (check_port(other_server, RENDEZVOUS_PORT), Vec::new())
        };
        Ok(Self {
            ctx: DirectRetryCtx {
                peer: peer.to_owned(),
                key: key.to_owned(),
                token: token.to_owned(),
                conn_type,
                switch_code: interface.get_switch_code(),
                force_relay: interface.is_force_relay(),
                policy_relay: interface.is_policy_relay(),
            },
            rendezvous_server,
            servers,
        })
    }

    fn legacy_secure(&self) -> bool {
        !self.ctx.key.is_empty() && (!self.ctx.token.is_empty() || !self.ctx.switch_code.is_empty())
    }
}

#[async_trait]
impl DirectNet for RealNet {
    type Rv = Stream;
    type Udp = Arc<UdpSocket>;
    type Conn = Stream;
    type Offer = OffererGuard;

    fn allowed(&self) -> Allowed {
        allowed_transports(
            self.ctx.force_relay,
            // A proxy switched on since login closes every direct transport while it is on: the
            // retries pause (each slot turned away, refunded) and go on once it is off again.
            self.ctx.policy_relay || Config::is_proxy(),
            crate::get_udp_punch_enabled(),
            tcp_punch_allowed(),
            Client::webrtc_offer_allowed(self.ctx.policy_relay),
            Config::get_nat_type() == NatType::SYMMETRIC as i32,
            crate::sym_punch::plan::decide_for_retry(&self.ctx.peer, self.ctx.policy_relay).wanted,
        )
    }

    fn policy_forbids_direct(&self) -> bool {
        // Read from the session just now. A proxy that is on now but was not at login is in
        // `allowed`: it pauses the retries, where this ends them.
        self.ctx.policy_relay
    }

    fn ctx(&self) -> &DirectRetryCtx {
        &self.ctx
    }

    fn my_nat_type(&self) -> i32 {
        Config::get_nat_type()
    }

    async fn open_rendezvous(&self, encrypted: bool) -> ResultType<(Stream, SocketAddr)> {
        let mut socket = connect_tcp(&*self.rendezvous_server, CONNECT_TIMEOUT).await;
        for server in &self.servers {
            if socket.is_ok() {
                break;
            }
            socket = connect_tcp(&*check_port(server.clone(), RENDEZVOUS_PORT), CONNECT_TIMEOUT)
                .await;
        }
        let mut socket = socket?;
        if encrypted {
            // An offer lists this machine's addresses: never in the clear.
            secure_tcp_required(&mut socket, &self.ctx.key)
                .await
                .map_err(|e| anyhow!("WebRTC signalling cannot be encrypted: {e}"))?;
        } else if self.legacy_secure() {
            secure_tcp(&mut socket, &self.ctx.key)
                .await
                .map_err(|e| anyhow!("Failed to secure tcp: {e}"))?;
        }
        let addr = socket.local_addr();
        Ok((socket, addr))
    }

    async fn ask(
        &self,
        rv: &mut Stream,
        req: PunchHoleRequest,
        wait: Duration,
        session_key: &str,
    ) -> ResultType<Reply> {
        let mut msg = RendezvousMessage::new();
        msg.set_punch_hole_request(req);
        rv.send(&msg).await?;
        let deadline = Instant::now() + wait;
        let mut pending_ice = Vec::<String>::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(Reply::Timeout);
            }
            let ms = remaining.as_millis().clamp(1, u64::MAX as u128) as u64;
            let Some(msg_in) = crate::get_next_nonkeyexchange_msg(rv, Some(ms)).await else {
                return Ok(Reply::Timeout);
            };
            match msg_in.union {
                Some(rendezvous_message::Union::PunchHoleResponse(ph)) => {
                    return Ok(Reply::Punch(ph, pending_ice));
                }
                Some(rendezvous_message::Union::RelayResponse(_)) => return Ok(Reply::Relay),
                Some(rendezvous_message::Union::IceCandidate(ice)) => {
                    if Client::is_expected_webrtc_ice_candidate(&ice, session_key) {
                        if pending_ice.len() >= Client::MAX_PENDING_WEBRTC_ICE {
                            pending_ice.remove(0);
                        }
                        pending_ice.push(ice.candidate);
                    }
                }
                other => log::debug!("[CONN-MP] retry: unexpected rendezvous message {other:?}"),
            }
        }
    }

    async fn udp_nat(&self) -> ResultType<(Arc<UdpSocket>, u16)> {
        if udp_nat_unanswered_recently(&self.rendezvous_server) {
            bail!("the server did not answer the UDP NAT test recently");
        }
        let (socket, addr) = new_direct_udp_for_unverified(&self.rendezvous_server).await?;
        let port = Arc::new(Mutex::new(0u16));
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (sock, up, rs) = (socket.clone(), port.clone(), self.rendezvous_server.clone());
        tokio::spawn(async move {
            allow_err!(test_udp_uat(sock, addr, up, stop_rx, rs).await);
        });
        let from = Instant::now();
        while from.elapsed() < UDP_NAT_WAIT && *port.lock().unwrap() == 0 {
            hbb_common::sleep(0.01).await;
        }
        let _ = stop_tx.send(());
        let mapped = *port.lock().unwrap();
        Ok((socket, mapped))
    }

    async fn connect_udp(
        &self,
        udp: Arc<UdpSocket>,
        peer: SocketAddr,
        ms: u64,
    ) -> ResultType<(Stream, Option<KcpStream>)> {
        udp.connect(peer).await?;
        let (conn, kcp, _) = udp_nat_connect(udp, "UDP", ms).await?;
        Ok((conn, kcp))
    }

    async fn connect_tcp(&self, local: SocketAddr, peer: SocketAddr, ms: u64) -> ResultType<Stream> {
        connect_tcp_local(peer, Some(local), ms).await
    }

    async fn new_offer(&self) -> ResultType<OffererGuard> {
        Ok(OffererGuard::new(
            WebRTCStream::new("", self.ctx.policy_relay, CONNECT_TIMEOUT).await?,
        ))
    }

    fn offer_ids(&self, offer: &OffererGuard) -> (String, String) {
        offer
            .stream()
            .map(|s| (s.local_endpoint().to_owned(), s.session_key().to_owned()))
            .unwrap_or_default()
    }

    async fn connect_webrtc(
        &self,
        offer: OffererGuard,
        rv: Stream,
        answer: &str,
        pending_ice: Vec<String>,
        ms: u64,
    ) -> ResultType<(Stream, bool)> {
        // The guard stays armed over every await: a cancel or an error closes the pc.
        let webrtc = offer.stream().ok_or_else(|| anyhow!("no offerer"))?;
        webrtc.set_remote_endpoint(answer).await?;
        for candidate in pending_ice {
            allow_err!(webrtc.add_remote_ice_candidate(&candidate).await);
        }
        let session_key = webrtc.session_key().to_owned();
        let bridge = Client::spawn_webrtc_ice_bridge(
            rv,
            webrtc.take_local_ice_rx(),
            webrtc.clone(),
            self.ctx.peer.clone(),
            session_key,
        );
        let mut raced = webrtc.clone();
        let connected = raced.wait_connected(ms).await;
        let _ = bridge.send(());
        connected?;
        let relayed = raced.is_relayed().await.unwrap_or(true);
        // Adopted: the returned stream keeps the pc alive.
        let _ = offer.into_inner();
        Ok((Stream::WebRTC(raced), relayed))
    }

    async fn secure(&self, conn: &mut Stream, signed_pk: Vec<u8>) -> ResultType<Option<Vec<u8>>> {
        Client::secure_connection_with(&self.ctx.peer, signed_pk, &self.ctx.key, conn, false).await
    }

    async fn sym_hit(&self) -> ResultType<SymHit<Arc<UdpSocket>>> {
        let (hit, _, _) = Client::sym_punch_hit(
            &self.ctx.peer,
            &self.ctx.key,
            &self.ctx.token,
            self.ctx.conn_type,
            self.ctx.switch_code.clone(),
            self.rendezvous_server.clone(),
            self.servers.clone(),
            Arc::new(crate::sym_punch::leg::Progress::default()),
            Instant::now(),
        )
        .await?;
        hit.socket.connect(hit.peer).await?;
        Ok(SymHit { udp: hit.socket, peer: hit.peer, pk: hit.response.pk.into() })
    }

    fn sym_note(&self, result: Result<(), FailKind>) {
        use crate::sym_punch::plan;
        match result {
            Ok(()) => plan::note_success(&self.ctx.peer),
            Err(kind) => plan::note_failure(&self.ctx.peer, kind),
        }
    }

    fn is_secured(&self, conn: &Stream) -> bool {
        conn.is_secured()
    }

    fn discard(&self, conn: Stream) {
        if let Stream::WebRTC(s) = &conn {
            s.close_detached();
        }
    }
}

impl Client {
    /// Whether a WebRTC offer may be built: the initial connect's gate with the policy flag
    /// given.
    fn webrtc_offer_allowed(policy_relay: bool) -> bool {
        crate::get_webrtc_enabled()
            && !Config::is_proxy()
            && !(policy_relay && !WebRTCStream::has_turn_server())
    }

    /// The transports a retry may try now for this session; feed it to `DirectRetry::set_allowed`.
    pub(crate) async fn direct_retry_allowed(
        peer: &str,
        key: &str,
        token: &str,
        conn_type: ConnType,
        interface: &impl Interface,
    ) -> Allowed {
        match RealNet::new(peer, key, token, conn_type, interface).await {
            Ok(net) => net.allowed(),
            Err(_) => Allowed::default(),
        }
    }

    /// One in-session direct attempt of `kind` (UDP, TCP or WebRTC; sym has its own entry): a new
    /// secured stream and its path kind, to be attached through `spawn_attach`. Never asks for a
    /// relay, never logs in, leaves the session's UI state and channel monitor alone. Cancel by
    /// dropping the future; `Err(e).outcome()` is what the retry policy is told.
    pub(crate) async fn start_direct_retry(
        peer: &str,
        key: &str,
        token: &str,
        conn_type: ConnType,
        interface: &impl Interface,
        kind: RetryKind,
    ) -> Result<DirectLeg<Stream>, DirectRetryError> {
        let net = RealNet::new(peer, key, token, conn_type, interface).await?;
        run_direct_retry(&net, kind, ATTEMPT_BUDGET).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio;
    use std::{
        collections::VecDeque,
        sync::atomic::{AtomicUsize, Ordering},
    };

    type Log = Arc<Mutex<Vec<String>>>;

    /// Logs its drop: tells that a socket, connection or offerer was released.
    struct Tok(String, Log);

    impl Drop for Tok {
        fn drop(&mut self) {
            self.1.lock().unwrap().push(format!("drop {}", self.0));
        }
    }

    struct FakeNet {
        ctx: DirectRetryCtx,
        allowed: Allowed,
        replies: Mutex<VecDeque<Reply>>,
        hang_ask: bool,
        nat_port: u16,
        connect_ok: bool,
        secure_ok: bool,
        relayed: bool,
        log: Log,
        requests: Mutex<Vec<PunchHoleRequest>>,
        offers: AtomicUsize,
        rv_encrypted: Mutex<Vec<bool>>,
        ice_seen: Mutex<Vec<String>>,
        hang_sym: bool,
        secured: bool,
        forbid: bool,
        no_pk: bool,
        sym_fail: Option<FailKind>,
        sym_err: Option<&'static str>,
        sym_notes: Mutex<Vec<Result<(), FailKind>>>,
    }

    impl FakeNet {
        fn new(allowed: Allowed, replies: Vec<Reply>) -> Self {
            Self {
                ctx: DirectRetryCtx {
                    peer: "peer-id".into(),
                    key: "k".into(),
                    token: String::new(),
                    conn_type: ConnType::DEFAULT_CONN,
                    switch_code: String::new(),
                    force_relay: false,
                    policy_relay: false,
                },
                allowed,
                replies: Mutex::new(replies.into()),
                hang_ask: false,
                nat_port: 5000,
                connect_ok: true,
                secure_ok: true,
                relayed: false,
                log: Default::default(),
                requests: Default::default(),
                offers: AtomicUsize::new(0),
                rv_encrypted: Default::default(),
                ice_seen: Default::default(),
                hang_sym: false,
                secured: true,
                forbid: false,
                no_pk: false,
                sym_fail: None,
                sym_err: None,
                sym_notes: Default::default(),
            }
        }

        fn note(&self, s: &str) {
            self.log.lock().unwrap().push(s.to_owned());
        }

        fn calls(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
    }

    fn all() -> Allowed {
        Allowed { udp: true, tcp: true, webrtc: true, sym: true }
    }

    fn punch(udp: bool, answer: &str) -> Reply {
        let ph = PunchHoleResponse {
            socket_addr: AddrMangle::encode("203.0.113.7:21116".parse().unwrap()).into(),
            is_udp: udp,
            webrtc_sdp_answer: answer.into(),
            ..Default::default()
        };
        Reply::Punch(ph, vec!["cand".into()])
    }

    fn refused(code: punch_hole_response::Failure) -> Reply {
        Reply::Punch(PunchHoleResponse { failure: code.into(), ..Default::default() }, vec![])
    }

    #[async_trait]
    impl DirectNet for FakeNet {
        type Rv = Tok;
        type Udp = Tok;
        type Conn = Tok;
        type Offer = Tok;

        fn allowed(&self) -> Allowed {
            self.allowed
        }
        fn policy_forbids_direct(&self) -> bool {
            self.forbid
        }
        fn ctx(&self) -> &DirectRetryCtx {
            &self.ctx
        }
        fn my_nat_type(&self) -> i32 {
            NatType::ASYMMETRIC as i32
        }
        async fn open_rendezvous(&self, encrypted: bool) -> ResultType<(Tok, SocketAddr)> {
            self.note("open_rendezvous");
            self.rv_encrypted.lock().unwrap().push(encrypted);
            Ok((Tok("rv".into(), self.log.clone()), "10.0.0.2:40000".parse().unwrap()))
        }
        async fn ask(
            &self,
            _rv: &mut Tok,
            req: PunchHoleRequest,
            _wait: Duration,
            _key: &str,
        ) -> ResultType<Reply> {
            self.note("ask");
            self.requests.lock().unwrap().push(req);
            if self.hang_ask {
                std::future::pending::<()>().await;
            }
            Ok(self.replies.lock().unwrap().pop_front().expect("scripted reply"))
        }
        async fn udp_nat(&self) -> ResultType<(Tok, u16)> {
            self.note("udp_nat");
            Ok((Tok("udp".into(), self.log.clone()), self.nat_port))
        }
        async fn connect_udp(
            &self,
            _udp: Tok,
            _peer: SocketAddr,
            _ms: u64,
        ) -> ResultType<(Tok, Option<KcpStream>)> {
            self.note("connect_udp");
            if !self.connect_ok {
                bail!("udp connect failed");
            }
            Ok((Tok("conn".into(), self.log.clone()), None))
        }
        async fn connect_tcp(&self, local: SocketAddr, _peer: SocketAddr, _ms: u64) -> ResultType<Tok> {
            self.note(&format!("connect_tcp from {local}"));
            if !self.connect_ok {
                bail!("tcp connect failed");
            }
            Ok(Tok("conn".into(), self.log.clone()))
        }
        async fn new_offer(&self) -> ResultType<Tok> {
            let n = self.offers.fetch_add(1, Ordering::SeqCst) + 1;
            self.note(&format!("new_offer {n}"));
            Ok(Tok(format!("offer{n}"), self.log.clone()))
        }
        fn offer_ids(&self, offer: &Tok) -> (String, String) {
            (format!("sdp-{}", offer.0), format!("key-{}", offer.0))
        }
        async fn connect_webrtc(
            &self,
            offer: Tok,
            rv: Tok,
            answer: &str,
            pending_ice: Vec<String>,
            _ms: u64,
        ) -> ResultType<(Tok, bool)> {
            self.note(&format!("connect_webrtc {answer}"));
            *self.ice_seen.lock().unwrap() = pending_ice;
            drop(rv);
            if !self.connect_ok {
                drop(offer); // what the real one does on failure
                bail!("ice failed");
            }
            // Adopted: the offerer lives on in the stream.
            Ok((Tok(format!("conn-of-{}", offer.0), self.log.clone()), self.relayed))
        }
        async fn secure(&self, _c: &mut Tok, _pk: Vec<u8>) -> ResultType<Option<Vec<u8>>> {
            self.note("secure");
            if self.secure_ok {
                Ok((!self.no_pk).then(|| vec![1]))
            } else {
                bail!("bad identity")
            }
        }
        async fn sym_hit(&self) -> ResultType<SymHit<Tok>> {
            self.note("sym_hit");
            if self.hang_sym {
                std::future::pending::<()>().await;
            }
            if let Some(msg) = self.sym_err {
                bail!(msg);
            }
            if let Some(kind) = self.sym_fail {
                return Err(hbb_common::anyhow::Error::new(crate::sym_punch::leg::LegFail {
                    kind,
                    code: "no_hit",
                }));
            }
            Ok(SymHit {
                udp: Tok(format!("sym-udp{}", self.log.lock().unwrap().len()), self.log.clone()),
                peer: "203.0.113.9:6000".parse().unwrap(),
                pk: vec![7],
            })
        }
        fn sym_note(&self, result: Result<(), FailKind>) {
            self.sym_notes.lock().unwrap().push(result);
        }
        fn is_secured(&self, _c: &Tok) -> bool {
            self.secured
        }
        fn discard(&self, conn: Tok) {
            self.note("discard");
            drop(conn);
        }
    }

    async fn run(net: &FakeNet, kind: RetryKind) -> Result<DirectLeg<Tok>, DirectRetryError> {
        run_direct_retry(net, kind, ATTEMPT_BUDGET).await
    }

    fn no_relay(calls: &[String]) {
        // The trait has no relay and no login: all there is to see is what was called.
        assert!(
            calls.iter().all(|c| !c.contains("relay") && !c.contains("login")),
            "{calls:?}"
        );
    }

    #[test]
    fn mp2_policy_gates() {
        let a = |f, p, u, t, w, s| allowed_transports(f, p, u, t, w, s, false);
        assert_eq!(a(false, false, true, true, true, false), Allowed { sym: false, ..all() });
        // The symmetric punch follows its own gate, also under a ws forced relay, never under a
        // relay policy.
        let sym = |f, p| allowed_transports(f, p, true, true, true, false, true).sym;
        assert!(sym(false, false) && sym(true, false) && !sym(false, true));
        // Relay by policy (peer option, proxy): nothing direct, not even WebRTC.
        assert_eq!(a(false, true, true, true, true, false), Allowed::default());
        assert_eq!(a(true, true, true, true, true, false), Allowed::default());
        // ws forces the classic paths to relay; WebRTC's own ICE remains.
        assert_eq!(
            a(true, false, true, true, true, false),
            Allowed { udp: false, tcp: false, webrtc: true, sym: false }
        );
        // A symmetric NAT's UDP mapping is useless to the peer; off switches are respected.
        assert_eq!(
            a(false, false, true, false, false, true),
            Allowed { udp: false, tcp: false, webrtc: false, sym: false }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_udp_retry_never_requests_relay_or_login() {
        // Success: one request, with the mapped port and the direct-only mark; the UDP path.
        let net = FakeNet::new(all(), vec![punch(true, "")]);
        let leg = run(&net, RetryKind::Udp).await.ok().unwrap();
        assert_eq!(leg.kind, PathKind::Udp);
        assert_eq!(leg.pk, Some(vec![1]));
        assert_eq!(
            net.calls().iter().filter(|c| !c.starts_with("drop")).cloned().collect::<Vec<_>>(),
            ["udp_nat", "open_rendezvous", "ask", "connect_udp", "secure"]
        );
        {
            let reqs = net.requests.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0].udp_port, 5000);
            assert_eq!(reqs[0].id, "peer-id");
            assert!(reqs[0].webrtc_sdp_offer.is_empty());
            assert!(!reqs[0].unknown_fields().iter().next().is_none(), "direct-only mark");
        }
        no_relay(&net.calls());

        // The peer answers with a relay: refused, nothing connected, nothing secured.
        let net = FakeNet::new(all(), vec![Reply::Relay]);
        let e = run(&net, RetryKind::Udp).await.err().unwrap();
        assert!(matches!(e, DirectRetryError::Refused(_)), "{e}");
        assert_eq!(e.outcome(), Outcome::Failed);
        assert!(!net.calls().iter().any(|c| c == "connect_udp" || c == "secure"));
        no_relay(&net.calls());
        // Likewise a TCP or local answer (not for UDP), and a plain failure.
        for r in [punch(false, ""), refused(punch_hole_response::Failure::OFFLINE)] {
            let net = FakeNet::new(all(), vec![r]);
            let e = run(&net, RetryKind::Udp).await.err().unwrap();
            assert!(matches!(e, DirectRetryError::Refused(_)), "{e}");
            assert!(!net.calls().iter().any(|c| c == "connect_udp"));
        }

        // No answer within the attempt budget; the UDP socket and the rendezvous connection are
        // released.
        let mut net = FakeNet::new(all(), vec![]);
        net.hang_ask = true;
        let e = run(&net, RetryKind::Udp).await.err().unwrap();
        assert!(matches!(e, DirectRetryError::Timeout), "{e}");
        let calls = net.calls();
        assert!(calls.contains(&"drop udp".to_string()) && calls.contains(&"drop rv".to_string()));

        // Cancelled (the future dropped) while waiting: the same cleanup.
        let mut net = FakeNet::new(all(), vec![]);
        net.hang_ask = true;
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::select! {
            _ = run(&net, RetryKind::Udp) => panic!("hangs"),
            _ = async { tokio::task::yield_now().await; tx.send(()).ok(); rx.await.ok(); } => {}
        }
        let calls = net.calls();
        assert!(calls.contains(&"drop udp".to_string()) && calls.contains(&"drop rv".to_string()));

        // The NAT test unanswered: no request is even sent.
        let mut net = FakeNet::new(all(), vec![]);
        net.nat_port = 0;
        assert!(matches!(run(&net, RetryKind::Udp).await, Err(DirectRetryError::Refused(_))));
        assert!(net.requests.lock().unwrap().is_empty());

        // A key problem stops the retries; a connect failure only backs off.
        let net = FakeNet::new(all(), vec![refused(punch_hole_response::Failure::LICENSE_MISMATCH)]);
        let e = run(&net, RetryKind::Udp).await.err().unwrap();
        assert_eq!(e.outcome(), Outcome::AuthFailed);
        let mut net = FakeNet::new(all(), vec![punch(true, "")]);
        net.connect_ok = false;
        let e = run(&net, RetryKind::Udp).await.err().unwrap();
        assert_eq!(e.outcome(), Outcome::Failed);

        // Forced relay / proxy: nothing is opened at all, and the policy is told to stop.
        let mut net = FakeNet::new(all(), vec![]);
        net.forbid = true;
        let e = run(&net, RetryKind::Udp).await.err().unwrap();
        assert_eq!(e.outcome(), Outcome::Forbidden);
        assert!(net.calls().is_empty());
        // No transport usable at the moment (cache expired, cooldown): a pause, not the end.
        let net = FakeNet::new(Allowed::default(), vec![]);
        for kind in [RetryKind::Udp, RetryKind::Sym] {
            let e = run(&net, kind).await.err().unwrap();
            assert!(matches!(e, DirectRetryError::NotAllowed(_)), "{e}");
            assert_eq!(e.outcome(), Outcome::Failed);
        }
        assert!(net.calls().is_empty());
        // One transport off: not tried, not a stop.
        let net = FakeNet::new(Allowed { udp: false, ..all() }, vec![]);
        let e = run(&net, RetryKind::Udp).await.err().unwrap();
        assert!(matches!(e, DirectRetryError::NotAllowed(RetryKind::Udp)));
        assert_eq!(e.outcome(), Outcome::Failed);
        assert!(net.calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_tcp_retry_allows_tcp_without_relay_fallback() {
        // TCP is not the UDP leg: a TCP answer is taken (the UDP leg would refuse it), the
        // request has no UDP port and no direct-only mark, and the rendezvous socket is gone
        // before the punch binds its address.
        let net = FakeNet::new(all(), vec![punch(false, "")]);
        let leg = run(&net, RetryKind::Tcp).await.ok().unwrap();
        assert_eq!(leg.kind, PathKind::Tcp);
        assert_eq!(
            net.calls(),
            [
                "open_rendezvous",
                "ask",
                "drop rv",
                "connect_tcp from 10.0.0.2:40000",
                "secure"
            ]
        );
        {
            let reqs = net.requests.lock().unwrap();
            assert_eq!(reqs[0].udp_port, 0);
            assert!(reqs[0].webrtc_sdp_offer.is_empty());
            assert!(reqs[0].unknown_fields().iter().next().is_none());
        }
        assert_eq!(*net.rv_encrypted.lock().unwrap(), [false]);

        // A relay answer is refused, the punch failing is a failure: neither asks for a relay.
        let net = FakeNet::new(all(), vec![Reply::Relay]);
        assert!(matches!(run(&net, RetryKind::Tcp).await, Err(DirectRetryError::Refused(_))));
        no_relay(&net.calls());
        assert!(!net.calls().iter().any(|c| c.starts_with("connect_tcp")));
        let mut net = FakeNet::new(all(), vec![punch(false, "")]);
        net.connect_ok = false;
        let e = run(&net, RetryKind::Tcp).await.err().unwrap();
        assert_eq!(e.outcome(), Outcome::Failed);
        no_relay(&net.calls());
        assert_eq!(net.requests.lock().unwrap().len(), 1);

        // The secure handshake fails (a middlebox answered): the stream is discarded, backoff,
        // and still no relay.
        let mut net = FakeNet::new(all(), vec![punch(false, "")]);
        net.secure_ok = false;
        let e = run(&net, RetryKind::Tcp).await.err().unwrap();
        assert_eq!(e.outcome(), Outcome::Failed);
        assert!(net.calls().contains(&"discard".to_string()));
        assert!(net.calls().contains(&"drop conn".to_string()));
        no_relay(&net.calls());
        assert_eq!(net.requests.lock().unwrap().len(), 1);

        // No answer in time.
        let mut net = FakeNet::new(all(), vec![]);
        net.hang_ask = true;
        assert!(matches!(run(&net, RetryKind::Tcp).await, Err(DirectRetryError::Timeout)));
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_webrtc_retry_uses_fresh_identity_and_cancels() {
        // Two attempts: two offerers, two session keys, two offers on the wire; the rendezvous
        // connection is keyed.
        let net = FakeNet::new(all(), vec![punch(false, "ans"), punch(false, "ans")]);
        let a = run(&net, RetryKind::WebRtc).await.ok().unwrap();
        let b = run(&net, RetryKind::WebRtc).await.ok().unwrap();
        assert_eq!((a.kind, b.kind), (PathKind::WebRtc, PathKind::WebRtc));
        {
            let reqs = net.requests.lock().unwrap();
            assert_eq!(reqs[0].webrtc_sdp_offer, "sdp-offer1");
            assert_eq!(reqs[1].webrtc_sdp_offer, "sdp-offer2");
            assert_eq!(reqs[0].udp_port, 0);
        }
        assert_eq!(*net.rv_encrypted.lock().unwrap(), [true, true]);
        // The candidates collected while waiting go to the new connection.
        assert_eq!(*net.ice_seen.lock().unwrap(), ["cand"]);
        assert!(net.calls().contains(&"connect_webrtc ans".to_string()));
        no_relay(&net.calls());

        // ICE ended on a TURN pair: that is the relay again; discarded, not attached.
        let mut net = FakeNet::new(all(), vec![punch(false, "ans")]);
        net.relayed = true;
        let e = run(&net, RetryKind::WebRtc).await.err().unwrap();
        assert!(matches!(e, DirectRetryError::Refused(_)), "{e}");
        assert!(net.calls().contains(&"discard".to_string()));
        assert!(!net.calls().contains(&"secure".to_string()));

        // No answer to the offer: the offerer is closed (dropped) at once.
        let net = FakeNet::new(all(), vec![punch(false, "")]);
        assert!(matches!(run(&net, RetryKind::WebRtc).await, Err(DirectRetryError::Refused(_))));
        assert!(net.calls().contains(&"drop offer1".to_string()));
        assert!(!net.calls().iter().any(|c| c.starts_with("connect_webrtc")));

        // A relay answer likewise; and the offerer of a failed ICE.
        let net = FakeNet::new(all(), vec![Reply::Relay]);
        assert!(run(&net, RetryKind::WebRtc).await.is_err());
        assert!(net.calls().contains(&"drop offer1".to_string()));
        no_relay(&net.calls());
        let mut net = FakeNet::new(all(), vec![punch(false, "ans")]);
        net.connect_ok = false;
        assert!(run(&net, RetryKind::WebRtc).await.is_err());
        assert!(net.calls().contains(&"drop offer1".to_string()));

        // Cancelled while waiting for the answer: the offerer and the connection are released.
        let mut net = FakeNet::new(all(), vec![]);
        net.hang_ask = true;
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::select! {
            _ = run(&net, RetryKind::WebRtc) => panic!("hangs"),
            _ = async { tokio::task::yield_now().await; tx.send(()).ok(); rx.await.ok(); } => {}
        }
        let calls = net.calls();
        assert!(calls.contains(&"drop offer1".to_string()), "{calls:?}");
        assert!(calls.contains(&"drop rv".to_string()), "{calls:?}");

        // The secure handshake of the new stream fails: the whole stream is discarded.
        let mut net = FakeNet::new(all(), vec![punch(false, "ans")]);
        net.secure_ok = false;
        assert!(run(&net, RetryKind::WebRtc).await.is_err());
        assert!(net.calls().contains(&"discard".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_sym_retry_respects_gate_and_counts_once() {
        // Gate off (the option, the NAT class, the failure memory said no): nothing runs and
        // nothing is counted.
        let net = FakeNet::new(Allowed { sym: false, ..all() }, vec![]);
        let e = run(&net, RetryKind::Sym).await.err().unwrap();
        assert!(matches!(e, DirectRetryError::NotAllowed(RetryKind::Sym)));
        assert!(net.calls().is_empty() && net.sym_notes.lock().unwrap().is_empty());

        // A win: its own punch (no classic request), the UDP leg's connect and secure after it,
        // counted once as a success.
        let net = FakeNet::new(all(), vec![]);
        let leg = run(&net, RetryKind::Sym).await.ok().unwrap();
        assert_eq!((leg.kind, leg.pk), (PathKind::Udp, Some(vec![1])));
        let calls: Vec<_> = net.calls().into_iter().filter(|c| !c.starts_with("drop")).collect();
        assert_eq!(calls, ["sym_hit", "connect_udp", "secure"]);
        assert!(net.requests.lock().unwrap().is_empty());
        assert_eq!(*net.sym_notes.lock().unwrap(), [Ok(())]);
        no_relay(&net.calls());

        // Failures count once each, with the kind the punch gave (it keeps the target away for
        // the memory's TTL); the policy backs off.
        let mut net = FakeNet::new(all(), vec![]);
        net.sym_fail = Some(FailKind::PeerNotCone);
        let e = run(&net, RetryKind::Sym).await.err().unwrap();
        assert_eq!(e.outcome(), Outcome::Failed);
        assert_eq!(*net.sym_notes.lock().unwrap(), [Err(FailKind::PeerNotCone)]);
        // After the hit: the connect or the handshake failing is an ordinary failure.
        let mut net = FakeNet::new(all(), vec![]);
        net.connect_ok = false;
        assert!(run(&net, RetryKind::Sym).await.is_err());
        assert_eq!(*net.sym_notes.lock().unwrap(), [Err(FailKind::Other)]);
        let mut net = FakeNet::new(all(), vec![]);
        net.secure_ok = false;
        assert!(run(&net, RetryKind::Sym).await.is_err());
        assert_eq!(*net.sym_notes.lock().unwrap(), [Err(FailKind::Other)]);
        assert!(net.calls().contains(&"discard".to_string()));
        // The budget ran out: one failure.
        let mut net = FakeNet::new(all(), vec![]);
        net.hang_sym = true;
        assert!(matches!(run(&net, RetryKind::Sym).await, Err(DirectRetryError::Timeout)));
        assert_eq!(*net.sym_notes.lock().unwrap(), [Err(FailKind::Other)]);

        // Cancelled mid-punch: dropped, not counted.
        let mut net = FakeNet::new(all(), vec![]);
        net.hang_sym = true;
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::select! {
            _ = run(&net, RetryKind::Sym) => panic!("hangs"),
            _ = async { tokio::task::yield_now().await; tx.send(()).ok(); rx.await.ok(); } => {}
        }
        assert!(net.sym_notes.lock().unwrap().is_empty());

        // Each attempt punches anew (the real punch draws a new tid per call), memory kept.
        let net = FakeNet::new(all(), vec![]);
        run(&net, RetryKind::Sym).await.ok().unwrap();
        run(&net, RetryKind::Sym).await.ok().unwrap();
        assert_eq!(net.calls().iter().filter(|c| *c == "sym_hit").count(), 2);
        assert_eq!(net.sym_notes.lock().unwrap().len(), 2);
    }

    #[test]
    fn mp2_retry_legs_map_back_to_their_path_kind() {
        use crate::session::attach::leg_kind;
        for kind in [PathKind::Udp, PathKind::Tcp, PathKind::WebRtc] {
            assert_eq!(leg_kind(true, path_label(kind)), Some(kind));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_unsecured_retry_stream_is_never_returned() {
        // The handshake "succeeded" without a verified identity: no pk, or not secured. Both are
        // an authentication failure, and the stream is released, for every transport.
        for kind in [RetryKind::Udp, RetryKind::Tcp, RetryKind::WebRtc, RetryKind::Sym] {
            let reply = match kind {
                RetryKind::Udp => punch(true, ""),
                RetryKind::WebRtc => punch(false, "ans"),
                _ => punch(false, ""),
            };
            let mut net = FakeNet::new(all(), vec![reply]);
            net.secured = false;
            let e = run(&net, kind).await.err().unwrap();
            assert_eq!(e.outcome(), Outcome::AuthFailed, "{kind:?}: {e}");
            assert!(net.calls().contains(&"discard".to_string()), "{kind:?}");
        }
        // A secured stream without the peer's key (the signed id was missing) is as bad.
        let mut net = FakeNet::new(all(), vec![punch(true, "")]);
        net.no_pk = true;
        let e = run(&net, RetryKind::Udp).await.err().unwrap();
        assert_eq!(e.outcome(), Outcome::AuthFailed);
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_proxy_policy_is_checked_at_every_attempt() {
        // The first attempt is allowed; the proxy is switched on; the next attempt opens nothing
        // (no UDP socket, no NAT probe, no rendezvous connection) and the retries stop.
        let mut net = FakeNet::new(all(), vec![punch(true, "")]);
        assert!(run(&net, RetryKind::Udp).await.is_ok());
        let before = net.calls().len();
        net.forbid = true;
        net.replies.lock().unwrap().push_back(punch(true, ""));
        for kind in [RetryKind::Udp, RetryKind::Sym] {
            let e = run(&net, kind).await.err().unwrap();
            assert_eq!(e.outcome(), Outcome::Forbidden, "{kind:?}");
        }
        assert_eq!(net.calls().len(), before, "nothing was opened");
        assert!(net.sym_notes.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn mp2_sym_license_errors_are_auth_failures() {
        for msg in ["Key mismatch", "Key overuse"] {
            let mut net = FakeNet::new(all(), vec![]);
            net.sym_err = Some(msg);
            let e = run(&net, RetryKind::Sym).await.err().unwrap();
            assert_eq!(e.outcome(), Outcome::AuthFailed, "{msg}");
        }
        // Any other text of the punch is an ordinary failure.
        let mut net = FakeNet::new(all(), vec![]);
        net.sym_err = Some("other punch hole failure");
        let e = run(&net, RetryKind::Sym).await.err().unwrap();
        assert_eq!(e.outcome(), Outcome::Failed);
    }
}
