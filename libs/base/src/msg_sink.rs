//! Where a message is sent to: a `Stream`, or whatever carries a session (the multipath mux).
//! Helpers that only need to send (file-transfer read jobs, login replies) take this instead of a
//! `Stream`.

use hbb_common::{futures::future::BoxFuture, ResultType, Stream};

use crate::message_proto::Message;

pub trait MsgSink: Send {
    fn send_msg<'a>(&'a mut self, msg: &'a Message) -> BoxFuture<'a, ResultType<()>>;
}

impl MsgSink for Stream {
    fn send_msg<'a>(&'a mut self, msg: &'a Message) -> BoxFuture<'a, ResultType<()>> {
        Box::pin(self.send(msg))
    }
}
