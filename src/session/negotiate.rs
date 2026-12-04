//! Capability negotiation: multipath runs only when both sides advertise a compatible version.

/// The highest multipath protocol version this build speaks.
pub const PROTOCOL_VERSION: u32 = 2;
/// The lowest version this build still accepts from a peer.
pub const MIN_PROTOCOL_VERSION: u32 = 1;

/// The first version that measures path quality and picks paths by it. A session bound at 1
/// keeps the phase 1 behaviour exactly.
pub const V2: u32 = 2;

/// The version to put into `LoginRequest.multipath_version` / `Features.multipath_version`;
/// 0 when the feature is switched off locally.
pub fn advertised_version(enabled: bool) -> u32 {
    if enabled {
        PROTOCOL_VERSION
    } else {
        0
    }
}

/// Whether the local option allows multipath: exactly "Y", off by default.
pub fn enabled() -> bool {
    hbb_common::config::Config::get_option(base::config::keys::OPTION_ALLOW_MULTIPATH) == "Y"
}

/// What this side puts into `LoginRequest.multipath_version` / `Features.multipath_version` now.
pub fn local_version() -> u32 {
    advertised_version(enabled())
}

/// The version to put into a `LoginRequest`: multipath runs only for a remote-desktop session
/// (the controlled side takes its messages for that connection type alone).
pub fn login_version(remote_desktop: bool) -> u32 {
    if remote_desktop {
        local_version()
    } else {
        0
    }
}

/// The version both sides run at, or `None` when multipath stays off (either side silent, or the
/// common version is below what we accept).
pub fn negotiate(local: u32, remote: u32) -> Option<u32> {
    if local == 0 || remote == 0 {
        return None;
    }
    let v = local.min(remote);
    (v >= MIN_PROTOCOL_VERSION).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truth_table() {
        // (local, remote, expected)
        let cases = [
            (0, 0, None),
            (0, 1, None),
            (1, 0, None),
            (1, 1, Some(1)),
            (1, 2, Some(1)),
            (2, 1, Some(1)),
            (2, 2, Some(2)),
        ];
        for (l, r, want) in cases {
            assert_eq!(negotiate(l, r), want, "local={l} remote={r}");
        }
    }

    #[test]
    fn advertised() {
        assert_eq!(advertised_version(false), 0);
        assert_eq!(advertised_version(true), PROTOCOL_VERSION);
        // A build with the feature off never negotiates it, whatever the peer says.
        assert_eq!(negotiate(advertised_version(false), PROTOCOL_VERSION), None);
    }
}
