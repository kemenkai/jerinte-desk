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

/// Hard deadline of the leg from its start, request round trip and the rounds that can win.
pub const SYM_LEG_DEADLINE_MS: u64 = 2400;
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
    pub const KCP_FAIL: &str = "sym_kcp_fail";
    pub const COOLDOWN: &str = "sym_cooldown";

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

/// Test the NAT with STUN over a fresh socket and cache the result, an unclassifiable one
/// included (so a network without UDP is not asked again for the cache's lifetime).
pub async fn measure_and_cache() -> Classification {
    let samples = async {
        let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok()?;
        let answers = stun::sample(
            &sock,
            &stun::stun_servers(),
            stun::MAX_ANSWERS,
            stun::TRY_TIMEOUT,
            stun::RETRIES,
        )
        .await;
        Some(answers.into_iter().map(|a| a.mapped).collect::<Vec<_>>())
    }
    .await
    .unwrap_or_default();
    let c = super::classify::classify(&samples, &[]);
    NAT_CACHE.put(c.clone(), Instant::now());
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
    let cached = NAT_CACHE.get(Instant::now(), None);
    let class = match cached {
        Some(c) => Some(c),
        None => tokio::time::timeout(MEASURE_TIMEOUT, measure_and_cache())
            .await
            .ok(),
    };
    capability(true, false, class.as_ref())
}

static REFRESHING: AtomicBool = AtomicBool::new(false);

/// Test the NAT in the background, one at a time, so a later connection finds the cache full.
pub fn refresh_in_background() {
    if REFRESHING.swap(true, Ordering::AcqRel) {
        return;
    }
    tokio::spawn(async {
        let _ = tokio::time::timeout(MEASURE_TIMEOUT, measure_and_cache()).await;
        REFRESHING.store(false, Ordering::Release);
    });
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

/// `decide` from the live state for `peer`; starts a background NAT test when nothing is cached.
pub fn decide_for(peer: &str, policy_relay: bool) -> LegDecision {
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
        fail_skip_reason(peer),
    )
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

static FAILURES: Mutex<Option<FailMemory>> = Mutex::new(None);

fn with_failures<R>(f: impl FnOnce(&mut FailMemory) -> R) -> R {
    f(FAILURES.lock().unwrap().get_or_insert_with(Default::default))
}

pub fn fail_skip_reason(peer: &str) -> Option<&'static str> {
    with_failures(|m| m.skip_reason(peer, Instant::now()))
}

pub fn note_failure(peer: &str, kind: FailKind) {
    with_failures(|m| m.record(peer, kind, Instant::now()));
}

pub fn note_success(peer: &str) {
    with_failures(|m| m.clear(peer));
}

/// How long after admitting a request from one source IP the next is refused.
pub const SOURCE_COOLDOWN: Duration = Duration::from_secs(10);
const COOLDOWN_MAX_ENTRIES: usize = 256;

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
    fn failure_memory_is_bounded() {
        let t0 = Instant::now();
        let mut m = FailMemory::default();
        for i in 0..FAIL_MAX_ENTRIES + 50 {
            m.record(&format!("id{i}"), FailKind::PeerOld, t0 + Duration::from_millis(i as u64));
        }
        assert_eq!(m.0.len(), FAIL_MAX_ENTRIES);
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
        let hole = |class| wire::SymHole { class, window: 16, sockets: 3, tid: [0; 8], port: None };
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
}
