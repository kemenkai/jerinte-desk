//! Symmetric <-> cone UDP hole punching with port prediction.
//!
//! The controller's leg is `leg` (driven by `client.rs`), the target's is `target` (driven by
//! `rendezvous_mediator.rs`); the rest are their building blocks. Some of those have parts the
//! two do not use, hence the blanket `dead_code` allowance.
//!
//! With the option on and no NAT result cached, the first registration waits up to 3 s for STUN
//! (deliberate, so it declares its capability at once); with the option off there is no wait.
#![allow(dead_code)]

pub mod classify;
#[cfg(test)]
mod e2e_tests;
#[cfg(test)]
mod fixture;
pub mod leg;
pub mod packet;
pub mod plan;
pub mod registered;
pub mod s_side;
pub mod stun;
pub mod t_side;
pub mod target;
pub mod wire;

/// An IPv4 address seen as an IPv4-mapped IPv6 one, back to IPv4; any other address as it is.
/// `IpAddr::to_canonical` does this, but is stable only since Rust 1.75 and the Windows 7 build
/// uses an older toolchain.
pub(crate) fn canonical_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or(std::net::IpAddr::V6(v6), std::net::IpAddr::V4),
        v4 => v4,
    }
}

#[cfg(test)]
mod canonical_ip_tests {
    use super::canonical_ip;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn maps_only_ipv4_mapped_addresses() {
        let v4 = Ipv4Addr::new(203, 0, 113, 7);
        assert_eq!(canonical_ip(IpAddr::V6(v4.to_ipv6_mapped())), IpAddr::V4(v4));
        assert_eq!(canonical_ip(IpAddr::V4(v4)), IpAddr::V4(v4));
        let v6: Ipv6Addr = "2001:db8::1".parse().unwrap();
        assert_eq!(canonical_ip(IpAddr::V6(v6)), IpAddr::V6(v6));
        // an IPv4-compatible (not mapped) address stays IPv6, as with `to_canonical`
        let compat = v4.to_ipv6_compatible();
        assert_eq!(canonical_ip(IpAddr::V6(compat)), IpAddr::V6(compat));
    }
}
