use super::VideoSource;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

// Generous on purpose: leave room for 3% random loss and SCTP retransmission.
pub const QUEUE_ALLOWANCE: Duration = Duration::from_millis(200);
const MIN_RTT: u32 = 20;
const MAX_WAIT: Duration = Duration::from_millis(50);
const POLL_INTERVAL: Duration = Duration::from_millis(1);
const ACK_RATE_MAX_AGE: Duration = Duration::from_secs(1);
/// A connection with bytes in flight whose ACKs have not progressed for this long is hung, not
/// congested (a congested path still delivers, and the ACKs keep coming): it does not hold frames.
const ACK_STALE_MS: u64 = 3_000;

type Subscription = (VideoSource, usize);

// Fork: observation only; integrate the previous state before every send, ACK or W event.
#[derive(Clone, Copy, Default)]
struct WindowDiag {
    start: Option<Instant>,
    at: Option<Instant>,
    window: u64,
    bytes: u64,
    totals: Option<(u64, u64, u64)>,
    generation: u64,
    sent_delta: u64,
    ack_delta: u64,
    peer_delta_ms: u64,
    full_us: u64,
    wait_us: u64,
    waiters: u64,
    frame_counts: (u64, u64),
    inflight_range: (u64, u64),
    recent: Option<(u64, u64, u64)>,
}
impl WindowDiag {
    fn advance(&mut self, now: Instant) -> Option<Self> {
        let end = *self.start.get_or_insert(now) + Duration::from_secs(1);
        let full = self.window > 0 && self.totals.is_some_and(|(_, ack, _)| ack > 0) && self.bytes > self.window;
        let elapsed = now.min(end).saturating_duration_since(self.at.unwrap_or(now)).as_micros() as u64;
        if full { self.full_us += elapsed; }
        if self.waiters > 0 { self.wait_us += elapsed; }
        self.at = Some(now);
        if now < end { return None; }
        let old = *self;
        let next = end + Duration::from_secs(now.duration_since(end).as_secs());
        self.recent = Some(if next == end { (old.sent_delta, old.ack_delta, old.full_us) } else { (0, 0, if full { 1_000_000 } else { 0 }) });
        self.start = Some(next);
        (self.sent_delta, self.ack_delta, self.peer_delta_ms) = (0, 0, 0);
        self.full_us = if full { now.duration_since(next).as_micros() as u64 } else { 0 };
        self.wait_us = if self.waiters > 0 { now.duration_since(next).as_micros() as u64 } else { 0 };
        self.frame_counts = (0, 0);
        self.inflight_range = (self.bytes, self.bytes);
        (old.window > 0 && old.totals.is_some_and(|(_, ack, _)| ack > 0) && (old.sent_delta > 0 || old.ack_delta > 0)).then_some(old)
    }
}
pub(in crate::server) struct ConnectionState {
    id: i32,
    diag: Mutex<WindowDiag>,
    bytes: AtomicU64,
    delivered_kbps: AtomicU32,
    last_ack_ms: AtomicU64,
    supported: AtomicBool,
    closed: AtomicBool,
    subscriptions: Mutex<HashSet<Subscription>>,
    pub(in crate::server) last_ack: Mutex<Option<Instant>>,
}

impl ConnectionState {
    fn new(id: i32) -> Self {
        Self {
            id,
            diag: Mutex::new(WindowDiag::default()),
            bytes: AtomicU64::new(0),
            delivered_kbps: AtomicU32::new(0),
            last_ack_ms: AtomicU64::new(0),
            supported: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            subscriptions: Mutex::new(HashSet::new()),
            last_ack: Mutex::new(None),
        }
    }

    fn subscribe(&self, key: Subscription) {
        self.closed.store(false, Ordering::Release);
        self.subscriptions.lock().unwrap().insert(key);
    }

    fn unsubscribe(&self, key: Subscription) {
        self.subscriptions.lock().unwrap().remove(&key);
    }

    fn is_active(&self, key: Subscription) -> bool {
        !self.closed.load(Ordering::Acquire) && self.subscriptions.lock().unwrap().contains(&key)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.subscriptions.lock().unwrap().clear();
    }

    pub(in crate::server) fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Acquire)
    }

    pub(in crate::server) fn supported(&self) -> bool {
        self.supported.load(Ordering::Acquire)
    }

    fn delivered_kbps(&self) -> Option<f32> {
        let rate = f32::from_bits(self.delivered_kbps.load(Ordering::Acquire));
        (rate.is_finite() && rate > 0.0).then_some(rate)
    }

    pub(in crate::server) fn last_ack(&self) -> Option<Instant> {
        *self.last_ack.lock().unwrap()
    }
    fn diagnose(&self, event: impl FnOnce(&mut WindowDiag)) {
        let enabled = hbb_common::config::Config::get_option(base::config::keys::OPTION_VIDEO_INFLIGHT_WINDOW) != "N";
        let mut diag = self.diag.lock().unwrap();
        if !enabled { diag.window = 0; }
        let sample = diag.advance(Instant::now());
        event(&mut diag);
        if !enabled { diag.window = 0; }
        drop(diag);
        let Some(d) = sample else { return; };
        hbb_common::log::info!("[WIN-DIAG] conn={} path_generation={} span_ms=1000 end_age_ms={} sent_delta={} ack_delta={} window_bytes={} inflight_min={} inflight_max={} full_ms={:.3} wait_ms={:.3} frames={} blocked_frames={} peer_delta_ms={} delivered_kbps={:?}", self.id, d.generation, d.start.map_or(0, |at| Instant::now().saturating_duration_since(at + Duration::from_secs(1)).as_millis()), d.sent_delta, d.ack_delta, d.window, d.inflight_range.0, d.inflight_range.1, d.full_us as f64 / 1000.0, d.wait_us as f64 / 1000.0, d.frame_counts.0, d.frame_counts.1, d.peer_delta_ms, self.delivered_kbps());
    }
}

#[derive(Default)]
struct Registry {
    connections: HashMap<i32, Arc<ConnectionState>>,
    subscriptions: HashMap<Subscription, HashMap<i32, Arc<ConnectionState>>>,
    /// The window each streaming display last worked out, in bytes. A connection carries all
    /// its displays' frames, so it is held at the sum of the windows of those it subscribes to.
    windows: HashMap<Subscription, u64>,
}

lazy_static::lazy_static! {
    static ref REGISTRY: Mutex<Registry> = Mutex::new(Registry::default());
}

fn parse_service(name: &str) -> Option<Subscription> {
    [
        ("monitor", VideoSource::Monitor),
        ("camera", VideoSource::Camera),
    ]
    .into_iter()
    .find_map(|(prefix, source)| {
        name.strip_prefix(prefix)
            .and_then(|display| display.parse().ok())
            .map(|display| (source, display))
    })
}

pub(in crate::server) fn subscribe_service(name: &str, id: i32) {
    let Some(key) = parse_service(name) else {
        return;
    };
    let mut registry = REGISTRY.lock().unwrap();
    let state = registry
        .connections
        .entry(id)
        .or_insert_with(|| Arc::new(ConnectionState::new(id)))
        .clone();
    state.subscribe(key);
    registry
        .subscriptions
        .entry(key)
        .or_default()
        .insert(id, state);
    drop(registry);
    diagnose_window(id);
}

pub(in crate::server) fn unsubscribe_service(name: &str, id: i32) {
    let Some(key) = parse_service(name) else {
        return;
    };
    let mut guard = REGISTRY.lock().unwrap();
    let registry = &mut *guard;
    if let Some(subscribers) = registry.subscriptions.get_mut(&key) {
        if let Some(state) = subscribers.remove(&id) {
            state.unsubscribe(key);
            if state.subscriptions.lock().unwrap().is_empty() {
                registry.connections.remove(&id);
                state.close();
            }
        }
        if subscribers.is_empty() {
            registry.subscriptions.remove(&key);
            registry.windows.remove(&key);
        }
    }
    drop(guard);
    diagnose_window(id);
}
fn diagnose_window(id: i32) {
    let registry = REGISTRY.lock().unwrap();
    let (state, window) = (registry.connections.get(&id).cloned(), registry.subscriptions.iter().filter(|(_, subscribers)| subscribers.contains_key(&id)).filter_map(|(key, _)| registry.windows.get(key)).sum());
    drop(registry);
    if let Some(state) = state { state.diagnose(|d| d.window = window); }
}

pub(in crate::server) fn publish(
    id: i32,
    bytes: u64,
    supported: bool,
    last_ack: Option<Instant>,
    delivered_kbps: Option<f32>,
    last_ack_ms: Option<u64>,
) {
    let state = REGISTRY.lock().unwrap().connections.get(&id).cloned();
    let Some(state) = state else {
        return;
    };
    if state.closed.load(Ordering::Acquire) {
        return;
    }
    state.bytes.store(bytes, Ordering::Release);
    state.delivered_kbps.store(
        delivered_kbps
            .filter(|rate| rate.is_finite() && *rate > 0.0)
            .unwrap_or_default()
            .to_bits(),
        Ordering::Release,
    );
    state
        .last_ack_ms
        .store(last_ack_ms.unwrap_or_default(), Ordering::Release);
    state.supported.store(supported, Ordering::Release);
    *state.last_ack.lock().unwrap() = last_ack;
}

pub(in crate::server) fn diagnose(id: i32, sent: u64, ack: u64, peer_ms: u64, generation: u64) {
    let state = REGISTRY.lock().unwrap().connections.get(&id).cloned();
    let Some(state) = state else { return; };
    state.diagnose(|d| {
        if let Some((before_sent, before_ack, before_peer)) = d.totals {
            d.sent_delta += sent.saturating_sub(before_sent);
            d.ack_delta += ack.saturating_sub(before_ack);
            d.peer_delta_ms += if before_peer > 0 { peer_ms.saturating_sub(before_peer) } else { 0 };
        }
        d.totals = Some((sent, ack, peer_ms));
        d.bytes = state.bytes();
        d.generation = generation;
        d.inflight_range = (d.inflight_range.0.min(d.bytes), d.inflight_range.1.max(d.bytes));
    });
}
pub(in crate::server) fn log_cut(id: i32, source: &str, basis: Option<f32>, nominal: u32, from: f32, to: f32) {
    let state = REGISTRY.lock().unwrap().connections.get(&id).cloned();
    let mut d = WindowDiag::default();
    if let Some(state) = state { state.diagnose(|diag| d = *diag); }
    let (sent, ack, full) = d.recent.unwrap_or((d.sent_delta, d.ack_delta, d.full_us));
    hbb_common::log::info!("[QOS-CUT] conn={id} path_generation={} source={source} basis_kbps={basis:?} nominal_kbps={nominal} old_ratio={from} new_ratio={to} sent_delta={sent} ack_delta={ack} full_ms={:.3} sample_ms={} sample_end_age_ms={}", d.generation, full as f64 / 1000.0, if d.recent.is_some() { 1000 } else { d.start.map_or(0, |at| at.elapsed().as_millis()) }, if d.recent.is_some() { d.start.map_or(0, |at| at.elapsed().as_millis()) } else { 0 });
}
pub(super) fn slowest_delivered_kbps(source: VideoSource, display: usize) -> Option<f32> {
    let now_ms = hbb_common::get_time() as u64;
    let registry = REGISTRY.lock().unwrap();
    let states = registry
        .subscriptions
        .get(&(source, display))?
        .values()
        .filter(|state| !state.closed.load(Ordering::Acquire) && state.supported())
        .map(|state| {
            (now_ms.saturating_sub(state.last_ack_ms.load(Ordering::Acquire))
                <= ACK_RATE_MAX_AGE.as_millis() as u64)
                .then(|| state.delivered_kbps())
                .flatten()
        })
        .collect::<Option<Vec<_>>>()?;
    states.into_iter().reduce(f32::min)
}

pub(in crate::server) fn remove_connection(id: i32) {
    let mut registry = REGISTRY.lock().unwrap();
    let Some(state) = registry.connections.remove(&id) else {
        return;
    };
    for subscribers in registry.subscriptions.values_mut() {
        subscribers.remove(&id);
    }
    registry
        .subscriptions
        .retain(|_, subscribers| !subscribers.is_empty());
    let Registry {
        subscriptions,
        windows,
        ..
    } = &mut *registry;
    windows.retain(|key, _| subscriptions.contains_key(key));
    state.close();
}

pub(super) fn subscriber_ids(source: VideoSource, display: usize) -> Vec<i32> {
    let key = (source, display);
    let registry = REGISTRY.lock().unwrap();
    registry
        .subscriptions
        .get(&key)
        .into_iter()
        .flat_map(|subscribers| subscribers.iter())
        .filter_map(|(id, state)| state.is_active(key).then_some(*id))
        .collect()
}

pub(super) fn window_bytes(rate_kbps: Option<f32>, rtt_ms: Option<u32>) -> Option<u64> {
    let rate_kbps = rate_kbps.filter(|rate| rate.is_finite() && *rate > 0.0)?;
    let rtt_ms = rtt_ms.unwrap_or(MIN_RTT).max(MIN_RTT);
    let queue_ms = rtt_ms.saturating_add(QUEUE_ALLOWANCE.as_millis() as u32);
    Some((rate_kbps * queue_ms as f32 / 8.0) as u64)
}

fn blocked(bytes: u64, supported: bool, window: u64) -> bool {
    supported && bytes > window
}

/// Whether the connection's ACKs stopped progressing while it has bytes in flight.
fn ack_stale(state: &ConnectionState, now_ms: u64) -> bool {
    let last = state.last_ack_ms.load(Ordering::Acquire);
    last != 0 && state.bytes() > 0 && now_ms.saturating_sub(last) > ACK_STALE_MS
}

pub(super) fn wait(
    source: VideoSource,
    display: usize,
    rate_kbps: Option<f32>,
    rtt_ms: Option<u32>,
) -> (Duration, bool) {
    wait_at_most(source, display, rate_kbps, rtt_ms, MAX_WAIT)
}

fn wait_at_most(
    source: VideoSource,
    display: usize,
    rate_kbps: Option<f32>,
    rtt_ms: Option<u32>,
    max_wait: Duration,
) -> (Duration, bool) {
    let Some(window) = window_bytes(rate_kbps, rtt_ms) else {
        return (Duration::ZERO, false);
    };
    let key = (source, display);
    // Each subscriber with the sum of the windows of all the displays it takes.
    let states = {
        let mut registry = REGISTRY.lock().unwrap();
        registry.windows.insert(key, window);
        let windows = &registry.windows;
        registry
            .subscriptions
            .get(&key)
            .map(|subscribers| {
                subscribers
                    .values()
                    .map(|state| {
                        let total: u64 = state
                            .subscriptions
                            .lock()
                            .unwrap()
                            .iter()
                            .filter_map(|other| windows.get(other))
                            .sum();
                        (state.clone(), total.max(window))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let is_blocked = || {
        let now_ms = hbb_common::get_time() as u64;
        states.iter().any(|(state, window)| {
            state.is_active(key)
                && !ack_stale(state, now_ms)
                && blocked(
                    state.bytes.load(Ordering::Acquire),
                    state.supported.load(Ordering::Acquire),
                    *window,
                )
        })
    };
    for (state, window) in &states {
        let full = state.is_active(key) && !ack_stale(state, hbb_common::get_time() as u64) && blocked(state.bytes(), state.supported(), *window);
        state.diagnose(|d| { d.window = *window; d.frame_counts.0 += 1; d.frame_counts.1 += full as u64; });
    }
    if !is_blocked() {
        return (Duration::ZERO, false);
    }
    for (state, _) in &states { state.diagnose(|d| d.waiters += 1); }
    let started = Instant::now();
    while started.elapsed() < max_wait && is_blocked() {
        let remaining = max_wait.saturating_sub(started.elapsed());
        thread::sleep(POLL_INTERVAL.min(remaining));
    }
    let waited = started.elapsed().min(max_wait);
    for (state, _) in &states { state.diagnose(|d| d.waiters -= 1); }
    (waited, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI32, Ordering};

    static NEXT_ID: AtomicI32 = AtomicI32::new(10_000);

    fn id() -> i32 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    #[test]
    fn diagnostic_full_time_integrates_send_ack_and_window_events() {
        let start = Instant::now();
        let mut diag = WindowDiag::default();
        diag.totals = Some((0, 1, 0));
        let events = [
            (0, 0, 100),
            (100, 150, 100),
            (300, 80, 100),
            (400, 80, 50),
            (700, 80, 200),
            (800, 250, 200),
        ];
        for (ms, bytes, window) in events {
            assert!(diag.advance(start + Duration::from_millis(ms)).is_none());
            diag.bytes = bytes;
            diag.window = window;
            diag.sent_delta += 1;
        }
        let sample = diag.advance(start + Duration::from_secs(1)).unwrap();
        assert_eq!(sample.full_us, 700_000);
        assert_eq!(diag.full_us, 0);
    }

    #[test]
    fn window_size_uses_floor_and_allowance() {
        assert_eq!(window_bytes(Some(8_000.0), Some(10)), Some(220_000));
        assert_eq!(window_bytes(Some(8_000.0), None), Some(220_000));
        assert_eq!(window_bytes(Some(0.0), Some(50)), None);
        assert_eq!(window_bytes(None, Some(50)), None);
        assert_eq!(window_bytes(Some(f32::NAN), Some(50)), None);
    }

    #[test]
    fn gate_ignores_unsupported_and_allows_at_window() {
        assert!(!blocked(1_001, false, 1_000));
        assert!(!blocked(1_000, true, 1_000));
        assert!(blocked(1_001, true, 1_000));
    }

    #[test]
    fn registry_is_keyed_by_source_and_display_and_removes_last_subscription() {
        let monitor = id();
        let camera = id();
        subscribe_service("monitor100", monitor);
        subscribe_service("monitor101", monitor);
        subscribe_service("camera100", camera);
        publish(monitor, 12, true, None, None, None);
        publish(camera, 34, true, None, None, None);
        assert_eq!(subscriber_ids(VideoSource::Monitor, 100), vec![monitor]);
        assert_eq!(subscriber_ids(VideoSource::Monitor, 101), vec![monitor]);
        assert_eq!(subscriber_ids(VideoSource::Camera, 100), vec![camera]);
        unsubscribe_service("monitor100", monitor);
        assert!(subscriber_ids(VideoSource::Monitor, 100).is_empty());
        subscribe_service("monitor100", monitor);
        let state = REGISTRY
            .lock()
            .unwrap()
            .connections
            .get(&monitor)
            .cloned()
            .unwrap();
        assert_eq!(state.bytes(), 12);
        unsubscribe_service("monitor100", monitor);
        unsubscribe_service("monitor101", monitor);
        assert!(!REGISTRY.lock().unwrap().connections.contains_key(&monitor));
        publish(monitor, 99, true, None, None, None);
        assert_eq!(state.bytes(), 12);
        remove_connection(camera);
    }

    #[test]
    fn wait_times_out_and_unsubscribe_releases_cached_state() {
        let connection = id();
        subscribe_service("monitor102", connection);
        publish(connection, 1_000_000, true, None, None, None);
        let (elapsed, blocked) = wait(VideoSource::Monitor, 102, Some(1.0), Some(20));
        assert!(blocked);
        assert!(elapsed >= MAX_WAIT);
        unsubscribe_service("monitor102", connection);
        let (elapsed, blocked) = wait(VideoSource::Monitor, 102, Some(1.0), Some(20));
        assert!(!blocked);
        assert_eq!(elapsed, Duration::ZERO);
        remove_connection(connection);
    }

    #[test]
    fn wait_ends_early_when_ack_drains_and_ignores_unsupported_peers() {
        let connection = id();
        subscribe_service("camera103", connection);
        publish(connection, 1_000_000, false, None, None, None);
        let (elapsed, blocked) = wait(VideoSource::Camera, 103, Some(1.0), Some(20));
        assert!(!blocked && elapsed == Duration::ZERO);
        publish(connection, 1_000_000, true, None, None, None);
        // The same display index of the other source is not affected.
        let (_, blocked) = wait(VideoSource::Monitor, 103, Some(1.0), Some(20));
        assert!(!blocked);
        let drain = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            publish(connection, 0, true, None, None, None);
        });
        // A generous limit: the wait ends because of the ACK, whenever the thread runs.
        let limit = Duration::from_secs(30);
        let (elapsed, blocked) =
            wait_at_most(VideoSource::Camera, 103, Some(1.0), Some(20), limit);
        drain.join().unwrap();
        assert!(blocked);
        assert!(elapsed < limit);
        remove_connection(connection);
    }

    fn now_ms() -> u64 {
        hbb_common::get_time() as u64
    }

    #[test]
    fn a_connection_is_held_at_the_sum_of_its_displays_windows() {
        // 8 Mbit/s at 20 ms: 220 000 bytes each.
        let window = window_bytes(Some(8_000.0), Some(20)).unwrap();
        let both = id();
        subscribe_service("monitor110", both);
        subscribe_service("monitor111", both);
        let none = Duration::ZERO;
        let probe = |display: usize| wait_at_most(VideoSource::Monitor, display, Some(8_000.0), Some(20), none);
        // Each display publishes its window.
        probe(110);
        probe(111);
        publish(both, window * 3 / 2, true, None, None, None);
        assert!(!probe(110).1 && !probe(111).1, "1.5 W of 2 W is not blocked");
        publish(both, window * 21 / 10, true, None, None, None);
        assert!(probe(110).1 && probe(111).1, "2.1 W of 2 W is blocked");
        // One display alone: its own window.
        let single = id();
        subscribe_service("monitor112", single);
        publish(single, window * 3 / 2, true, None, None, None);
        assert!(probe(112).1);
        publish(single, window, true, None, None, None);
        assert!(!probe(112).1);
        // A display that stops no longer counts, and its window is dropped.
        unsubscribe_service("monitor111", both);
        assert!(!REGISTRY.lock().unwrap().windows.contains_key(&(VideoSource::Monitor, 111)));
        publish(both, window * 3 / 2, true, None, None, None);
        assert!(probe(110).1);
        remove_connection(both);
        remove_connection(single);
    }

    #[test]
    fn a_connection_whose_acks_stopped_is_ignored_until_the_next_ack() {
        let connection = id();
        subscribe_service("monitor113", connection);
        let probe = || wait_at_most(VideoSource::Monitor, 113, Some(8_000.0), Some(20), Duration::ZERO);
        publish(connection, 1_000_000, true, None, None, Some(now_ms()));
        assert!(probe().1);
        publish(connection, 1_000_000, true, None, None, Some(now_ms() - ACK_STALE_MS - 500));
        assert!(!probe().1, "hung viewer holds nothing");
        publish(connection, 1_000_000, true, None, None, Some(now_ms()));
        assert!(probe().1, "counts again on its next ACK");
        remove_connection(connection);
    }
}
