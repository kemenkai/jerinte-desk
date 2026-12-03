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
//! left. After both directions are on the new path for a grace period, the old relay is closed.

use std::{
    any::Any,
    collections::{HashMap, VecDeque},
    io,
    time::Duration,
};

use base::message_proto::{multipath_message::Union, Message, MpSwitchMarker};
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
        spawn_path, Ctl, Inbound, Knob, Life, MuxEvent, Outbound, PathEvent, PathHandle, PathIo,
        Role, Shared, INITIAL_PATH, PATH_PENDING_LIMIT,
    },
    order::{Aborted, Delivery, RecvOrder},
    path::{Direction, PathId, PathKind, PathState},
    state::{SessionCore, SwitchPlan, DEFAULT_MAX_PATHS},
    wire,
};

/// How long the peer has to ack a marker.
pub const ACK_TIMEOUT: Duration = Duration::from_secs(10);
/// How long both directions must have been on the new path before the old relay is closed.
pub const GRACE: Duration = Duration::from_secs(2);
/// Most messages held while a switch is in flight (either way).
const HOLD_CAP: usize = 1024;
/// Most markers kept for a path the peer named before this side has it.
const DEFERRED_CAP: usize = 4;

/// Most bytes held while a switch is in flight.
pub const HOLD_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub ack_timeout: Duration,
    pub grace: Duration,
    pub hold_bytes: usize,
}

impl Default for Timing {
    fn default() -> Self {
        Self { ack_timeout: ACK_TIMEOUT, grace: GRACE, hold_bytes: HOLD_BYTES }
    }
}

pub(super) struct Parts {
    pub role: Role,
    pub first: (PathKind, Box<dyn PathIo>),
    pub out_rx: mpsc::Receiver<Outbound>,
    pub ctl_rx: mpsc::UnboundedReceiver<Ctl>,
    pub inbound_tx: mpsc::Sender<Inbound>,
    pub events: mpsc::UnboundedSender<MuxEvent>,
    pub replay: Vec<BytesMut>,
    pub shared: std::sync::Arc<Shared>,
    pub timing: Timing,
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
}

struct Entry {
    h: PathHandle,
    kind: PathKind,
    _guard: Option<Box<dyn Any + Send>>,
}

impl Drop for Entry {
    fn drop(&mut self) {
        // A task stuck in a write must not keep its stream alive past the path.
        self.h.abort();
    }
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
    /// The path the directions left, until it is closed.
    old_path: Option<PathId>,
    grace: Option<(PathId, Instant)>,
    knobs: Vec<Knob>,
    mux_events: mpsc::UnboundedSender<MuxEvent>,
    shared: std::sync::Arc<Shared>,
    /// Set when the last path ended: how.
    ended: bool,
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
        old_path: None,
        grace: None,
        knobs: Vec::new(),
        mux_events: p.events,
        shared: p.shared,
        ended: false,
    };
    let (kind, io) = p.first;
    let _ = a.core.attach_initial(INITIAL_PATH, kind);
    a.start_path(INITIAL_PATH, kind, io, None);
    a.sync_in_progress();
    a.sync_active();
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
        self.paths.insert(id, Entry { h, kind, _guard: guard });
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
        [self.out.as_ref().map(|s| s.deadline), self.grace.map(|g| g.1)]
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
                if self.paths.contains_key(&id) || self.core.attach(id, kind).is_err() {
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
            _ => {}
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
                self.after_commit(path);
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
                self.sync_in_progress();
                log::info!("[CONN-MP] switch {} abandoned by the peer: inbound back on {}", m.epoch, path.0);
                self.update_grace();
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
            Some(e) => {
                log::info!("[CONN-MP] peer closed path {} (told on {}): {}", id.0, on.0, ev.reason);
                e.h.close();
            }
            None => log::info!("[CONN-MP] peer closed path {}, which is not here", id.0),
        }
    }

    /// Tells the peer, on a path that stays, that `id` is closed on purpose.
    fn announce_close(&self, id: PathId, why: &str) {
        use base::message_proto::mp_path_event::Kind;
        let to = self
            .core
            .active_path(self.out_dir())
            .filter(|p| *p != id)
            .or_else(|| self.paths.keys().copied().filter(|p| *p != id).min());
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
        self.after_commit(plan.from);
    }

    // ---- switching ----

    /// Phase 1 rule: when the sending direction is on a relay and a warm direct path exists, go
    /// to it.
    fn maybe_begin_switch(&mut self) {
        if self.out.is_some() || self.ended {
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
        match self.core.begin_switch(out_dir, to) {
            Ok(plan) => {
                // Behind everything already written to the old path: its queue is in order.
                self.write_control(
                    plan.from,
                    &wire::switch_marker(out_dir, plan.epoch, plan.from, plan.to),
                );
                log::info!("[CONN-MP] switching outbound {} -> {}", plan.from.0, plan.to.0);
                self.out = Some(OutSwitch {
                    plan,
                    held: VecDeque::new(),
                    held_bytes: 0,
                    deadline: Instant::now() + self.timing.ack_timeout,
                });
            }
            Err(e) => log::warn!("[CONN-MP] switch not started: {e:?}"),
        }
    }

    /// A direction left `old`: when both have, it is closed after the grace period.
    fn after_commit(&mut self, old: PathId) {
        self.old_path = Some(old);
        self.update_grace();
    }

    fn update_grace(&mut self) {
        let Some(old) = self.old_path else {
            self.grace = None;
            return;
        };
        let off = self.paths.contains_key(&old)
            && self.core.active_path(self.out_dir()) != Some(old)
            && self.core.active_path(self.in_dir()) != Some(old);
        if off {
            if self.grace.is_none() {
                self.grace = Some((old, Instant::now() + self.timing.grace));
            }
        } else {
            self.grace = None;
        }
    }

    fn on_timer(&mut self) {
        let now = Instant::now();
        if self.out.as_ref().map_or(false, |s| now >= s.deadline) {
            self.give_up_switch("no ack in time");
        }
        if let Some((old, at)) = self.grace {
            if now >= at {
                self.grace = None;
                self.old_path = None;
                let in_use = [self.out_dir(), self.in_dir()]
                    .iter()
                    .any(|d| self.core.active_path(*d) == Some(old));
                if !in_use && self.paths.contains_key(&old) {
                    log::info!("[CONN-MP] old path {} closed after the grace period", old.0);
                    self.announce_close(old, "switched away");
                    if let Some(e) = self.paths.get(&old) {
                        e.h.close();
                    }
                }
            }
        }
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
        if self.grace.map_or(false, |g| g.0 == id) {
            self.grace = None;
        }
        if self.old_path == Some(id) {
            self.old_path = None;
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
        let fallback = self.paths.keys().copied().min();
        if let Some(to) = fallback {
            for dir in &removal.lost_active {
                let dir = *dir;
                let _ = self.core.fallback(dir, to);
                log::warn!("[CONN-MP] {:?} fell back to path {}", dir, to.0);
                let kind = self.kind_of(to);
                self.emit(MuxEvent::FellBack { dir, to, kind });
            }
            if was_inbound {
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
        self.update_grace();
        self.maybe_begin_switch();
    }

    /// The inbound path ended and all it had read has been taken: what `to` held is released.
    fn finish_inbound_fallback(&mut self) {
        let Some(to) = self.paths.keys().copied().min() else {
            return;
        };
        for m in self.recv.fall_back(to) {
            self.deliver(Ok(m));
        }
        self.sync_in_progress();
    }

    /// No path is left and nothing more is on its way: the session's stream ends, with the
    /// error of the last path if it ended in one.
    fn finish_session(&mut self) {
        use super::mux::CloseReason;
        match self.last_reason.take() {
            Some(CloseReason::ReadError(e)) | Some(CloseReason::WriteError(e)) => {
                self.deliver(Err(io::Error::new(io::ErrorKind::ConnectionReset, e)))
            }
            _ => {}
        }
        self.ended = true;
    }
}
