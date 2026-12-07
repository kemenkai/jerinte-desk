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

pub(in crate::server) struct ConnectionState {
    bytes: AtomicU64,
    delivered_kbps: AtomicU32,
    last_ack_ms: AtomicU64,
    supported: AtomicBool,
    closed: AtomicBool,
    subscriptions: Mutex<HashSet<Subscription>>,
    pub(in crate::server) last_ack: Mutex<Option<Instant>>,
}

impl ConnectionState {
    fn new() -> Self {
        Self {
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
}

#[derive(Default)]
struct Registry {
    connections: HashMap<i32, Arc<ConnectionState>>,
    subscriptions: HashMap<Subscription, HashMap<i32, Arc<ConnectionState>>>,
    topology_at: Option<Instant>,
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

pub(in crate::server) fn topology() -> (Option<Instant>, bool) {
    let registry = REGISTRY.lock().unwrap();
    let single = registry.connections.len() == 1 && registry.subscriptions.len() == 1;
    (registry.topology_at, single)
}

pub(in crate::server) fn subscriptions_changed() {
    let mut qos = super::VIDEO_QOS.lock().unwrap();
    let (at, single) = topology();
    if let Some(at) = at {
        qos.video_subscriptions_changed(at, single);
    }
}

pub(in crate::server) fn subscribe_service(name: &str, id: i32) -> bool {
    let Some(key) = parse_service(name) else {
        return false;
    };
    let mut registry = REGISTRY.lock().unwrap();
    let state = registry
        .connections
        .entry(id)
        .or_insert_with(|| Arc::new(ConnectionState::new()))
        .clone();
    state.subscribe(key);
    let changed = registry
        .subscriptions
        .entry(key)
        .or_default()
        .insert(id, state)
        .is_none();
    if changed {
        registry.topology_at = Some(Instant::now());
    }
    changed
}

pub(in crate::server) fn unsubscribe_service(name: &str, id: i32) -> bool {
    let Some(key) = parse_service(name) else {
        return false;
    };
    let mut guard = REGISTRY.lock().unwrap();
    let registry = &mut *guard;
    let mut changed = false;
    if let Some(subscribers) = registry.subscriptions.get_mut(&key) {
        if let Some(state) = subscribers.remove(&id) {
            changed = true;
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
    if changed {
        registry.topology_at = Some(Instant::now());
    }
    changed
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

pub(super) fn slowest_delivered_kbps(source: VideoSource, display: usize) -> Option<f32> {
    let now_ms = hbb_common::get_time() as u64;
    let registry = REGISTRY.lock().unwrap();
    if registry.connections.len() != 1 || registry.subscriptions.len() != 1 {
        return None;
    }
    let states = registry
        .subscriptions
        .get(&(source, display))?
        .values()
        .filter(|state| !state.closed.load(Ordering::Acquire) && state.supported())
        .map(|state| {
            if state.last_ack()? < registry.topology_at? {
                return None;
            }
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
    registry.topology_at = Some(Instant::now());
    drop(registry);
    subscriptions_changed();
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
    if !is_blocked() {
        return (Duration::ZERO, false);
    }
    let started = Instant::now();
    while started.elapsed() < max_wait && is_blocked() {
        let remaining = max_wait.saturating_sub(started.elapsed());
        thread::sleep(POLL_INTERVAL.min(remaining));
    }
    (started.elapsed().min(max_wait), true)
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
    fn subscription_changes_exclude_duplicates_and_invalid_removals() {
        let connection = id();
        assert!(!subscribe_service("audio", connection));
        assert!(!unsubscribe_service("audio", connection));
        assert!(!unsubscribe_service("monitor114", connection));
        assert!(subscribe_service("monitor114", connection));
        assert!(!subscribe_service("monitor114", connection));
        assert!(!unsubscribe_service("camera114", connection));
        assert!(subscribe_service("camera114", connection));
        assert!(unsubscribe_service("monitor114", connection));
        assert!(!unsubscribe_service("monitor114", connection));
        assert!(unsubscribe_service("camera114", connection));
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
