//! Runtime interface of a session: what the client `io_loop` and the server `Connection` talk
//! through instead of a bare `Stream`.
//!
//! - `SessionIo::Single` forwards every call to the one `Stream`, nothing else: no task, no
//!   channel, no buffer. A session that did not negotiate multipath is always this.
//! - `SessionIo::Multipath` is a `SessionMux`: a handle on an actor task (`actor.rs`) that owns
//!   the session's paths. Every path is a task of its own that owns its stream (through
//!   `PathIo`), reading and writing; the actor is the one ordering point for what goes out and
//!   what comes in, runs the switch protocol and keeps the path table.

use std::{
    any::Any,
    io,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use hbb_common::{
    anyhow::anyhow,
    bytes::{Bytes, BytesMut},
    futures::future::BoxFuture,
    protobuf::Message as _,
    tokio::{
        self,
        sync::{mpsc, oneshot, watch},
        task::JoinHandle,
    },
    ResultType, Stream,
};

use super::{
    actor,
    path::{Direction, PathId, PathKind},
};

/// The path every session starts on: the one it logged in over. `MpBindAck` carries no path id,
/// so both sides rely on this constant.
pub const INITIAL_PATH: PathId = PathId(1);

/// Events (messages, closes) the paths may have queued towards the actor before they wait.
const EVENT_QUEUE: usize = 64;
/// Messages the session may have queued towards the actor, and the actor towards the session.
const SESSION_QUEUE: usize = 64;
/// Bytes queued on one path's writer before the actor stops taking more from the session.
pub(super) const PATH_PENDING_LIMIT: usize = 4 * 1024 * 1024;

/// Which end of the session this is. The controlling side sends client-to-server data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Client,
    Server,
}

impl Role {
    /// The direction this side sends in.
    pub fn out_dir(self) -> Direction {
        match self {
            Role::Client => Direction::ClientToServer,
            Role::Server => Direction::ServerToClient,
        }
    }

    pub fn in_dir(self) -> Direction {
        match self {
            Role::Client => Direction::ServerToClient,
            Role::Server => Direction::ClientToServer,
        }
    }
}

/// One transport path as the mux sees it. Production: a `Stream`; tests: a fake.
pub trait PathIo: Send + 'static {
    /// Frames and writes one message.
    fn send_message(&mut self, bytes: Bytes) -> BoxFuture<'_, ResultType<()>>;
    /// The next message; `None` when the path ended.
    fn next_message(&mut self) -> BoxFuture<'_, Option<Result<BytesMut, io::Error>>>;

    // What the `Stream` knobs mean here: each path has its own, the mux applies one setting to
    // every path. The defaults are for transports (and fakes) that have none.
    fn set_send_timeout(&mut self, _ms: u64) {}
    fn set_raw(&mut self) {}
    fn set_max_packet_length(&mut self, _n: usize) {}
    fn flush(&mut self, _within: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn linger(&mut self, _within: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn rx_progress(&self) -> Option<u64> {
        None
    }
    /// Bytes of a message that have arrived and wait for the rest of it: how a large message that
    /// is still coming in shows. For liveness, with `rx_progress`; 0 where the transport does
    /// not tell.
    fn pending_rx_bytes(&self) -> usize {
        0
    }
}

impl PathIo for Stream {
    fn send_message(&mut self, bytes: Bytes) -> BoxFuture<'_, ResultType<()>> {
        // `send_raw`, not `send_bytes`: this is `Stream::send` for bytes already serialized, so
        // a keyed stream encrypts it. `send_bytes` writes as it is given and would put plaintext
        // on a stream whose peer decrypts everything.
        Box::pin(self.send_raw(bytes.to_vec()))
    }

    fn next_message(&mut self) -> BoxFuture<'_, Option<Result<BytesMut, io::Error>>> {
        Box::pin(self.next())
    }

    fn set_send_timeout(&mut self, ms: u64) {
        Stream::set_send_timeout(self, ms)
    }

    fn set_raw(&mut self) {
        Stream::set_raw(self)
    }

    fn set_max_packet_length(&mut self, n: usize) {
        Stream::set_max_packet_length(self, n)
    }

    fn flush(&mut self, within: Duration) -> BoxFuture<'_, ()> {
        Box::pin(Stream::flush(self, within))
    }

    fn linger(&mut self, within: Duration) -> BoxFuture<'_, ()> {
        Box::pin(Stream::linger(self, within))
    }

    fn rx_progress(&self) -> Option<u64> {
        Stream::rx_progress(self)
    }

    fn pending_rx_bytes(&self) -> usize {
        match self {
            // What the codec has read of the message it is still waiting to complete (TCP, and
            // KCP, which is framed the same way).
            Stream::Tcp(s) => s.0.read_buffer().len(),
            _ => 0,
        }
    }
}

/// A setting every path gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Knob {
    SendTimeout(u64),
    Raw,
    MaxPacket(usize),
}

/// What the actor asks of a path task.
pub enum PathCommand {
    Send(Bytes),
    Close,
    Knob(Knob),
    /// Waits (after everything sent before it) for the transport to have taken the data in, or
    /// for the peer to have read it when `linger`.
    Drain { within: Duration, linger: bool, done: oneshot::Sender<()> },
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

/// A message a path task read.
#[derive(Debug)]
pub struct PathEvent {
    pub path: PathId,
    pub data: BytesMut,
}

/// The end of a path task. It travels on a channel of its own that is always read, so that a
/// session that is not taking messages can still learn a path is dead. `total` is how many
/// messages the task has handed over or will (the one it still holds included): the actor takes
/// the end only after it has had them all.
#[derive(Debug)]
pub struct Life {
    pub path: PathId,
    pub reason: CloseReason,
    pub total: u64,
}

const NO_PROGRESS: u64 = u64::MAX;
const NO_WRITE: u64 = u64::MAX;

/// The actor's handle on a running path task.
#[derive(Debug, Clone)]
pub struct PathHandle {
    pub id: PathId,
    cmd: mpsc::UnboundedSender<PathCommand>,
    /// Bytes handed to the writer and not yet written.
    pending: Arc<AtomicUsize>,
    /// The transport's `rx_progress`, refreshed by the task (`NO_PROGRESS` for none).
    progress: Arc<AtomicU64>,
    /// Messages the task has handed to the actor.
    sent: Arc<AtomicU64>,
    abort: tokio::task::AbortHandle,
    /// When the task was made, and how long after it the transport last gave it something
    /// (milliseconds): liveness is told from this, not from what the actor has taken, so a
    /// session that is slow to take messages does not make a healthy path look dead.
    born: tokio::time::Instant,
    last_read_ms: Arc<AtomicU64>,
    /// When the write now in flight began, in milliseconds after `born` (`NO_WRITE` for none).
    writing_since_ms: Arc<AtomicU64>,
    /// When the last write completed, in the same unit (`NO_WRITE` for none yet).
    last_write_done_ms: Arc<AtomicU64>,
}

impl PathHandle {
    /// When the write now in flight began; `None` when the task is not inside a write.
    pub fn writing_since(&self) -> Option<tokio::time::Instant> {
        match self.writing_since_ms.load(Ordering::Acquire) {
            NO_WRITE => None,
            ms => Some(self.born + Duration::from_millis(ms)),
        }
    }

    /// When the last write completed (successfully or not); `None` before the first.
    pub fn last_write_done(&self) -> Option<tokio::time::Instant> {
        match self.last_write_done_ms.load(Ordering::Acquire) {
            NO_WRITE => None,
            ms => Some(self.born + Duration::from_millis(ms)),
        }
    }

    /// `false` when the path is gone.
    pub fn send(&self, bytes: Bytes) -> bool {
        self.pending.fetch_add(bytes.len(), Ordering::AcqRel);
        self.cmd.send(PathCommand::Send(bytes)).is_ok()
    }

    pub fn close(&self) {
        let _ = self.cmd.send(PathCommand::Close);
    }

    pub fn knob(&self, k: Knob) {
        let _ = self.cmd.send(PathCommand::Knob(k));
    }

    pub fn drain(&self, within: Duration, linger: bool, done: oneshot::Sender<()>) {
        let _ = self.cmd.send(PathCommand::Drain { within, linger, done });
    }

    pub fn pending_bytes(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    /// The last time the path's transport gave the task anything (or it was made).
    pub fn last_read(&self) -> tokio::time::Instant {
        self.born + Duration::from_millis(self.last_read_ms.load(Ordering::Acquire))
    }

    /// Ends the task now, whatever it is doing (a write that never returns included).
    pub fn abort(&self) {
        self.abort.abort();
    }

    /// Messages the task has handed to the actor so far.
    pub fn sent_count(&self) -> u64 {
        self.sent.load(Ordering::Acquire)
    }

    pub fn progress(&self) -> Option<u64> {
        match self.progress.load(Ordering::Acquire) {
            NO_PROGRESS => None,
            n => Some(n),
        }
    }
}

/// Starts the task that owns `io`. It ends, after reporting `Life`, when the path ends or fails,
/// when asked to close, or when every handle is dropped. Reading never holds up writing: a message
/// the actor has no room for yet waits in the task while commands go on.
pub fn spawn_path(
    id: PathId,
    mut io: impl PathIo,
    events: mpsc::Sender<PathEvent>,
    life: mpsc::UnboundedSender<Life>,
    wake: Arc<tokio::sync::Notify>,
) -> PathHandle {
    let (cmd, mut cmd_rx) = mpsc::unbounded_channel();
    let pending = Arc::new(AtomicUsize::new(0));
    let progress = Arc::new(AtomicU64::new(NO_PROGRESS));
    let sent = Arc::new(AtomicU64::new(0));
    let (p2, pr2, s2) = (pending.clone(), progress.clone(), sent.clone());
    let born = tokio::time::Instant::now();
    let last_read_ms = Arc::new(AtomicU64::new(0));
    let lr2 = last_read_ms.clone();
    let writing_since_ms = Arc::new(AtomicU64::new(NO_WRITE));
    let last_write_done_ms = Arc::new(AtomicU64::new(NO_WRITE));
    let (ws2, wd2) = (writing_since_ms.clone(), last_write_done_ms.clone());
    let join = tokio::spawn(async move {
        let (pending, progress, sent) = (p2, pr2, s2);
        let last_read_ms = lr2;
        let (writing_since_ms, last_write_done_ms) = (ws2, wd2);
        let mut stash: Option<BytesMut> = None;
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        // Liveness is bytes arriving, not only whole messages: a key frame of megabytes on a slow
        // link is a long time between messages. What the transport has taken of one in progress
        // (`completed` + the part waiting) is a counter that advances while the peer is sending.
        let mut completed: u64 = 0;
        let mut seen = (0u64, None::<u64>);
        let reason = loop {
            tokio::select! {
                // Deliberately not `biased`: tokio picks among the ready branches at random, so no
                // branch starves another. With commands first, a path whose outbound queue stayed
                // non-empty (a burst after a switch) never polled the read branch or the tick:
                // `last_read` went stale and the actor killed a healthy path as silent. A close
                // is not starved by a busy reader either, since the command branch is ready (and
                // wins half the turns) while a reader is busy. Order is kept regardless: all
                // commands (sends, drain, close) come from one FIFO queue.
                // Limit: a send in progress holds the task, reads included, until it completes;
                // on a healthy path that is quick (and a stuck write is the send timeout's job).
                // A write completing is not liveness (a dead peer still takes writes until the
                // kernel buffer fills): only bytes arriving count.
                c = cmd_rx.recv() => match c {
                    Some(PathCommand::Send(b)) => {
                        let n = b.len();
                        // Told to the actor: while this write is in flight nothing is read, so
                        // silence on the read side is judged with it (`check_liveness`).
                        writing_since_ms.store(born.elapsed().as_millis() as u64, Ordering::Release);
                        let r = io.send_message(b).await;
                        last_write_done_ms.store(born.elapsed().as_millis() as u64, Ordering::Release);
                        writing_since_ms.store(NO_WRITE, Ordering::Release);
                        let before = pending.fetch_sub(n, Ordering::AcqRel);
                        // The writer has room again: whoever waited for that is told.
                        if before >= PATH_PENDING_LIMIT && before - n < PATH_PENDING_LIMIT {
                            wake.notify_one();
                        }
                        if let Err(e) = r {
                            break CloseReason::WriteError(e.to_string());
                        }
                    }
                    Some(PathCommand::Knob(k)) => match k {
                        Knob::SendTimeout(ms) => io.set_send_timeout(ms),
                        Knob::Raw => io.set_raw(),
                        Knob::MaxPacket(n) => io.set_max_packet_length(n),
                    },
                    Some(PathCommand::Drain { within, linger, done }) => {
                        if linger {
                            io.linger(within).await;
                        } else {
                            io.flush(within).await;
                        }
                        let _ = done.send(());
                    }
                    Some(PathCommand::Close) | None => break CloseReason::Requested,
                },
                permit = events.reserve(), if stash.is_some() => match permit {
                    Ok(p) => {
                        if let Some(data) = stash.take() {
                            p.send(PathEvent { path: id, data });
                            sent.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                    Err(_) => return, // the actor is gone
                },
                m = io.next_message(), if stash.is_none() => match m {
                    Some(Ok(data)) => {
                        completed += data.len() as u64;
                        last_read_ms.store(born.elapsed().as_millis() as u64, Ordering::Release);
                        stash = Some(data)
                    }
                    Some(Err(e)) => break CloseReason::ReadError(e.to_string()),
                    None => break CloseReason::Eof,
                },
                _ = tick.tick() => {
                    let rx = io.rx_progress();
                    progress.store(rx.unwrap_or(NO_PROGRESS), Ordering::Release);
                    let now_seen = (completed + io.pending_rx_bytes() as u64, rx);
                    // A message waiting for the actor is the transport alive (no read happens
                    // until it is taken); so is a transport whose byte counters advance.
                    if stash.is_some() || now_seen != seen {
                        last_read_ms.store(born.elapsed().as_millis() as u64, Ordering::Release);
                    }
                    seen = now_seen;
                }
            }
        };
        // The end is told first, at once (that channel never fills), with the count of what is
        // owed; then what was read but not handed over goes.
        let total = sent.load(Ordering::Acquire) + stash.is_some() as u64;
        let _ = life.send(Life { path: id, reason, total });
        if let Some(data) = stash.take() {
            if events.send(PathEvent { path: id, data }).await.is_ok() {
                sent.fetch_add(1, Ordering::AcqRel);
            }
        }
    });
    PathHandle { id, cmd, pending, progress, sent, abort: join.abort_handle(),
        born,
        last_read_ms,
        writing_since_ms,
        last_write_done_ms,
    }
}

/// What the session hands the actor to send.
pub(super) enum Outbound {
    Data(Bytes),
    /// A flush or linger, kept in order with the data before it.
    Drain { within: Duration, linger: bool, done: oneshot::Sender<()> },
}

/// What the session says about itself when it first gets a second path.
pub struct MuxInit {
    pub role: Role,
    /// What kind of path the login path is.
    pub initial: PathKind,
    /// The version the session was bound at (what `negotiate` gave), not this build's highest.
    pub version: u32,
    /// Lives as long as the login path does (the controlled side's slot in the registry).
    pub initial_guard: Option<Box<dyn Any + Send>>,
    pub events: mpsc::UnboundedSender<MuxEvent>,
    /// Mux control frames the login path delivered before there was a mux (`EarlyControl`):
    /// the peer may start a switch the moment it has the new path, before this side has.
    pub replay: Vec<BytesMut>,
}

/// Mux control frames (switch marker, ack, abort, path event) that arrive on a session that is
/// still a plain stream: kept, in order, for the mux to take as its first input. Dropping them
/// is what loses a peer's switch that began before this side had the second path. Bounded by
/// count and bytes; what does not fit is dropped, and said so once.
#[derive(Default)]
pub struct EarlyControl {
    frames: Vec<BytesMut>,
    bytes: usize,
    warned: bool,
}

/// Most frames kept: a few switches' worth.
const EARLY_CONTROL_CAP: usize = 16;
/// Most bytes kept (a marker is tens of bytes).
const EARLY_CONTROL_BYTES: usize = 64 * 1024;

/// What `EarlyControl::offer` did with a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offered {
    /// Not a mux control frame (or a bind ack): not for this buffer.
    NotControl,
    Kept,
    /// A control frame that did not fit.
    Dropped,
}

impl EarlyControl {
    /// Keeps `data` if it is a mux control frame other than a bind ack and there is room.
    /// For a session bound at version 1.
    pub fn offer(&mut self, data: &[u8]) -> Offered {
        self.offer_v(data, 1)
    }

    /// As `offer`, for a session bound at `version`: a frame of a later version than that is not
    /// taken (it is a peer breaking the agreement).
    pub fn offer_v(&mut self, data: &[u8], version: u32) -> Offered {
        if !actor::is_control(data) {
            return Offered::NotControl;
        }
        let Ok(msg) = base::message_proto::Message::parse_from_bytes(data) else {
            return Offered::NotControl;
        };
        use base::message_proto::multipath_message::Union;
        let wanted = match super::wire::multipath(&msg).and_then(|m| m.union.as_ref()) {
            Some(Union::SwitchMarker(_) | Union::SwitchMarkerAck(_) | Union::PathEvent(_)) => true,
            Some(Union::PathSelect(_)) => version >= super::negotiate::V2,
            _ => false,
        };
        if !wanted {
            return Offered::NotControl;
        }
        if self.frames.len() >= EARLY_CONTROL_CAP || self.bytes + data.len() > EARLY_CONTROL_BYTES {
            if !self.warned {
                self.warned = true;
                hbb_common::log::warn!(
                    "[CONN-MP] early control buffer full ({} frames, {} bytes): further frames are dropped",
                    self.frames.len(),
                    self.bytes
                );
            }
            return Offered::Dropped;
        }
        self.bytes += data.len();
        self.frames.push(BytesMut::from(data));
        Offered::Kept
    }

    pub fn take(&mut self) -> Vec<BytesMut> {
        self.bytes = 0;
        std::mem::take(&mut self.frames)
    }
}

/// What the actor needs besides data.
pub(super) enum Ctl {
    AddPath { id: PathId, kind: PathKind, io: Box<dyn PathIo>, guard: Option<Box<dyn Any + Send>> },
    Knob(Knob),
    #[cfg(test)]
    ClosePath(PathId),
}

/// What the session may want to react to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxEvent {
    /// This side's sending direction moved to another path (the switch committed).
    OutSwitched { to: PathId, kind: PathKind },
    /// The peer's sending direction moved: its marker came in.
    InSwitched { to: PathId, kind: PathKind },
    /// The path that carried a direction broke and the direction went to a path that was left.
    FellBack { dir: Direction, to: PathId, kind: PathKind },
}

impl MuxEvent {
    /// Whether messages of the direction this side receives may have been lost with a path that
    /// broke: what the controlled side has to answer by letting go of what the peer held down.
    pub fn may_have_lost_input(&self, role: Role) -> bool {
        matches!(*self, MuxEvent::FellBack { dir, .. } if dir == role.in_dir())
    }

    /// Whether messages of the direction this side sends may have been lost with a path that
    /// broke (a death fallback, or a retire without waiting for its marker): what the sender
    /// wrote into the path's queue and the peer never got. A switch that went through its marker
    /// loses nothing.
    pub fn may_have_lost_output(&self, role: Role) -> bool {
        matches!(*self, MuxEvent::FellBack { dir, .. } if dir == role.out_dir())
    }

    /// Whether `dir` (as seen by the side that has `role`) is on another path because of this.
    pub fn moves(&self, role: Role, dir: Direction) -> bool {
        match *self {
            MuxEvent::OutSwitched { .. } => dir == role.out_dir(),
            MuxEvent::InSwitched { .. } => dir == role.in_dir(),
            MuxEvent::FellBack { dir: d, .. } => d == dir,
        }
    }
}

/// Drops what is queued in `rx` and reports how much it was: the video queued for the path a
/// direction has just left.
pub fn drain_stale<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> usize {
    let mut n = 0;
    while rx.try_recv().is_ok() {
        n += 1;
    }
    n
}

pub(super) type Inbound = Result<BytesMut, io::Error>;

/// One path of the session as the actor holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathInfo {
    pub id: PathId,
    pub kind: PathKind,
    /// Carries the direction this side sends.
    pub out: bool,
    /// Carries the direction this side receives.
    pub inbound: bool,
}

/// A read-only picture of the session's paths, republished by the actor whenever it changes
/// (latest value only: nothing queues, and nothing here takes part in ordering).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathSnapshot {
    /// In id order.
    pub paths: Vec<PathInfo>,
    /// How many more paths the session takes.
    pub free_slots: usize,
}

/// State the actor shares with the handle.
#[derive(Default)]
pub(super) struct Shared {
    /// `rx_progress` of the path the inbound direction is on.
    pub(super) in_progress: Mutex<Option<PathHandle>>,
    pub(super) path_count: AtomicUsize,
    /// The paths this side's two directions are on now (ids; 0 for none).
    pub(super) out_path: AtomicUsize,
    pub(super) in_path: AtomicUsize,
    /// Test only: answers taken per path by the quality probes.
    #[cfg(test)]
    pub(super) samples: Mutex<std::collections::HashMap<PathId, u64>>,
    /// Test only: a selection is in progress.
    #[cfg(test)]
    pub(super) selecting: std::sync::atomic::AtomicBool,
}

/// The multi-path side of a session.
pub struct SessionMux {
    out_tx: mpsc::Sender<Outbound>,
    ctl_tx: mpsc::UnboundedSender<Ctl>,
    inbound: mpsc::Receiver<Inbound>,
    shared: Arc<Shared>,
    topology: watch::Receiver<PathSnapshot>,
    task: Option<JoinHandle<()>>,
}

impl Drop for SessionMux {
    fn drop(&mut self) {
        // The paths end with the actor: their handles go, their tasks close the streams.
        if let Some(t) = &self.task {
            t.abort();
        }
    }
}

impl SessionMux {
    /// A mux over the path the session logged in over, which becomes `INITIAL_PATH` (of `kind`).
    /// `events` is where the mux reports what the session may react to; the session keeps the
    /// receiving end (it exists before the mux does, and a select over it must not borrow the mux).
    pub fn new(
        role: Role,
        kind: PathKind,
        first: impl PathIo,
        events: mpsc::UnboundedSender<MuxEvent>,
    ) -> Self {
        Self::with_timing(role, kind, first, events, actor::Timing::default())
    }

    pub fn with_timing(
        role: Role,
        kind: PathKind,
        first: impl PathIo,
        ev_tx: mpsc::UnboundedSender<MuxEvent>,
        timing: actor::Timing,
    ) -> Self {
        Self::new_with(role, kind, first, ev_tx, Vec::new(), timing, 1, None)
    }

    /// As `with_timing`, for a session bound at `version`.
    pub fn with_version(
        role: Role,
        kind: PathKind,
        first: impl PathIo,
        ev_tx: mpsc::UnboundedSender<MuxEvent>,
        timing: actor::Timing,
        version: u32,
    ) -> Self {
        Self::new_with(role, kind, first, ev_tx, Vec::new(), timing, version, None)
    }

    pub fn new_with(
        role: Role,
        kind: PathKind,
        first: impl PathIo,
        ev_tx: mpsc::UnboundedSender<MuxEvent>,
        replay: Vec<BytesMut>,
        timing: actor::Timing,
        version: u32,
        first_guard: Option<Box<dyn Any + Send>>,
    ) -> Self {
        let (out_tx, out_rx) = mpsc::channel(SESSION_QUEUE);
        let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
        let (inbound_tx, inbound) = mpsc::channel(SESSION_QUEUE);
        let shared = Arc::new(Shared::default());
        let (topology_tx, topology) = watch::channel(PathSnapshot::default());
        let task = tokio::spawn(actor::run(actor::Parts {
            role,
            first: (kind, Box::new(first), first_guard),
            out_rx,
            ctl_rx,
            inbound_tx,
            events: ev_tx,
            replay,
            shared: shared.clone(),
            timing,
            version,
            topology: topology_tx,
        }));
        Self { out_tx, ctl_tx, inbound, shared, topology, task: Some(task) }
    }

    /// A mux with nothing behind it: every send fails and nothing comes in. Only a stand-in while
    /// a session is being turned from `Single` into `Multipath`.
    fn closed() -> Self {
        let (out_tx, _) = mpsc::channel(1);
        let (ctl_tx, _) = mpsc::unbounded_channel();
        let (_, inbound) = mpsc::channel(1);
        let topology = watch::channel(PathSnapshot::default()).1;
        Self { out_tx, ctl_tx, inbound, shared: Default::default(), topology, task: None }
    }

    /// Test only: whether the controlling side has a selection in progress.
    #[cfg(test)]
    pub(super) fn selecting(&self) -> bool {
        self.shared.selecting.load(Ordering::SeqCst)
    }

    /// Test only: answers the quality probes of path `id` have got.
    #[cfg(test)]
    pub(super) fn probe_samples(&self, id: PathId) -> u64 {
        self.shared.samples.lock().unwrap().get(&id).copied().unwrap_or(0)
    }

    pub fn path_count(&self) -> usize {
        self.shared.path_count.load(Ordering::Acquire)
    }

    /// The paths this side sends on and receives on now.
    pub fn active_paths(&self) -> (PathId, PathId) {
        (
            PathId(self.shared.out_path.load(Ordering::Acquire) as u32),
            PathId(self.shared.in_path.load(Ordering::Acquire) as u32),
        )
    }

    /// The session's paths now, and a way to wait for them to change.
    pub fn topology(&self) -> watch::Receiver<PathSnapshot> {
        self.topology.clone()
    }

    /// Adds a further path; the actor refuses (and closes) one whose id is in use or that does not
    /// fit. `guard` lives as long as the path does.
    pub fn add_path(
        &self,
        id: PathId,
        kind: PathKind,
        io: impl PathIo,
        guard: Option<Box<dyn Any + Send>>,
    ) -> bool {
        self.ctl_tx.send(Ctl::AddPath { id, kind, io: Box::new(io), guard }).is_ok()
    }

    pub async fn send_bytes(&mut self, bytes: Bytes) -> ResultType<()> {
        self.out_tx
            .send(Outbound::Data(bytes))
            .await
            .map_err(|_| anyhow!("session closed"))
    }

    pub async fn send(&mut self, msg: &impl hbb_common::protobuf::Message) -> ResultType<()> {
        self.send_bytes(Bytes::from(msg.write_to_bytes()?)).await
    }

    /// The next message from the session's inbound path; `None` when no path is left.
    pub async fn next(&mut self) -> Option<Inbound> {
        self.inbound.recv().await
    }

    pub fn set_knob(&self, k: Knob) {
        let _ = self.ctl_tx.send(Ctl::Knob(k));
    }

    /// Waits until what was sent before has been taken in by the transport of the path that
    /// carries it (`linger`: until the peer read it), at most `within` (plus a little).
    pub async fn drain(&mut self, within: Duration, linger: bool) {
        let (done, wait) = oneshot::channel();
        if self.out_tx.send(Outbound::Drain { within, linger, done }).await.is_err() {
            return;
        }
        let _ = tokio::time::timeout(within + Duration::from_millis(500), wait).await;
    }

    /// Test helper: closes one path from this side.
    #[cfg(test)]
    pub(super) fn close_path_for_test(&self, id: PathId) {
        let _ = self.ctl_tx.send(Ctl::ClosePath(id));
    }

    pub fn rx_progress(&self) -> Option<u64> {
        self.shared.in_progress.lock().unwrap().as_ref().and_then(|h| h.progress())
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

impl base::msg_sink::MsgSink for SessionIo {
    fn send_msg<'a>(&'a mut self, msg: &'a base::message_proto::Message) -> BoxFuture<'a, ResultType<()>> {
        Box::pin(self.send(msg))
    }
}

impl SessionIo {
    /// Whether this is still one plain stream. Only then do the stream's own liveness hints
    /// (KCP silence, WebRTC disconnected) speak for the session: once it is multipath the actor
    /// judges every path, the last one included, and a dead initial leg is just a path that ended.
    #[inline]
    pub fn is_single(&self) -> bool {
        matches!(self, SessionIo::Single(_))
    }

    /// The session's paths now; `None` while it is still a plain stream (one path).
    pub fn paths(&self) -> Option<PathSnapshot> {
        match self {
            SessionIo::Multipath(m) => Some(m.topology().borrow().clone()),
            SessionIo::Single(_) => None,
        }
    }

    /// Adds a further path. A `Single` session becomes a `Multipath` one here, over the same
    /// stream, which turns into `INITIAL_PATH` (as `init` says): this is the only way into the mux,
    /// so a session pays for it only when it really gets a second path. `false` when the actor
    /// takes no more.
    pub fn add_path(
        &mut self,
        init: MuxInit,
        id: PathId,
        kind: PathKind,
        io: impl PathIo,
        guard: Option<Box<dyn Any + Send>>,
    ) -> bool {
        if matches!(self, SessionIo::Single(_)) {
            // `Multipath` needs a mux, and the mux needs the stream: make it from a stream taken
            // out of the enum, with a throwaway in its place that is replaced at once.
            let placeholder = SessionIo::Multipath(SessionMux::closed());
            if let SessionIo::Single(first) = std::mem::replace(self, placeholder) {
                *self = SessionIo::Multipath(SessionMux::new_with(
                    init.role,
                    init.initial,
                    first,
                    init.events,
                    init.replay,
                    actor::Timing::default(),
                    init.version,
                    init.initial_guard,
                ));
            }
        }
        match self {
            SessionIo::Multipath(m) => m.add_path(id, kind, io, guard),
            SessionIo::Single(_) => false,
        }
    }

    /// Takes the stream out of a `Single` session (what is left is a closed stand-in).
    pub fn take_single(&mut self) -> Option<Stream> {
        if !matches!(self, SessionIo::Single(_)) {
            return None;
        }
        match std::mem::replace(self, SessionIo::Multipath(SessionMux::closed())) {
            SessionIo::Single(s) => Some(s),
            other => {
                *self = other;
                None
            }
        }
    }

    /// The plain stream: for the calls that still take `&mut Stream` (port forwarding). `None`
    /// once the session runs over the mux.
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

    /// Runs the file-transfer read jobs, which write to the session themselves (`base::fs`).
    pub async fn handle_read_jobs(&mut self, jobs: &mut Vec<base::fs::TransferJob>) -> ResultType<String> {
        base::fs::handle_read_jobs(jobs, self).await
    }

    #[inline]
    pub fn set_send_timeout(&mut self, ms: u64) {
        match self {
            SessionIo::Single(s) => s.set_send_timeout(ms),
            SessionIo::Multipath(m) => m.set_knob(Knob::SendTimeout(ms)),
        }
    }

    #[inline]
    pub fn set_raw(&mut self) {
        match self {
            SessionIo::Single(s) => s.set_raw(),
            SessionIo::Multipath(m) => m.set_knob(Knob::Raw),
        }
    }

    #[inline]
    pub fn set_max_packet_length(&mut self, n: usize) {
        match self {
            SessionIo::Single(s) => s.set_max_packet_length(n),
            SessionIo::Multipath(m) => m.set_knob(Knob::MaxPacket(n)),
        }
    }

    #[inline]
    pub async fn flush(&mut self, within: Duration) {
        match self {
            SessionIo::Single(s) => s.flush(within).await,
            SessionIo::Multipath(m) => m.drain(within, false).await,
        }
    }

    /// Whether it is one WebRTC stream.
    #[inline]
    pub fn is_webrtc(&self) -> bool {
        matches!(self, SessionIo::Single(s) if s.is_webrtc())
    }

    /// Whether `linger` waits at all: over WebRTC, which a further path may be too.
    #[inline]
    pub fn lingers(&self) -> bool {
        self.is_webrtc() || !self.is_single()
    }

    #[inline]
    pub async fn linger(&mut self, within: Duration) {
        match self {
            SessionIo::Single(s) => s.linger(within).await,
            SessionIo::Multipath(m) => m.drain(within, true).await,
        }
    }

    #[inline]
    pub fn rx_progress(&self) -> Option<u64> {
        match self {
            SessionIo::Single(s) => s.rx_progress(),
            SessionIo::Multipath(m) => m.rx_progress(),
        }
    }

    #[inline]
    pub fn webrtc_disconnected(&self) -> bool {
        match self {
            SessionIo::Single(s) => s.webrtc_disconnected(),
            // A path that broke is told by its close event, and the session falls back.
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

