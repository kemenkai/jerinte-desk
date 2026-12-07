//! Whether and how this device takes part in a symmetric punch: the option, the capability it
//! declares, the controller's leg decision and request, the failure memory, the target's answer
//! slots' cooldown and the quality monitor's detail codes. Pure where it can be; the punching
//! itself is not here.

use super::{
    classify::{Classification, NatClass, NAT_CACHE},
    stun,
    wire::{self, SymRequest, Tid},
};
use base::config::keys;
use hbb_common::{config::Config, tokio};
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

/// The punch phase's budget: the rounds get this much from the moment the target's answer is in
/// (the answer's own wait is not part of it: it is the target's STUN and two hops of the server,
/// seen to take 1.8 s with a far target).
pub const SYM_LEG_DEADLINE_MS: u64 = 2400;
/// The whole leg, from its start (the connection to the server included) to the last round: the
/// answer's wait and the punch phase together. Past it the other legs have long been decided,
/// and the leg keeps a socket and a connection to the server for nothing.
pub const SYM_LEG_OVERALL_MS: u64 = 5000;
/// Prediction window and sockets per round a request asks for (T0b: 16 covers the common case).
pub const DEFAULT_WINDOW: u8 = 16;
pub const DEFAULT_SOCKETS: u8 = 3;
/// How long a registration waits for the first NAT test at most. Deliberate: with the option on
/// and no NAT result cached, the first registration waits up to this for STUN so that it declares
/// its capability right away; with the option off nothing waits.
const MEASURE_TIMEOUT: Duration = Duration::from_millis(3000);

/// Quality monitor `detail` codes of the symmetric leg (they ride the UDP row).
pub mod detail {
    pub const CLASS_UNKNOWN: &str = "sym_class_unknown";
    pub const CGNAT: &str = "sym_cgnat";
    pub const IP_VARIES: &str = "sym_ip_varies";
    pub const IP_MISMATCH: &str = "sym_ip_mismatch";
    pub const PEER_OLD: &str = "sym_peer_old";
    pub const PEER_NOT_CONE: &str = "sym_peer_not_cone";
    /// A cone controller's target is not an easy symmetric NAT: the other legs cover it.
    pub const PEER_NOT_SYM: &str = "sym_peer_not_sym";
    /// The answer names an address that is not a public IPv4 one to spray at.
    pub const PEER_ADDR: &str = "sym_peer_addr";
    pub const STUN_FAIL: &str = "sym_stun_fail";
    pub const DEADLINE: &str = "sym_deadline";
    /// Only a relay answer came while waiting for the symmetric one.
    pub const RELAY_ONLY: &str = "sym_relay_only";
    pub const KCP_FAIL: &str = "sym_kcp_fail";
    pub const COOLDOWN: &str = "sym_cooldown";
    /// Fork: skipped because a request went to this peer inside the target's `SOURCE_COOLDOWN`.
    pub const SOURCE_COOLDOWN: &str = "sym_source_cooldown";

    pub fn miss(round: u8) -> Option<&'static str> {
        match round {
            1 => Some("sym_miss_r1"),
            2 => Some("sym_miss_r2"),
            3 => Some("sym_miss_r3"),
            _ => None,
        }
    }

    pub fn hit(round: u8) -> Option<&'static str> {
        match round {
            1 => Some("sym_hit_r1"),
            2 => Some("sym_hit_r2"),
            3 => Some("sym_hit_r3"),
            _ => None,
        }
    }
}

/// The option `sym-punch`, off unless it is exactly "Y": its name has no `allow-` / `enable-`
/// prefix, so `option2bool` would read an unset value as on.
pub fn enabled() -> bool {
    Config::get_option(keys::OPTION_SYM_PUNCH) == "Y"
}

/// The capability to declare on `RegisterPk` 1005: 0 unless the option is on, no proxy is set,
/// and the classification (`class`, from the cache or a test) is one that can take a role.
pub fn capability(enabled: bool, proxy: bool, class: Option<&Classification>) -> u8 {
    match class {
        Some(c) if enabled && !proxy && !c.ip_varies => wire::cap_for_class(c.class),
        _ => 0,
    }
}

/// `capability` from what is cached now; never tests anything.
pub fn cached_capability() -> u8 {
    capability(
        enabled(),
        Config::is_proxy(),
        NAT_CACHE.get(Instant::now(), None).as_ref(),
    )
}

/// The STUN servers the measurement asks; a test's own list when one is set.
fn measurement_servers() -> Vec<String> {
    #[cfg(test)]
    if let Some(list) = TEST_SERVERS.lock().unwrap().clone() {
        return list;
    }
    stun::stun_servers()
}

#[cfg(test)]
pub(crate) static TEST_SERVERS: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// The steps between neighbouring samples' ports, for the log: an easy symmetric exit shows ones.
fn port_steps(samples: &[std::net::SocketAddr]) -> Vec<i32> {
    samples
        .windows(2)
        .map(|w| i32::from(w[1].port()) - i32::from(w[0].port()))
        .collect()
}

/// Test the NAT with STUN over a fresh socket and cache the result, an unclassifiable one
/// included (so a network without UDP is not asked again for the cache's lifetime). The servers
/// are asked in one burst, so the mappings are allocated back to back, in the order of the
/// samples (see `stun::sample_burst`).
pub async fn measure_and_cache() -> Classification {
    let started = Instant::now();
    let servers = measurement_servers();
    let samples = async {
        let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok()?;
        let answers = stun::sample_burst(&sock, &servers).await;
        Some(answers.into_iter().map(|a| a.mapped).collect::<Vec<_>>())
    }
    .await
    .unwrap_or_default();
    let c = super::classify::classify(&samples, &[]);
    NAT_CACHE.put(c.clone(), Instant::now());
    hbb_common::log::info!(
        "sym punch: NAT class {:?}{} from {} of {} STUN answers in {:?}, port steps {:?}, ip varies: {}",
        c.class,
        if c.near { " (near: two-sided window)" } else { "" },
        samples.len(),
        servers.len(),
        started.elapsed(),
        port_steps(&samples),
        c.ip_varies
    );
    c
}

/// The capability to register with: the cached classification, or one test bounded by
/// `MEASURE_TIMEOUT` when there is none. 0 without a test when the option is off.
pub async fn registration_capability() -> u8 {
    let cap = registration_capability_inner().await;
    DECLARED_CAP.store(cap, Ordering::Relaxed);
    cap
}

/// What the last registration declared: the answer a request is checked against, as the server
/// checked it, whatever the NAT cache holds by now.
pub fn declared_capability() -> u8 {
    DECLARED_CAP.load(Ordering::Relaxed)
}

static DECLARED_CAP: AtomicU8 = AtomicU8::new(0);

async fn registration_capability_inner() -> u8 {
    if !enabled() || Config::is_proxy() {
        return 0;
    }
    ensure_loop();
    let class = ensure_measured(MEASURE_TIMEOUT).await;
    capability(true, false, class.as_ref())
}

static MEASURING: AtomicBool = AtomicBool::new(false);
static MEASURED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Start a measurement unless one is running (one at a time, so a burst never meets another's
/// flows). Whoever wants its result `wait_measurement`s.
pub fn refresh_in_background() {
    if MEASURING.swap(true, Ordering::AcqRel) {
        return;
    }
    tokio::spawn(async {
        // given back whichever way this ends, a runtime shutting down included
        let _running = MeasuringGuard;
        let _ = tokio::time::timeout(MEASURE_TIMEOUT, measure_and_cache()).await;
    });
}

struct MeasuringGuard;

impl Drop for MeasuringGuard {
    fn drop(&mut self) {
        MEASURING.store(false, Ordering::Release);
        MEASURED.notify_waiters();
    }
}

/// Wait for the measurement that is running, at most `max`; at once when none is.
pub async fn wait_measurement(max: Duration) {
    let done = MEASURED.notified();
    tokio::pin!(done);
    // registered before the flag is read, so a measurement ending in between wakes it
    done.as_mut().enable();
    if MEASURING.load(Ordering::Acquire) {
        let _ = tokio::time::timeout(max, done).await;
    }
}

/// The classification: the cached one, or the result of the measurement that is running (one is
/// started if none is), waited for at most `max`. `None` if there is still none by then; the
/// measurement goes on and fills the cache for the next connection.
pub async fn ensure_measured(max: Duration) -> Option<Classification> {
    if let Some(c) = NAT_CACHE.get(Instant::now(), None) {
        return Some(c);
    }
    refresh_in_background();
    wait_measurement(max).await;
    NAT_CACHE.get(Instant::now(), None)
}

/// How long a connection's start waits for a measurement that is running (a burst takes
/// 0.7-0.9 s: the window it waits for the silent servers).
pub const START_WAIT: Duration = Duration::from_millis(1000);

/// What a connection does first when the option is on: make sure the loop that keeps the cache
/// full runs, and wait for the measurement in progress (at most `START_WAIT`) if there is no
/// class yet, so the first connection of a process does not skip the leg.
pub async fn prepare_for_start() {
    if enabled() && !Config::is_proxy() {
        ensure_loop();
        ensure_measured(START_WAIT).await;
    }
}
/// The cache's life is `CACHE_TTL`; it is refreshed a little before it runs out.
const REFRESH_EVERY: Duration = Duration::from_secs(540);
/// After a measurement with no class (no STUN answers, e.g. UDP briefly lost) the next one comes
/// sooner: `RETEST_FIRST`, doubled each time up to `RETEST_MAX`, for `RETEST_TRIES` tries in all;
/// after those (a host that stays offline) the normal interval is back.
const RETEST_FIRST: Duration = Duration::from_secs(30);
const RETEST_MAX: Duration = Duration::from_secs(120);
const RETEST_TRIES: u32 = 5;

/// The wait before the next measurement, given how many measurements in a row found no class.
fn next_measure_in(unknown_in_a_row: u32) -> Duration {
    match unknown_in_a_row {
        0 => REFRESH_EVERY,
        n if n > RETEST_TRIES => REFRESH_EVERY,
        n => (RETEST_FIRST * 2u32.saturating_pow(n - 1)).min(RETEST_MAX),
    }
}

/// How far ahead of its end a cached class counts as due for a new measurement.
const IDLE_EVERY: Duration = Duration::from_secs(60);

static LOOP_STARTED: AtomicBool = AtomicBool::new(false);
static REMEASURE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// The NAT may have changed (startup, a new route or entry: whatever calls `test_nat_type`): the
/// cached class is dropped and measured again at once. Starts the measuring loop if the option
/// is on.
pub fn network_changed() {
    if !option_on() {
        // a loop still running is woken to find the option off and end
        if LOOP_STARTED.load(Ordering::Acquire) {
            REMEASURE.notify_one();
        }
        return;
    }
    NAT_CACHE.invalidate();
    ensure_loop();
    REMEASURE.notify_one();
}

/// The option `sym-punch` was set (at runtime, from the settings): once the setting has reached
/// the config (the service writes it, this process reads it back) the class is measured at once,
/// not by the first connection. Starts nothing when it was switched off (a loop running ends).
pub fn option_changed() {
    let _ = std::thread::Builder::new().name("sym-opt".to_owned()).spawn(|| {
        std::thread::sleep(Duration::from_secs(1));
        network_changed();
    });
}

/// The loop that keeps the cache full: a measurement now, another before the cache runs out or
/// when `network_changed` says so. On a thread of its own with its own runtime, as the callers
/// of `test_nat_type` have none.
fn ensure_loop() {
    if LOOP_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new().name("sym-nat".to_owned()).spawn(|| {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            LOOP_STARTED.store(false, Ordering::Release);
            return;
        };
        rt.block_on(measure_loop());
    });
    if spawned.is_err() {
        LOOP_STARTED.store(false, Ordering::Release);
    }
}

/// Whether the loop has anything to keep up: the option is on and no proxy is set.
fn loop_wanted() -> bool {
    option_on() && !Config::is_proxy()
}

/// `enabled()`, which a test can override (the real option lives in the shared config).
fn option_on() -> bool {
    #[cfg(test)]
    if let Some(v) = test_hook::option() {
        return v;
    }
    enabled()
}

/// Ends when it finds nothing to keep up (option off, a proxy), leaving `LOOP_STARTED` cleared
/// so that `ensure_loop` starts a new one when the option comes back.
async fn measure_loop() {
    #[cfg(test)]
    let _live = test_hook::Live::new();
    let mut unknown_in_a_row = 0u32;
    loop {
        if !loop_wanted() {
            LOOP_STARTED.store(false, Ordering::Release);
            // switched on just as this ended: the caller's `ensure_loop` may have seen the flag
            // still set and started nothing, so take the flag back (or leave it to whoever did)
            if loop_wanted() && !LOOP_STARTED.swap(true, Ordering::AcqRel) {
                continue;
            }
            return;
        }
        #[cfg(test)]
        let measure = test_hook::option().is_none();
        #[cfg(not(test))]
        let measure = true;
        if measure && NAT_CACHE.get(Instant::now() + IDLE_EVERY, None).is_none() {
            refresh_in_background();
            wait_measurement(MEASURE_TIMEOUT).await;
        }
        if measure {
            let known = NAT_CACHE
                .get(Instant::now(), None)
                .map_or(false, |c| c.class != NatClass::Unknown);
            unknown_in_a_row = if known { 0 } else { unknown_in_a_row.saturating_add(1) };
        }
        tokio::select! {
            _ = tokio::time::sleep(next_measure_in(unknown_in_a_row)) => {
                // the cached "no class" would still be fresh: drop it so it is measured again
                if unknown_in_a_row > 0 {
                    NAT_CACHE.invalidate();
                }
            }
            _ = REMEASURE.notified() => unknown_in_a_row = 0,
        }
    }
}

#[cfg(test)]
mod test_hook {
    use std::sync::atomic::{AtomicIsize, AtomicU8, Ordering};

    /// 0: not overridden, 1: off, 2: on.
    static OPTION: AtomicU8 = AtomicU8::new(0);
    /// How many `measure_loop`s are running.
    pub static LIVE: AtomicIsize = AtomicIsize::new(0);

    pub fn option() -> Option<bool> {
        match OPTION.load(Ordering::Acquire) {
            0 => None,
            v => Some(v == 2),
        }
    }

    pub fn set_option(v: Option<bool>) {
        OPTION.store(v.map_or(0, |on| 1 + on as u8), Ordering::Release);
    }

    pub struct Live;

    impl Live {
        pub fn new() -> Self {
            LIVE.fetch_add(1, Ordering::AcqRel);
            Live
        }
    }

    impl Drop for Live {
        fn drop(&mut self) {
            LIVE.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Whether a controller starts the symmetric leg: only for an easy symmetric NAT (the S end, which
/// predicts the target's ports) or a cone one (the T end, for a target that turns out to be an
/// easy symmetric NAT) with one exit IP, and never when the relay is forced by policy or a proxy
/// is set. `use_ws()` is not an
/// input on purpose: under WSS only the signalling is tunnelled and UDP can still go out.
pub fn sym_leg_wanted(
    policy_relay: bool,
    proxy: bool,
    class: NatClass,
    ip_varies: bool,
    enabled: bool,
) -> bool {
    enabled
        && !policy_relay
        && !proxy
        && !ip_varies
        && matches!(
            class,
            NatClass::Cone | NatClass::EasyInc | NatClass::EasyDec
        )
}

/// Why a leg that would otherwise be wanted is not: the monitor's code. `None` for classes this
/// leg is not for at all (hard) and when the option is off or the relay is forced.
pub fn class_skip_reason(class: Option<&Classification>) -> Option<&'static str> {
    let c = match class {
        None => return Some(detail::CLASS_UNKNOWN),
        Some(c) => c,
    };
    match c.class {
        NatClass::Unknown => Some(detail::CLASS_UNKNOWN),
        NatClass::CgnatShared => Some(detail::CGNAT),
        _ if c.ip_varies => Some(detail::IP_VARIES),
        _ => None,
    }
}

/// What the connection start decides for one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegDecision {
    pub wanted: bool,
    /// Detail code to show when the leg was wanted in principle but is not run.
    pub skip: Option<&'static str>,
}

impl LegDecision {
    const OFF: Self = Self { wanted: false, skip: None };
}

/// The pure part of the decision; `memory_skip` is what the failure memory says for the target.
pub fn decide(
    enabled: bool,
    policy_relay: bool,
    proxy: bool,
    class: Option<&Classification>,
    memory_skip: Option<&'static str>,
) -> LegDecision {
    if !enabled || policy_relay || proxy {
        return LegDecision::OFF;
    }
    if let Some(reason) = class_skip_reason(class) {
        return LegDecision { wanted: false, skip: Some(reason) };
    }
    let c = class.map(|c| (c.class, c.ip_varies));
    let (class, ip_varies) = c.unwrap_or((NatClass::Unknown, false));
    if !sym_leg_wanted(policy_relay, proxy, class, ip_varies, enabled) {
        return LegDecision::OFF;
    }
    match memory_skip {
        Some(reason) => LegDecision { wanted: false, skip: Some(reason) },
        None => LegDecision { wanted: true, skip: None },
    }
}

fn initial_skip_reason(peer: &str) -> Option<&'static str> {
    fail_skip_reason(peer).or_else(|| sent_cooldown(peer).map(|_| detail::SOURCE_COOLDOWN))
}


/// `decide` from the live state for `peer`; starts a background NAT test when nothing is cached.
pub fn decide_for(peer: &str, policy_relay: bool) -> LegDecision {
    decide_live(peer, policy_relay, initial_skip_reason)
}

/// `decide_for` for an in-session retry: only a capability block of the failure memory counts.
/// Fork: not `sent_cooldown` either: the retry spaces its own symmetric punches (`sym_spacing`,
/// counted from the bind), and this end's send time comes a second or more after that, so the
/// cooldown would turn its due attempt into a skipped one and push its backoff a step further.
pub fn decide_for_retry(peer: &str, policy_relay: bool) -> LegDecision {
    decide_live(peer, policy_relay, fail_capability_block)
}

fn decide_live(
    peer: &str,
    policy_relay: bool,
    memory: fn(&str) -> Option<&'static str>,
) -> LegDecision {
    if !enabled() {
        return LegDecision::OFF;
    }
    let class = NAT_CACHE.get(Instant::now(), None);
    if class.is_none() {
        refresh_in_background();
    }
    decide(
        true,
        policy_relay,
        Config::is_proxy(),
        class.as_ref(),
        memory(peer),
    )
}

/// The connection's line about the leg: this end's class, and whether the leg starts or why not.
pub fn log_decision(d: &LegDecision) {
    log_decision_inner(None, d);
}

/// Fork: like `log_decision`, adding how long `sent_cooldown` has left when skipped for it.
pub fn log_decision_for(peer: &str, d: &LegDecision) {
    log_decision_inner(Some(peer), d);
}

fn log_decision_inner(peer: Option<&str>, d: &LegDecision) {
    if !enabled() {
        return;
    }
    let class = NAT_CACHE
        .get(Instant::now(), None)
        .map(|c| {
            format!(
                "{:?}{}{}",
                c.class,
                if c.near { " (near)" } else { "" },
                if c.ip_varies { " (exit IP varies)" } else { "" }
            )
        });
    let leg = match (d.wanted, d.skip) {
        (true, _) => "started".to_owned(),
        (false, Some(why)) if why == detail::SOURCE_COOLDOWN => match peer.and_then(sent_cooldown) {
            Some(left) => format!("skipped ({why}, {:.1}s left)", left.as_secs_f32()),
            None => format!("skipped ({why})"),
        },
        (false, Some(why)) => format!("skipped ({why})"),
        (false, None) => "not wanted".to_owned(),
    };
    hbb_common::log::info!(
        "sym punch: own class {}, leg {leg}",
        class.as_deref().unwrap_or("not measured yet"),
    );
}

/// The controller's 1006 for the leg: its class, the exit IP its STUN answers gave, a fresh tid.
/// `None` when the classification has no wire class or its exit IP is not an IPv4 one.
pub fn build_request(c: &Classification, tid: Tid) -> Option<SymRequest> {
    let IpAddr::V4(ip) = c.exit_ip? else {
        return None;
    };
    SymRequest::new(c.class, DEFAULT_WINDOW, DEFAULT_SOCKETS, ip, tid, None)
}

/// A cone controller's 1006 for the leg: its class, the mapping of the spray socket (`ip` is what
/// its STUN answer gave, the server compares it with the one it observes; `port` is the one the
/// symmetric target probes).
pub fn build_cone_request(ip: std::net::Ipv4Addr, port: u16, tid: Tid) -> Option<SymRequest> {
    SymRequest::new(
        NatClass::Cone,
        DEFAULT_WINDOW,
        DEFAULT_SOCKETS,
        ip,
        tid,
        Some(port),
    )
}

/// Why a symmetric leg failed, as far as it decides how long to stay away from the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailKind {
    /// Anything else: two in a row are needed to stay away.
    Other,
    /// The exit IP its STUN gave is not the one the server saw.
    IpMismatch,
    /// The target is symmetric as well.
    PeerNotCone,
    /// The target of a cone controller is not symmetric: the classic legs are for it.
    PeerNotSym,
    /// The target declared no capability.
    PeerOld,
}

impl FailKind {
    fn code(self) -> &'static str {
        match self {
            FailKind::Other => detail::COOLDOWN,
            FailKind::IpMismatch => detail::IP_MISMATCH,
            FailKind::PeerNotCone => detail::PEER_NOT_CONE,
            FailKind::PeerNotSym => detail::PEER_NOT_SYM,
            FailKind::PeerOld => detail::PEER_OLD,
        }
    }
}

pub const FAIL_LIMIT: u8 = 2;
pub const FAIL_TTL: Duration = Duration::from_secs(600);
const FAIL_MAX_ENTRIES: usize = 256;

/// Failures per target id: a target that failed `FAIL_LIMIT` times in a row (or once for a
/// reason that will not change) is not asked again for `FAIL_TTL`. Like `UdpNatMemory`.
#[derive(Default)]
pub struct FailMemory(HashMap<String, (u8, FailKind, Instant)>);

impl FailMemory {
    fn live(at: Instant, now: Instant) -> bool {
        now.saturating_duration_since(at) < FAIL_TTL
    }

    pub fn record(&mut self, id: &str, kind: FailKind, now: Instant) {
        self.0.retain(|_, (_, _, at)| Self::live(*at, now));
        if !self.0.contains_key(id) && self.0.len() >= FAIL_MAX_ENTRIES {
            if let Some(oldest) = self.0.iter().min_by_key(|(_, (_, _, at))| *at).map(|(k, _)| k.clone()) {
                self.0.remove(&oldest);
            }
        }
        let prior = self.0.get(id).copied();
        let (fails, kind) = match (kind, prior) {
            (FailKind::Other, Some((n, k, _))) => (n.saturating_add(1), k),
            (FailKind::Other, None) => (1, FailKind::Other),
            (k, _) => (FAIL_LIMIT, k),
        };
        self.0.insert(id.to_owned(), (fails, kind, now));
    }

    pub fn clear(&mut self, id: &str) {
        self.0.remove(id);
    }

    /// The detail code to show when `id` is to be left alone now.
    pub fn skip_reason(&mut self, id: &str, now: Instant) -> Option<&'static str> {
        match self.0.get(id).copied() {
            Some((n, kind, at)) if Self::live(at, now) => (n >= FAIL_LIMIT).then(|| kind.code()),
            Some(_) => {
                self.0.remove(id);
                None
            }
            None => None,
        }
    }
}

impl FailMemory {
    /// Like `skip_reason`, but only for a block that a capability verdict (anything but
    /// `FailKind::Other`) put there: the target or this end cannot do it, whatever the timing.
    /// A block made of transient failures alone is not reported.
    pub fn capability_block(&mut self, id: &str, now: Instant) -> Option<&'static str> {
        match self.0.get(id) {
            Some((_, FailKind::Other, _)) => None,
            _ => self.skip_reason(id, now),
        }
    }
}

static FAILURES: Mutex<Option<FailMemory>> = Mutex::new(None);

fn with_failures<R>(f: impl FnOnce(&mut FailMemory) -> R) -> R {
    f(FAILURES.lock().unwrap().get_or_insert_with(Default::default))
}

pub fn fail_skip_reason(peer: &str) -> Option<&'static str> {
    with_failures(|m| m.skip_reason(peer, Instant::now()))
}

/// The in-session retry's gate: ignores a block made of transient failures (the retries have
/// their own backoff and quota), keeps a capability block.
pub fn fail_capability_block(peer: &str) -> Option<&'static str> {
    with_failures(|m| m.capability_block(peer, Instant::now()))
}

pub fn note_failure(peer: &str, kind: FailKind) {
    with_failures(|m| m.record(peer, kind, Instant::now()));
}

pub fn note_success(peer: &str) {
    with_failures(|m| m.clear(peer));
}

/// How long after admitting a request from one source IP the next is refused.
pub const SOURCE_COOLDOWN: Duration = Duration::from_secs(10);
/// Fork: controller-side wait between sym requests to the same peer (`SOURCE_COOLDOWN` runs from
/// target receipt, so +2 s covers transit from send time).
pub const PEER_COOLDOWN: Duration = Duration::from_secs(SOURCE_COOLDOWN.as_secs() + 2);
const COOLDOWN_MAX_ENTRIES: usize = 256;
const SENT_MAX_ENTRIES: usize = 256;

/// Fork: last time a sym request was actually sent to each peer, bounded like `FailMemory`.
#[derive(Default)]
pub struct SentMemory(HashMap<String, Instant>);

impl SentMemory {
    fn remaining(at: Instant, now: Instant) -> Option<Duration> {
        PEER_COOLDOWN
            .checked_sub(now.saturating_duration_since(at))
            .filter(|d| !d.is_zero())
    }

    pub fn record(&mut self, id: &str, now: Instant) {
        self.0.retain(|_, at| Self::remaining(*at, now).is_some());
        if !self.0.contains_key(id) && self.0.len() >= SENT_MAX_ENTRIES {
            if let Some(oldest) = self.0.iter().min_by_key(|e| *e.1).map(|e| e.0.clone()) {
                self.0.remove(&oldest);
            }
        }
        self.0.insert(id.to_owned(), now);
    }

    pub fn cooldown(&mut self, id: &str, now: Instant) -> Option<Duration> {
        let left = self.0.get(id).and_then(|at| Self::remaining(*at, now));
        if left.is_none() {
            self.0.remove(id);
        }
        left
    }
}

static SENT: Mutex<Option<SentMemory>> = Mutex::new(None);

fn with_sent<R>(f: impl FnOnce(&mut SentMemory) -> R) -> R {
    f(SENT.lock().unwrap().get_or_insert_with(Default::default))
}

pub fn note_sent(peer: &str) {
    with_sent(|m| m.record(peer, Instant::now()));
}

pub fn sent_cooldown(peer: &str) -> Option<Duration> {
    with_sent(|m| m.cooldown(peer, Instant::now()))
}

/// One admission per source IP per `SOURCE_COOLDOWN`: whoever asks hbbs for a punch can make us
/// open sockets, and the two places are no protection against one source taking both again and
/// again. Full means refuse: failing closed beats growing without bound.
#[derive(Default)]
pub struct SourceCooldown(HashMap<IpAddr, Instant>);

impl SourceCooldown {
    pub fn admit(&mut self, src: IpAddr, now: Instant) -> bool {
        self.0.retain(|_, at| now.saturating_duration_since(*at) < SOURCE_COOLDOWN);
        if self.0.contains_key(&src) || self.0.len() >= COOLDOWN_MAX_ENTRIES {
            return false;
        }
        self.0.insert(src, now);
        true
    }
}

/// Whether a target answers a symmetric request: the option on, no proxy, the relay not forced
/// by hbbs, and the capability the request needs declared (the one it declared at registration,
/// so what the server checked is what is answered). `use_ws()` and the symmetric NAT of the
/// requester are not inputs: they are what this path exists for.
pub fn target_answers(enabled: bool, force_relay: bool, proxy: bool, my_cap: u8, hole: &wire::SymHole) -> bool {
    enabled && !force_relay && !proxy && my_cap & hole.my_cap_needed() != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use NatClass::*;

    fn cls(class: NatClass, ip_varies: bool) -> Classification {
        Classification {
            class,
            ip_varies,
            exit_ip: Some(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10))),
            jumps: vec![],
            extra_gaps: vec![],
            near: false,
        }
    }

    #[test]
    fn leg_wanted_truth_table() {
        // (policy_relay, proxy, class, ip_varies, enabled)
        let all = [Unknown, Cone, EasyInc, EasyDec, Hard, CgnatShared];
        for class in all {
            for policy in [false, true] {
                for proxy in [false, true] {
                    for varies in [false, true] {
                        for on in [false, true] {
                            let want = on
                                && !policy
                                && !proxy
                                && !varies
                                && matches!(class, Cone | EasyInc | EasyDec);
                            assert_eq!(
                                sym_leg_wanted(policy, proxy, class, varies, on),
                                want,
                                "{class:?} policy={policy} proxy={proxy} varies={varies} on={on}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn decision_and_monitor_codes() {
        let inc = cls(EasyInc, false);
        let d = |on, policy, proxy, c: Option<&Classification>, mem| decide(on, policy, proxy, c, mem);
        assert_eq!(d(true, false, false, Some(&inc), None), LegDecision { wanted: true, skip: None });
        // off, forced relay and proxy show nothing of their own: the monitor has codes for them
        for (on, policy, proxy) in [(false, false, false), (true, true, false), (true, false, true)] {
            assert_eq!(d(on, policy, proxy, Some(&inc), None), LegDecision::OFF);
        }
        assert_eq!(d(true, false, false, None, None).skip, Some("sym_class_unknown"));
        assert_eq!(d(true, false, false, Some(&cls(Unknown, false)), None).skip, Some("sym_class_unknown"));
        assert_eq!(d(true, false, false, Some(&cls(CgnatShared, false)), None).skip, Some("sym_cgnat"));
        assert_eq!(d(true, false, false, Some(&cls(Hard, true)), None).skip, Some("sym_ip_varies"));
        // a cone NAT is the T end of the reverse case; a hard one is not this leg's business
        assert_eq!(
            d(true, false, false, Some(&cls(Cone, false)), None),
            LegDecision {
                wanted: true,
                skip: None
            }
        );
        assert_eq!(
            d(true, false, false, Some(&cls(Hard, false)), None),
            LegDecision::OFF
        );
        let blocked = d(true, false, false, Some(&inc), Some("sym_cooldown"));
        assert_eq!(blocked, LegDecision { wanted: false, skip: Some("sym_cooldown") });
    }

    #[test]
    fn registration_capability_follows_class_option_and_proxy() {
        let c = |class, varies| cls(class, varies);
        assert_eq!(capability(true, false, Some(&c(Cone, false))), wire::CAP_CONE);
        assert_eq!(capability(true, false, Some(&c(EasyInc, false))), wire::CAP_SYM);
        assert_eq!(capability(true, false, Some(&c(EasyDec, false))), wire::CAP_SYM);
        for class in [Unknown, Hard, CgnatShared] {
            assert_eq!(capability(true, false, Some(&c(class, false))), 0);
        }
        assert_eq!(capability(false, false, Some(&c(Cone, false))), 0);
        assert_eq!(capability(true, true, Some(&c(Cone, false))), 0);
        assert_eq!(capability(true, false, None), 0);
        assert_eq!(capability(true, false, Some(&c(EasyInc, true))), 0);
    }

    #[test]
    fn request_carries_the_declared_exit_ip() {
        let tid = [9, 8, 7, 6, 5, 4, 3, 2];
        let r = build_request(&cls(EasyDec, false), tid).unwrap();
        assert_eq!(
            r.encode(),
            vec![1, 3, 16, 3, 203, 0, 113, 10, 9, 8, 7, 6, 5, 4, 3, 2]
        );
        let mut v6 = cls(EasyInc, false);
        v6.exit_ip = Some("2001:db8::1".parse().unwrap());
        assert!(build_request(&v6, tid).is_none());
        let mut none = cls(EasyInc, false);
        none.exit_ip = None;
        assert!(build_request(&none, tid).is_none());
        assert!(build_request(&cls(Hard, false), tid).is_none());
    }

    #[test]
    fn cone_request_carries_the_mapped_port() {
        let tid = [9, 8, 7, 6, 5, 4, 3, 2];
        let r = build_cone_request(Ipv4Addr::new(203, 0, 113, 10), 40000, tid).unwrap();
        assert_eq!(
            r.encode(),
            vec![1, 1, 16, 3, 203, 0, 113, 10, 9, 8, 7, 6, 5, 4, 3, 2, 0x9c, 0x40]
        );
        assert!(build_cone_request(Ipv4Addr::LOCALHOST, 0, tid).is_none());
    }

    #[test]
    fn measurement_schedule_retests_soon_after_no_class() {
        let secs = |n| Duration::from_secs(n);
        assert_eq!(next_measure_in(0), REFRESH_EVERY, "a known class: the normal interval");
        let quick: Vec<_> = (1..=RETEST_TRIES).map(next_measure_in).collect();
        assert_eq!(quick, [secs(30), secs(60), secs(120), secs(120), secs(120)]);
        assert_eq!(next_measure_in(RETEST_TRIES + 1), REFRESH_EVERY, "bounded: then normal again");
        assert_eq!(next_measure_in(u32::MAX), REFRESH_EVERY);
    }

    #[test]
    fn failure_memory() {
        let t0 = Instant::now();
        let mut m = FailMemory::default();
        assert_eq!(m.skip_reason("a", t0), None);
        m.record("a", FailKind::Other, t0);
        assert_eq!(m.skip_reason("a", t0), None, "one failure is not enough");
        m.record("a", FailKind::Other, t0);
        assert_eq!(m.skip_reason("a", t0), Some("sym_cooldown"));
        assert_eq!(m.skip_reason("b", t0), None);
        let late = t0 + FAIL_TTL;
        assert_eq!(m.skip_reason("a", late - Duration::from_secs(1)), Some("sym_cooldown"));
        assert_eq!(m.skip_reason("a", late), None, "forgotten after the TTL");
        // reasons that will not change count at once, each with its own code
        for (kind, code) in [
            (FailKind::IpMismatch, "sym_ip_mismatch"),
            (FailKind::PeerNotCone, "sym_peer_not_cone"),
            (FailKind::PeerNotSym, "sym_peer_not_sym"),
            (FailKind::PeerOld, "sym_peer_old"),
        ] {
            let mut m = FailMemory::default();
            m.record("a", kind, t0);
            assert_eq!(m.skip_reason("a", t0), Some(code));
            // a later generic failure does not rewrite the reason
            m.record("a", FailKind::Other, t0);
            assert_eq!(m.skip_reason("a", t0), Some(code));
            m.clear("a");
            assert_eq!(m.skip_reason("a", t0), None, "success clears");
        }
        // an old single failure does not add up to a new one
        let mut m = FailMemory::default();
        m.record("a", FailKind::Other, t0);
        m.record("a", FailKind::Other, t0 + FAIL_TTL);
        assert_eq!(m.skip_reason("a", t0 + FAIL_TTL), None);
    }

    #[test]
    fn retry_gate_ignores_transient_blocks_only() {
        let t0 = Instant::now();
        let mut m = FailMemory::default();
        m.record("a", FailKind::Other, t0);
        m.record("a", FailKind::Other, t0);
        assert_eq!(m.skip_reason("a", t0), Some("sym_cooldown"), "the initial connect is blocked");
        assert_eq!(m.capability_block("a", t0), None, "the retry is not");
        for kind in [FailKind::IpMismatch, FailKind::PeerNotCone, FailKind::PeerNotSym, FailKind::PeerOld] {
            let mut m = FailMemory::default();
            m.record("a", FailKind::Other, t0);
            m.record("a", kind, t0);
            assert!(m.skip_reason("a", t0).is_some());
            assert_eq!(m.capability_block("a", t0), m.skip_reason("a", t0), "{kind:?} blocks both");
            // a later transient failure does not hide it
            m.record("a", FailKind::Other, t0);
            assert!(m.capability_block("a", t0).is_some());
            assert_eq!(m.capability_block("a", t0 + FAIL_TTL), None, "forgotten after the TTL");
        }
    }

    #[test]
    fn retry_gate_on_the_live_memory() {
        note_failure("retry-gate-transient", FailKind::Other);
        note_failure("retry-gate-transient", FailKind::Other);
        assert!(fail_skip_reason("retry-gate-transient").is_some());
        assert_eq!(fail_capability_block("retry-gate-transient"), None);
        note_failure("retry-gate-old", FailKind::PeerOld);
        assert!(fail_capability_block("retry-gate-old").is_some());
    }

    #[test]
    fn failure_memory_is_bounded() {
        let t0 = Instant::now();
        let mut m = FailMemory::default();
        for i in 0..FAIL_MAX_ENTRIES + 50 {
            m.record(&format!("id{i}"), FailKind::PeerOld, t0 + Duration::from_millis(i as u64));
        }
        assert_eq!(m.0.len(), FAIL_MAX_ENTRIES);
    }

    #[test]
    fn sent_memory_tracks_cooldown_expiry_and_bound() {
        assert_eq!(PEER_COOLDOWN, SOURCE_COOLDOWN + Duration::from_secs(2));
        let t0 = Instant::now();
        let mut m = SentMemory::default();
        assert_eq!(m.cooldown("a", t0), None);
        m.record("a", t0);
        assert_eq!(m.cooldown("a", t0), Some(PEER_COOLDOWN));
        assert_eq!(
            m.cooldown("a", t0 + Duration::from_secs(3)),
            Some(PEER_COOLDOWN - Duration::from_secs(3))
        );
        assert_eq!(m.cooldown("b", t0 + Duration::from_secs(3)), None);
        assert_eq!(
            m.cooldown("a", t0 + PEER_COOLDOWN - Duration::from_millis(1)),
            Some(Duration::from_millis(1))
        );
        assert_eq!(m.cooldown("a", t0 + PEER_COOLDOWN), None, "expired after cooldown");
        assert!(!m.0.contains_key("a"));

        let mut bounded = SentMemory::default();
        for i in 0..SENT_MAX_ENTRIES + 50 {
            bounded.record(&format!("id{i}"), t0 + Duration::from_millis(i as u64));
        }
        assert_eq!(bounded.0.len(), SENT_MAX_ENTRIES);
        assert_eq!(bounded.cooldown("id0", t0 + Duration::from_secs(1)), None);
        assert!(bounded
            .cooldown(&format!("id{}", SENT_MAX_ENTRIES + 49), t0 + Duration::from_secs(1))
            .is_some());

        let mut purged = SentMemory::default();
        for i in 0..SENT_MAX_ENTRIES {
            purged.record(&format!("old{i}"), t0);
        }
        purged.record("fresh", t0 + PEER_COOLDOWN);
        assert_eq!(purged.0.len(), 1);
        assert!(purged.cooldown("fresh", t0 + PEER_COOLDOWN).is_some());
    }

    #[test]
    fn source_cooldown_skips_without_recording_failure() {
        note_sent("sym-cd-skip");
        assert!(sent_cooldown("sym-cd-skip").is_some());
        assert_eq!(initial_skip_reason("sym-cd-skip"), Some(detail::SOURCE_COOLDOWN));
        assert_eq!(fail_capability_block("sym-cd-skip"), None, "the retry gate ignores it");
        assert_eq!(fail_skip_reason("sym-cd-skip"), None);
        assert_eq!(fail_capability_block("sym-cd-skip"), None);

        // Regression: real failures still enter FailMemory and stay separate from retry gate.
        note_failure("sym-cd-real-fail", FailKind::Other);
        assert_eq!(fail_skip_reason("sym-cd-real-fail"), None);
        note_failure("sym-cd-real-fail", FailKind::Other);
        assert_eq!(fail_skip_reason("sym-cd-real-fail"), Some(detail::COOLDOWN));
        assert_eq!(initial_skip_reason("sym-cd-real-fail"), Some(detail::COOLDOWN));
        assert_eq!(fail_capability_block("sym-cd-real-fail"), None);

        // Capability verdict takes precedence over source cooldown.
        note_sent("sym-cd-cap");
        note_failure("sym-cd-cap", FailKind::PeerOld);
        assert_eq!(initial_skip_reason("sym-cd-cap"), Some(detail::PEER_OLD));
        assert_eq!(fail_capability_block("sym-cd-cap"), Some(detail::PEER_OLD));

        let inc = cls(EasyInc, false);
        assert_eq!(
            decide(true, false, false, Some(&inc), Some(detail::SOURCE_COOLDOWN)),
            LegDecision { wanted: false, skip: Some(detail::SOURCE_COOLDOWN) }
        );
        assert_eq!(
            decide(true, false, false, Some(&inc), None),
            LegDecision { wanted: true, skip: None }
        );
        assert_eq!(
            decide(true, false, false, Some(&cls(Hard, false)), Some(detail::SOURCE_COOLDOWN)),
            LegDecision::OFF
        );
    }

    #[test]
    fn source_cooldown() {
        let t0 = Instant::now();
        let (a, b): (IpAddr, IpAddr) = ("198.51.100.1".parse().unwrap(), "198.51.100.2".parse().unwrap());
        let mut c = SourceCooldown::default();
        assert!(c.admit(a, t0));
        assert!(!c.admit(a, t0 + Duration::from_secs(9)), "same source inside the cooldown");
        assert!(c.admit(b, t0 + Duration::from_secs(9)), "another source");
        assert!(c.admit(a, t0 + SOURCE_COOLDOWN), "and again after it");
        // full: fail closed
        let mut c = SourceCooldown::default();
        for i in 0..COOLDOWN_MAX_ENTRIES as u32 {
            assert!(c.admit(IpAddr::V4(Ipv4Addr::from(0xc633_6400 + i)), t0));
        }
        assert!(!c.admit(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), t0));
        assert!(c.admit(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), t0 + SOURCE_COOLDOWN));
    }

    #[test]
    fn target_answers_truth_table() {
        let hole = |class| wire::SymHole { version: 1, class, window: 16, sockets: 3, tid: [0; 8], port: None };
        // (enabled, force_relay, proxy, my_cap) against a symmetric requester (needs a cone end)
        for on in [false, true] {
            for force in [false, true] {
                for proxy in [false, true] {
                    for cap in 0..=3u8 {
                        let base = on && !force && !proxy;
                        assert_eq!(
                            target_answers(on, force, proxy, cap, &hole(wire::CLASS_EASY_INC)),
                            base && cap & wire::CAP_CONE != 0
                        );
                        assert_eq!(
                            target_answers(on, force, proxy, cap, &hole(wire::CLASS_CONE)),
                            base && cap & wire::CAP_SYM != 0
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn detail_codes_by_round() {
        assert_eq!(detail::miss(1), Some("sym_miss_r1"));
        assert_eq!(detail::hit(3), Some("sym_hit_r3"));
        assert_eq!(detail::miss(0), None);
        assert_eq!(detail::hit(4), None);
    }

    // The measurement touches process-wide state (the cache, the server list, the running flag):
    // the tests that use it take turns.
    static GLOBALS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn use_servers(list: &[SocketAddr]) {
        *TEST_SERVERS.lock().unwrap() = Some(list.iter().map(|a| a.to_string()).collect());
        NAT_CACHE.invalidate();
    }

    use std::net::SocketAddr;

    #[tokio::test]
    async fn the_first_connection_uses_the_startup_measurement() {
        use super::super::stun::tests::fake_seq;
        use std::sync::{atomic::AtomicU16, Arc};
        let _turn = GLOBALS.lock().await;
        let counter = Arc::new(AtomicU16::new(43000));
        // two of them slow, so the measurement is still running when the connection starts
        let servers = [
            fake_seq(counter.clone(), Duration::from_millis(250)).await,
            fake_seq(counter.clone(), Duration::from_millis(150)).await,
            fake_seq(counter.clone(), Duration::ZERO).await,
        ];
        use_servers(&servers);
        // startup: the measurement begins (what `network_changed`'s loop does)
        refresh_in_background();
        assert!(MEASURING.load(Ordering::Acquire));
        let t = Instant::now();
        let class = ensure_measured(START_WAIT).await.expect("the connection gets the class");
        assert!(t.elapsed() < START_WAIT, "{:?}", t.elapsed());
        assert_eq!(class.class, NatClass::EasyInc);
        // it was the startup measurement, not a second one: three flows, one each
        assert_eq!(counter.load(Ordering::SeqCst), 43003);
        let again = ensure_measured(START_WAIT).await.expect("cached");
        assert_eq!(again.class, NatClass::EasyInc);
        assert_eq!(counter.load(Ordering::SeqCst), 43003);
        NAT_CACHE.invalidate();
        *TEST_SERVERS.lock().unwrap() = None;
    }

    #[tokio::test]
    async fn a_connection_waits_for_a_running_measurement_for_a_moment_only() {
        use super::super::stun::tests::fake_seq;
        use std::sync::{atomic::AtomicU16, Arc};
        let _turn = GLOBALS.lock().await;
        let counter = Arc::new(AtomicU16::new(44000));
        // nobody answers within the burst's window
        let servers = [fake_seq(counter.clone(), Duration::from_millis(3000)).await];
        use_servers(&servers);
        let t = Instant::now();
        assert!(ensure_measured(Duration::from_millis(300)).await.is_none());
        let took = t.elapsed();
        assert!(took >= Duration::from_millis(250) && took < Duration::from_millis(600), "{took:?}");
        // the measurement goes on and fills the cache for the next one, an unusable class included
        wait_measurement(Duration::from_secs(3)).await;
        assert!(NAT_CACHE.get(Instant::now(), None).is_some());
        assert!(!MEASURING.load(Ordering::Acquire));
        NAT_CACHE.invalidate();
        *TEST_SERVERS.lock().unwrap() = None;
    }

    #[tokio::test]
    async fn a_measurement_runs_one_at_a_time() {
        use super::super::stun::tests::fake_seq;
        use std::sync::{atomic::AtomicU16, Arc};
        let _turn = GLOBALS.lock().await;
        let counter = Arc::new(AtomicU16::new(45000));
        let servers = [
            fake_seq(counter.clone(), Duration::from_millis(100)).await,
            fake_seq(counter.clone(), Duration::ZERO).await,
            fake_seq(counter.clone(), Duration::ZERO).await,
        ];
        use_servers(&servers);
        let (a, b, c) = tokio::join!(
            ensure_measured(START_WAIT),
            ensure_measured(START_WAIT),
            ensure_measured(START_WAIT)
        );
        assert!(a.is_some() && b.is_some() && c.is_some());
        assert_eq!(counter.load(Ordering::SeqCst), 45003, "one burst for the three of them");
        NAT_CACHE.invalidate();
        *TEST_SERVERS.lock().unwrap() = None;
    }

    /// Waits (at most 5 s) for a condition a loop thread brings about.
    async fn until(what: &str, cond: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < end, "timed out waiting for: {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn live() -> isize {
        test_hook::LIVE.load(Ordering::Acquire)
    }

    #[tokio::test]
    async fn the_loop_ends_when_the_option_is_off_and_a_later_start_brings_it_back() {
        let _turn = GLOBALS.lock().await;
        assert_eq!(live(), 0);
        assert!(!LOOP_STARTED.load(Ordering::Acquire));
        test_hook::set_option(Some(true));
        network_changed();
        until("loop up", || live() == 1).await;
        // no second concurrent loop, however often it is asked for
        for _ in 0..5 {
            network_changed();
            ensure_loop();
        }
        assert_eq!(live(), 1);
        // switched off: the loop is woken and ends, the flag is free again
        test_hook::set_option(Some(false));
        network_changed();
        until("loop down", || live() == 0 && !LOOP_STARTED.load(Ordering::Acquire)).await;
        // nothing starts while it is off
        network_changed();
        assert!(!LOOP_STARTED.load(Ordering::Acquire));
        // switched on again: a new loop
        test_hook::set_option(Some(true));
        network_changed();
        until("loop up again", || live() == 1).await;
        assert!(LOOP_STARTED.load(Ordering::Acquire));
        // and it ends again, so the process is left with no thread
        test_hook::set_option(Some(false));
        network_changed();
        until("loop down again", || live() == 0 && !LOOP_STARTED.load(Ordering::Acquire)).await;
        test_hook::set_option(None);
        NAT_CACHE.invalidate();
    }

    #[tokio::test]
    async fn a_loop_started_with_the_option_off_ends_at_once() {
        let _turn = GLOBALS.lock().await;
        test_hook::set_option(Some(false));
        ensure_loop();
        until("loop ended", || live() == 0 && !LOOP_STARTED.load(Ordering::Acquire)).await;
        test_hook::set_option(None);
    }
}
