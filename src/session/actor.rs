//! The task behind a `SessionMux`: the session's one ordering point.
//!
//! It owns the path table (`SessionCore`), receives what the paths read, and takes what the
//! session sends. Per direction it runs the switch protocol of the plan:
//!
//! - Sending: to move this side's sending direction from path A to path B, the actor stops
//!   writing (what the session sends meanwhile is held, in order), writes a `SwitchMarker` on A
//!   behind everything already written there, and waits for the peer's `SwitchMarkerAck`. On the
//!   ack B carries the direction and the held messages go out on it. No ack within a bound:
//!   the switch is given up, A stays, B is closed.
//! - Receiving: what arrives on a path that does not carry the inbound direction yet is held
//!   (`RecvOrder`); the peer's marker on the current path releases it, in order, and moves the
//!   direction; the ack goes back on the old path.
//!
//! - Giving up: when no ack comes, the sender writes an abort for that epoch on the old path
//!   right behind its marker, so a marker that arrives late is undone at the receiver, and both
//!   ends count the epoch as spent.
//!
//! A path that breaks frees its place, and the directions it carried fall back to a path that is
//! left. The relay a session started on is kept as a warm standby after a switch to a direct
//! path: it carries pings only, and is where the directions go when the direct path dies.
//!
//! Liveness: any frame received on a path is the path alive. A path that carries a direction
//! and has been quiet is pinged; one that stays silent for `dead_after` is dead: its directions
//! fall back to the best path left (a direct one before the relay), the peer is told in-band, and
//! when none is left the session's stream ends with an error, so the reconnect starts at once.

use std::{
    any::Any,
    collections::{HashMap, VecDeque},
    io,
    time::Duration,
};

use base::message_proto::{multipath_message::Union, Message, MpPathSelect, MpSwitchMarker};
use hbb_common::{
    bytes::{Bytes, BytesMut},
    log,
    protobuf::Message as _,
    tokio::{
        self,
        sync::mpsc::{self, error::TrySendError},
        time::Instant,
    },
};

use super::{
    mux::{
        spawn_path, Ctl, Inbound, Knob, Life, MuxEvent, Outbound, PathEvent, PathHandle, PathInfo, PathIo,
        PathSnapshot, Role, Shared, INITIAL_PATH, PATH_PENDING_LIMIT,
    },
    order::{Aborted, Delivery, RecvOrder},
    quality::{Candidate, Decision, PathSelector, ProbeTracker, SelectorConfig},
    path::{Direction, PathId, PathKind, PathState},
    state::{SessionCore, SwitchPlan, DEFAULT_MAX_PATHS},
    wire,
};

/// How long the peer has to ack a marker.
pub const ACK_TIMEOUT: Duration = Duration::from_secs(10);
/// A path that carries a direction is suspect when it has been quiet this long, which is more than
/// an idle path's own ping round trip takes: then the standbys are probed too.
pub const SUSPECT_AFTER: Duration = Duration::from_millis(1500);
/// A path that carries a direction is pinged when nothing came on it for this long (and then
/// once per `PING_EVERY`).
pub const PING_AFTER: Duration = Duration::from_secs(1);
pub const PING_EVERY: Duration = Duration::from_secs(1);
/// A path that carries a direction and has been silent this long is dead.
pub const DEAD_AFTER: Duration = Duration::from_secs(3);
/// A standby (a path that carries no direction) is pinged this often: often enough to stay under
/// the idle timeout of a relay server (~30 s in the field).
pub const STANDBY_PING: Duration = Duration::from_secs(10);
/// A standby silent this long (two pings missed and some) is dead.
pub const STANDBY_DEAD_AFTER: Duration = Duration::from_secs(25);
/// How often liveness is looked at.
/// A write in flight this long is stalled (the transport takes nothing): until then a path busy
/// writing is not judged dead for read silence, since the task reads nothing during a write.
pub const WRITE_STALL: Duration = Duration::from_secs(10);
pub const LIVENESS_TICK: Duration = Duration::from_millis(500);
/// Protocol v2, controlling side: a path that carries a direction is probed this often, busy or
/// not (the probes are what measures its queue), and a standby this often.
pub const PROBE_ACTIVE: Duration = Duration::from_secs(1);
pub const PROBE_STANDBY: Duration = Duration::from_secs(2);
/// Protocol v2: a selection whose marker is still not through after this long retires the old
/// path instead of waiting for it (the path is congested beyond use, though not dead).
pub const RETIRE_AFTER: Duration = Duration::from_secs(2);
/// How many retired path ids are remembered (ids are never reused, so a few are enough).
const RETIRED_KEPT: usize = 16;
/// Protocol v2: how often the controlling side asks the peer to follow when its two directions
/// are on different paths.
const RECONCILE_EVERY: Duration = Duration::from_secs(3);
/// Most messages held while a switch is in flight (either way).
const HOLD_CAP: usize = 1024;
/// Most markers kept for a path the peer named before this side has it.
const DEFERRED_CAP: usize = 4;

/// Most bytes held while a switch is in flight.
pub const HOLD_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub ack_timeout: Duration,
    pub hold_bytes: usize,
    pub ping_after: Duration,
    pub suspect_after: Duration,
    pub ping_every: Duration,
    pub dead_after: Duration,
    pub standby_ping: Duration,
    pub standby_dead_after: Duration,
    pub tick: Duration,
    pub probe_active: Duration,
    pub probe_standby: Duration,
    pub retire_after: Duration,
    pub write_stall: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            ack_timeout: ACK_TIMEOUT,
            hold_bytes: HOLD_BYTES,
            ping_after: PING_AFTER,
            suspect_after: SUSPECT_AFTER,
            ping_every: PING_EVERY,
            dead_after: DEAD_AFTER,
            standby_ping: STANDBY_PING,
            standby_dead_after: STANDBY_DEAD_AFTER,
            tick: LIVENESS_TICK,
            probe_active: PROBE_ACTIVE,
            probe_standby: PROBE_STANDBY,
            retire_after: RETIRE_AFTER,
            write_stall: WRITE_STALL,
        }
    }
}

pub(super) struct Parts {
    pub role: Role,
    pub first: (PathKind, Box<dyn PathIo>, Option<Box<dyn Any + Send>>),
    pub out_rx: mpsc::Receiver<Outbound>,
    pub ctl_rx: mpsc::UnboundedReceiver<Ctl>,
    pub inbound_tx: mpsc::Sender<Inbound>,
    pub events: mpsc::UnboundedSender<MuxEvent>,
    pub replay: Vec<BytesMut>,
    pub shared: std::sync::Arc<Shared>,
    pub timing: Timing,
    /// The version the session was bound at.
    pub version: u32,
    pub topology: tokio::sync::watch::Sender<super::mux::PathSnapshot>,
}

impl PathIo for Box<dyn PathIo> {
    fn send_message(&mut self, b: Bytes) -> hbb_common::futures::future::BoxFuture<'_, hbb_common::ResultType<()>> {
        (**self).send_message(b)
    }
    fn next_message(&mut self) -> hbb_common::futures::future::BoxFuture<'_, Option<Result<BytesMut, io::Error>>> {
        (**self).next_message()
    }
    fn set_send_timeout(&mut self, ms: u64) {
        (**self).set_send_timeout(ms)
    }
    fn set_raw(&mut self) {
        (**self).set_raw()
    }
    fn set_max_packet_length(&mut self, n: usize) {
        (**self).set_max_packet_length(n)
    }
    fn flush(&mut self, w: Duration) -> hbb_common::futures::future::BoxFuture<'_, ()> {
        (**self).flush(w)
    }
    fn linger(&mut self, w: Duration) -> hbb_common::futures::future::BoxFuture<'_, ()> {
        (**self).linger(w)
    }
    fn rx_progress(&self) -> Option<u64> {
        (**self).rx_progress()
    }
    fn pending_rx_bytes(&self) -> usize {
        (**self).pending_rx_bytes()
    }
}

struct Entry {
    h: PathHandle,
    kind: PathKind,
    _guard: Option<Box<dyn Any + Send>>,
    /// Since when the path carries a direction (or was made): its silence is counted from the
    /// later of this and the last thing it gave us, so a standby that has just been called on
    /// is not judged by how long it has been idle.
    active_since: Instant,
    last_ping: Instant,
    /// When something was last written to the path: a path that has been written to for a while
    /// is pinged, so the peer hears from this side even when it has nothing to read.
    last_write: std::cell::Cell<Instant>,
    /// While the session is suspect (a path that carries a direction went quiet) a standby is
    /// being asked whether it is there: since when. Its silence counts from then.
    probe_since: Option<Instant>,
    /// Quality probes (protocol v2, controlling side only; unused otherwise).
    probes: ProbeTracker,
}

impl Drop for Entry {
    fn drop(&mut self) {
        // A task stuck in a write must not keep its stream alive past the path.
        self.h.abort();
    }
}

/// A selection this side (the controlling one) made and has not seen finished.
struct Selection {
    target: PathId,
    started: Instant,
    /// The old path was retired already (once per selection).
    retired: bool,
}

/// This side's sending direction mid-switch.
struct OutSwitch {
    plan: SwitchPlan,
    held: VecDeque<Outbound>,
    held_bytes: usize,
    deadline: Instant,
}

struct Actor {
    role: Role,
    /// Controlling side: the id of the last `path_select` sent. Controlled side: of the last one
    /// taken (the next must be higher).
    last_selection: u64,
    /// Controlling side, v2: chooses the path to send on from what the probes say.
    selector: PathSelector,
    /// Controlling side: a selection in progress (until both directions are on its target, or
    /// it timed out). While there is one no new selection is made.
    sel: Option<Selection>,
    /// Controlled side, v2: the path the controlling side last asked this side's sending direction
    /// to go to, kept while a switch of this side's own is in flight and applied when it is over.
    want_out: Option<PathId>,
    /// Controlling side, v2: when the directions were last found on different paths and a
    /// selection was sent to bring them together.
    last_reconcile: Option<Instant>,
    /// Paths ended on purpose by a retire (v2): nothing they say afterwards is taken as control,
    /// so a late frame cannot bring one back.
    retired: VecDeque<PathId>,
    /// While a retired path is being closed: where its directions go (the target the selection
    /// announced), instead of the best path left.
    forced_target: Option<PathId>,
    /// The inbound direction's fall-back target of a retire, kept until what the retired path
    /// had already read has been taken.
    inbound_fallback_to: Option<PathId>,
    /// Epoch of `sent_at_ms` in the probes.
    started: Instant,
    /// The version the session was bound at: v2 behaviour runs only at 2 or more.
    version: u32,
    timing: Timing,
    core: SessionCore,
    paths: HashMap<PathId, Entry>,
    events: mpsc::Receiver<PathEvent>,
    events_tx: mpsc::Sender<PathEvent>,
    /// Told by a path's task when its writer has room again (the actor may be waiting on that).
    wake: std::sync::Arc<tokio::sync::Notify>,
    life: mpsc::UnboundedReceiver<Life>,
    life_tx: mpsc::UnboundedSender<Life>,
    /// Messages taken from each path so far.
    received: HashMap<PathId, u64>,
    /// Paths that ended with messages of theirs still on the way: (owed, the entry, kept so its
    /// task is not cut short). Gone when all arrived.
    dead: HashMap<PathId, (u64, Entry)>,
    /// The inbound path ended while its last messages were on the way: the fall-back waits for them.
    inbound_fallback_after: Option<PathId>,
    /// How the last path ended, while its messages are still on the way.
    last_reason: Option<super::mux::CloseReason>,
    inbound: mpsc::Sender<Inbound>,
    /// What the session has no room for yet; paths are not read while it is not empty.
    overflow: VecDeque<Inbound>,
    recv: RecvOrder<BytesMut>,
    out: Option<OutSwitch>,
    /// Markers for a path this side does not have yet.
    deferred: Vec<(PathId, MpSwitchMarker)>,
    next_liveness: Instant,
    knobs: Vec<Knob>,
    mux_events: mpsc::UnboundedSender<MuxEvent>,
    shared: std::sync::Arc<Shared>,
    /// Set when the last path ended: how.
    ended: bool,
    topology: tokio::sync::watch::Sender<PathSnapshot>,
}

pub(super) async fn run(mut p: Parts) {
    let (events_tx, events) = mpsc::channel(64);
    let (life_tx, life) = mpsc::unbounded_channel();
    let core = SessionCore::new(
        super::auth::SessionId([0; 16]),
        String::new(),
        DEFAULT_MAX_PATHS,
    );
    let mut a = Actor {
        role: p.role,
        started: Instant::now(),
        last_selection: 0,
        selector: PathSelector::new(SelectorConfig::default()),
        sel: None,
        want_out: None,
        last_reconcile: None,
        retired: VecDeque::new(),
        forced_target: None,
        inbound_fallback_to: None,
        version: p.version,
        timing: p.timing,
        core,
        paths: HashMap::new(),
        events,
        events_tx,
        wake: Default::default(),
        life,
        life_tx,
        received: HashMap::new(),
        dead: HashMap::new(),
        inbound_fallback_after: None,
        last_reason: None,
        inbound: p.inbound_tx,
        overflow: VecDeque::new(),
        recv: RecvOrder::new(INITIAL_PATH, HOLD_CAP),
        out: None,
        deferred: Vec::new(),
        next_liveness: Instant::now() + p.timing.tick,
        knobs: Vec::new(),
        mux_events: p.events,
        shared: p.shared,
        ended: false,
        topology: p.topology,
    };
    let (kind, io, guard) = p.first;
    let _ = a.core.attach_initial(INITIAL_PATH, kind);
    a.start_path(INITIAL_PATH, kind, io, guard);
    a.sync_in_progress();
    a.sync_active();
    a.sync_topology();
    // What the login path said before there was a mux comes first (not counted as read by the
    // path's task: it was read by the session).
    for data in std::mem::take(&mut p.replay) {
        a.on_message(INITIAL_PATH, data);
    }

    enum Step {
        Event(Option<PathEvent>),
        Life(Option<Life>),
        Ctl(Option<Ctl>),
        Out(Option<Outbound>),
        Room(bool),
        Timer,
        Wake,
    }
    loop {
        let out_ready = a.out_ready();
        let deadline = a.next_deadline();
        let overflowing = !a.overflow.is_empty();
        let step = tokio::select! {
            // The end of a path is read whatever else is stuck: a session that takes no messages
            // must still learn that its path is dead.
            l = a.life.recv() => Step::Life(l),
            _ = a.wake.notified() => Step::Wake,
            ev = a.events.recv(), if !overflowing => Step::Event(ev),
            ctl = p.ctl_rx.recv() => Step::Ctl(ctl),
            out = p.out_rx.recv(), if out_ready => Step::Out(out),
            // Room in the session's queue again (the permit is given back at once: only this
            // task sends there).
            room = a.inbound.reserve(), if overflowing => Step::Room(room.is_ok()),
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => Step::Timer,
        };
        match step {
            Step::Event(Some(ev)) => a.on_event(ev),
            Step::Life(Some(l)) => a.on_closed(l),
            Step::Ctl(Some(c)) => a.on_ctl(c),
            Step::Out(Some(o)) => a.on_outbound(o),
            Step::Room(true) => {
                if let Some(i) = a.overflow.pop_front() {
                    match a.inbound.try_send(i) {
                        Err(TrySendError::Full(i)) => a.overflow.push_front(i),
                        Ok(()) | Err(TrySendError::Closed(_)) => {}
                    }
                }
            }
            Step::Timer => a.on_timer(),
            Step::Wake => {}
            // The session dropped its handle, or the session's queue is gone.
            Step::Event(None) | Step::Life(None) | Step::Ctl(None) | Step::Out(None) | Step::Room(false) => break,
        }
        a.sync_active();
        a.sync_topology();
        a.settle_selection();
        #[cfg(test)]
        a.shared.selecting.store(a.sel.is_some(), std::sync::atomic::Ordering::SeqCst);
        if a.ended {
            break;
        }
    }
    // What the session was owed is still delivered; then the stream ends.
    while let Some(i) = a.overflow.pop_front() {
        if a.inbound.send(i).await.is_err() {
            break;
        }
    }
}

/// What the controlled side knows when a `path_select` arrives.
pub(super) struct SelectView {
    pub version: u32,
    pub role: Role,
    pub last_selection: u64,
    /// The path the frame came on.
    pub arrived_on: PathId,
    /// `None` when the target is not attached, else whether it is still pending.
    pub target_pending: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SelectError {
    /// The session is not bound at version 2.
    NotV2,
    /// Only the controlled side takes a selection.
    WrongRole,
    /// Not higher than the last one taken (a replay or a reordering).
    Stale,
    /// Not written on the path it names as the target.
    WrongPath,
    UnknownTarget,
    PendingTarget,
    /// It retires the target itself. (A path to retire that is not here is fine: it may have
    /// ended on this side already, and the selection still has to be followed.)
    BadRetire,
}

/// Whether a `path_select` may be acted on. Pure, so every refusal can be tested alone.
pub(super) fn validate_select(v: &SelectView, s: &MpPathSelect) -> Result<(), SelectError> {
    if v.version < super::negotiate::V2 {
        return Err(SelectError::NotV2);
    }
    if v.role != Role::Server {
        return Err(SelectError::WrongRole);
    }
    if s.selection_id <= v.last_selection {
        return Err(SelectError::Stale);
    }
    let target = PathId(s.target_path);
    if v.arrived_on != target {
        return Err(SelectError::WrongPath);
    }
    match v.target_pending {
        None => return Err(SelectError::UnknownTarget),
        Some(true) => return Err(SelectError::PendingTarget),
        Some(false) => {}
    }
    if s.retire_path != 0 && s.retire_path == s.target_path {
        return Err(SelectError::BadRetire);
    }
    Ok(())
}

pub(super) fn is_control(data: &[u8]) -> bool {
    // `Message.multipath` is field 100, wire type 2: tag bytes 0xA2 0x06, first in the message.
    data.len() >= 2 && data[0] == 0xA2 && data[1] == 0x06
}

impl Actor {
    fn out_dir(&self) -> Direction {
        self.role.out_dir()
    }

    fn in_dir(&self) -> Direction {
        self.role.in_dir()
    }

    fn start_path(
        &mut self,
        id: PathId,
        kind: PathKind,
        io: Box<dyn PathIo>,
        guard: Option<Box<dyn Any + Send>>,
    ) {
        let h = spawn_path(id, io, self.events_tx.clone(), self.life_tx.clone(), self.wake.clone());
        for k in &self.knobs {
            h.knob(*k);
        }
        let now = Instant::now();
        self.paths.insert(id, Entry { h, kind, _guard: guard, active_since: now, last_ping: now, last_write: std::cell::Cell::new(now), probe_since: None, probes: ProbeTracker::new(id) });
        self.shared
            .path_count
            .store(self.paths.len(), std::sync::atomic::Ordering::Release);
    }

    fn sync_active(&self) {
        use std::sync::atomic::Ordering::Release;
        let id = |d: Direction| self.core.active_path(d).map_or(0, |p| p.0 as usize);
        self.shared.out_path.store(id(self.out_dir()), Release);
        self.shared.in_path.store(id(self.in_dir()), Release);
    }

    /// Publishes the path table when it differs from what was last published.
    fn sync_topology(&self) {
        let (out, inb) = (self.core.active_path(self.out_dir()), self.core.active_path(self.in_dir()));
        let mut paths: Vec<_> = self
            .paths
            .iter()
            .map(|(id, e)| PathInfo { id: *id, kind: e.kind, out: out == Some(*id), inbound: inb == Some(*id) })
            .collect();
        paths.sort_by_key(|p| p.id);
        let free_slots = DEFAULT_MAX_PATHS.saturating_sub(paths.len());
        self.topology.send_if_modified(|s| {
            let same = s.paths == paths && s.free_slots == free_slots;
            if !same {
                *s = PathSnapshot { paths, free_slots };
            }
            !same
        });
    }

    fn sync_in_progress(&self) {
        *self.shared.in_progress.lock().unwrap() =
            self.paths.get(&self.recv.current()).map(|e| e.h.clone());
    }

    /// Room for another message from the session? Not while a path's writer has too much queued,
    /// nor while the messages held for a switch are at their cap.
    fn out_ready(&self) -> bool {
        match &self.out {
            Some(sw) => sw.held.len() < HOLD_CAP && sw.held_bytes < self.timing.hold_bytes,
            None => self
                .core
                .active_path(self.out_dir())
                .and_then(|p| self.paths.get(&p))
                .map_or(true, |e| e.h.pending_bytes() < PATH_PENDING_LIMIT),
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        [
            Some(self.next_liveness),
            self.out.as_ref().map(|s| s.deadline),
            self.sel.as_ref().map(|s| s.started + self.selection_timeout()),
            // Once the retire time has come, the check goes with the liveness tick (the old path
            // may be shown congested later); an expired deadline here would only spin.
            self.sel
                .as_ref()
                .filter(|s| !s.retired)
                .map(|s| s.started + self.timing.retire_after)
                .filter(|d| *d > Instant::now()),
        ]
            .into_iter()
            .flatten()
            .min()
    }

    fn deliver(&mut self, item: Inbound) {
        if self.overflow.is_empty() {
            match self.inbound.try_send(item) {
                Ok(()) | Err(TrySendError::Closed(_)) => {}
                Err(TrySendError::Full(i)) => self.overflow.push_back(i),
            }
        } else {
            self.overflow.push_back(item);
        }
    }

    fn emit(&self, e: MuxEvent) {
        let _ = self.mux_events.send(e);
    }

    fn kind_of(&self, id: PathId) -> PathKind {
        self.paths.get(&id).map_or(PathKind::Relay, |e| e.kind)
    }

    // ---- what the session sends ----

    fn on_outbound(&mut self, o: Outbound) {
        match &mut self.out {
            Some(sw) => {
                if let Outbound::Data(b) = &o {
                    sw.held_bytes += b.len();
                }
                sw.held.push_back(o)
            }
            None => {
                if let Some(p) = self.core.active_path(self.role.out_dir()) {
                    self.write_to(p, o);
                }
            }
        }
    }

    fn write_to(&self, path: PathId, o: Outbound) {
        let Some(e) = self.paths.get(&path) else {
            return;
        };
        e.last_write.set(Instant::now());
        match o {
            Outbound::Data(b) => {
                if !e.h.send(b) {
                    log::debug!("[CONN-MP] write to closed path {}", path.0);
                }
            }
            Outbound::Drain { within, linger, done } => e.h.drain(within, linger, done),
        }
    }

    fn write_control(&self, path: PathId, m: &Message) {
        if let (Some(e), Ok(b)) = (self.paths.get(&path), m.write_to_bytes()) {
            e.last_write.set(Instant::now());
            e.h.send(Bytes::from(b));
        }
    }

    fn on_ctl(&mut self, c: Ctl) {
        match c {
            Ctl::Knob(k) => {
                self.knobs.retain(|x| std::mem::discriminant(x) != std::mem::discriminant(&k));
                self.knobs.push(k);
                for e in self.paths.values() {
                    e.h.knob(k);
                }
            }
            #[cfg(test)]
            Ctl::ClosePath(id) => {
                if let Some(e) = self.paths.get(&id) {
                    e.h.close();
                }
            }
            Ctl::AddPath { id, kind, io, guard } => {
                if self.paths.contains_key(&id) || self.retired.contains(&id) || self.core.attach(id, kind).is_err() {
                    log::warn!("[CONN-MP] path {} refused (id in use or too many)", id.0);
                    return; // `io` and `guard` drop: the stream closes, the place is freed
                }
                let _ = self.core.mark_warm(id);
                self.start_path(id, kind, io, guard);
                log::info!("[CONN-MP] path {} ({:?}) is warm", id.0, kind);
                self.retry_deferred();
                self.maybe_begin_switch();
            }
        }
    }

    // ---- what the paths read ----

    fn on_event(&mut self, ev: PathEvent) {
        let PathEvent { path, data } = ev;
        *self.received.entry(path).or_insert(0) += 1;
        self.on_message(path, data);
        self.check_drained(path);
    }

    fn on_message(&mut self, path: PathId, data: BytesMut) {
        if is_control(&data) {
            if self.retired.contains(&path) {
                log::info!("[CONN-MP] control frame from retired path {} ignored", path.0);
                return;
            }
            if let Ok(m) = Message::parse_from_bytes(&data) {
                if let Some(mp) = wire::multipath(&m) {
                    self.on_control(path, mp);
                    return;
                }
            }
        }
        match self.recv.on_message(path, data) {
            Ok(Delivery::Deliver(d)) => self.deliver(Ok(d)),
            Ok(Delivery::Held) | Ok(Delivery::Dropped) => {}
            Err(e) => log::warn!("[CONN-MP] message on path {} not kept: {e:?}", path.0),
        }
    }

    /// A path that ended is finished with once all it had read has been taken.
    fn check_drained(&mut self, path: PathId) {
        let Some((owed, _)) = self.dead.get(&path) else {
            return;
        };
        if self.received.get(&path).copied().unwrap_or(0) < *owed {
            return;
        }
        self.dead.remove(&path);
        self.received.remove(&path);
        if self.inbound_fallback_after == Some(path) {
            self.inbound_fallback_after = None;
            self.finish_inbound_fallback();
        }
        if self.paths.is_empty() && self.dead.is_empty() {
            self.finish_session();
        }
    }

    fn on_control(&mut self, path: PathId, mp: &base::message_proto::MultipathMessage) {
        match &mp.union {
            Some(Union::SwitchMarker(m)) => {
                if m.abort {
                    self.on_abort(path, m);
                } else {
                    self.on_marker(path, m.clone());
                }
            }
            Some(Union::SwitchMarkerAck(a)) => {
                if Direction::from_proto(a.direction) == Some(self.out_dir()) {
                    self.on_ack(path, a.epoch);
                } else {
                    log::info!("[CONN-MP] ack refused: direction {:?} is not the one this side sends", a.direction);
                }
            }
            Some(Union::PathEvent(ev)) => self.on_path_event(path, ev),
            // Any frame is the path alive (the task noted it); a ping is answered on its path.
            Some(Union::PathSelect(s)) => self.on_path_select(path, s),
            Some(Union::PathPing(p)) => self.write_control(path, &wire::path_pong(p)),
            Some(Union::PathPong(p)) => {
                if self.probing() {
                    let now = Instant::now();
                    if let Some(e) = self.paths.get_mut(&path) {
                        e.probes.pong(path, p.path_id, p.seq, now);
                        #[cfg(test)]
                        self.shared.samples.lock().unwrap().insert(path, e.probes.samples());
                    }
                }
            }
            _ => {}
        }
    }

    /// The controlling side chose a path (protocol v2). Taken only if it checks out.
    fn on_path_select(&mut self, path: PathId, s: &MpPathSelect) {
        let target = PathId(s.target_path);
        let view = SelectView {
            version: self.version,
            role: self.role,
            last_selection: self.last_selection,
            arrived_on: path,
            target_pending: self.core.path(target).map(|p| p.state == PathState::Pending),
        };
        match validate_select(&view, s) {
            Ok(()) => {
                self.last_selection = s.selection_id;
                log::info!("[CONN-MP] path select {}: target {}, retire {}", s.selection_id, s.target_path, s.retire_path);
                if s.retire_path != 0 {
                    let old = PathId(s.retire_path);
                    if self.paths.contains_key(&old) {
                        self.retire(old, target);
                    } else {
                        self.follow_retire_of_ended(old, target);
                    }
                } else {
                    // Not while a switch of this side's own is in flight: it is applied when
                    // that one is over (`apply_wanted`).
                    self.want_out = Some(target);
                    self.apply_wanted();
                }
            }
            Err(e) => log::info!("[CONN-MP] path select {} refused: {e:?}", s.selection_id),
        }
    }

    /// The latest target the controlling side asked for, once no switch of this side's own is in
    /// flight: switched to if it is still attached, ready and not the path in use.
    fn apply_wanted(&mut self) {
        if self.out.is_some() || self.ended {
            return;
        }
        let Some(to) = self.want_out.take() else {
            return;
        };
        let ready = self.paths.contains_key(&to) && self.core.path(to).map_or(false, |p| p.state != PathState::Pending);
        if !ready || self.core.active_path(self.out_dir()) == Some(to) {
            return;
        }
        if let Err(e) = self.start_out_switch(to) {
            log::warn!("[CONN-MP] select: switch to {} not started: {e:?}", to.0);
        }
    }

    fn on_marker(&mut self, path: PathId, m: MpSwitchMarker) {
        if Direction::from_proto(m.direction) != Some(self.in_dir()) {
            log::info!("[CONN-MP] marker refused: direction {:?} is not the one this side receives", m.direction);
            return;
        }
        // It must say what it is: written on the path it names as old, going to another one.
        if m.from_path != path.0 || m.to_path == path.0 {
            log::info!("[CONN-MP] marker refused: it names path {} but came on {}", m.from_path, path.0);
            return;
        }
        let to = PathId(m.to_path);
        if !self.paths.contains_key(&to) {
            // The peer may have finished the attach before this side added the path.
            if self.deferred.len() < DEFERRED_CAP {
                log::info!("[CONN-MP] marker for epoch {} waits: path {} is not here yet", m.epoch, m.to_path);
                self.deferred.push((path, m));
            } else {
                log::info!("[CONN-MP] marker for epoch {} refused: too many wait for a path", m.epoch);
            }
            return;
        }
        let in_dir = self.in_dir();
        match self.recv.on_marker(path, m.epoch, to) {
            Ok(rel) => {
                if rel.dropped > 0 {
                    log::warn!("[CONN-MP] {} held messages were for no path that carries", rel.dropped);
                }
                for msg in rel.msgs {
                    self.deliver(Ok(msg));
                }
                let moved = self
                    .core
                    .begin_switch(in_dir, to)
                    .and_then(|_| self.core.commit_switch(in_dir, m.epoch));
                if moved.is_err() {
                    let _ = self.core.fallback(in_dir, to);
                }
                self.write_control(path, &wire::switch_marker_ack(in_dir, m.epoch));
                self.sync_in_progress();
                log::info!("[CONN-MP] inbound moved {} -> {}", path.0, to.0);
                self.emit(MuxEvent::InSwitched { to, kind: self.kind_of(to) });
                self.note_active(to);
            }
            Err(e) => log::info!("[CONN-MP] marker epoch {} on path {} refused: {e:?}", m.epoch, path.0),
        }
    }

    /// The peer gave a switch up: undo it if it was taken, else only spend its epoch.
    fn on_abort(&mut self, path: PathId, m: &MpSwitchMarker) {
        let in_dir = self.in_dir();
        if Direction::from_proto(m.direction) != Some(in_dir) {
            log::info!("[CONN-MP] abort refused: direction {:?} is not the one this side receives", m.direction);
            return;
        }
        self.deferred.retain(|(_, d)| d.epoch != m.epoch);
        match self.recv.on_abort(path, m.epoch) {
            Aborted::Reverted => {
                let _ = self.core.fallback(in_dir, path);
                self.note_active(path);
                self.sync_in_progress();
                log::info!("[CONN-MP] switch {} abandoned by the peer: inbound back on {}", m.epoch, path.0);
            }
            Aborted::Spent => {
                self.core.spend_epoch(in_dir, m.epoch);
                log::info!("[CONN-MP] switch {} abandoned by the peer before it was taken", m.epoch);
            }
            Aborted::Ignored => {
                log::info!("[CONN-MP] abort of epoch {} on path {} ignored (nothing to undo)", m.epoch, path.0)
            }
        }
    }

    /// The peer ended a path on purpose and says so on another one: this side lets go of it at
    /// once (its directions fall back as for any path that ends), instead of waiting for a
    /// transport that may never show it.
    fn on_path_event(&mut self, on: PathId, ev: &base::message_proto::MpPathEvent) {
        use base::message_proto::mp_path_event::Kind;
        if ev.kind.enum_value() != Ok(Kind::Closed) {
            return;
        }
        let id = PathId(ev.path_id);
        match self.paths.get(&id) {
            Some(_) => {
                log::info!("[CONN-MP] peer closed path {} (told on {}): {}", id.0, on.0, ev.reason);
                self.force_close(id, super::mux::CloseReason::Requested);
            }
            None => log::info!("[CONN-MP] peer closed path {}, which is not here", id.0),
        }
    }

    /// Tells the peer, on a path that stays, that `id` is closed on purpose.
    fn announce_close(&self, id: PathId, why: &str) {
        use base::message_proto::mp_path_event::Kind;
        let to = self
            .paths
            .iter()
            .filter(|(p, _)| **p != id)
            .map(|(p, e)| ((e.kind == PathKind::Relay, p.0), *p))
            .min()
            .map(|(_, p)| p);
        if let Some(to) = to {
            self.write_control(to, &wire::path_event(id, Kind::Closed, why));
        }
    }

    fn retry_deferred(&mut self) {
        for (path, m) in std::mem::take(&mut self.deferred) {
            self.on_marker(path, m);
        }
    }

    fn on_ack(&mut self, path: PathId, epoch: u64) {
        let out_dir = self.out_dir();
        let Some(sw) = &self.out else {
            log::info!("[CONN-MP] ack for epoch {epoch} refused: no switch of this side is waiting");
            return;
        };
        // The ack comes back on the path the marker went out on, for this very switch.
        if sw.plan.epoch != epoch || sw.plan.from != path {
            log::info!(
                "[CONN-MP] ack for epoch {epoch} on path {} refused: the switch is epoch {} from path {}",
                path.0,
                sw.plan.epoch,
                sw.plan.from.0
            );
            return;
        }
        let Ok(plan) = self.core.commit_switch(out_dir, epoch) else {
            return;
        };
        let sw = self.out.take();
        if let Some(sw) = sw {
            for o in sw.held {
                self.write_to(plan.to, o);
            }
        }
        log::info!("[CONN-MP] outbound moved {} -> {}", plan.from.0, plan.to.0);
        self.emit(MuxEvent::OutSwitched { to: plan.to, kind: self.kind_of(plan.to) });
        self.note_active(plan.to);
        self.apply_wanted();
    }

    // ---- switching ----

    /// Phase 1 rule: when the sending direction is on a relay and a warm direct path exists, go
    /// to it.
    fn maybe_begin_switch(&mut self) {
        // From version 2 on the controlling side chooses (`maybe_select`); nothing is switched
        // to just because it is direct.
        if self.out.is_some() || self.ended || self.version >= super::negotiate::V2 {
            return;
        }
        let out_dir = self.out_dir();
        let Some(active) = self.core.active_path(out_dir) else {
            return;
        };
        if self.kind_of(active) != PathKind::Relay {
            return;
        }
        let target = self
            .paths
            .iter()
            .filter(|(id, e)| {
                **id != active
                    && e.kind != PathKind::Relay
                    && self.core.path(**id).map_or(false, |p| p.state != PathState::Pending)
            })
            .map(|(id, _)| *id)
            .min();
        let Some(to) = target else {
            return;
        };
        if let Err(e) = self.start_out_switch(to) {
            log::warn!("[CONN-MP] switch not started: {e:?}");
        }
    }

    /// Starts moving this side's sending direction to `to`: the marker goes behind everything
    /// already written to the old path, what the session sends meanwhile is held.
    fn start_out_switch(&mut self, to: PathId) -> Result<(), super::state::SessionError> {
        let out_dir = self.out_dir();
        let plan = self.core.begin_switch(out_dir, to)?;
        // Behind everything already written to the old path: its queue is in order.
        self.write_control(plan.from, &wire::switch_marker(out_dir, plan.epoch, plan.from, plan.to));
        log::info!("[CONN-MP] switching outbound {} -> {}", plan.from.0, plan.to.0);
        self.out = Some(OutSwitch {
            plan,
            held: VecDeque::new(),
            held_bytes: 0,
            deadline: Instant::now() + self.timing.ack_timeout,
        });
        Ok(())
    }

    /// How long a selection may take before it is forgotten: the peer's own switch gives up
    /// after `ack_timeout`.
    fn selection_timeout(&self) -> Duration {
        self.timing.ack_timeout + Duration::from_secs(2)
    }

    /// Controlling side, v2: asks the selector which path to send on; on a switch, moves this
    /// side's sending direction with the marker and tells the peer, on the target, to do the same.
    /// Nothing is asked while a selection is in progress.
    fn maybe_select(&mut self, now: Instant) {
        if !self.probing() || self.out.is_some() || self.sel.is_some() || self.ended {
            return;
        }
        // The directions on different paths (a switch of the peer's that did not go through while
        // ours did): ask again for the path ours is on, not more than every 3 s.
        let (out, inb) = (self.core.active_path(self.out_dir()), self.core.active_path(self.in_dir()));
        if let (Some(out), Some(inb)) = (out, inb) {
            if out != inb {
                let due = self.last_reconcile.map_or(true, |t| now.saturating_duration_since(t) >= RECONCILE_EVERY);
                if due && self.core.path(out).map_or(false, |p| p.state != PathState::Pending) {
                    self.last_reconcile = Some(now);
                    self.last_selection += 1;
                    log::info!(
                        "[CONN-MP] sending on {} but receiving on {}: selection {} asks the peer to follow",
                        out.0,
                        inb.0,
                        self.last_selection
                    );
                    self.write_control(out, &wire::path_select(self.last_selection, out, None));
                    self.sel = Some(Selection { target: out, started: now, retired: false });
                }
                return;
            }
        }
        let cands: Vec<Candidate> = self
            .paths
            .iter()
            .filter(|(id, _)| self.core.path(**id).map_or(false, |p| p.state != PathState::Pending))
            .map(|(_, e)| Candidate::of(&e.probes, e.kind != PathKind::Relay, now))
            .collect();
        let current = self.core.active_path(self.out_dir());
        if let Decision::Switch(to) = self.selector.decide(now, current, &cands) {
            self.start_selection(to, now);
        }
    }

    fn start_selection(&mut self, to: PathId, now: Instant) {
        if let Err(e) = self.start_out_switch(to) {
            log::warn!("[CONN-MP] selection of path {} not started: {e:?}", to.0);
            return;
        }
        self.last_selection += 1;
        log::info!("[CONN-MP] selection {}: path {}", self.last_selection, to.0);
        // Written on the target: that is how the peer knows it is reachable.
        self.write_control(to, &wire::path_select(self.last_selection, to, None));
        self.sel = Some(Selection { target: to, started: now, retired: false });
    }

    /// Controlling side: a selection whose marker is still not through `retire_after` on is
    /// stuck behind a path that is congested rather than dead (bytes still come, so liveness
    /// keeps it). The marker cannot be waited for: the old path is retired on both sides, at once
    /// and lossily, and what it carried goes to the selection's target.
    fn maybe_retire(&mut self, now: Instant) {
        let (target, started) = match &self.sel {
            Some(s) if !s.retired => (s.target, s.started),
            _ => return,
        };
        if now.saturating_duration_since(started) < self.timing.retire_after {
            return;
        }
        // The direction that is not on the target yet names the path to give up: this side's
        // marker is the one that is stuck, or else the peer's.
        let old = match &self.out {
            Some(o) if o.plan.to == target => Some(o.plan.from),
            _ => self.core.active_path(self.in_dir()).filter(|p| *p != target),
        };
        let usable = self.core.path(target).map_or(false, |p| p.state != PathState::Pending);
        match old {
            Some(old) if usable && self.paths.contains_key(&old) && self.congested(old, target, now) => {
                if let Some(s) = self.sel.as_mut() {
                    s.retired = true; // once per selection
                }
                self.last_selection += 1;
                log::warn!(
                    "[CONN-MP] selection {}: path {} is stuck, retired in favour of {}",
                    self.last_selection,
                    old.0,
                    target.0
                );
                // On the target, ahead of anything that goes there from now on.
                self.write_control(target, &wire::path_select(self.last_selection, target, Some(old)));
                self.retire(old, target);
            }
            _ => {}
        }
    }

    /// Whether `old` is shown to be congested rather than merely slow, by its own probes. Only a
    /// path that is not the relay can be (the relay is the session's safety net: it is never
    /// cut for being slow, the marker is waited for until `ack_timeout`), and then when
    ///  - its oldest unanswered probe is as old as `retire_after`, or
    ///  - probes have timed out on it and its score is worse than the target's by what the
    ///    selector counts as a clear gain.
    fn congested(&self, old: PathId, target: PathId, now: Instant) -> bool {
        let Some(e) = self.paths.get(&old).filter(|e| e.kind != PathKind::Relay) else {
            return false;
        };
        if e.probes.oldest_age(now).map_or(false, |a| a >= self.timing.retire_after) {
            return true;
        }
        let target_score = self.paths.get(&target).and_then(|t| t.probes.score(now));
        match (e.probes.score(now), target_score) {
            (Some(os), Some(ts)) => {
                e.probes.timeout_ratio() > 0.0 && os >= ts + self.selector.cfg().gain_needed(os)
            }
            _ => false,
        }
    }

    /// The controlling side retired `old`, which has ended on this side already (the paths are
    /// read independently, so its end may have been seen first and the directions have gone to
    /// whatever was best). Both directions still have to end on `target`: the sending one by the
    /// usual marker switch, the receiving one re-pointed at once (the peer sends there now, and
    /// its messages would be held for a marker that never comes).
    fn follow_retire_of_ended(&mut self, old: PathId, target: PathId) {
        log::info!("[CONN-MP] retire of path {}, already ended here: following to {}", old.0, target.0);
        if self.retired.len() == RETIRED_KEPT {
            self.retired.pop_front();
        }
        self.retired.push_back(old);
        self.want_out = Some(target);
        self.apply_wanted();
        let in_dir = self.in_dir();
        if self.recv.current() == target && self.core.active_path(in_dir) == Some(target) {
            return;
        }
        if self.inbound_fallback_after.is_some() {
            // What the path that ended had read is still being taken: the fall-back that waits for
            // it goes to the announced target.
            self.inbound_fallback_to = Some(target);
            return;
        }
        let _ = self.core.fallback(in_dir, target);
        for m in self.recv.fall_back(target) {
            self.deliver(Ok(m));
        }
        self.sync_in_progress();
        self.note_active(target);
        let kind = self.kind_of(target);
        self.emit(MuxEvent::FellBack { dir: in_dir, to: target, kind });
    }

    /// Ends `old` now, on purpose: nothing it says later is taken as control, and the directions
    /// it carried go to `target` (named by the peer, or by us, never picked by what happens to be
    /// left), the inbound one once what `old` had read is taken.
    fn retire(&mut self, old: PathId, target: PathId) {
        if !self.paths.contains_key(&old) || !self.paths.contains_key(&target) {
            return;
        }
        if self.retired.len() == RETIRED_KEPT {
            self.retired.pop_front();
        }
        self.retired.push_back(old);
        self.want_out = None;
        self.forced_target = Some(target);
        self.force_close(old, super::mux::CloseReason::Requested);
        self.forced_target = None;
    }

    /// Ends the selection in progress when both directions are on its target, its target is
    /// gone, or it has taken too long.
    fn settle_selection(&mut self) {
        let Some(sel) = &self.sel else {
            return;
        };
        let on_target = |d| self.core.active_path(d) == Some(sel.target);
        let done = on_target(self.out_dir()) && on_target(self.in_dir());
        let gone = !self.paths.contains_key(&sel.target);
        let late = Instant::now().saturating_duration_since(sel.started) >= self.selection_timeout();
        if done || gone || late {
            log::info!("[CONN-MP] selection of path {} over (done {done}, target gone {gone}, late {late})", sel.target.0);
            self.sel = None;
        }
    }

    /// `id` has just come to carry a direction: its silence counts from now.
    fn note_active(&mut self, id: PathId) {
        if let Some(e) = self.paths.get_mut(&id) {
            let now = Instant::now();
            // A standby that was being probed keeps what the probe has already told: no new
            // lease for a path that was silent while the active one was.
            e.active_since = e.probe_since.map_or(now, |p| p.min(now));
        }
    }

    fn on_timer(&mut self) {
        let now = Instant::now();
        if self.out.as_ref().map_or(false, |s| now >= s.deadline) {
            self.give_up_switch("no ack in time");
        }
        self.maybe_retire(now);
        if now >= self.next_liveness {
            self.next_liveness = now + self.timing.tick;
            self.check_liveness(now);
            self.maybe_select(now);
        }
    }

    /// Whether this side measures path quality with its pings: protocol v2, and the controlling
    /// side, which is the one that chooses paths. Everything else pings exactly as phase 1 did.
    fn probing(&self) -> bool {
        self.version >= super::negotiate::V2 && self.role == Role::Client
    }

    /// Pings the paths that need it and lets go of the ones that went silent.
    fn check_liveness(&mut self, now: Instant) {
        let carrying: Vec<PathId> = [self.out_dir(), self.in_dir()]
            .iter()
            .filter_map(|d| self.core.active_path(*d))
            .collect();
        let t = self.timing;
        let probing = self.probing();
        // Suspect: a path that carries a direction has been quiet. Then the standbys are asked
        // too, and judged as sharply, so that a session whose paths are all gone ends at once
        // rather than after the standby's own long patience.
        let suspect = carrying.iter().any(|id| {
            self.paths.get(id).map_or(false, |e| {
                now.saturating_duration_since(e.h.last_read().max(e.active_since)) >= t.suspect_after
            })
        });
        let mut dead = Vec::new();
        let mut pings = Vec::new();
        for (id, e) in self.paths.iter_mut() {
            let last = e.h.last_read();
            if probing {
                e.probes.tick(now);
            }
            let (base, dead_after, every, quiet) = if carrying.contains(id) && probing {
                // Probed on a schedule of its own, busy or idle.
                (last.max(e.active_since), t.dead_after, t.probe_active, Duration::ZERO)
            } else if carrying.contains(id) {
                (last.max(e.active_since), t.dead_after, t.ping_every, t.ping_after)
            } else if suspect {
                let since = *e.probe_since.get_or_insert(now);
                (last.max(since), t.dead_after, t.ping_every, Duration::ZERO)
            } else {
                e.probe_since = None;
                let every = if probing { t.probe_standby } else { t.standby_ping };
                (last, t.standby_dead_after, every, Duration::ZERO)
            };
            let silent = now.saturating_duration_since(base);
            // What counts as silence for the verdict. The task reads nothing while a write is in
            // flight, so a path draining a backlog (a relay across an ocean) looks mute though
            // the peer is talking: a write in flight for less than `write_stall` suspends the
            // verdict; a stalled one (`write_stall` or more) does not, and reads decide alone.
            // A write that completed counts as transport progress only while bytes are still
            // queued: an idle path gets nothing from it and dies in `dead_after` as ever.
            // Writes alone cannot keep a dead peer alive: once the kernel buffer is full a write
            // stalls, so the worst case is the time to fill the buffer plus `write_stall`
            // (and `dead_after` of read silence, already elapsed by then).
            let judged = match e.h.writing_since() {
                Some(ws) if now.saturating_duration_since(ws) < t.write_stall => Duration::ZERO,
                Some(_) => silent,
                None => match e.h.last_write_done() {
                    Some(wd) if e.h.pending_bytes() > 0 => silent.min(now.saturating_duration_since(wd)),
                    _ => silent,
                },
            };
            if judged > dead_after {
                dead.push((*id, silent));
            } else if (silent >= quiet
                || (carrying.contains(id)
                    && now.saturating_duration_since(e.last_write.get()) >= t.ping_after))
                && now.saturating_duration_since(e.last_ping) >= every
            {
                e.last_ping = now;
                // A probe carries a seq of its own; none while too many are unanswered. A path
                // that is not probed gets the phase 1 ping, which says nothing (seq 0).
                let seq = if probing { e.probes.sent(now) } else { Some(0) };
                if let Some(seq) = seq {
                    pings.push((*id, seq));
                }
            }
        }
        let sent_at_ms = now.saturating_duration_since(self.started).as_millis() as u64;
        for (id, seq) in pings {
            self.write_control(id, &wire::path_ping(id, seq, if seq == 0 { 0 } else { sent_at_ms }));
        }
        for (id, silent) in dead {
            self.declare_dead(id, silent);
        }
    }

    /// A path that gave nothing for too long: told to the peer on the best path left, cut (a
    /// write that never returns included), and its directions fall back.
    fn declare_dead(&mut self, id: PathId, silent: Duration) {
        use super::mux::CloseReason;
        if !self.paths.contains_key(&id) {
            return;
        }
        log::info!("[CONN-MP] path {} dead (silent {} ms)", id.0, silent.as_millis());
        self.announce_close(id, "silent");
        self.force_close(
            id,
            CloseReason::ReadError(format!("path {} silent for {} ms", id.0, silent.as_millis())),
        );
    }

    /// Ends a path now, without waiting for its task to say it ended: the task is cut and the
    /// path is handled as one that ended.
    fn force_close(&mut self, id: PathId, reason: super::mux::CloseReason) {
        let Some(e) = self.paths.get(&id) else {
            return;
        };
        e.h.abort();
        let total = self.received.get(&id).copied().unwrap_or(0);
        self.on_closed(Life { path: id, reason, total });
    }

    /// The best path left to carry a direction: a direct one before a relay, then the lowest id.
    fn best_remaining(&self) -> Option<PathId> {
        self.paths
            .iter()
            .map(|(id, e)| ((e.kind == PathKind::Relay, id.0), *id))
            .min()
            .map(|(_, id)| id)
    }

    /// The old path stays; the target is closed; what was held goes out on the old path. The
    /// marker is already on the old path and may arrive at the peer later: an abort for its
    /// epoch is written right behind it, so the peer undoes it, and both ends count the epoch
    /// as spent.
    fn give_up_switch(&mut self, why: &str) {
        let Some(sw) = self.out.take() else {
            return;
        };
        let out_dir = self.out_dir();
        self.core.abort_switch(out_dir);
        log::info!(
            "[CONN-MP] switch {} -> {} given up: {why}",
            sw.plan.from.0,
            sw.plan.to.0
        );
        self.write_control(
            sw.plan.from,
            &wire::switch_abort(out_dir, sw.plan.epoch, sw.plan.from, sw.plan.to),
        );
        // The target is closed unless the other direction is on it: giving a switch up undoes
        // this direction only.
        let in_use = self.core.active_path(self.in_dir()) == Some(sw.plan.to);
        if in_use {
            log::info!(
                "[CONN-MP] path {} stays: the other direction is on it",
                sw.plan.to.0
            );
        } else if self.paths.contains_key(&sw.plan.to) {
            self.announce_close(sw.plan.to, "switch given up");
            if let Some(e) = self.paths.get(&sw.plan.to) {
                e.h.close();
            }
        }
        for o in sw.held {
            self.on_outbound(o);
        }
        self.apply_wanted();
    }

    // ---- paths that end ----

    fn on_closed(&mut self, life: Life) {
        use super::mux::CloseReason;
        let Life { path: id, reason, total } = life;
        let Some(entry) = self.paths.remove(&id) else {
            return;
        };
        self.shared
            .path_count
            .store(self.paths.len(), std::sync::atomic::Ordering::Release);
        // What the path read is still on its way to this task: it is not lost, and it is not
        // reordered past what the direction falls back to.
        let got = self.received.get(&id).copied().unwrap_or(0);
        let owed = got < total;
        if owed {
            self.dead.insert(id, (total, entry));
        } else {
            self.received.remove(&id);
            drop(entry);
        }
        self.recv.forget_path(id);
        self.deferred.retain(|(p, m)| *p != id && PathId(m.to_path) != id);
        log::info!("[CONN-MP] path {} ended: {reason:?}", id.0);
        let was_inbound = self.recv.current() == id;
        let removal = self.core.remove_path(id).unwrap_or_default();
        // A selection is about the paths as they were: when a path that carried a direction
        // ended (the directions fall back to what is best now) or its switch was cut, it is
        // over. The selector decides again later; a stale one would retire a path that never
        // carried its marker.
        if self.sel.is_some() && (!removal.lost_active.is_empty() || !removal.aborted.is_empty()) {
            log::info!("[CONN-MP] selection dropped: path {} ended under it", id.0);
            self.sel = None;
        }
        if self.paths.is_empty() {
            self.last_reason = Some(reason.clone());
            if !owed && self.dead.is_empty() {
                self.finish_session();
            }
            let _ = (CloseReason::Eof, was_inbound);
            return;
        }
        // The directions that were on it go to a path that is left.
        let forced = self.forced_target.take().filter(|t| self.paths.contains_key(t));
        let fallback = forced.or_else(|| self.best_remaining());
        if let Some(to) = fallback {
            for dir in &removal.lost_active {
                let dir = *dir;
                let _ = self.core.fallback(dir, to);
                log::warn!("[CONN-MP] {:?} fell back to path {}", dir, to.0);
                let kind = self.kind_of(to);
                self.emit(MuxEvent::FellBack { dir, to, kind });
            }
            if was_inbound {
                self.inbound_fallback_to = forced;
                if owed {
                    self.inbound_fallback_after = Some(id);
                } else {
                    self.finish_inbound_fallback();
                }
            }
        }
        // A switch that lost a path cannot finish. The peer may have taken its marker: it is told
        // on the path that is left that the epoch is spent, and what was held goes out there.
        for plan in removal.aborted.iter().filter(|p| p.dir == self.out_dir()) {
            let target = [plan.from, plan.to].into_iter().find(|p| self.paths.contains_key(p));
            if let Some(t) = target {
                self.write_control(
                    t,
                    &wire::switch_abort(plan.dir, plan.epoch, plan.from, plan.to),
                );
            }
        }
        if self.out.is_some() && self.core.switch_in_flight(self.out_dir()).is_none() {
            if let Some(sw) = self.out.take() {
                for o in sw.held {
                    self.on_outbound(o);
                }
            }
        }
        if let Some(to) = fallback {
            self.note_active(to);
        }
        self.apply_wanted();
        self.maybe_begin_switch();
    }

    /// The inbound path ended and all it had read has been taken: what `to` held is released.
    fn finish_inbound_fallback(&mut self) {
        // The target a retire announced, if it is still here; else the best path left.
        let announced = self.inbound_fallback_to.take().filter(|t| self.paths.contains_key(t));
        let Some(to) = announced.or_else(|| self.best_remaining()) else {
            return;
        };
        self.note_active(to);
        for m in self.recv.fall_back(to) {
            self.deliver(Ok(m));
        }
        self.sync_in_progress();
    }

    /// No path is left and nothing more is on its way: the session's stream ends, with the
    /// error of the last path if it ended in one.
    fn finish_session(&mut self) {
        use super::mux::CloseReason;
        log::info!("[CONN-MP] no path left: the session ends ({:?})", self.last_reason);
        match self.last_reason.take() {
            Some(CloseReason::ReadError(e)) | Some(CloseReason::WriteError(e)) => {
                self.deliver(Err(io::Error::new(io::ErrorKind::ConnectionReset, e)))
            }
            _ => {}
        }
        self.ended = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> SelectView {
        SelectView {
            version: 2,
            role: Role::Server,
            last_selection: 4,
            arrived_on: PathId(2),
            target_pending: Some(false),
        }
    }

    fn select(id: u64, target: u32, retire: u32) -> MpPathSelect {
        let m = wire::path_select(id, PathId(target), (retire != 0).then_some(PathId(retire)));
        wire::multipath(&m).unwrap().path_select().clone()
    }

    #[test]
    fn mp2_path_select_roundtrip_and_validation() {
        // On the wire: the frame is a control frame, and what was put in comes out.
        let m = wire::path_select(9, PathId(2), Some(PathId(1)));
        let bytes = m.write_to_bytes().unwrap();
        assert!(is_control(&bytes));
        let back = Message::parse_from_bytes(&bytes).unwrap();
        let s = wire::multipath(&back).unwrap().path_select().clone();
        assert_eq!((s.selection_id, s.target_path, s.retire_path), (9, 2, 1));
        assert_eq!(wire::multipath(&wire::path_select(1, PathId(2), None)).unwrap().path_select().retire_path, 0);

        assert_eq!(validate_select(&view(), &select(5, 2, 0)), Ok(()));
        assert_eq!(validate_select(&view(), &select(5, 2, 1)), Ok(()));
        let bad = |f: &dyn Fn(&mut SelectView), s: MpPathSelect| {
            let mut v = view();
            f(&mut v);
            validate_select(&v, &s)
        };
        assert_eq!(bad(&|v| v.version = 1, select(5, 2, 0)), Err(SelectError::NotV2));
        assert_eq!(bad(&|v| v.role = Role::Client, select(5, 2, 0)), Err(SelectError::WrongRole));
        assert_eq!(bad(&|_| {}, select(4, 2, 0)), Err(SelectError::Stale), "not higher");
        assert_eq!(bad(&|_| {}, select(3, 2, 0)), Err(SelectError::Stale), "older");
        assert_eq!(bad(&|v| v.arrived_on = PathId(1), select(5, 2, 0)), Err(SelectError::WrongPath));
        assert_eq!(bad(&|v| v.target_pending = None, select(5, 2, 0)), Err(SelectError::UnknownTarget));
        assert_eq!(bad(&|v| v.target_pending = Some(true), select(5, 2, 0)), Err(SelectError::PendingTarget));
        assert_eq!(bad(&|_| {}, select(5, 2, 2)), Err(SelectError::BadRetire), "retires its own target");
        // A path to retire that is gone here is fine: the selection is still followed.
        assert_eq!(validate_select(&view(), &select(5, 2, 7)), Ok(()));
    }
}
