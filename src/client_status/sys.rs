//! The machine's load and the kind of network it is on, for the snapshot's `sys`, and what the
//! controlled side may do, for its `perm`. Sampled on the reporter's own thread, never while
//! reports are held.

use super::quality::round_percent;
use hbb_common::sysinfo::System;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const SAMPLE_EVERY: Duration = Duration::from_secs(60);
/// The network type rarely changes and finding it resolves the API's host, which can hang on a
/// bad network: looked at again this often, and at once on a network change.
const NET_EVERY: Duration = Duration::from_secs(600);

pub(super) struct Sampler {
    system: System,
    sampled_at: Option<Instant>,
    /// CPU usage is a difference between two readings: the first one only sets the start.
    cpu_baseline: bool,
    cpu_pct: Option<u8>,
    mem_pct: Option<u8>,
    mem_total_mb: Option<u64>,
    net: Option<&'static str>,
    net_at: Option<Instant>,
    /// Only while this process serves connections.
    perm: Option<Value>,
}

impl Sampler {
    pub(super) fn new() -> Self {
        Self {
            system: System::new(),
            sampled_at: None,
            cpu_baseline: false,
            cpu_pct: None,
            mem_pct: None,
            mem_total_mb: None,
            net: None,
            net_at: None,
            perm: None,
        }
    }

    /// Samples when due; `net_changed` looks at the network type again at once, and `host` (this
    /// process serves connections) reads `perm` at once when it starts. Returns whether anything
    /// was read.
    pub(super) fn refresh(
        &mut self,
        now: Instant,
        api_base: &str,
        net_changed: bool,
        host: bool,
    ) -> bool {
        let due = self
            .sampled_at
            .map_or(true, |at| now.duration_since(at) >= SAMPLE_EVERY);
        let perm_due = due || host != self.perm.is_some();
        if perm_due {
            self.perm = host.then(super::perm::sample);
        }
        if due {
            self.sampled_at = Some(now);
            self.system.refresh_cpu_usage();
            // No CPUs: the platform did not let them be read (Android's /proc/stat, a sandbox),
            // and the usage it would give is a made-up 0.
            let readable = !self.system.cpus().is_empty();
            self.cpu_pct = if readable && self.cpu_baseline {
                round_percent(self.system.global_cpu_info().cpu_usage() as f64)
            } else {
                None
            };
            self.cpu_baseline = readable;
            self.system.refresh_memory();
            let total = self.system.total_memory();
            (self.mem_pct, self.mem_total_mb) = if total == 0 {
                (None, None)
            } else {
                (
                    round_percent(self.system.used_memory() as f64 * 100.0 / total as f64),
                    Some(total / (1024 * 1024)),
                )
            };
        }
        let net_due = self
            .net_at
            .map_or(true, |at| now.duration_since(at) >= NET_EVERY);
        if net_due || net_changed {
            self.net_at = Some(now);
            self.net = net_type(api_base);
        }
        perm_due || net_due || net_changed
    }

    pub(super) fn perm(&self) -> Option<Value> {
        self.perm.clone()
    }

    /// `None` before the first sample.
    pub(super) fn value(&self) -> Option<Value> {
        self.sampled_at.map(|_| {
            json!({
                "cpu_pct": self.cpu_pct, "mem_pct": self.mem_pct,
                "mem_total_mb": self.mem_total_mb, "net": self.net
            })
        })
    }
}

/// The interface the reports go out on: towards the API's own host, which on a network with no
/// way to the internet is the only address that finds the right one; the default interface when
/// that host cannot be resolved.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn net_type(api_base: &str) -> Option<&'static str> {
    use std::net::IpAddr;
    let local = reqwest::Url::parse(api_base)
        .ok()
        .and_then(|url| url.socket_addrs(|| None).ok())
        .and_then(|addrs| addrs.into_iter().next())
        .and_then(crate::common::local_ip_towards);
    let interface = match local {
        Some(ip) => default_net::get_interfaces()
            .into_iter()
            .find(|interface| match ip {
                IpAddr::V4(ip) => interface.ipv4.iter().any(|net| net.addr == ip),
                IpAddr::V6(ip) => interface.ipv6.iter().any(|net| net.addr == ip),
            }),
        None => default_net::get_default_interface().ok(),
    }?;
    #[cfg(target_os = "linux")]
    {
        linux_net_type(std::path::Path::new("/sys/class/net"), &interface.name)
    }
    #[cfg(not(target_os = "linux"))]
    {
        interface_net_type(interface.if_type, &interface.name)
    }
}

/// What the OS calls the interface. A tunnel (a VPN's or a proxy's TUN; on macOS a `utun`, which
/// the OS does not type) is `vpn`; PPP or anything unnamed is no answer.
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "ios")))]
fn interface_net_type(
    kind: default_net::interface::InterfaceType,
    name: &str,
) -> Option<&'static str> {
    use default_net::interface::InterfaceType::*;
    match kind {
        Ethernet | Ethernet3Megabit | FastEthernetT | FastEthernetFx | GigabitEthernet => {
            Some("wired")
        }
        Wireless80211 => Some("wifi"),
        Wwanpp | Wwanpp2 | Wman => Some("cellular"),
        Tunnel => Some("vpn"),
        _ if cfg!(target_os = "macos") && name.starts_with("utun") => Some("vpn"),
        _ => None,
    }
}

/// Linux reports Wi-Fi as Ethernet in the interface's `type`, so sysfs is read instead (`root`
/// is /sys/class/net). A TUN or TAP (a VPN's or a proxy's; `tun_flags`) or an interface with no
/// link layer (type 65534, as WireGuard's) is `vpn`. A wired one is a hardware interface of
/// type 1: a bridge, veth or TUN has no `device`.
#[cfg(any(target_os = "linux", test))]
fn linux_net_type(root: &std::path::Path, name: &str) -> Option<&'static str> {
    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
        return None;
    }
    let dir = root.join(name);
    if dir.join("wireless").exists() || dir.join("phy80211").exists() {
        return Some("wifi");
    }
    let uevent = std::fs::read_to_string(dir.join("uevent")).unwrap_or_default();
    if uevent.lines().any(|line| line.trim() == "DEVTYPE=wwan") {
        return Some("cellular");
    }
    let kind = std::fs::read_to_string(dir.join("type")).unwrap_or_default();
    if kind.trim() == "65534" || dir.join("tun_flags").exists() {
        return Some("vpn");
    }
    (kind.trim() == "1" && dir.join("device").exists()).then_some("wired")
}

/// Android's own answer, from `MainApplication.rustNetType`; no answer on any failure.
#[cfg(target_os = "android")]
fn net_type(_api_base: &str) -> Option<&'static str> {
    match scrap::android::ffi::call_application_net_type()
        .ok()?
        .as_str()
    {
        "wired" => Some("wired"),
        "wifi" => Some("wifi"),
        "cellular" => Some("cellular"),
        "vpn" => Some("vpn"),
        _ => None,
    }
}

#[cfg(target_os = "ios")]
fn net_type(_api_base: &str) -> Option<&'static str> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    struct Root(PathBuf);

    impl Root {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "client-status-net-{}-{}",
                std::process::id(),
                hbb_common::rand::random::<u64>()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn interface(&self, name: &str, files: &[(&str, &str)], dirs: &[&str]) {
            let dir = self.0.join(name);
            fs::create_dir_all(&dir).unwrap();
            for (file, content) in files {
                fs::write(dir.join(file), content).unwrap();
            }
            for sub in dirs {
                fs::create_dir_all(dir.join(sub)).unwrap();
            }
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn linux_interfaces_are_told_apart_by_sysfs() {
        let root = Root::new();
        // Wi-Fi says type 1 as Ethernet does.
        root.interface("wlan0", &[("type", "1\n")], &["wireless", "device"]);
        root.interface("wlp2s0", &[("type", "1\n")], &["phy80211", "device"]);
        root.interface(
            "wwan0",
            &[
                ("type", "1\n"),
                ("uevent", "INTERFACE=wwan0\nDEVTYPE=wwan\n"),
            ],
            &["device"],
        );
        root.interface("eth0", &[("type", "1\n")], &["device"]);
        root.interface(
            "br0",
            &[("type", "1\n"), ("uevent", "DEVTYPE=bridge\n")],
            &[],
        );
        root.interface("tun0", &[("type", "65534\n")], &[]);
        // A proxy's TUN, named as it likes; a TAP says type 1, as Ethernet does.
        root.interface(
            "Mihomo",
            &[("type", "65534\n"), ("tun_flags", "0x1001\n")],
            &[],
        );
        root.interface("tap0", &[("type", "1\n"), ("tun_flags", "0x1002\n")], &[]);
        root.interface("wg0", &[("type", "65534\n")], &[]);
        for (name, kind) in [
            ("wlan0", Some("wifi")),
            ("wlp2s0", Some("wifi")),
            ("wwan0", Some("cellular")),
            ("eth0", Some("wired")),
            ("br0", None),
            ("tun0", Some("vpn")),
            ("Mihomo", Some("vpn")),
            ("tap0", Some("vpn")),
            ("wg0", Some("vpn")),
            ("missing0", None),
            ("", None),
            ("..", None),
            ("../wlan0", None),
        ] {
            assert_eq!(linux_net_type(&root.0, name), kind, "{name}");
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "ios")))]
    #[test]
    fn tunnels_are_vpn() {
        use default_net::interface::InterfaceType;
        assert_eq!(
            interface_net_type(InterfaceType::Tunnel, "tun1"),
            Some("vpn")
        );
        assert_eq!(
            interface_net_type(InterfaceType::Ethernet, "en0"),
            Some("wired")
        );
        assert_eq!(
            interface_net_type(InterfaceType::Wireless80211, "en1"),
            Some("wifi")
        );
        assert_eq!(interface_net_type(InterfaceType::Ppp, "ppp0"), None);
        // macOS does not type its tunnels.
        assert_eq!(
            interface_net_type(InterfaceType::Unknown, "utun4"),
            cfg!(target_os = "macos").then_some("vpn")
        );
        assert_eq!(interface_net_type(InterfaceType::Unknown, "bridge0"), None);
    }

    #[test]
    fn the_first_cpu_reading_is_only_a_baseline() {
        let mut sampler = Sampler::new();
        assert!(sampler.value().is_none());
        let start = Instant::now();
        // An unparsable API base falls back to the default interface; whatever it is, sampling
        // must not fail.
        assert!(sampler.refresh(start, "", false, false));
        let first = sampler.value().unwrap();
        assert_eq!(first["cpu_pct"], Value::Null);
        assert!(sampler.perm().is_none());
        // Not due yet: nothing is read again.
        assert!(!sampler.refresh(start + Duration::from_secs(1), "", false, false));
        assert_eq!(sampler.value().unwrap(), first);
        // Serving connections from now: `perm` is read at once, and dropped when it stops.
        assert!(sampler.refresh(start + Duration::from_secs(2), "", false, true));
        assert_eq!(sampler.perm().unwrap().as_object().unwrap().len(), 6);
        assert!(!sampler.refresh(start + Duration::from_secs(3), "", false, true));
        assert!(sampler.refresh(start + Duration::from_secs(4), "", false, false));
        assert!(sampler.perm().is_none());
        // The CPU usage is a difference over real time: two readings a moment apart give 0/0.
        std::thread::sleep(Duration::from_millis(300));
        assert!(sampler.refresh(start + SAMPLE_EVERY, "", false, false));
        let second = sampler.value().unwrap();
        if !sampler.system.cpus().is_empty() {
            assert!(second["cpu_pct"].as_u64().map_or(false, |pct| pct <= 100));
        }
        if let Some(total) = second["mem_total_mb"].as_u64() {
            assert!(total > 0);
            assert!(second["mem_pct"].as_u64().map_or(false, |pct| pct <= 100));
        }
    }
}
