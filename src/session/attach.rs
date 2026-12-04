//! Attach requests of further paths.
//!
//! Client: `attach_client` runs on a leg's stream that has done the transport's own secure
//! handshake already (and has been answered by the controlled side's connection like any
//! other: its `Hash` is passed over), says it is no login, proves the session secret and gets a path id; no login is made.
//! Server: `serve` checks an attach that opened a connection and `Reserved::complete` hands the
//! stream to the session's existing `Connection`.

use std::{sync::Arc, time::{Duration, Instant}};

use base::message_proto::{multipath_message::Union, Message, MpRefusal};
use base::message_proto::MpAttachInit;
use hbb_common::{
    anyhow::bail, bytes::Bytes, futures::future::BoxFuture, log, protobuf::Message as _, tokio,
    ResultType, Stream,
};

use super::{
    auth::{make_hello, AttachError, SessionId, CHALLENGE_LEN},
    bind::AttachParams,
    mux::PathIo,
    path::{PathId, PathKind},
    registry::{AttachHandle, Registry},
    wire,
};
use crate::kcp_stream::KcpStream;

/// How long each step of an attach (challenge, ack) may take.
pub const STEP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum AttachFailure {
    Io(String),
    TimedOut,
    /// The controlled side said no (the reason, when it is one we know).
    Refused(Option<MpRefusal>),
    /// A reply that is not what the step expects.
    Unexpected,
}

/// What kind of path a finished leg is, when it may be attached: direct ones only. A relay, and
/// WebRTC through a TURN server (`direct == false`), are not (a relay standby is `late_leg_kind`'s).
pub fn leg_kind(direct: bool, stream_type: &str) -> Option<PathKind> {
    if !direct {
        return None;
    }
    match stream_type {
        "TCP" => Some(PathKind::Tcp),
        "UDP" => Some(PathKind::Udp),
        "WebRTC" => Some(PathKind::WebRtc),
        _ => None,
    }
}

/// Like `leg_kind`, for a late leg of the initial connect that may also become the session's
/// relay standby: the one relay leg of a v2 session whose login path is direct. `relay_free`: the
/// session has no relay path and has not attached one before. A TURN-carried WebRTC leg is not a
/// relay of this kind (it is no "Relay" or "WebSocket" stream).
pub fn late_leg_kind(direct: bool, stream_type: &str, v2: bool, relay_free: bool) -> Option<PathKind> {
    leg_kind(direct, stream_type).or_else(|| {
        (v2 && relay_free && !direct && matches!(stream_type, "Relay" | "WebSocket"))
            .then_some(PathKind::Relay)
    })
}

/// Whether a stream may carry an attach (either side): its handshake secured it, which also
/// means the peer's identity was verified. The handshake otherwise "succeeds" without that (no
/// signed id, or one that does not check out) and then whoever is on the path could strip the
/// signature and relay the attach challenge and proof.
pub fn may_attach(stream: &Stream) -> bool {
    stream.is_secured()
}

/// A leg's stream with whatever must stay alive with it (the KCP session's handle).
pub struct LegIo {
    pub stream: Stream,
    _kcp: Option<KcpStream>,
}

impl LegIo {
    pub fn new(stream: Stream, kcp: Option<KcpStream>) -> Self {
        Self { stream, _kcp: kcp }
    }
}

impl PathIo for LegIo {
    fn send_message(&mut self, bytes: Bytes) -> BoxFuture<'_, ResultType<()>> {
        self.stream.send_message(bytes)
    }

    fn next_message(
        &mut self,
    ) -> BoxFuture<'_, Option<Result<hbb_common::bytes::BytesMut, std::io::Error>>> {
        self.stream.next_message()
    }

    fn set_send_timeout(&mut self, ms: u64) {
        PathIo::set_send_timeout(&mut self.stream, ms)
    }

    fn set_raw(&mut self) {
        PathIo::set_raw(&mut self.stream)
    }

    fn set_max_packet_length(&mut self, n: usize) {
        PathIo::set_max_packet_length(&mut self.stream, n)
    }

    fn flush(&mut self, within: Duration) -> BoxFuture<'_, ()> {
        PathIo::flush(&mut self.stream, within)
    }

    fn linger(&mut self, within: Duration) -> BoxFuture<'_, ()> {
        PathIo::linger(&mut self.stream, within)
    }

    fn rx_progress(&self) -> Option<u64> {
        PathIo::rx_progress(&self.stream)
    }

    fn pending_rx_bytes(&self) -> usize {
        PathIo::pending_rx_bytes(&self.stream)
    }
}

async fn send(io: &mut impl PathIo, msg: &Message) -> Result<(), AttachFailure> {
    let bytes = msg.write_to_bytes().map_err(|e| AttachFailure::Io(e.to_string()))?;
    io.send_message(Bytes::from(bytes))
        .await
        .map_err(|e| AttachFailure::Io(e.to_string()))
}

async fn read_mp(
    io: &mut impl PathIo,
    wait: Duration,
) -> Result<base::message_proto::MultipathMessage, AttachFailure> {
    read_mp_skipping(io, wait, 0).await
}

/// Like `read_mp`, passing over up to `skip` messages that are valid but not multipath: the
/// controlled side's connection speaks first (its `Hash`) on every path, an attach included.
async fn read_mp_skipping(
    io: &mut impl PathIo,
    wait: Duration,
    skip: usize,
) -> Result<base::message_proto::MultipathMessage, AttachFailure> {
    let mut skipped = 0;
    loop {
        let bytes = match tokio::time::timeout(wait, io.next_message()).await {
            Err(_) => return Err(AttachFailure::TimedOut),
            Ok(None) => return Err(AttachFailure::Io("closed".into())),
            Ok(Some(Err(e))) => return Err(AttachFailure::Io(e.to_string())),
            Ok(Some(Ok(b))) => b,
        };
        match Message::parse_from_bytes(&bytes).ok().and_then(|m| m.union) {
            Some(base::message_proto::message::Union::Multipath(mp)) => return Ok(mp),
            Some(_) if skipped < skip => skipped += 1,
            _ => return Err(AttachFailure::Unexpected),
        }
    }
}

/// Most messages a client passes over (the controlled side's `Hash`, and a little more) before
/// the first multipath reply.
const CLIENT_SKIP: usize = 4;

fn refused(a: &base::message_proto::MpAttachAck) -> AttachFailure {
    AttachFailure::Refused(a.reason.enum_value().ok())
}

/// The client's side of an attach on `io`: init, challenge, hello with the proof, ack. Returns the
/// path id the controlled side gave. No login is sent.
pub async fn attach_client(
    io: &mut impl PathIo,
    p: &AttachParams,
    kind: PathKind,
    wait: Duration,
) -> Result<PathId, AttachFailure> {
    send(io, &wire::attach_init(&p.session_id, p.version)).await?;
    let challenge = match read_mp_skipping(io, wait, CLIENT_SKIP).await?.union {
        Some(Union::AttachChallenge(c)) => {
            <[u8; CHALLENGE_LEN]>::try_from(&c.challenge[..]).map_err(|_| AttachFailure::Unexpected)?
        }
        Some(Union::AttachAck(a)) => return Err(refused(&a)),
        _ => return Err(AttachFailure::Unexpected),
    };
    let hello = make_hello(&p.key, challenge, p.session_id, &p.client_id, kind, p.version);
    send(io, &wire::attach_hello(&hello)).await?;
    match read_mp_skipping(io, wait, CLIENT_SKIP).await?.union {
        Some(Union::AttachAck(a)) if a.accepted => Ok(PathId(a.path_id)),
        Some(Union::AttachAck(a)) => Err(refused(&a)),
        _ => Err(AttachFailure::Unexpected),
    }
}

/// A verified attach that has its place in the session: what is left is the ack and the hand-over.
pub struct Reserved {
    handle: Arc<AttachHandle>,
    pub id: PathId,
    pub kind: PathKind,
}

struct ForgetChallenge {
    session: Arc<AttachHandle>,
    challenge: [u8; CHALLENGE_LEN],
}

impl Drop for ForgetChallenge {
    fn drop(&mut self) {
        self.session.cancel_challenge(&self.challenge);
    }
}

/// Why nothing is handed over: the peer was told ('refused') or the connection broke.
async fn refuse(io: &mut impl PathIo, e: AttachError) -> ResultType<Option<Reserved>> {
    log::info!("[CONN-MP] attach refused: {e:?}");
    io.send_message(Bytes::from(wire::attach_refused(e).write_to_bytes()?)).await?;
    Ok(None)
}

/// The controlled side's handling of an `MpAttachInit` that opened a connection: finds the
/// session, challenges, checks the proof and the path limit. Every refusal is answered with its
/// type and gives `Ok(None)`; no `Connection` is involved. `wait` bounds the hello.
pub async fn serve(
    io: &mut impl PathIo,
    init: &MpAttachInit,
    registry: &Registry,
    wait: Duration,
) -> ResultType<Option<Reserved>> {
    let Some(session) = SessionId::from_slice(&init.session_id).and_then(|id| registry.lookup(&id))
    else {
        log::info!("[CONN-MP] attach for an unknown session");
        return refuse(io, AttachError::SessionMismatch).await;
    };
    log::info!("[CONN-MP] attach for session {:?}, version {}", session.session_id(), init.version);
    if init.version != session.version() {
        return refuse(io, AttachError::UnsupportedVersion).await;
    }
    let challenge = match session.issue_challenge(Instant::now()) {
        Ok(c) => c,
        Err(e) => return refuse(io, e).await,
    };
    // Whatever way this ends, the challenge is not left behind (verifying spends it already).
    let _forget = ForgetChallenge { session: session.clone(), challenge: challenge.bytes };
    io.send_message(Bytes::from(wire::attach_challenge(&challenge).write_to_bytes()?)).await?;
    let hello = match read_mp(io, wait).await {
        Ok(mp) => match mp.union {
            Some(Union::AttachHello(h)) => wire::decode_hello(&h),
            _ => None,
        },
        Err(AttachFailure::Unexpected) => None,
        Err(e) => bail!("attach: no hello ({e:?})"),
    };
    let Some(hello) = hello else {
        return refuse(io, AttachError::BadProof).await;
    };
    if let Err(e) = session.verify(Instant::now(), &hello) {
        return refuse(io, e).await;
    }
    // The proof binds the kind. A path of the relay kind is accepted only as the standby of a v2
    // session (`reserve` decides).
    match session.reserve(hello.path_kind) {
        Ok(id) => Ok(Some(Reserved { handle: session, id, kind: hello.path_kind })),
        Err(e) => refuse(io, e).await,
    }
}

/// Serves an attach on a stream whose first message (`init`) has been read: to its refusal, or
/// to the hand-over of the stream to the session's connection.
pub async fn serve_stream(
    mut stream: Stream,
    init: &MpAttachInit,
    registry: &Registry,
    wait: Duration,
    closer: Option<&super::registry::Closer>,
) -> ResultType<()> {
    if !may_attach(&stream) {
        // Not even a challenge goes out on a connection that is not secured.
        refuse(&mut stream, AttachError::BadProof).await?;
        return Ok(());
    }
    if let Some(reserved) = serve(&mut stream, init, registry, wait).await? {
        reserved.complete(stream, closer)?;
    }
    Ok(())
}

impl Reserved {
    /// Gives the stream to the session's connection, which takes the path in (`join`). No second
    /// connection, no login, no prompt: the path joins the session that is there. The peer is not
    /// told yet: the ack goes out only when the connection has the path (`join`), so a session
    /// that ended in between is never acked. Gives `Err` (the place is free again) when the
    /// session is closing or its connection is gone.
    pub fn complete(self, stream: Stream, closer: Option<&super::registry::Closer>) -> ResultType<()> {
        match self.handle.deliver(self.id, self.kind, stream, closer) {
            Ok(()) => Ok(()),
            Err(_stream) => bail!("the session ended before the path could join it"),
        }
    }
}

/// The connection's side of an attach: it has the path, so the peer is told, and the path leaves
/// the limits of an unauthenticated one. An error means the path is not usable (and is dropped,
/// which frees its place).
pub async fn join(mut path: super::registry::AttachedPath) -> ResultType<super::registry::AttachedPath> {
    path.stream.send(&wire::attach_accepted(path.id)).await?;
    path.stream.set_max_packet_length(usize::MAX);
    log::info!("[CONN-MP] path {} ({:?}) accepted", path.id.0, path.kind);
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        auth::{AttachError, AttachLimits, AttachVerifier},
        bind::ClientBind,
    };
    use hbb_common::{bytes::BytesMut, tokio::sync::mpsc};
    use std::{io, time::Instant};

    /// One end of an in-memory path pair.
    struct End {
        tx: mpsc::UnboundedSender<BytesMut>,
        rx: mpsc::UnboundedReceiver<BytesMut>,
        sent: Vec<Message>,
    }

    fn pair() -> (End, End) {
        let (a_tx, b_rx) = mpsc::unbounded_channel();
        let (b_tx, a_rx) = mpsc::unbounded_channel();
        (
            End { tx: a_tx, rx: a_rx, sent: vec![] },
            End { tx: b_tx, rx: b_rx, sent: vec![] },
        )
    }

    impl PathIo for End {
        fn send_message(&mut self, bytes: Bytes) -> BoxFuture<'_, ResultType<()>> {
            Box::pin(async move {
                if let Ok(m) = Message::parse_from_bytes(&bytes) {
                    self.sent.push(m);
                }
                let _ = self.tx.send(BytesMut::from(&bytes[..]));
                Ok(())
            })
        }
        fn next_message(&mut self) -> BoxFuture<'_, Option<Result<BytesMut, io::Error>>> {
            Box::pin(async move { self.rx.recv().await.map(Ok) })
        }
    }

    fn params() -> (ClientBind, AttachParams) {
        let b = ClientBind::start(1, 1).unwrap();
        let p = b.attach_params("me".into());
        (b, p)
    }

    /// A controlled side that does what the server will: challenge, verify, ack.
    async fn serve(mut end: End, p: AttachParams, server_client_id: &'static str, accept: bool) {
        let mut v = AttachVerifier::new(
            p.session_id,
            server_client_id.into(),
            p.key.clone(),
            p.version,
            AttachLimits::default(),
        );
        let init = read_mp(&mut end, STEP_TIMEOUT).await.unwrap();
        assert!(matches!(init.union, Some(Union::AttachInit(_))));
        let ch = v.issue_challenge(Instant::now()).unwrap();
        send(&mut end, &wire::attach_challenge(&ch)).await.unwrap();
        let hello = match read_mp(&mut end, STEP_TIMEOUT).await.unwrap().union {
            Some(Union::AttachHello(h)) => wire::decode_hello(&h).unwrap(),
            _ => panic!("no hello"),
        };
        let reply = match v.verify(Instant::now(), &hello) {
            Ok(()) if accept => wire::attach_accepted(PathId(2)),
            Ok(()) => wire::attach_refused(AttachError::TooManyOutstanding),
            Err(e) => wire::attach_refused(e),
        };
        send(&mut end, &reply).await.unwrap();
    }

    #[tokio::test]
    async fn attach_gets_a_path_id_without_any_login() {
        let (c, s) = pair();
        let (_b, p) = params();
        let sp = p.clone();
        let server = tokio::spawn(serve(s, sp, "me", true));
        let mut c = c;
        let id = attach_client(&mut c, &p, PathKind::Tcp, STEP_TIMEOUT).await.unwrap();
        server.await.unwrap();
        assert_eq!(id, PathId(2));
        // Exactly init and hello went out: never a LoginRequest.
        assert_eq!(c.sent.len(), 2);
        assert!(c.sent.iter().all(|m| wire::multipath(m).is_some()));
    }

    #[tokio::test]
    async fn refusals_are_typed_and_the_wrong_proof_is_one() {
        // The server knows the client under another id: the proof does not verify.
        let (c, s) = pair();
        let (_b, p) = params();
        let sp = p.clone();
        let server = tokio::spawn(serve(s, sp, "someone else", true));
        let mut c = c;
        let err = attach_client(&mut c, &p, PathKind::Udp, STEP_TIMEOUT).await.unwrap_err();
        server.await.unwrap();
        assert!(matches!(err, AttachFailure::Refused(Some(MpRefusal::MpRefusalBadProof))), "{err:?}");

        let (c, s) = pair();
        let sp = p.clone();
        let server = tokio::spawn(serve(s, sp, "me", false));
        let mut c = c;
        let err = attach_client(&mut c, &p, PathKind::Udp, STEP_TIMEOUT).await.unwrap_err();
        server.await.unwrap();
        assert!(matches!(err, AttachFailure::Refused(Some(MpRefusal::MpRefusalLimit))), "{err:?}");
    }

    #[tokio::test]
    async fn an_early_refusal_and_silence_and_garbage_fail_cleanly() {
        let (_b, p) = params();
        // Refused at once, in place of a challenge.
        let (mut c, mut s) = pair();
        s.tx.send(BytesMut::from(
            &wire::attach_refused(AttachError::SessionMismatch).write_to_bytes().unwrap()[..],
        ))
        .unwrap();
        let err = attach_client(&mut c, &p, PathKind::Tcp, STEP_TIMEOUT).await.unwrap_err();
        assert!(matches!(err, AttachFailure::Refused(Some(MpRefusal::MpRefusalUnknownSession))));
        let _ = &mut s;
        // Nothing comes back.
        let (mut c, _s) = pair();
        let err = attach_client(&mut c, &p, PathKind::Tcp, Duration::from_millis(30)).await.unwrap_err();
        assert!(matches!(err, AttachFailure::TimedOut));
        // The peer hangs up / says something else.
        let (mut c, s) = pair();
        drop(s);
        assert!(matches!(
            attach_client(&mut c, &p, PathKind::Tcp, STEP_TIMEOUT).await.unwrap_err(),
            AttachFailure::Io(_)
        ));
        let (mut c, s) = pair();
        s.tx.send(BytesMut::from(&b"\xff\xff"[..])).unwrap();
        assert!(matches!(
            attach_client(&mut c, &p, PathKind::Tcp, STEP_TIMEOUT).await.unwrap_err(),
            AttachFailure::Unexpected
        ));
    }

    #[test]
    fn only_direct_kinds_attach() {
        assert_eq!(leg_kind(true, "TCP"), Some(PathKind::Tcp));
        assert_eq!(leg_kind(true, "UDP"), Some(PathKind::Udp));
        assert_eq!(leg_kind(true, "WebRTC"), Some(PathKind::WebRtc));
        assert_eq!(leg_kind(false, "WebRTC"), None, "WebRTC through TURN");
        assert_eq!(leg_kind(false, "Relay"), None);
        assert_eq!(leg_kind(true, "Relay"), None);
        assert_eq!(leg_kind(false, "WebSocket"), None);
        assert_eq!(leg_kind(false, "TCP"), None);
    }

    /// A connected loopback stream: an attach that is accepted hands one over.
    async fn loopback() -> Stream {
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false).await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let far = hbb_common::socket_client::connect_tcp(host, 3000).await.unwrap();
        let (near, addr) = listener.accept().await.unwrap();
        // Keep the far end alive for the test's length.
        std::mem::forget(far);
        Stream::Tcp(hbb_common::tcp::FramedStream::from(near, addr))
    }

    /// The controlled side of one attach connection: reads the init, serves it.
    async fn serve_one(
        end: &mut End,
        registry: &Registry,
    ) -> Option<Reserved> {
        let init = match read_mp(end, STEP_TIMEOUT).await.unwrap().union {
            Some(Union::AttachInit(i)) => i,
            other => panic!("{other:?}"),
        };
        super::serve(end, &init, registry, STEP_TIMEOUT).await.unwrap()
    }

    fn challenge_of(m: &Message) -> Vec<u8> {
        match &wire::multipath(m).unwrap().union {
            Some(Union::AttachChallenge(c)) => c.challenge.to_vec(),
            other => panic!("{other:?}"),
        }
    }

    fn hello_of(m: &Message) -> base::message_proto::MpAttachHello {
        match &wire::multipath(m).unwrap().union {
            Some(Union::AttachHello(h)) => h.clone(),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn mp2_repeated_fresh_attach_survives_path_death() {
        use crate::session::{auth::AttachLimits, bind::server_accept, path::PathKind};
        // A bound session on the controlled side, its login path on a relay.
        let client = ClientBind::start(2, 2).unwrap();
        let bind = wire::multipath(&client.message()).unwrap().bind().clone();
        let registry = Registry::new();
        let (_reg, mut delivered) = registry
            .register(
                server_accept(2, 2, false, &bind).unwrap(),
                "me".into(),
                7,
                4,
                PathKind::Relay,
                AttachLimits::default(),
            )
            .unwrap();
        let handle = registry.lookup(&client.session_id).unwrap();
        let initial = handle.take_initial_slot().unwrap();
        let p = client.attach_params("me".into());
        assert_eq!(handle.path_count(), 1);

        let mut challenges = Vec::new();
        let mut nonces = Vec::new();
        let mut proofs = Vec::new();
        let mut ids = Vec::new();
        let mut first_hello = None;
        let kinds = [PathKind::Udp, PathKind::Tcp, PathKind::WebRtc];
        for round in 0..7 {
            let kind = kinds[round % kinds.len()];
            let (c, mut s) = pair();
            let params = p.clone();
            let client_task = tokio::spawn(async move {
                let mut c = c;
                let got = attach_client(&mut c, &params, kind, STEP_TIMEOUT).await;
                (got, c)
            });
            let reserved = serve_one(&mut s, &registry).await;
            reserved.expect("accepted").complete(loopback().await, None).unwrap();
            let path = delivered.recv().await.expect("delivered once");
            let path = join(path).await.expect("joined");
            assert_eq!(handle.path_count(), 2, "the login path and this one: no slot leaks");
            // The connection's ack (here on the in-memory end) gives the client its path id.
            send(&mut s, &wire::attach_accepted(path.id)).await.unwrap();
            let (got, c) = client_task.await.unwrap();
            assert_eq!(got.unwrap(), path.id);
            ids.push(path.id.0);
            // Fresh challenge, nonce and proof every time.
            challenges.push(challenge_of(&s.sent[0]));
            let hello = hello_of(&c.sent[1]);
            nonces.push(hello.nonce.to_vec());
            proofs.push(hello.proof.to_vec());
            if first_hello.is_none() {
                first_hello = Some(c.sent[1].clone());
            }
            // No login anywhere: everything the client sent is multipath.
            assert!(c.sent.iter().all(|m| wire::multipath(m).is_some()));
            // Nothing further is delivered for a path that is there already.
            assert!(delivered.try_recv().is_err());
            // The path dies: its slot is given back and it is never delivered again.
            drop(path);
            assert_eq!(handle.path_count(), 1, "the slot is free again");
            assert!(delivered.try_recv().is_err());

            if round == 3 {
                // An old attach, replayed on a new connection: the new challenge is not the one
                // it answers.
                let (mut c, mut s) = pair();
                let old = first_hello.clone().unwrap();
                let (_, reserved) = tokio::join!(
                    async {
                        send(&mut c, &wire::attach_init(&p.session_id, p.version)).await.unwrap();
                        let _ = read_mp(&mut c, STEP_TIMEOUT).await.unwrap();
                        send(&mut c, &old).await.unwrap();
                        read_mp(&mut c, STEP_TIMEOUT).await.unwrap()
                    },
                    serve_one(&mut s, &registry)
                );
                assert!(reserved.is_none(), "a replayed proof is refused");
                assert!(delivered.try_recv().is_err());
                assert_eq!(handle.path_count(), 1);
            }
        }
        let distinct = |v: &Vec<Vec<u8>>| v.iter().collect::<std::collections::HashSet<_>>().len();
        assert_eq!(distinct(&challenges), 7);
        assert_eq!(distinct(&nonces), 7);
        assert_eq!(distinct(&proofs), 7);
        // Ids are not reused, and no challenge is left behind.
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "{ids:?}");
        assert_eq!(handle.outstanding_challenges(), 0);
        // The login path ending frees its own place too.
        drop(initial);
        assert_eq!(handle.path_count(), 0);
        assert_eq!(registry.len(), 1, "the session is still registered");
    }

    /// One attach of `kind` against a registered session; the client's result and what the
    /// controlled side reserved.
    async fn attach_once(
        registry: &Registry,
        client: &ClientBind,
        kind: PathKind,
    ) -> (Result<PathId, AttachFailure>, Option<Reserved>) {
        let (mut c, mut s) = pair();
        let p = client.attach_params("me".into());
        let (got, reserved) = tokio::join!(
            async {
                let r = attach_client(&mut c, &p, kind, STEP_TIMEOUT).await;
                r
            },
            async {
                let reserved = serve_one(&mut s, registry).await;
                // The connection's ack stands in for `join`, which the test does not run.
                if let Some(r) = &reserved {
                    send(&mut s, &wire::attach_accepted(r.id)).await.unwrap();
                }
                reserved
            }
        );
        (got, reserved)
    }

    fn register_at(
        registry: &Arc<Registry>,
        version: u32,
        initial: PathKind,
    ) -> (ClientBind, super::super::registry::Registration, hbb_common::tokio::sync::mpsc::UnboundedReceiver<super::super::registry::AttachedPath>) {
        use crate::session::{auth::AttachLimits, bind::server_accept};
        let client = ClientBind::start(version, version).unwrap();
        let bind = wire::multipath(&client.message()).unwrap().bind().clone();
        let (reg, rx) = registry
            .register(
                server_accept(version, version, false, &bind).unwrap(),
                "me".into(),
                7,
                4,
                initial,
                AttachLimits::default(),
            )
            .unwrap();
        (client, reg, rx)
    }

    #[tokio::test]
    async fn mp2_v1_or_second_relay_is_refused() {
        let is_refused = |r: &(Result<PathId, AttachFailure>, Option<Reserved>)| {
            r.0.is_err() && r.1.is_none()
        };
        // A v1 session keeps refusing a relay attach, as before.
        let registry = Registry::new();
        let (client, _reg, _rx) = register_at(&registry, 1, PathKind::Tcp);
        let r = attach_once(&registry, &client, PathKind::Relay).await;
        assert!(is_refused(&r), "{:?}", r.0);
        let handle = registry.lookup(&client.session_id).unwrap();
        assert_eq!(handle.path_count(), 1);
        // A v1 session still takes its direct kinds.
        let r = attach_once(&registry, &client, PathKind::Udp).await;
        assert!(r.0.is_ok() && r.1.is_some());

        // A v2 session whose login path is the relay has one already.
        let registry = Registry::new();
        let (client, _reg, _rx) = register_at(&registry, 2, PathKind::Relay);
        let r = attach_once(&registry, &client, PathKind::Relay).await;
        assert!(is_refused(&r), "{:?}", r.0);

        // A v2 session on a direct login path takes one relay standby, and not a second.
        let registry = Registry::new();
        let (client, _reg, _rx) = register_at(&registry, 2, PathKind::Tcp);
        let handle = registry.lookup(&client.session_id).unwrap();
        let first = attach_once(&registry, &client, PathKind::Relay).await;
        assert!(first.0.is_ok() && first.1.is_some(), "{:?}", first.0);
        assert_eq!(handle.path_count(), 2);
        let second = attach_once(&registry, &client, PathKind::Relay).await;
        assert!(is_refused(&second), "{:?}", second.0);
        assert_eq!(handle.path_count(), 2, "the refused one took no place");
        assert_eq!(handle.outstanding_challenges(), 0);
        // Direct kinds are unaffected by the standby.
        let r = attach_once(&registry, &client, PathKind::Udp).await;
        assert!(r.0.is_ok());
        drop(first.1);
    }

    #[test]
    fn mp2_the_relay_standby_gate_of_the_client() {
        // v2, login path direct, none attached yet: the initial connect's relay leg qualifies
        // (both of its stream names).
        assert_eq!(late_leg_kind(false, "Relay", true, true), Some(PathKind::Relay));
        assert_eq!(late_leg_kind(false, "WebSocket", true, true), Some(PathKind::Relay));
        // v1, a login path that is the relay, or one already attached: no.
        assert_eq!(late_leg_kind(false, "Relay", false, true), None);
        assert_eq!(late_leg_kind(false, "Relay", true, false), None);
        // TURN-carried WebRTC and plain TCP that is not direct are no relay standby.
        assert_eq!(late_leg_kind(false, "WebRTC", true, true), None);
        assert_eq!(late_leg_kind(false, "TCP", true, true), None);
        assert_eq!(late_leg_kind(true, "Relay", true, true), None);
        // Direct legs are as before, whatever the rest.
        assert_eq!(late_leg_kind(true, "UDP", false, false), Some(PathKind::Udp));
    }

    /// A loopback pair, both ends keyed alike when `secured`.
    async fn keyed_pair(secured: bool) -> (Stream, Stream) {
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false).await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let (a, b) = tokio::join!(
            hbb_common::socket_client::connect_tcp(host, 3000),
            listener.accept()
        );
        let (b, baddr) = b.unwrap();
        let (mut a, mut b) =
            (a.unwrap(), Stream::Tcp(hbb_common::tcp::FramedStream::from(b, baddr)));
        if secured {
            let key = hbb_common::sodiumoxide::crypto::secretbox::gen_key();
            a.set_key(key.clone());
            b.set_key(key);
        }
        (a, b)
    }

    #[tokio::test]
    async fn mp2_attach_needs_a_secured_stream_on_both_sides() {
        use crate::session::{auth::AttachLimits, bind::server_accept, path::PathKind};
        // The client side's gate (spawn_attach asks it).
        let (unsecured, _far) = keyed_pair(false).await;
        assert!(!may_attach(&unsecured));
        let (secured, _far2) = keyed_pair(true).await;
        assert!(may_attach(&secured));

        // The controlled side: an attach on an unsecured connection is refused before any
        // challenge exists; on a secured one it is served (a challenge goes out).
        let client = ClientBind::start(2, 2).unwrap();
        let bind = wire::multipath(&client.message()).unwrap().bind().clone();
        let registry = Registry::new();
        let (_reg, _rx) = registry
            .register(
                server_accept(2, 2, false, &bind).unwrap(),
                "me".into(),
                7,
                4,
                PathKind::Relay,
                AttachLimits::default(),
            )
            .unwrap();
        let handle = registry.lookup(&client.session_id).unwrap();
        let init = MpAttachInit {
            session_id: client.session_id.0.to_vec().into(),
            version: client.version,
            ..Default::default()
        };
        for secured in [false, true] {
            let (near, mut far) = keyed_pair(secured).await;
            let served = tokio::spawn({
                let registry = registry.clone();
                let init = init.clone();
                async move {
                    let _ = serve_stream(near, &init, &registry, Duration::from_millis(300), None).await;
                }
            });
            let first = tokio::time::timeout(Duration::from_secs(2), far.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let msg = Message::parse_from_bytes(&first).unwrap();
            match (secured, wire::multipath(&msg).unwrap().union.clone()) {
                (false, Some(Union::AttachAck(a))) => assert!(!a.accepted),
                (true, Some(Union::AttachChallenge(_))) => {}
                (s, other) => panic!("secured={s}: {other:?}"),
            }
            served.await.unwrap();
            assert_eq!(handle.outstanding_challenges(), 0);
        }
    }
}
