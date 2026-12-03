//! Attach requests of further paths, on the controlled side.
//!
//! Stub: the real handshake (challenge, hello, hand-over of the stream to the session) comes with
//! the attach task. Until then every attach is refused, so no second path can reach a session.

use base::message_proto::MpAttachInit;
use hbb_common::{bytes::Bytes, log, protobuf::Message as _, ResultType};

use super::{auth::AttachError, mux::PathIo, wire};

/// Answers an `MpAttachInit` that came as the first frame of a new connection. The connection is
/// not a login and gets no `Connection`; the caller drops the stream after this returns.
pub async fn handle_init(io: &mut impl PathIo, init: &MpAttachInit) -> ResultType<()> {
    log::info!("[CONN-MP] attach request refused (version {}): not supported yet", init.version);
    let nack = wire::attach_refused(AttachError::UnsupportedVersion);
    io.send_message(Bytes::from(nack.write_to_bytes()?)).await
}
