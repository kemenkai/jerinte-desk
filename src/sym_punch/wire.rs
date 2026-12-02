//! The signalling of the symmetric punch, byte for byte what hbbs parses and rebuilds
//! (rustdesk-server `src/sym_punch.rs`, version 1, all integers big endian):
//!
//! * `RegisterPk` 1005, varint: capability bits (bit0 can be the cone end T, bit1 the symmetric
//!   end S).
//! * `PunchHoleRequest` 1006, 16 or 18 bytes: `ver class W n ip[4] tid[8] (port[2])`.
//! * `PunchHole` 1006, 12 or 14 bytes: `ver class W n tid[8] (port[2])`.
//! * `PunchHoleSent` / `PunchHoleResponse` 1006, 8 bytes: `ver class ip[4] port[2]`.
//! * Hints ride `IceCandidate { session_key: "sym", candidate: "sym1 <tid hex> <round> <port> <window>" }`.
//!
//! `class` is 1 cone, 2 easy symmetric (increasing ports), 3 easy symmetric (decreasing).

use super::classify::NatClass;
use hbb_common::{
    protobuf::{Message, UnknownValueRef},
    rand::RngCore,
    rendezvous_proto::{PunchHole, PunchHoleRequest, PunchHoleResponse, PunchHoleSent, RegisterPk},
};
use std::net::Ipv4Addr;

use crate::{PUNCH_SYM, REGISTER_PK_SYM_CAP};

pub const VERSION: u8 = 1;
/// The `PunchHole` field's version of a server that keeps connections open as `SymHole::version`
/// says. Requests and answers stay at `VERSION`.
pub const HOLE_VERSION_KEEP_OPEN: u8 = 2;
pub const CLASS_CONE: u8 = 1;
pub const CLASS_EASY_INC: u8 = 2;
pub const CLASS_EASY_DEC: u8 = 3;
/// `RegisterPk` 1005 bits.
pub const CAP_CONE: u8 = 1;
pub const CAP_SYM: u8 = 2;
/// What hbbs clamps the prediction window and the sockets per round to.
pub const MAX_WINDOW: u8 = 40;
pub const MAX_SOCKETS: u8 = 3;
pub const MAX_HINT_LEN: usize = 64;
pub const MAX_HINT_ROUND: u8 = 4;
pub const HINT_SESSION_KEY: &str = "sym";

pub type Tid = [u8; 8];

pub fn new_tid() -> Tid {
    let mut t = [0u8; 8];
    hbb_common::rand::thread_rng().fill_bytes(&mut t);
    t
}

/// The wire class of a local classification; only the punchable ones have one.
pub fn class_to_wire(c: NatClass) -> Option<u8> {
    match c {
        NatClass::Cone => Some(CLASS_CONE),
        NatClass::EasyInc => Some(CLASS_EASY_INC),
        NatClass::EasyDec => Some(CLASS_EASY_DEC),
        _ => None,
    }
}

pub fn class_from_wire(b: u8) -> Option<NatClass> {
    match b {
        CLASS_CONE => Some(NatClass::Cone),
        CLASS_EASY_INC => Some(NatClass::EasyInc),
        CLASS_EASY_DEC => Some(NatClass::EasyDec),
        _ => None,
    }
}

/// The role a device with this classification can take: a cone one is the cone end, an easy
/// symmetric one the symmetric end, anything else none.
pub fn cap_for_class(c: NatClass) -> u8 {
    match c {
        NatClass::Cone => CAP_CONE,
        NatClass::EasyInc | NatClass::EasyDec => CAP_SYM,
        _ => 0,
    }
}

/// The capability the other end must have declared for a request of this wire class: a cone
/// requester needs a symmetric target to probe it, a symmetric one a cone target to spray at it.
pub fn peer_cap_needed(class: u8) -> u8 {
    if class == CLASS_CONE {
        CAP_SYM
    } else {
        CAP_CONE
    }
}

fn valid_class(c: u8) -> bool {
    (CLASS_CONE..=CLASS_EASY_DEC).contains(&c)
}

fn bytes_of<'a>(v: Option<UnknownValueRef<'a>>) -> Option<&'a [u8]> {
    match v {
        Some(UnknownValueRef::LengthDelimited(b)) => Some(b),
        _ => None,
    }
}

/// A controller's 1006 in its `PunchHoleRequest`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymRequest {
    pub class: u8,
    pub window: u8,
    pub sockets: u8,
    /// The exit IP its STUN answers gave.
    pub ip: Ipv4Addr,
    pub tid: Tid,
    /// A cone controller's own mapped port, for a symmetric target that probes it.
    pub port: Option<u16>,
}

impl SymRequest {
    /// `window` and `sockets` are clamped the way hbbs clamps them, so the request says what
    /// will be kept; `None` when `class` has no wire form or `port` is 0.
    pub fn new(
        class: NatClass,
        window: u8,
        sockets: u8,
        ip: Ipv4Addr,
        tid: Tid,
        port: Option<u16>,
    ) -> Option<Self> {
        if port == Some(0) {
            return None;
        }
        Some(Self {
            class: class_to_wire(class)?,
            window: window.clamp(1, MAX_WINDOW),
            sockets: sockets.clamp(1, MAX_SOCKETS),
            ip,
            tid,
            port,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut v = vec![VERSION, self.class, self.window, self.sockets];
        v.extend_from_slice(&self.ip.octets());
        v.extend_from_slice(&self.tid);
        if let Some(p) = self.port {
            v.extend_from_slice(&p.to_be_bytes());
        }
        v
    }

    /// As hbbs reads it: anything but exactly the specified form is `None`, sizes are clamped.
    pub fn parse(b: &[u8]) -> Option<Self> {
        if (b.len() != 16 && b.len() != 18) || b[0] != VERSION || !valid_class(b[1]) {
            return None;
        }
        let port = if b.len() == 18 {
            match u16::from_be_bytes([b[16], b[17]]) {
                0 => return None,
                p => Some(p),
            }
        } else {
            None
        };
        Some(Self {
            class: b[1],
            window: b[2].clamp(1, MAX_WINDOW),
            sockets: b[3].clamp(1, MAX_SOCKETS),
            ip: Ipv4Addr::new(b[4], b[5], b[6], b[7]),
            tid: b[8..16].try_into().ok()?,
            port,
        })
    }

    pub fn mark(&self, req: &mut PunchHoleRequest) {
        req.mut_unknown_fields()
            .add_length_delimited(PUNCH_SYM, self.encode());
    }
}

/// What the target is given in `PunchHole` 1006: the validated request without the declared IP
/// (the address hbbs observed is in `socket_addr`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymHole {
    /// The field's version: 1, or 2 from a server that keeps a connection open after a
    /// `PunchHoleSent` that holds a registration or carries a valid symmetric answer (so the
    /// answer may leave on the registration stream, and the S role's hints follow an answer on
    /// the same connection).
    pub version: u8,
    pub class: u8,
    pub window: u8,
    pub sockets: u8,
    pub tid: Tid,
    pub port: Option<u16>,
}

impl SymHole {
    /// Strict: hbbs only ever sends clamped values, so anything outside them is not its.
    pub fn parse(b: &[u8]) -> Option<Self> {
        if (b.len() != 12 && b.len() != 14) || !(VERSION..=HOLE_VERSION_KEEP_OPEN).contains(&b[0]) || !valid_class(b[1]) {
            return None;
        }
        if !(1..=MAX_WINDOW).contains(&b[2]) || !(1..=MAX_SOCKETS).contains(&b[3]) {
            return None;
        }
        let port = if b.len() == 14 {
            match u16::from_be_bytes([b[12], b[13]]) {
                0 => return None,
                p => Some(p),
            }
        } else {
            None
        };
        Some(Self {
            version: b[0],
            class: b[1],
            window: b[2],
            sockets: b[3],
            tid: b[4..12].try_into().ok()?,
            port,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut v = vec![self.version, self.class, self.window, self.sockets];
        v.extend_from_slice(&self.tid);
        if let Some(p) = self.port {
            v.extend_from_slice(&p.to_be_bytes());
        }
        v
    }

    pub fn from_punch_hole(ph: &PunchHole) -> Option<Self> {
        Self::parse(bytes_of(ph.unknown_fields().get(PUNCH_SYM))?)
    }

    /// Whether the field is there at all, valid or not: an old controller's request never has it.
    pub fn present(ph: &PunchHole) -> bool {
        ph.unknown_fields().get(PUNCH_SYM).is_some()
    }

    /// The capability this end must have to answer.
    pub fn my_cap_needed(&self) -> u8 {
        if self.class == CLASS_CONE {
            CAP_SYM
        } else {
            CAP_CONE
        }
    }
}

/// A target's 1006 in `PunchHoleSent`, and (with the IP hbbs observed) in `PunchHoleResponse`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymAnswer {
    pub class: u8,
    pub ip: Ipv4Addr,
    pub port: u16,
}

impl SymAnswer {
    pub fn new(class: NatClass, ip: Ipv4Addr, port: u16) -> Option<Self> {
        (port != 0).then_some(())?;
        Some(Self {
            class: class_to_wire(class)?,
            ip,
            port,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut v = vec![VERSION, self.class];
        v.extend_from_slice(&self.ip.octets());
        v.extend_from_slice(&self.port.to_be_bytes());
        v
    }

    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() != 8 || b[0] != VERSION || !valid_class(b[1]) {
            return None;
        }
        let port = u16::from_be_bytes([b[6], b[7]]);
        (port != 0).then(|| Self {
            class: b[1],
            ip: Ipv4Addr::new(b[2], b[3], b[4], b[5]),
            port,
        })
    }

    pub fn mark(&self, sent: &mut PunchHoleSent) {
        sent.mut_unknown_fields()
            .add_length_delimited(PUNCH_SYM, self.encode());
    }

    pub fn from_response(r: &PunchHoleResponse) -> Option<Self> {
        Self::parse(bytes_of(r.unknown_fields().get(PUNCH_SYM))?)
    }

    pub fn from_sent(s: &PunchHoleSent) -> Option<Self> {
        Self::parse(bytes_of(s.unknown_fields().get(PUNCH_SYM))?)
    }

    /// Whether the response carries the field at all: an old target's never does.
    pub fn present_in_response(r: &PunchHoleResponse) -> bool {
        r.unknown_fields().get(PUNCH_SYM).is_some()
    }
}

/// Declares `cap` on a registration; nothing is written for 0, so a device that cannot take
/// part registers exactly as before (and one without the field takes it back on the server).
pub fn declare_cap(rk: &mut RegisterPk, cap: u8) {
    if cap & (CAP_CONE | CAP_SYM) != 0 {
        rk.mut_unknown_fields()
            .add_varint(REGISTER_PK_SYM_CAP, u64::from(cap & (CAP_CONE | CAP_SYM)));
    }
}

/// A hint: `sym1 <tid> <round> <port> <window>`, in exactly this spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hint {
    pub tid: Tid,
    pub round: u8,
    pub port: u16,
    /// The prediction window the sender wants sprayed, 1..=MAX_WINDOW.
    pub window: u8,
}

impl Hint {
    pub fn parse(s: &str) -> Option<Self> {
        if s.len() > MAX_HINT_LEN {
            return None;
        }
        let mut it = s.split(' ');
        let (magic, tid, round, port, window) =
            (it.next()?, it.next()?, it.next()?, it.next()?, it.next()?);
        if magic != "sym1" || it.next().is_some() || tid.len() != 16 {
            return None;
        }
        let mut t = [0u8; 8];
        for (i, b) in t.iter_mut().enumerate() {
            *b = u8::from_str_radix(tid.get(2 * i..2 * i + 2)?, 16).ok()?;
        }
        let hint = Self {
            tid: t,
            round: round.parse().ok()?,
            port: port.parse().ok()?,
            window: window.parse().ok()?,
        };
        // Canonical only: no sign, no leading zero, no upper case.
        (hint.to_candidate() == s
            && (1..=MAX_HINT_ROUND).contains(&hint.round)
            && hint.port != 0
            && (1..=MAX_WINDOW).contains(&hint.window))
        .then_some(hint)
    }

    pub fn to_candidate(&self) -> String {
        let tid: String = self.tid.iter().map(|b| format!("{b:02x}")).collect();
        format!("sym1 {tid} {} {} {}", self.round, self.port, self.window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The vectors of hbbs's own tests.
    fn req_bytes() -> Vec<u8> {
        let mut v = vec![1, 2, 16, 3, 203, 0, 113, 7];
        v.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        v
    }

    #[test]
    fn request_encodes_to_what_hbbs_parses() {
        let r = SymRequest::new(
            NatClass::EasyInc,
            16,
            3,
            Ipv4Addr::new(203, 0, 113, 7),
            [1, 2, 3, 4, 5, 6, 7, 8],
            None,
        )
        .unwrap();
        assert_eq!(r.encode(), req_bytes());
        assert_eq!(SymRequest::parse(&req_bytes()), Some(r.clone()));
        let with_port = SymRequest { port: Some(0x1234), ..r };
        let mut b = req_bytes();
        b.extend_from_slice(&[0x12, 0x34]);
        assert_eq!(with_port.encode(), b);
        assert_eq!(SymRequest::parse(&b), Some(with_port));
    }

    #[test]
    fn request_is_clamped_and_never_repaired() {
        let ip = Ipv4Addr::new(203, 0, 113, 7);
        let big = SymRequest::new(NatClass::EasyDec, 255, 200, ip, [0; 8], None).unwrap();
        assert_eq!((big.class, big.window, big.sockets), (3, MAX_WINDOW, MAX_SOCKETS));
        let small = SymRequest::new(NatClass::Cone, 0, 0, ip, [0; 8], None).unwrap();
        assert_eq!((small.window, small.sockets), (1, 1));
        for c in [NatClass::Unknown, NatClass::Hard, NatClass::CgnatShared] {
            assert!(SymRequest::new(c, 16, 3, ip, [0; 8], None).is_none());
        }
        assert!(SymRequest::new(NatClass::Cone, 16, 3, ip, [0; 8], Some(0)).is_none());
        for len in [0, 8, 15, 17, 19, 32] {
            let mut b = req_bytes();
            b.resize(len, 0);
            assert!(SymRequest::parse(&b).is_none(), "len {len}");
        }
        for (i, v) in [(0, 0), (0, 2), (1, 0), (1, 4)] {
            let mut b = req_bytes();
            b[i] = v;
            assert!(SymRequest::parse(&b).is_none(), "byte {i}={v}");
        }
        let mut b = req_bytes();
        b.extend_from_slice(&[0, 0]);
        assert!(SymRequest::parse(&b).is_none(), "port 0");
    }

    #[test]
    fn punch_hole_field_is_what_hbbs_rebuilds() {
        let b = [1, 2, 16, 3, 1, 2, 3, 4, 5, 6, 7, 8];
        let h = SymHole::parse(&b).unwrap();
        assert_eq!(
            h,
            SymHole { version: 1, class: 2, window: 16, sockets: 3, tid: [1, 2, 3, 4, 5, 6, 7, 8], port: None }
        );
        assert_eq!(h.encode(), b);
        assert_eq!(h.my_cap_needed(), CAP_CONE);
        let mut b14 = b.to_vec();
        b14.extend_from_slice(&[0x12, 0x34]);
        let h = SymHole::parse(&b14).unwrap();
        assert_eq!(h.port, Some(0x1234));
        assert_eq!(h.encode(), b14);
        // hbbs derives it from the request: same bytes
        let req = SymRequest::parse(&{
            let mut v = req_bytes();
            v.extend_from_slice(&[0x12, 0x34]);
            v
        })
        .unwrap();
        assert_eq!(
            SymHole { version: 1, class: req.class, window: req.window, sockets: req.sockets, tid: req.tid, port: req.port }
                .encode(),
            b14
        );
        let cone = SymHole::parse(&[1, 1, 16, 3, 1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        assert_eq!(cone.my_cap_needed(), CAP_SYM);
    }

    #[test]
    fn punch_hole_field_version_is_recorded() {
        let mut b = vec![1, 2, 16, 3, 1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(SymHole::parse(&b).unwrap().version, 1);
        b[0] = 2;
        let h = SymHole::parse(&b).unwrap();
        assert_eq!(h.version, HOLE_VERSION_KEEP_OPEN);
        assert_eq!(h.encode(), b, "re-encoded as it came");
    }

    #[test]
    fn punch_hole_field_rejects_everything_else() {
        let ok = vec![1, 2, 16, 3, 1, 2, 3, 4, 5, 6, 7, 8];
        for len in [0, 11, 13, 15, 16] {
            let mut b = ok.clone();
            b.resize(len, 0);
            assert!(SymHole::parse(&b).is_none(), "len {len}");
        }
        for (i, v) in [(0, 0), (0, 3), (1, 0), (1, 4), (2, 0), (2, 41), (3, 0), (3, 4)] {
            let mut b = ok.clone();
            b[i] = v;
            assert!(SymHole::parse(&b).is_none(), "byte {i}={v}");
        }
        let mut b = ok;
        b.extend_from_slice(&[0, 0]);
        assert!(SymHole::parse(&b).is_none(), "port 0");
    }

    #[test]
    fn answer_round_trips_and_matches_hbbs() {
        let a = SymAnswer::parse(&[1, 1, 198, 51, 100, 9, 0x1f, 0x90]).unwrap();
        assert_eq!((a.class, a.ip, a.port), (1, Ipv4Addr::new(198, 51, 100, 9), 8080));
        assert_eq!(a.encode(), vec![1, 1, 198, 51, 100, 9, 0x1f, 0x90]);
        assert_eq!(
            SymAnswer::new(NatClass::Cone, Ipv4Addr::new(198, 51, 100, 9), 8080),
            Some(a)
        );
        for b in [
            vec![1, 1, 1, 2, 3, 4, 0, 0],
            vec![2, 1, 1, 2, 3, 4, 0, 1],
            vec![1, 0, 1, 2, 3, 4, 0, 1],
            vec![1, 1, 1, 2, 3, 4, 0],
            vec![1, 1, 1, 2, 3, 4, 0, 1, 0],
        ] {
            assert!(SymAnswer::parse(&b).is_none(), "{b:?}");
        }
        assert!(SymAnswer::new(NatClass::Cone, Ipv4Addr::LOCALHOST, 0).is_none());
        assert!(SymAnswer::new(NatClass::Hard, Ipv4Addr::LOCALHOST, 1).is_none());
    }

    #[test]
    fn fields_ride_the_private_numbers() {
        assert_eq!((REGISTER_PK_SYM_CAP, PUNCH_SYM), (1005, 1006));
        let mut rk = RegisterPk::default();
        declare_cap(&mut rk, 0);
        assert!(rk.unknown_fields().get(1005).is_none());
        declare_cap(&mut rk, 0xff);
        assert!(matches!(rk.unknown_fields().get(1005), Some(UnknownValueRef::Varint(3))));

        let req = SymRequest::parse(&req_bytes()).unwrap();
        let mut pr = PunchHoleRequest::default();
        req.mark(&mut pr);
        assert_eq!(bytes_of(pr.unknown_fields().get(1006)), Some(&req_bytes()[..]));

        let ans = SymAnswer::new(NatClass::Cone, Ipv4Addr::new(198, 51, 100, 9), 4000).unwrap();
        let mut sent = PunchHoleSent::default();
        ans.mark(&mut sent);
        assert_eq!(SymAnswer::from_sent(&sent), Some(ans.clone()));
        let mut resp = PunchHoleResponse::default();
        assert!(!SymAnswer::present_in_response(&resp));
        assert!(SymAnswer::from_response(&resp).is_none());
        resp.mut_unknown_fields().add_length_delimited(PUNCH_SYM, ans.encode());
        assert_eq!(SymAnswer::from_response(&resp), Some(ans));

        let mut ph = PunchHole::default();
        assert!(!SymHole::present(&ph));
        ph.mut_unknown_fields().add_varint(PUNCH_SYM, 1);
        assert!(SymHole::present(&ph) && SymHole::from_punch_hole(&ph).is_none());
    }

    #[test]
    fn hints_are_canonical_or_nothing() {
        let h = Hint::parse("sym1 0102030405060708 2 40000 32").unwrap();
        assert_eq!(h.tid, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!((h.round, h.port, h.window), (2, 40000, 32));
        assert_eq!(h.to_candidate(), "sym1 0102030405060708 2 40000 32");
        assert_eq!(Hint::parse("sym1 0102030405060708 1 1 1").unwrap().window, 1);
        assert_eq!(Hint::parse("sym1 0102030405060708 4 65535 40").unwrap().window, 40);
        for bad in [
            "",
            "sym2 0102030405060708 2 40000 32",
            "sym1 0102030405060708 0 40000 32",
            "sym1 0102030405060708 5 40000 32",
            "sym1 0102030405060708 2 0 32",
            "sym1 0102030405060708 2 65536 32",
            "sym1 0102030405060708 2 040000 32",
            "sym1 0102030405060708 +2 40000 32",
            "sym1 010203040506070 2 40000 32",
            "sym1 01020304050607080 2 40000 32",
            "sym1 010203040506070G 2 40000 32",
            "sym1 010203040506070A 2 40000 32",
            "sym1 0102030405060708 2 40000 32 ",
            "sym1 0102030405060708 2 40000 32 x",
            "sym1  0102030405060708 2 40000 32",
            "sym1 0102030405060708 2",
            "sym1 0102030405060708 2 40000",
            "sym1 0102030405060708 2 40000 0",
            "sym1 0102030405060708 2 40000 41",
            "sym1 0102030405060708 2 40000 032",
            "sym1 0102030405060708 2 40000 +32",
            "sym1 0102030405060708 2 40000 256",
            &format!("sym1 0102030405060708 2 {} 32", "9".repeat(60)),
        ] {
            assert!(Hint::parse(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn classes_and_capabilities() {
        use NatClass::*;
        for (c, wire, cap) in [
            (Cone, Some(1), CAP_CONE),
            (EasyInc, Some(2), CAP_SYM),
            (EasyDec, Some(3), CAP_SYM),
            (Hard, None, 0),
            (Unknown, None, 0),
            (CgnatShared, None, 0),
        ] {
            assert_eq!(class_to_wire(c), wire, "{c:?}");
            assert_eq!(cap_for_class(c), cap, "{c:?}");
            assert_eq!(wire.and_then(class_from_wire), wire.map(|_| c));
        }
        assert_eq!(peer_cap_needed(CLASS_CONE), CAP_SYM);
        assert_eq!(peer_cap_needed(CLASS_EASY_INC), CAP_CONE);
    }
}
