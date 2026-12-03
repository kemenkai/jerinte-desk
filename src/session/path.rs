//! Path identity and state.

use base::message_proto::{MpDirection, MpPathKind};
use hbb_common::protobuf::EnumOrUnknown;

/// Id of a path inside one session; assigned by the controlled side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PathId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathKind {
    Tcp,
    Udp,
    Relay,
    WebRtc,
    WebSocket,
}

impl PathKind {
    /// Stable number used in the attach proof; equals the `MpPathKind` value.
    pub fn code(self) -> u32 {
        self.to_proto().value() as u32
    }

    pub fn to_proto(self) -> EnumOrUnknown<MpPathKind> {
        EnumOrUnknown::new(match self {
            PathKind::Tcp => MpPathKind::MpPathTcp,
            PathKind::Udp => MpPathKind::MpPathUdp,
            PathKind::Relay => MpPathKind::MpPathRelay,
            PathKind::WebRtc => MpPathKind::MpPathWebrtc,
            PathKind::WebSocket => MpPathKind::MpPathWebsocket,
        })
    }

    pub fn from_proto(k: EnumOrUnknown<MpPathKind>) -> Option<Self> {
        match k.enum_value().ok()? {
            MpPathKind::MpPathTcp => Some(PathKind::Tcp),
            MpPathKind::MpPathUdp => Some(PathKind::Udp),
            MpPathKind::MpPathRelay => Some(PathKind::Relay),
            MpPathKind::MpPathWebrtc => Some(PathKind::WebRtc),
            MpPathKind::MpPathWebsocket => Some(PathKind::WebSocket),
            MpPathKind::MpPathUnknown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathState {
    /// Attached but not yet usable.
    Pending,
    /// Ready and idle: a switch target.
    Warm,
    /// Carries the session's traffic in at least one direction.
    Active,
}

/// Direction of data flow. Each direction switches paths on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    ClientToServer,
    ServerToClient,
}

impl Direction {
    pub const ALL: [Direction; 2] = [Direction::ClientToServer, Direction::ServerToClient];

    pub fn index(self) -> usize {
        match self {
            Direction::ClientToServer => 0,
            Direction::ServerToClient => 1,
        }
    }

    pub fn to_proto(self) -> EnumOrUnknown<MpDirection> {
        EnumOrUnknown::new(match self {
            Direction::ClientToServer => MpDirection::MpClientToServer,
            Direction::ServerToClient => MpDirection::MpServerToClient,
        })
    }

    pub fn from_proto(d: EnumOrUnknown<MpDirection>) -> Option<Self> {
        match d.enum_value().ok()? {
            MpDirection::MpClientToServer => Some(Direction::ClientToServer),
            MpDirection::MpServerToClient => Some(Direction::ServerToClient),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Path {
    pub id: PathId,
    pub kind: PathKind,
    pub state: PathState,
}
