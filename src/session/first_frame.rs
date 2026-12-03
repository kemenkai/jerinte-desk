//! The first frame of a new connection on the controlled side, read once after the identity
//! handshake: it tells an ordinary login (which goes to `Connection::start` untouched) from an
//! attach request of a second path (which must not create a `Connection`).

use std::{io, time::Duration};

use base::message_proto::{multipath_message, message, Message, MpAttachInit};
use hbb_common::{bytes::BytesMut, protobuf::Message as _, tokio};

use super::mux::PathIo;

#[derive(Debug)]
pub enum FirstFrame {
    /// Anything that is not an attach request: the frame exactly as received, whether or not it
    /// parses (the login code decides what an unparseable frame is worth).
    Ordinary(BytesMut),
    Attach(MpAttachInit),
    /// The peer closed before sending a frame.
    Closed,
    Failed(io::Error),
    TimedOut,
}

/// What a frame is, without altering it.
pub fn classify(bytes: BytesMut) -> FirstFrame {
    if let Ok(msg) = Message::parse_from_bytes(&bytes) {
        if let Some(message::Union::Multipath(mp)) = msg.union {
            if let Some(multipath_message::Union::AttachInit(init)) = mp.union {
                return FirstFrame::Attach(init);
            }
        }
    }
    FirstFrame::Ordinary(bytes)
}

/// Reads exactly one frame, waiting at most `wait`.
pub async fn read_first_frame(io: &mut impl PathIo, wait: Duration) -> FirstFrame {
    match tokio::time::timeout(wait, io.next_message()).await {
        Err(_) => FirstFrame::TimedOut,
        Ok(None) => FirstFrame::Closed,
        Ok(Some(Err(e))) => FirstFrame::Failed(e),
        Ok(Some(Ok(bytes))) => classify(bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{auth::SessionId, wire};
    use base::message_proto::LoginRequest;
    use hbb_common::{
        bytes::Bytes,
        futures::future::BoxFuture,
        tokio::sync::mpsc,
        ResultType,
    };

    /// A path that yields what is pushed into it.
    struct Fake(mpsc::UnboundedReceiver<Result<BytesMut, io::Error>>);

    impl PathIo for Fake {
        fn send_message(&mut self, _: Bytes) -> BoxFuture<'_, ResultType<()>> {
            Box::pin(async { Ok(()) })
        }
        fn next_message(&mut self) -> BoxFuture<'_, Option<Result<BytesMut, io::Error>>> {
            Box::pin(self.0.recv())
        }
    }

    fn fake() -> (Fake, mpsc::UnboundedSender<Result<BytesMut, io::Error>>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Fake(rx), tx)
    }

    fn login_bytes() -> Vec<u8> {
        let mut lr = LoginRequest::new();
        lr.username = "target".into();
        lr.my_id = "me".into();
        lr.multipath_version = 1;
        let mut m = Message::new();
        m.set_login_request(lr);
        m.write_to_bytes().unwrap()
    }

    #[tokio::test]
    async fn login_frame_is_passed_on_byte_for_byte() {
        let (mut io, tx) = fake();
        let sent = login_bytes();
        tx.send(Ok(BytesMut::from(&sent[..]))).unwrap();
        match read_first_frame(&mut io, Duration::from_secs(1)).await {
            FirstFrame::Ordinary(b) => assert_eq!(&b[..], &sent[..]),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn frames_that_are_not_attach_stay_ordinary() {
        // Garbage, an empty frame, a bind (not an attach), a login with unknown fields.
        let bind = wire::bind(
            &SessionId::random(),
            &crate::session::auth::SessionSecret::random(),
            1,
        )
        .write_to_bytes()
        .unwrap();
        let mut with_unknown = login_bytes();
        with_unknown.extend_from_slice(&[0xf8, 0x3e, 0x01]); // an unknown varint field
        for raw in [vec![0xff, 0xff, 0xff], vec![], bind, with_unknown] {
            let (mut io, tx) = fake();
            tx.send(Ok(BytesMut::from(&raw[..]))).unwrap();
            match read_first_frame(&mut io, Duration::from_secs(1)).await {
                FirstFrame::Ordinary(b) => assert_eq!(&b[..], &raw[..]),
                other => panic!("unexpected {other:?} for {raw:?}"),
            }
        }
    }

    #[tokio::test]
    async fn attach_init_is_recognised() {
        let (mut io, tx) = fake();
        let id = SessionId::random();
        let raw = wire::attach_init(&id, 1).write_to_bytes().unwrap();
        tx.send(Ok(BytesMut::from(&raw[..]))).unwrap();
        match read_first_frame(&mut io, Duration::from_secs(1)).await {
            FirstFrame::Attach(init) => {
                assert_eq!(&init.session_id[..], &id.0[..]);
                assert_eq!(init.version, 1);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn silence_times_out_and_close_and_error_are_told() {
        let (mut io, _tx) = fake();
        assert!(matches!(
            read_first_frame(&mut io, Duration::from_millis(30)).await,
            FirstFrame::TimedOut
        ));
        let (mut io, tx) = fake();
        drop(tx);
        assert!(matches!(read_first_frame(&mut io, Duration::from_secs(1)).await, FirstFrame::Closed));
        let (mut io, tx) = fake();
        tx.send(Err(io::Error::new(io::ErrorKind::Other, "x"))).unwrap();
        assert!(matches!(read_first_frame(&mut io, Duration::from_secs(1)).await, FirstFrame::Failed(_)));
    }

    #[tokio::test]
    async fn only_one_frame_is_consumed() {
        let (mut io, tx) = fake();
        let first = login_bytes();
        tx.send(Ok(BytesMut::from(&first[..]))).unwrap();
        tx.send(Ok(BytesMut::from(&b"second"[..]))).unwrap();
        let _ = read_first_frame(&mut io, Duration::from_secs(1)).await;
        assert_eq!(&io.next_message().await.unwrap().unwrap()[..], b"second");
    }
}
