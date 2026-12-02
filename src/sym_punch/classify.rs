//! NAT classification from STUN samples: a pure function plus a small time-boxed cache.

use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Smallest number of answers that classification will judge.
pub const MIN_SAMPLES: usize = 3;
/// An adjacent difference larger than this is a block jump, not a step.
const JUMP_ABS: i32 = 64;
/// Steps of an easy NAT lie within this distance of zero.
const STEP_MAX: i32 = 24;
/// Steps of a "near" exit (ports within a few of each other but in no one direction) lie within
/// this distance of zero.
const NEAR_STEP_MAX: i32 = 8;
/// Allowed block jumps within one sample run.
const MAX_JUMPS: usize = 1;
/// Port blocks the office exit allocates from (observed; only used for statistics).
const BLOCK: u16 = 64;
pub const CACHE_TTL: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatClass {
    Unknown,
    /// Mapping independent of destination.
    Cone,
    /// Per-destination mapping, ports handed out in increasing order.
    EasyInc,
    /// Per-destination mapping, ports handed out in decreasing order.
    EasyDec,
    /// Per-destination mapping that cannot be predicted (random ports, or an IP pool).
    Hard,
    /// The mapped address is not a public one (carrier NAT / double NAT): not punchable.
    CgnatShared,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    pub class: NatClass,
    /// Different mapped IPs per destination (IP pooling).
    pub ip_varies: bool,
    /// First mapped IP; the cache is only valid while the exit stays the same.
    pub exit_ip: Option<IpAddr>,
    /// `(port before, port after)` of every block jump.
    pub jumps: Vec<(u16, u16)>,
    /// First port of each extra socket minus the last sample's port (queue-jumping strength).
    pub extra_gaps: Vec<i32>,
    /// A busy exit whose neighbouring mappings are a few ports apart but in no one direction
    /// (field: steps like `[-3, -3, 5, -1, -2, -3]`): `class` is `EasyInc` for the wire, and the
    /// S end's hint is moved up by half the window so that the target's spray, which runs
    /// downwards from the hint, covers both sides of the measured port.
    pub near: bool,
}

impl Classification {
    fn new(class: NatClass) -> Self {
        Self {
            class,
            ip_varies: false,
            exit_ip: None,
            jumps: Vec::new(),
            extra_gaps: Vec::new(),
            near: false,
        }
    }

    /// Offsets inside their 64-port block of every jump's two ends, for the log.
    pub fn jump_offsets(&self) -> Vec<(u16, u16)> {
        self.jumps.iter().map(|(a, b)| (a % BLOCK, b % BLOCK)).collect()
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_unspecified()
                || (o[0] == 100 && (o[1] & 0xc0) == 64)) // 100.64.0.0/10
        }
        IpAddr::V6(v) => {
            let s = v.segments()[0];
            !(v.is_loopback() || v.is_unspecified() || (s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80)
        }
    }
}

/// Classify one socket's ordered samples (one per STUN server, fixed order). `extra_bind` holds
/// the first answer of each additional fresh socket and only feeds statistics.
pub fn classify(samples: &[SocketAddr], extra_bind: &[SocketAddr]) -> Classification {
    let mut out = Classification::new(NatClass::Unknown);
    out.exit_ip = samples.first().map(|a| a.ip());
    if samples.len() < MIN_SAMPLES {
        return out;
    }
    if let Some(last) = samples.last() {
        out.extra_gaps = extra_bind
            .iter()
            .map(|e| i32::from(e.port()) - i32::from(last.port()))
            .collect();
    }
    if samples.iter().any(|a| !is_public(a.ip())) {
        out.class = NatClass::CgnatShared;
        return out;
    }
    let first = samples[0];
    if samples.iter().any(|a| a.ip() != first.ip()) {
        out.class = NatClass::Hard;
        out.ip_varies = true;
        return out;
    }
    if samples.iter().all(|a| a.port() == first.port()) {
        out.class = NatClass::Cone;
        return out;
    }
    let mut steps = Vec::new();
    for w in samples.windows(2) {
        let d = i32::from(w[1].port()) - i32::from(w[0].port());
        if d.abs() > JUMP_ABS {
            out.jumps.push((w[0].port(), w[1].port()));
        } else {
            steps.push(d);
        }
    }
    out.class = NatClass::Hard;
    if out.jumps.len() > MAX_JUMPS || steps.is_empty() {
        return out;
    }
    let share = |lo: i32, hi: i32| steps.iter().filter(|d| (lo..=hi).contains(*d)).count() * 4 >= steps.len() * 3;
    // Steps all within a few ports are "near" whatever their signs: on a busy exit the order the
    // mappings are handed out in is blurred by the other hosts, and a one-sided window set by
    // the sign of the last few steps then misses (field: P moved by tens between rounds, and
    // the same exit read as EasyInc, EasyDec or Hard from one measurement to the next). The
    // price is that a two-sided window reaches only half as far to the side the ports really
    // lie on (`W/2` below the measured port, not `W`). Larger steps keep a one-sided class, when
    // they are consistently signed.
    if steps.len() >= 2 && steps.iter().all(|d| d.abs() <= NEAR_STEP_MAX) {
        out.class = NatClass::EasyInc;
        out.near = true;
    } else if share(1, STEP_MAX) {
        out.class = NatClass::EasyInc;
    } else if share(-STEP_MAX, -1) {
        out.class = NatClass::EasyDec;
    }
    out
}

/// The last classification, kept for [`CACHE_TTL`] and only while the exit IP is unchanged.
pub struct NatCache(Mutex<Option<(Classification, Instant)>>);

impl NatCache {
    pub const fn new() -> Self {
        Self(Mutex::new(None))
    }

    pub fn put(&self, c: Classification, now: Instant) {
        *self.0.lock().unwrap() = Some((c, now));
    }

    /// `current_exit` is the exit IP seen now, if known; a different one voids the entry.
    pub fn get(&self, now: Instant, current_exit: Option<IpAddr>) -> Option<Classification> {
        let g = self.0.lock().unwrap();
        let (c, at) = g.as_ref()?;
        let fresh = now.saturating_duration_since(*at) < CACHE_TTL;
        let same_exit = current_exit.is_none() || current_exit == c.exit_ip;
        (fresh && same_exit).then(|| c.clone())
    }

    /// E.g. after a leg failed because of the classification.
    pub fn invalidate(&self) {
        *self.0.lock().unwrap() = None;
    }
}

/// Process-wide cache of the connection path's last NAT test.
pub static NAT_CACHE: NatCache = NatCache::new();

#[cfg(test)]
mod tests {
    use super::super::fixture::*;
    use super::*;

    fn sa(ip: &str, port: u16) -> SocketAddr {
        SocketAddr::new(ip.parse().unwrap(), port)
    }
    fn on(ports: &[u16]) -> Vec<SocketAddr> {
        ports.iter().map(|p| sa("203.0.113.10", *p)).collect()
    }

    /// EasyTier's rule (stun/client.rs:476): symmetric-hard when max - min > 15.
    fn easytier_says_hard(ports: &[u16]) -> bool {
        let (min, max) = (ports.iter().min().unwrap(), ports.iter().max().unwrap());
        max - min > 15
    }

    #[test]
    fn fixture_is_the_116_field_samples() {
        let count: usize = RUN1.iter().chain(&RUN2).map(|s| s.iter().flatten().count()).sum();
        assert_eq!(count, 116);
        assert!(RUN1.iter().chain(&RUN2).flatten().flatten().all(|p| *p > 0));
    }

    #[test]
    fn office_sockets_are_easy_increasing() {
        for &(run, no, class, jumps) in EXPECTED {
            let sock = if run == 1 { &RUN1[no - 1] } else { &RUN2[no - 1] };
            let c = classify(&addrs(sock), &[]);
            assert_eq!(c.class, class, "run {run} socket {no}");
            assert_eq!(c.jumps.len(), jumps, "run {run} socket {no}");
            assert!(!c.ip_varies);
            assert_eq!(c.exit_ip, Some(EXIT_IP));
            // within 8 ports a socket is near: its probes (a port or three below the STUN one,
            // the usual gap) lie inside P-W/2..P+W/2-1; with a larger step it is one-sided
            let ports = addrs(sock);
            let max_step = ports
                .windows(2)
                .map(|w| i32::from(w[1].port()) - i32::from(w[0].port()))
                .filter(|d| d.abs() <= JUMP_ABS)
                .map(i32::abs)
                .max()
                .unwrap();
            assert_eq!(c.near, max_step <= NEAR_STEP_MAX, "run {run} socket {no}: {max_step}");
        }
        assert_eq!(EXPECTED.len(), 20);
    }

    #[test]
    fn office_jumps_sit_at_block_ends() {
        let c = classify(&addrs(&RUN1[3]), &[]);
        assert_eq!(c.jumps, vec![(7551, 4801)]);
        assert_eq!(c.jump_offsets(), vec![(63, 1)]);
        let c = classify(&addrs(&RUN2[9]), &[]);
        assert_eq!(c.jump_offsets(), vec![(63, 1)]);
    }

    #[test]
    fn easytier_rule_misjudges_office_sockets() {
        // Run 1 #4 (a block jump) and run 2 #9 (spread 23) are easy, yet its rule calls them hard.
        let ports = |s: &Sock| s.iter().flatten().copied().collect::<Vec<_>>();
        assert!(easytier_says_hard(&ports(&RUN1[3])));
        assert!(easytier_says_hard(&ports(&RUN2[8])));
        assert!(easytier_says_hard(&ports(&RUN2[9])));
        assert_eq!(classify(&addrs(&RUN1[3]), &[]).class, NatClass::EasyInc);
        assert_eq!(classify(&addrs(&RUN2[8]), &[]).class, NatClass::EasyInc);
        // and on a clean socket both agree
        assert!(!easytier_says_hard(&ports(&RUN1[0])));
    }

    #[test]
    fn decreasing_is_easy_dec() {
        // steps beyond a few ports, all downwards: a one-sided class
        let c = classify(&on(&[5000, 4990, 4978, 4965, 4950]), &[]);
        assert_eq!((c.class, c.near), (NatClass::EasyDec, false));
        // within a few ports it is near, whichever way they go
        let c = classify(&on(&[5000, 4999, 4997, 4996, 4995]), &[]);
        assert_eq!((c.class, c.near), (NatClass::EasyInc, true));
    }

    #[test]
    fn random_ports_are_hard() {
        let c = classify(&on(&[41233, 12877, 55102, 30044, 23911, 60001]), &[]);
        assert_eq!(c.class, NatClass::Hard);
        assert!(!c.ip_varies);
        // two block jumps are one too many
        let c = classify(&on(&[100, 101, 5000, 5001, 9000, 9001]), &[]);
        assert_eq!(c.class, NatClass::Hard);
    }

    #[test]
    fn mixed_direction_within_a_few_ports_is_near() {
        let c = classify(&on(&[5000, 5002, 5001, 5003, 5002, 5004]), &[]);
        assert_eq!((c.class, c.near), (NatClass::EasyInc, true));
        // wider than a few ports, or in two blocks, it is not
        let c = classify(&on(&[5000, 5012, 5001, 5013, 5002]), &[]);
        assert_eq!((c.class, c.near), (NatClass::Hard, false));
        let c = classify(&on(&[100, 102, 101, 5000, 5002, 5001, 9000]), &[]);
        assert_eq!(c.class, NatClass::Hard, "two block jumps");
        // one block jump is tolerated, as for the easy classes
        let c = classify(&on(&[5000, 5002, 5001, 5003, 9000, 9002, 9001]), &[]);
        assert_eq!((c.class, c.near), (NatClass::EasyInc, true));
        // the easy classes stay what they were, and are not near
        let c = classify(&on(&[5000, 5010, 5021, 5033, 5046]), &[]);
        assert_eq!((c.class, c.near), (NatClass::EasyInc, false));
        // even steps of 1 are near: no sign to trust
        let c = classify(&on(&[5000, 5001, 5002, 5003]), &[]);
        assert_eq!((c.class, c.near), (NatClass::EasyInc, true));
    }

    /// The controller's measurements of the second to fourth field runs (steps between the ports of the
    /// servers asked back to back from one socket, a busy server exit): all of them within a few
    /// ports, in no one direction; the exit it came from was hit by a prediction twice.
    const FIELD_STEPS: &[&[i32]] = &[
        &[-6, 1, 2, -1, 5, -2],
        &[-3, 6, -1, -1],
        &[-1, -1, 5, 2, -4, 3],
        &[-3, 5, -4, 3, 3],
        &[-5, 6, -5, 6],
        &[-1, 4, -2, -4],
        &[4, -6, 3, -2, -2],
        &[-2, 3, -2, -2, 7],
        &[-7, 1, 1, 4, -3],
        &[-4, -3, 5, -4, 5, -4],
        &[2, -4, -3, 4],
        &[2, -5, 6, -2],
        &[-4, 5, -6, 4, -5, 3],
        &[-5, -1, -2, 4],
        &[1, -2, -3, -2, 1, 3],
        &[-3, -2, 3, 4],
        &[-2, 4, 1, -6, 2],
        &[-3, 1, -2, 3, -4, -1],
        &[-4, -2, -1, 4, -2],
        &[-3, -2, 4, -1, 3],
        &[-5, 4, -6, 4, -1, -2],
        &[-3, -3, 5, -1, -2, -3],
        &[-6, -1, 3, 2, 1],
        &[3, -1, 4, -2, -3],
        &[-4, -2, 3, -2, 7, -4],
        &[-3, 2, 3],
        &[-2, 6, -5, 6],
        &[-4, 3, 2, -6, 3],
        &[2, 1, -2, -5, 3],
        &[4, -1, 2, -3, 4],
        &[2, -1, 4, -2, 3],
        &[1, -4, -1, 3],
        &[1, 1, 3, -1, 2, -3],
        &[5, -3, -3, -1, 5, 1],
        &[4, 2, -5, 1],
        &[-3, -4, 6, -4, 3, -2],
        &[2, 1, -4, 7, -5, 4],
        &[2, -1, 4, -1, 2],
        &[-2, -4, 2, -1, 4, 2],
        &[1, 6, -5, 3, -2],
        &[2, -1, 4, -7, 1],
        &[6, -7, 4, -2, 1],
        &[-2, -1, -2],
        &[-1, 2, 3, 1, -2, -1],
        &[3, 1, 1, -7, -1],
        &[-3, 1, 5, -1],
        &[4, -3, 2, -1, 5],
        &[5, -1, 3, -5, -1, 2],
        &[-6, 1, 4, -1, -2, -3],
        &[-2, -4, 5, -3, -1],
        &[-2, 4, -3, 5, -7],
        &[-4, 2, 4],
        &[-1, -5, 2],
        &[-3, 5, -4, 3, 3, -1],
        &[-2, 1, -2, 6, -7],
        &[4, -1, 3, -4, 3],
        &[3, 1, -3, 1, 3, 1],
        &[-6, 7, -5, 1],
        &[-3, -2, -1, 7],
        &[1, -2, -3, 1, 5],
        &[-3, 1, 4, 1, -2],
        &[-6, 5, 2, -5, 1, 1],
        &[-3, -1, 2, 1, 2, 1],
        &[4, -6, 4, -3, 6],
        &[2, -6, 7, -4, 2, -3],
        &[-1, -3, 1],
        &[4, -1, -1, -3],
        &[2, -7, 2, 1, 3],
        &[4, -7, 6, -1],
        &[3, -4, -1, 7, 2],
        &[2, -4, 1, 5, -3],
        &[1, 1, -3, 5, 1, -2],
        &[6, 1, -6, 3, 1, -3],
        &[7, -4, -1, -1, 5],
        &[-3, 2, -4, 6],
        &[-3, 6, -5, 6, -3],
        &[3, -1, -3],
        &[5, -4, 5, 1],
        &[3, 2, -3, -3],
        &[-2, -4, 5, -4, -2, 3],
        &[-5, 3, -2, 3, -2, -3],
        &[-7, 4, 1, -4, 2],
        &[-7, 2, 3, -2, -2, 5],
        &[5, -1, -3, -3, 4, -3],
        &[2, 3, -1, -6, 1],
    ];

    #[test]
    fn the_second_field_runs_samples_are_predictable() {
        let (mut easy, mut near) = (0, 0);
        for steps in FIELD_STEPS {
            let mut port = 20000i32;
            let mut ports = vec![port];
            for d in *steps {
                port += d;
                ports.push(port);
            }
            let c = classify(&on(&ports.iter().map(|p| *p as u16).collect::<Vec<_>>()), &[]);
            assert!(
                matches!(c.class, NatClass::EasyInc | NatClass::EasyDec),
                "{steps:?} is {:?}",
                c.class
            );
            if c.near {
                near += 1;
                assert_eq!(c.class, NatClass::EasyInc);
            } else {
                easy += 1;
            }
        }
        assert_eq!(easy + near, FIELD_STEPS.len());
        assert_eq!((easy, near), (0, FIELD_STEPS.len()), "all of them are within a few ports: near");
    }

    #[test]
    fn equal_ports_are_cone() {
        let c = classify(&on(&[6345, 6345, 6345, 6345]), &[]);
        assert_eq!(c.class, NatClass::Cone);
    }

    #[test]
    fn two_ips_are_an_ip_pool() {
        let s = vec![sa("203.0.113.10", 4000), sa("203.0.113.11", 4001), sa("203.0.113.10", 4002)];
        let c = classify(&s, &[]);
        assert_eq!(c.class, NatClass::Hard);
        assert!(c.ip_varies);
    }

    #[test]
    fn non_public_mapped_ip_is_cgnat() {
        for ip in ["100.64.1.2", "100.127.255.1", "10.1.2.3", "192.168.1.5", "172.16.0.9", "127.0.0.1"] {
            let s: Vec<_> = (0..4).map(|i| sa(ip, 5000 + i)).collect();
            assert_eq!(classify(&s, &[]).class, NatClass::CgnatShared, "{ip}");
        }
        // 100.128/9 is outside the CGNAT block
        let s: Vec<_> = (0..4).map(|i| sa("100.128.0.1", 5000 + i)).collect();
        assert_eq!(classify(&s, &[]).class, NatClass::EasyInc);
    }

    #[test]
    fn too_few_answers_is_unknown() {
        assert_eq!(classify(&on(&[]), &[]).class, NatClass::Unknown);
        assert_eq!(classify(&on(&[4000, 4001]), &[]).class, NatClass::Unknown);
    }

    #[test]
    fn extra_bind_gaps_are_recorded_only() {
        let c = classify(&on(&[4000, 4001, 4002]), &on(&[4008, 4001]));
        assert_eq!(c.class, NatClass::EasyInc);
        assert_eq!(c.extra_gaps, vec![6, -1]);
    }

    #[test]
    fn cache_expires_and_follows_the_exit_ip() {
        let cache = NatCache::new();
        let t0 = Instant::now();
        let c = classify(&addrs(&RUN1[0]), &[]);
        assert!(cache.get(t0, None).is_none());
        cache.put(c.clone(), t0);
        assert_eq!(cache.get(t0 + Duration::from_secs(599), Some(EXIT_IP)), Some(c.clone()));
        assert_eq!(cache.get(t0 + Duration::from_secs(10), None), Some(c));
        assert!(cache.get(t0 + CACHE_TTL, Some(EXIT_IP)).is_none());
        assert!(cache.get(t0, Some("203.0.113.99".parse().unwrap())).is_none());
        cache.invalidate();
        assert!(cache.get(t0, None).is_none());
    }
}
