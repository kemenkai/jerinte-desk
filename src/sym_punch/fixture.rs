//! Field data from the office exit (two runs of 10 fresh sockets, each querying the same six STUN
//! servers in order), with the public IP replaced by a TEST-NET address. `None` = no answer.
//! One exit IP; mapped ports follow one counter across sockets, with 64-aligned block jumps.

use super::classify::NatClass;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

pub const EXIT_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10));

pub type Sock = [Option<u16>; 6];

const fn s(a: u16, b: u16, c: u16, d: u16, e: u16, f: u16) -> Sock {
    [Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)]
}
const fn n(b: u16, c: u16, d: u16, e: u16, f: u16) -> Sock {
    [None, Some(b), Some(c), Some(d), Some(e), Some(f)]
}

pub const RUN1: [Sock; 10] = [
    s(7518, 7519, 7520, 7521, 7523, 7524),
    s(7526, 7528, 7529, 7530, 7531, 7532),
    s(7534, 7535, 7536, 7537, 7538, 7540),
    s(7545, 7546, 7548, 7551, 4801, 4803),
    s(4804, 4805, 4806, 4809, 4811, 4812),
    s(4813, 4814, 4815, 4823, 4825, 4828),
    s(4829, 4830, 4831, 4832, 4839, 4840),
    s(4841, 4842, 4843, 4845, 4846, 4847),
    s(4850, 4851, 4852, 4859, 4861, 4862),
    s(6338, 6339, 6340, 6341, 6342, 6344),
];

pub const RUN2: [Sock; 10] = [
    s(4113, 4114, 4115, 4116, 4117, 4118),
    n(4131, 4132, 4133, 4134, 4135),
    s(4137, 4138, 4139, 4140, 4141, 4144),
    s(4145, 4149, 4151, 4152, 4153, 4155),
    n(6276, 6277, 6278, 6279, 6280),
    n(6287, 6288, 6289, 6290, 6291),
    n(6296, 6297, 6298, 6299, 6302),
    s(6304, 6305, 6306, 6307, 6309, 6310),
    s(6311, 6312, 6313, 6318, 6321, 6334),
    s(6335, 7233, 7235, 7236, 7239, 7240),
];

/// Ordered answered samples of one socket, as the classifier takes them.
pub fn addrs(sock: &Sock) -> Vec<SocketAddr> {
    sock.iter()
        .flatten()
        .map(|p| SocketAddr::new(EXIT_IP, *p))
        .collect()
}

/// (run, socket number 1-based, expected class, expected block jumps)
pub const EXPECTED: &[(u8, usize, NatClass, usize)] = &[
    (1, 1, NatClass::EasyInc, 0),
    (1, 2, NatClass::EasyInc, 0),
    (1, 3, NatClass::EasyInc, 0),
    (1, 4, NatClass::EasyInc, 1), // 7551 -> 4801
    (1, 5, NatClass::EasyInc, 0),
    (1, 6, NatClass::EasyInc, 0),
    (1, 7, NatClass::EasyInc, 0),
    (1, 8, NatClass::EasyInc, 0),
    (1, 9, NatClass::EasyInc, 0),
    (1, 10, NatClass::EasyInc, 0),
    (2, 1, NatClass::EasyInc, 0),
    (2, 2, NatClass::EasyInc, 0),
    (2, 3, NatClass::EasyInc, 0),
    (2, 4, NatClass::EasyInc, 0),
    (2, 5, NatClass::EasyInc, 0),
    (2, 6, NatClass::EasyInc, 0),
    (2, 7, NatClass::EasyInc, 0),
    (2, 8, NatClass::EasyInc, 0),
    (2, 9, NatClass::EasyInc, 0),
    (2, 10, NatClass::EasyInc, 1), // 6335 -> 7233
];
