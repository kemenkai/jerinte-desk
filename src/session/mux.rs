//! Runtime interface of a session: what the client `io_loop` and the server `Connection` talk
//! through instead of a bare `Stream`.
//!
//! - `SessionIo::Single` forwards every call to the one `Stream`, nothing else: no task, no
//!   channel, no buffer. A session that did not negotiate multipath is always this.
//! - `SessionIo::Multipath` is the skeleton of the multi-path mux: one task per path owns its
//!   stream (through `PathIo`), the mux gets their messages and close events over one channel and
//!   sends through one point. Ordering across paths (`order.rs`) and the switch are not wired yet.

use std::{collections::HashMap, io, time::Duration};

use hbb_common::{
    anyhow::anyhow,
    bytes::{Bytes, BytesMut},
    futures::future::BoxFuture,
    protobuf::Message as _,
    tokio::{self, sync::mpsc},
    ResultType, Stream,
};

use super::path::PathId;

/// The path every session starts on: the one it logged in over. `MpBindAck` carries no path id,
/// so both sides rely on this constant.
pub const INITIAL_PATH: PathId = PathId(1);

/// Messages a path may have queued towards its writer before senders wait.
const PATH_QUEUE: usize = 64;
/// Events (messages, closes) the paths may have queued towards the mux before they wait.
const EVENT_QUEUE: usize = 64;

/// One transport path as the mux sees it. Production: a `Stream`; tests: a fake.
pub trait PathIo: Send + 'static {
    /// Frames and writes one message.
    fn send_message(&mut self, bytes: Bytes) -> BoxFuture<'_, ResultType<()>>;
    /// The next message; `None` when the path ended.
    fn next_message(&mut self) -> BoxFuture<'_, Option<Result<BytesMut, io::Error>>>;
}

impl PathIo for Stream {
    fn send_message(&mut self, bytes: Bytes) -> BoxFuture<'_, ResultType<()>> {
        Box::pin(self.send_bytes(bytes))
    }

    fn next_message(&mut self) -> BoxFuture<'_, Option<Result<BytesMut, io::Error>>> {
        Box::pin(self.next())
    }
}

/// What the mux asks of a path task.
#[derive(Debug)]
pub enum PathCommand {
    Send(Bytes),
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseReason {
    /// The peer ended the path cleanly.
    Eof,
    /// Reading failed.
    ReadError(String),
    /// Writing failed.
    WriteError(String),
    /// The mux closed it (or dropped its handle).
    Requested,
}

/// What a path task reports to the mux.
#[derive(Debug)]
pub enum PathEvent {
    Message { path: PathId, data: BytesMut },
    /// The last event of a path; its task has ended.
    Closed { path: PathId, reason: CloseReason },
}

/// The mux's handle on a running path task.
#[derive(Debug, Clone)]
pub struct PathHandle {
    pub id: PathId,
    cmd: mpsc::Sender<PathCommand>,
}

impl PathHandle {
    /// `false` when the path is gone.
    pub async fn send(&self, bytes: Bytes) -> bool {
        self.cmd.send(PathCommand::Send(bytes)).await.is_ok()
    }

    pub async fn close(&self) {
        let _ = self.cmd.send(PathCommand::Close).await;
    }
}

/// Starts the task that owns `io`. It ends, after one `Closed` event, when the path ends or fails,
/// when asked to close, or when every handle is dropped.
pub fn spawn_path(
    id: PathId,
    mut io: impl PathIo,
    events: mpsc::Sender<PathEvent>,
) -> PathHandle {
    let (cmd, mut cmd_rx) = mpsc::channel(PATH_QUEUE);
    tokio::spawn(async move {
        let reason = loop {
            tokio::select! {
                // Commands first, so a close is not starved by a busy reader.
                biased;
                c = cmd_rx.recv() => match c {
                    Some(PathCommand::Send(b)) => {
                        if let Err(e) = io.send_message(b).await {
                            break CloseReason::WriteError(e.to_string());
                        }
                    }
                    Some(PathCommand::Close) | None => break CloseReason::Requested,
                },
                m = io.next_message() => match m {
                    Some(Ok(data)) => {
                        if events.send(PathEvent::Message { path: id, data }).await.is_err() {
                            return; // the mux is gone
                        }
                    }
                    Some(Err(e)) => break CloseReason::ReadError(e.to_string()),
                    None => break CloseReason::Eof,
                },
            }
        };
        let _ = events.send(PathEvent::Closed { path: id, reason }).await;
    });
    PathHandle { id, cmd }
}

/// The multi-path side of a session. Skeleton: it sends on the active path and delivers what the
/// paths deliver, in arrival order; per-direction switching and ordering come with the later tasks.
pub struct SessionMux {
    events: mpsc::Receiver<PathEvent>,
    events_tx: mpsc::Sender<PathEvent>,
    paths: HashMap<PathId, PathHandle>,
    active: PathId,
}

impl SessionMux {
    /// A mux over the path the session logged in over, which becomes `INITIAL_PATH`.
    pub fn new(first: impl PathIo) -> Self {
        let mut mux = Self::empty();
        mux.add_path(INITIAL_PATH, first);
        mux
    }

    fn empty() -> Self {
        let (events_tx, events) = mpsc::channel(EVENT_QUEUE);
        Self { events, events_tx, paths: HashMap::new(), active: INITIAL_PATH }
    }

    /// Adds a path; the caller picked an id not in use. Returns `false` (and drops `io`) when it is.
    pub fn add_path(&mut self, id: PathId, io: impl PathIo) -> bool {
        if self.paths.contains_key(&id) {
            return false;
        }
        let h = spawn_path(id, io, self.events_tx.clone());
        self.paths.insert(id, h);
        true
    }

    pub fn active(&self) -> PathId {
        self.active
    }

    pub fn path_count(&self) -> usize {
        self.paths.len()
    }

    pub async fn send_bytes(&mut self, bytes: Bytes) -> ResultType<()> {
        let h = self.paths.get(&self.active).ok_or_else(|| anyhow!("no active path"))?;
        if h.send(bytes).await {
            Ok(())
        } else {
            Err(anyhow!("path {} is closed", self.active.0))
        }
    }

    pub async fn send(&mut self, msg: &impl hbb_common::protobuf::Message) -> ResultType<()> {
        self.send_bytes(Bytes::from(msg.write_to_bytes()?)).await
    }

    /// The next message from any path. The end of the active path ends the session's stream (a
    /// failure as `Err`); an extra path closing is only dropped from the table.
    pub async fn next(&mut self) -> Option<Result<BytesMut, io::Error>> {
        loop {
            // `events_tx` lives in `self`, so the channel never closes while we wait.
            match self.events.recv().await? {
                PathEvent::Message { data, .. } => return Some(Ok(data)),
                PathEvent::Closed { path, reason } => {
                    self.paths.remove(&path);
                    if path != self.active {
                        continue;
                    }
                    return match reason {
                        CloseReason::Eof | CloseReason::Requested => None,
                        CloseReason::ReadError(e) | CloseReason::WriteError(e) => {
                            Some(Err(io::Error::new(io::ErrorKind::ConnectionReset, e)))
                        }
                    };
                }
            }
        }
    }
}

/// What the client `io_loop` and the server `Connection` hold instead of a `Stream`.
pub enum SessionIo {
    Single(Stream),
    Multipath(SessionMux),
}

impl From<Stream> for SessionIo {
    fn from(s: Stream) -> Self {
        SessionIo::Single(s)
    }
}

impl SessionIo {
    /// Adds a further path. A `Single` session turns into a `Multipath` one here, with its stream
    /// as `INITIAL_PATH`: only a session that really gets a second path pays for the mux.
    /// `false` when the id is in use.
    pub fn add_path(&mut self, id: PathId, io: impl PathIo) -> bool {
        if matches!(self, SessionIo::Single(_)) {
            if let SessionIo::Single(first) =
                std::mem::replace(self, SessionIo::Multipath(SessionMux::empty()))
            {
                if let SessionIo::Multipath(m) = self {
                    m.add_path(INITIAL_PATH, first);
                }
            }
        }
        match self {
            SessionIo::Multipath(m) => m.add_path(id, io),
            SessionIo::Single(_) => false,
        }
    }

    /// The plain stream: for the calls that still take `&mut Stream` (login helpers, port
    /// forwarding). `None` once the session runs over the mux.
    #[inline]
    pub fn single_mut(&mut self) -> Option<&mut Stream> {
        match self {
            SessionIo::Single(s) => Some(s),
            SessionIo::Multipath(_) => None,
        }
    }

    #[inline]
    pub async fn send(&mut self, msg: &impl hbb_common::protobuf::Message) -> ResultType<()> {
        match self {
            SessionIo::Single(s) => s.send(msg).await,
            SessionIo::Multipath(m) => m.send(msg).await,
        }
    }

    #[inline]
    pub async fn send_bytes(&mut self, bytes: Bytes) -> ResultType<()> {
        match self {
            SessionIo::Single(s) => s.send_bytes(bytes).await,
            SessionIo::Multipath(m) => m.send_bytes(bytes).await,
        }
    }

    #[inline]
    pub async fn send_raw(&mut self, bytes: Vec<u8>) -> ResultType<()> {
        match self {
            SessionIo::Single(s) => s.send_raw(bytes).await,
            SessionIo::Multipath(m) => m.send_bytes(Bytes::from(bytes)).await,
        }
    }

    #[inline]
    pub async fn next(&mut self) -> Option<Result<BytesMut, io::Error>> {
        match self {
            SessionIo::Single(s) => s.next().await,
            SessionIo::Multipath(m) => m.next().await,
        }
    }

    /// Runs the file-transfer read jobs, which write to the stream themselves (`base::fs`).
    #[inline]
    pub async fn handle_read_jobs(&mut self, jobs: &mut Vec<base::fs::TransferJob>) -> ResultType<String> {
        match self {
            SessionIo::Single(s) => base::fs::handle_read_jobs(jobs, s).await,
            // `base::fs` takes a `Stream`; it is made generic with the mux task.
            SessionIo::Multipath(_) => Err(anyhow!("file jobs over the mux are not wired yet")),
        }
    }

    // The per-stream knobs below belong to a path, not to the session: the mux leaves them alone
    // until the tasks that need them (raw mode, per-path timeouts) are written.

    #[inline]
    pub fn set_send_timeout(&mut self, ms: u64) {
        if let SessionIo::Single(s) = self {
            s.set_send_timeout(ms);
        }
    }

    #[inline]
    pub fn set_raw(&mut self) {
        if let SessionIo::Single(s) = self {
            s.set_raw();
        }
    }

    #[inline]
    pub fn set_max_packet_length(&mut self, n: usize) {
        if let SessionIo::Single(s) = self {
            s.set_max_packet_length(n);
        }
    }

    #[inline]
    pub async fn flush(&mut self, within: Duration) {
        if let SessionIo::Single(s) = self {
            s.flush(within).await;
        }
    }

    #[inline]
    pub async fn linger(&mut self, within: Duration) {
        if let SessionIo::Single(s) = self {
            s.linger(within).await;
        }
    }

    #[inline]
    pub fn rx_progress(&self) -> Option<u64> {
        match self {
            SessionIo::Single(s) => s.rx_progress(),
            SessionIo::Multipath(_) => None,
        }
    }

    #[inline]
    pub fn webrtc_disconnected(&self) -> bool {
        match self {
            SessionIo::Single(s) => s.webrtc_disconnected(),
            SessionIo::Multipath(_) => false,
        }
    }

    #[inline]
    pub fn is_secured(&self) -> bool {
        match self {
            SessionIo::Single(s) => s.is_secured(),
            // Only a secured primary path is ever bound.
            SessionIo::Multipath(_) => true,
        }
    }

    #[inline]
    pub async fn webrtc_remote_ipv6(&self) -> Option<bool> {
        match self {
            SessionIo::Single(s) => s.webrtc_remote_ipv6().await,
            SessionIo::Multipath(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A fake path: what the mux writes lands in `sent`; what the test pushes into `inbox` is read.
    struct Fake {
        sent: Arc<Mutex<Vec<Bytes>>>,
        inbox: mpsc::UnboundedReceiver<Result<BytesMut, io::Error>>,
        fail_writes: bool,
    }

    fn fake() -> (Fake, Arc<Mutex<Vec<Bytes>>>, mpsc::UnboundedSender<Result<BytesMut, io::Error>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::unbounded_channel();
        (Fake { sent: sent.clone(), inbox: rx, fail_writes: false }, sent, tx)
    }

    impl PathIo for Fake {
        fn send_message(&mut self, bytes: Bytes) -> BoxFuture<'_, ResultType<()>> {
            Box::pin(async move {
                if self.fail_writes {
                    return Err(anyhow!("write refused"));
                }
                self.sent.lock().unwrap().push(bytes);
                Ok(())
            })
        }

        fn next_message(&mut self) -> BoxFuture<'_, Option<Result<BytesMut, io::Error>>> {
            Box::pin(self.inbox.recv())
        }
    }

    #[test]
    fn initial_path_is_one() {
        // Both sides assume it; `MpBindAck` does not carry it.
        assert_eq!(INITIAL_PATH, PathId(1));
    }

    #[tokio::test]
    async fn duplicate_path_id_is_refused() {
        let (a, _, _ka) = fake();
        let mut mux = SessionMux::new(a);
        let (b, _, _kb) = fake();
        assert!(!mux.add_path(INITIAL_PATH, b));
        let (c, _, _kc) = fake();
        assert!(mux.add_path(PathId(2), c));
        assert_eq!(mux.path_count(), 2);
        assert_eq!(mux.active(), INITIAL_PATH);
    }

    #[tokio::test]
    async fn send_goes_to_the_active_path_and_messages_come_back() {
        let (a, sent, tx) = fake();
        let mut mux = SessionMux::new(a);
        mux.send_bytes(Bytes::from_static(b"hi")).await.unwrap();
        tx.send(Ok(BytesMut::from(&b"yo"[..]))).unwrap();
        assert_eq!(&mux.next().await.unwrap().unwrap()[..], b"yo");
        assert_eq!(sent.lock().unwrap().as_slice(), [Bytes::from_static(b"hi")]);
    }

    #[tokio::test]
    async fn eof_emits_one_closed_event() {
        let (f, _, tx) = fake();
        let (etx, mut erx) = mpsc::channel(8);
        let _h = spawn_path(PathId(7), f, etx);
        drop(tx);
        match erx.recv().await.unwrap() {
            PathEvent::Closed { path, reason } => {
                assert_eq!(path, PathId(7));
                assert_eq!(reason, CloseReason::Eof);
            }
            e => panic!("unexpected {e:?}"),
        }
        assert!(erx.recv().await.is_none(), "task ended: nothing after Closed");
    }

    #[tokio::test]
    async fn read_error_and_write_error_are_reported() {
        let (f, _, tx) = fake();
        let (etx, mut erx) = mpsc::channel(8);
        let _h = spawn_path(PathId(2), f, etx);
        tx.send(Err(io::Error::new(io::ErrorKind::Other, "boom"))).unwrap();
        match erx.recv().await.unwrap() {
            PathEvent::Closed { reason: CloseReason::ReadError(e), .. } => assert!(e.contains("boom")),
            e => panic!("unexpected {e:?}"),
        }

        let (mut f, _, _tx) = fake();
        f.fail_writes = true;
        let (etx, mut erx) = mpsc::channel(8);
        let h = spawn_path(PathId(3), f, etx);
        assert!(h.send(Bytes::from_static(b"x")).await);
        match erx.recv().await.unwrap() {
            PathEvent::Closed { path, reason: CloseReason::WriteError(_) } => assert_eq!(path, PathId(3)),
            e => panic!("unexpected {e:?}"),
        }
    }

    #[tokio::test]
    async fn close_command_and_dropped_handle_end_the_task() {
        let (f, _, _tx) = fake();
        let (etx, mut erx) = mpsc::channel(8);
        let h = spawn_path(PathId(4), f, etx);
        h.close().await;
        assert!(matches!(
            erx.recv().await.unwrap(),
            PathEvent::Closed { reason: CloseReason::Requested, .. }
        ));

        let (f, _, _tx) = fake();
        let (etx, mut erx) = mpsc::channel(8);
        let h = spawn_path(PathId(5), f, etx);
        drop(h);
        assert!(matches!(
            erx.recv().await.unwrap(),
            PathEvent::Closed { reason: CloseReason::Requested, .. }
        ));
    }

    #[tokio::test]
    async fn extra_path_closing_is_not_the_end_but_the_active_one_is() {
        let (a, _, ta) = fake();
        let mut mux = SessionMux::new(a);
        let (b, _, tb) = fake();
        assert!(mux.add_path(PathId(2), b));
        drop(tb); // the extra path ends
        tokio::time::sleep(Duration::from_millis(50)).await; // its Closed event is queued first
        ta.send(Ok(BytesMut::from(&b"m"[..]))).unwrap();
        assert_eq!(&mux.next().await.unwrap().unwrap()[..], b"m");
        assert_eq!(mux.path_count(), 1, "closed extra path leaves the table");
        drop(ta); // the active one ends
        assert!(mux.next().await.is_none());
        assert!(mux.send_bytes(Bytes::from_static(b"late")).await.is_err());
    }

    #[tokio::test]
    async fn a_single_session_becomes_multipath_on_its_first_extra_path() {
        // A real Stream pair stands for the login path.
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false).await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let mut peer = hbb_common::socket_client::connect_tcp(host, 3000).await.unwrap();
        let (accepted, addr) = listener.accept().await.unwrap();
        let mut io = SessionIo::from(Stream::Tcp(hbb_common::tcp::FramedStream::from(accepted, addr)));
        assert!(io.single_mut().is_some());
        let (extra, _, _tx) = fake();
        assert!(io.add_path(PathId(2), extra));
        assert!(io.single_mut().is_none());
        // The login path goes on carrying the session, now through the mux.
        peer.send_raw(b"hello".to_vec()).await.unwrap();
        assert_eq!(&io.next().await.unwrap().unwrap()[..], b"hello");
        io.send_raw(b"back".to_vec()).await.unwrap();
        assert_eq!(&peer.next().await.unwrap().unwrap()[..], b"back");
        let (dup, _, _tx2) = fake();
        assert!(!io.add_path(PathId(2), dup), "id in use");
    }

    #[tokio::test]
    async fn active_path_error_surfaces_as_err() {
        let (a, _, ta) = fake();
        let mut mux = SessionMux::new(a);
        ta.send(Err(io::Error::new(io::ErrorKind::Other, "gone"))).unwrap();
        assert!(mux.next().await.unwrap().is_err());
    }
}
