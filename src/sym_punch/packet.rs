//! The 16-byte datagrams of the symmetric punch.
//!
//! Layout (little endian): `magic[4] | version u8 | round u8 | port u16 | tid u64`.
//! The magics differ from the plain punch's `RDP?` / `RDP!` (src/common.rs), so a datagram of one
//! protocol can never be mistaken for the other. `port` is 0 except in an ACK, where it carries
//! the source port the acknowledger observed the PROBE come from (the sender's mapped port `X`).

pub const PACKET_LEN: usize = 16;
pub const VERSION: u8 = 1;

const MAGIC_PROBE: [u8; 4] = *b"RSP?";
const MAGIC_SPRAY: [u8; 4] = *b"RSS*";
const MAGIC_ACK: [u8; 4] = *b"RSA!";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Packet {
    /// Symmetric side to the cone side's mapped address: opens the symmetric side's mapping.
    Probe { round: u8, tid: u64 },
    /// Cone side to a predicted port of the symmetric side.
    Spray { round: u8, tid: u64 },
    /// Reply to a PROBE or SPRAY; `port` is the port the request was seen coming from.
    Ack { round: u8, tid: u64, port: u16 },
}

impl Packet {
    pub fn tid(&self) -> u64 {
        match *self {
            Packet::Probe { tid, .. } | Packet::Spray { tid, .. } | Packet::Ack { tid, .. } => tid,
        }
    }

    pub fn encode(&self) -> [u8; PACKET_LEN] {
        let (magic, round, tid, port) = match *self {
            Packet::Probe { round, tid } => (MAGIC_PROBE, round, tid, 0),
            Packet::Spray { round, tid } => (MAGIC_SPRAY, round, tid, 0),
            Packet::Ack { round, tid, port } => (MAGIC_ACK, round, tid, port),
        };
        let mut b = [0u8; PACKET_LEN];
        b[..4].copy_from_slice(&magic);
        b[4] = VERSION;
        b[5] = round;
        b[6..8].copy_from_slice(&port.to_le_bytes());
        b[8..].copy_from_slice(&tid.to_le_bytes());
        b
    }

    /// `None` for anything that is not exactly one well-formed packet of this version.
    pub fn decode(b: &[u8]) -> Option<Packet> {
        if b.len() != PACKET_LEN || b[4] != VERSION {
            return None;
        }
        let round = b[5];
        let port = u16::from_le_bytes([b[6], b[7]]);
        let tid = u64::from_le_bytes(b[8..].try_into().ok()?);
        let magic: [u8; 4] = b[..4].try_into().ok()?;
        match magic {
            MAGIC_PROBE if port == 0 => Some(Packet::Probe { round, tid }),
            MAGIC_SPRAY if port == 0 => Some(Packet::Spray { round, tid }),
            MAGIC_ACK => Some(Packet::Ack { round, tid, port }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples() -> [Packet; 3] {
        [
            Packet::Probe { round: 1, tid: 0x0123_4567_89ab_cdef },
            Packet::Spray { round: 3, tid: u64::MAX },
            Packet::Ack { round: 2, tid: 7, port: 54321 },
        ]
    }

    #[test]
    fn roundtrip() {
        for p in samples() {
            let b = p.encode();
            assert_eq!(b.len(), PACKET_LEN);
            assert_eq!(Packet::decode(&b), Some(p));
        }
    }

    #[test]
    fn fixed_layout() {
        let b = Packet::Ack { round: 2, tid: 0x0102, port: 0x0a0b }.encode();
        assert_eq!(&b[..4], b"RSA!");
        assert_eq!(&b[4..8], &[1, 2, 0x0b, 0x0a]);
        assert_eq!(&b[8..], &[2, 1, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn rejects_truncated_and_oversized() {
        for p in samples() {
            let b = p.encode();
            for n in 0..PACKET_LEN {
                assert_eq!(Packet::decode(&b[..n]), None, "len {n}");
            }
            let mut long = b.to_vec();
            long.push(0);
            assert_eq!(Packet::decode(&long), None);
        }
    }

    #[test]
    fn rejects_wrong_magic_and_version() {
        let mut b = samples()[0].encode();
        b[0] ^= 0xff;
        assert_eq!(Packet::decode(&b), None);
        let mut b = samples()[0].encode();
        b[4] = VERSION + 1;
        assert_eq!(Packet::decode(&b), None);
        // plain punch packets are never taken for ours, whatever their padding
        let mut b = [0u8; PACKET_LEN];
        b[..4].copy_from_slice(b"RDP?");
        assert_eq!(Packet::decode(&b), None);
        b[..4].copy_from_slice(b"RDP!");
        assert_eq!(Packet::decode(&b), None);
    }

    #[test]
    fn probe_and_spray_carry_no_port() {
        let mut b = Packet::Probe { round: 1, tid: 1 }.encode();
        b[6] = 1;
        assert_eq!(Packet::decode(&b), None);
        let mut b = Packet::Spray { round: 1, tid: 1 }.encode();
        b[7] = 1;
        assert_eq!(Packet::decode(&b), None);
    }
}
