//! Builders and readers for the multipath protobuf messages (`Message.multipath`, tag 100).

use base::message_proto::*;
use hbb_common::{bytes::Bytes, protobuf::EnumOrUnknown};

use super::{
    auth::{
        AttachError, AttachHello, Challenge, SessionId, SessionSecret, CHALLENGE_LEN, NONCE_LEN,
        PROOF_LEN,
    },
    path::{Direction, PathId},
};

fn wrap(f: impl FnOnce(&mut MultipathMessage)) -> Message {
    let mut mp = MultipathMessage::new();
    f(&mut mp);
    let mut msg = Message::new();
    msg.set_multipath(mp);
    msg
}

fn bytes(b: &[u8]) -> Bytes {
    Bytes::from(b.to_vec())
}

/// The multipath payload of a message, if it is one.
pub fn multipath(msg: &Message) -> Option<&MultipathMessage> {
    match &msg.union {
        Some(message::Union::Multipath(m)) => Some(m),
        _ => None,
    }
}

pub fn bind(id: &SessionId, secret: &SessionSecret, version: u32) -> Message {
    wrap(|m| {
        let mut b = MpBind::new();
        b.session_id = bytes(&id.0);
        b.secret = bytes(secret.as_bytes());
        b.version = version;
        m.set_bind(b);
    })
}

pub fn bind_ack(id: &SessionId, accepted: bool, max_paths: u32) -> Message {
    wrap(|m| {
        let mut b = MpBindAck::new();
        b.session_id = bytes(&id.0);
        b.accepted = accepted;
        b.max_paths = max_paths;
        m.set_bind_ack(b);
    })
}

pub fn attach_init(id: &SessionId, version: u32) -> Message {
    wrap(|m| {
        let mut b = MpAttachInit::new();
        b.session_id = bytes(&id.0);
        b.version = version;
        m.set_attach_init(b);
    })
}

pub fn attach_challenge(c: &Challenge) -> Message {
    wrap(|m| {
        let mut b = MpAttachChallenge::new();
        b.challenge = bytes(&c.bytes);
        b.ttl_ms = c.ttl.as_millis().min(u32::MAX as u128) as u32;
        m.set_attach_challenge(b);
    })
}

pub fn attach_hello(h: &AttachHello) -> Message {
    wrap(|m| {
        let mut b = MpAttachHello::new();
        b.session_id = bytes(&h.session_id.0);
        b.client_id = h.client_id.clone();
        b.path_kind = h.path_kind.to_proto();
        b.nonce = bytes(&h.nonce);
        b.proof = bytes(&h.proof);
        b.version = h.version;
        b.challenge = bytes(&h.challenge);
        m.set_attach_hello(b);
    })
}

/// `None` when a field has the wrong size or the path kind is unknown.
pub fn decode_hello(h: &MpAttachHello) -> Option<AttachHello> {
    Some(AttachHello {
        session_id: SessionId::from_slice(&h.session_id)?,
        client_id: h.client_id.clone(),
        path_kind: super::path::PathKind::from_proto(h.path_kind)?,
        nonce: <[u8; NONCE_LEN]>::try_from(&h.nonce[..]).ok()?,
        proof: <[u8; PROOF_LEN]>::try_from(&h.proof[..]).ok()?,
        version: h.version,
        challenge: <[u8; CHALLENGE_LEN]>::try_from(&h.challenge[..]).ok()?,
    })
}

pub fn attach_accepted(path: PathId) -> Message {
    wrap(|m| {
        let mut b = MpAttachAck::new();
        b.accepted = true;
        b.path_id = path.0;
        m.set_attach_ack(b);
    })
}

pub fn attach_refused(e: AttachError) -> Message {
    wrap(|m| {
        let mut b = MpAttachAck::new();
        b.accepted = false;
        b.reason = EnumOrUnknown::new(refusal(e));
        m.set_attach_ack(b);
    })
}

/// How an internal error is told to the peer; it learns no more than the category.
pub fn refusal(e: AttachError) -> MpRefusal {
    match e {
        AttachError::UnsupportedVersion => MpRefusal::MpRefusalUnsupported,
        AttachError::SessionMismatch => MpRefusal::MpRefusalUnknownSession,
        AttachError::ClientMismatch | AttachError::UnknownChallenge | AttachError::BadProof => {
            MpRefusal::MpRefusalBadProof
        }
        AttachError::ChallengeExpired => MpRefusal::MpRefusalExpired,
        AttachError::NonceReplayed => MpRefusal::MpRefusalReplay,
        AttachError::TooManyOutstanding | AttachError::PathLimit => MpRefusal::MpRefusalLimit,
        AttachError::RateLimited | AttachError::Locked => MpRefusal::MpRefusalRateLimited,
    }
}

pub fn switch_marker(dir: Direction, epoch: u64, from: PathId, to: PathId) -> Message {
    wrap(|m| {
        let mut b = MpSwitchMarker::new();
        b.direction = dir.to_proto();
        b.epoch = epoch;
        b.from_path = from.0;
        b.to_path = to.0;
        m.set_switch_marker(b);
    })
}

/// Cancels the switch of `epoch` whose marker is already on `from`: written on `from` behind it.
pub fn switch_abort(dir: Direction, epoch: u64, from: PathId, to: PathId) -> Message {
    wrap(|m| {
        let mut b = MpSwitchMarker::new();
        b.direction = dir.to_proto();
        b.epoch = epoch;
        b.from_path = from.0;
        b.to_path = to.0;
        b.abort = true;
        m.set_switch_marker(b);
    })
}

pub fn switch_marker_ack(dir: Direction, epoch: u64) -> Message {
    wrap(|m| {
        let mut b = MpSwitchMarkerAck::new();
        b.direction = dir.to_proto();
        b.epoch = epoch;
        m.set_switch_marker_ack(b);
    })
}

pub fn path_ping(path: PathId, seq: u64, sent_at_ms: u64) -> Message {
    wrap(|m| {
        let mut b = MpPathPing::new();
        b.path_id = path.0;
        b.seq = seq;
        b.sent_at_ms = sent_at_ms;
        m.set_path_ping(b);
    })
}

/// The pong for a ping: echoes everything unchanged.
pub fn path_pong(ping: &MpPathPing) -> Message {
    wrap(|m| {
        let mut b = MpPathPong::new();
        b.path_id = ping.path_id;
        b.seq = ping.seq;
        b.sent_at_ms = ping.sent_at_ms;
        m.set_path_pong(b);
    })
}

/// v2: asks the peer to move its sending direction to `target` (and, when `retire` is not 0, to
/// close that path and fall back to `target`). Written on `target`.
pub fn path_select(selection_id: u64, target: PathId, retire: Option<PathId>) -> Message {
    wrap(|m| {
        let mut b = MpPathSelect::new();
        b.selection_id = selection_id;
        b.target_path = target.0;
        b.retire_path = retire.map_or(0, |p| p.0);
        m.set_path_select(b);
    })
}

pub fn path_event(path: PathId, kind: mp_path_event::Kind, reason: &str) -> Message {
    wrap(|m| {
        let mut b = MpPathEvent::new();
        b.path_id = path.0;
        b.kind = EnumOrUnknown::new(kind);
        b.reason = reason.to_owned();
        m.set_path_event(b);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        auth::{make_hello, AttachLimits, AttachVerifier},
        path::PathKind,
    };
    use hbb_common::protobuf::Message as _;
    use std::time::Instant;

    fn round_trip(m: &Message) -> Message {
        Message::parse_from_bytes(&m.write_to_bytes().unwrap()).unwrap()
    }

    #[test]
    fn bind_round_trip() {
        let id = SessionId::random();
        let secret = SessionSecret::random();
        let back = round_trip(&bind(&id, &secret, 1));
        let b = multipath(&back).unwrap().bind();
        assert_eq!(SessionId::from_slice(&b.session_id), Some(id));
        assert_eq!(&b.secret[..], &secret.as_bytes()[..]);
        assert_eq!(b.version, 1);
        let ack = round_trip(&bind_ack(&id, true, 4));
        assert!(multipath(&ack).unwrap().bind_ack().accepted);
    }

    #[test]
    fn attach_flow_round_trip_verifies() {
        let id = SessionId::random();
        let key = SessionSecret::random().proof_key();
        let mut v = AttachVerifier::new(id, "c".into(), key.clone(), 1, AttachLimits::default());
        let now = Instant::now();

        let init = round_trip(&attach_init(&id, 1));
        assert_eq!(multipath(&init).unwrap().attach_init().version, 1);

        let ch = v.issue_challenge(now).unwrap();
        let ch_msg = round_trip(&attach_challenge(&ch));
        let got = &multipath(&ch_msg).unwrap().attach_challenge().challenge;
        let mut bytes32 = [0u8; CHALLENGE_LEN];
        bytes32.copy_from_slice(got);

        let hello = make_hello(&key, bytes32, id, "c", PathKind::WebRtc, 1);
        let wire = round_trip(&attach_hello(&hello));
        let decoded = decode_hello(multipath(&wire).unwrap().attach_hello()).unwrap();
        assert_eq!(decoded, hello);
        assert_eq!(v.verify(now, &decoded), Ok(()));
    }

    #[test]
    fn hello_with_bad_sizes_is_rejected() {
        let id = SessionId::random();
        let key = SessionSecret::random().proof_key();
        let hello = make_hello(&key, [1; CHALLENGE_LEN], id, "c", PathKind::Tcp, 1);
        let wire = attach_hello(&hello);
        let mut h = multipath(&wire).unwrap().attach_hello().clone();
        h.proof = bytes(&[0; 5]);
        assert!(decode_hello(&h).is_none());
        let mut h = multipath(&wire).unwrap().attach_hello().clone();
        h.path_kind = EnumOrUnknown::new(MpPathKind::MpPathUnknown);
        assert!(decode_hello(&h).is_none());
    }

    #[test]
    fn ack_marker_ping_event_round_trip() {
        let m = round_trip(&attach_accepted(PathId(7)));
        let a = multipath(&m).unwrap().attach_ack();
        assert!(a.accepted && a.path_id == 7);

        let m = round_trip(&attach_refused(AttachError::NonceReplayed));
        let a = multipath(&m).unwrap().attach_ack();
        assert!(!a.accepted);
        assert_eq!(a.reason.enum_value(), Ok(MpRefusal::MpRefusalReplay));

        let m = round_trip(&switch_marker(
            Direction::ServerToClient,
            3,
            PathId(1),
            PathId(2),
        ));
        let s = multipath(&m).unwrap().switch_marker();
        assert_eq!(
            Direction::from_proto(s.direction),
            Some(Direction::ServerToClient)
        );
        assert_eq!((s.epoch, s.from_path, s.to_path), (3, 1, 2));

        let m = round_trip(&switch_marker_ack(Direction::ClientToServer, 3));
        let s = multipath(&m).unwrap().switch_marker_ack();
        assert_eq!(
            Direction::from_proto(s.direction),
            Some(Direction::ClientToServer)
        );
        assert_eq!(s.epoch, 3);

        let ping = round_trip(&path_ping(PathId(2), 9, 1234));
        let p = multipath(&ping).unwrap().path_ping().clone();
        let pong = round_trip(&path_pong(&p));
        let q = multipath(&pong).unwrap().path_pong();
        assert_eq!((q.path_id, q.seq, q.sent_at_ms), (2, 9, 1234));

        let m = round_trip(&path_event(
            PathId(2),
            mp_path_event::Kind::Failed,
            "timeout",
        ));
        let e = multipath(&m).unwrap().path_event();
        assert_eq!(e.kind.enum_value(), Ok(mp_path_event::Kind::Failed));
        assert_eq!(e.reason, "timeout");
    }

    #[test]
    fn non_multipath_message_is_not_multipath() {
        let mut m = Message::new();
        m.set_misc(Misc::new());
        assert!(multipath(&m).is_none());
    }

    #[test]
    fn old_peer_ignores_the_new_tags() {
        // The multipath payload sits at Message tag 100, a number the base schema never used;
        // a protobuf reader that does not know a tag skips it, so an old peer sees no union.
        let m = bind(&SessionId::random(), &SessionSecret::random(), 1);
        let bytes = m.write_to_bytes().unwrap();
        // key = (100 << 3) | 2 as a varint
        assert_eq!(&bytes[..2], &[0xA2, 0x06]);
        // Unknown trailing fields do not stop a message from parsing (what an old peer does with
        // `multipath_version`, tag 100 in LoginRequest, and with an unknown Message tag).
        let mut login = LoginRequest::new();
        login.my_id = "x".into();
        let mut raw = login.write_to_bytes().unwrap();
        raw.extend_from_slice(&[0xA2, 0x06, 0x00]);
        assert_eq!(LoginRequest::parse_from_bytes(&raw).unwrap().my_id, "x");
        // And the reverse: a peer that never sends the fields reads as "no multipath".
        assert_eq!(LoginRequest::new().multipath_version, 0);
    }

    #[test]
    fn capability_fields_round_trip_and_default_to_zero() {
        let mut l = LoginRequest::new();
        assert_eq!(l.multipath_version, 0);
        l.multipath_version = 1;
        assert_eq!(
            LoginRequest::parse_from_bytes(&l.write_to_bytes().unwrap())
                .unwrap()
                .multipath_version,
            1
        );
        let mut f = Features::new();
        assert_eq!(f.multipath_version, 0);
        f.multipath_version = 1;
        assert_eq!(
            Features::parse_from_bytes(&f.write_to_bytes().unwrap())
                .unwrap()
                .multipath_version,
            1
        );
    }
}
