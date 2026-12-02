//! Where the target's messages of a symmetric punch (its answer, and the hints of the S role)
//! leave: on the device's registration stream when it is registered over one (TCP or WSS), else
//! on a connection of their own.
//!
//! hbbs takes a `PunchHoleSent` (and a device's hint) on any stream from the device's own
//! address, so the registration stream, which is up already, saves the connection's setup: a TCP
//! connect, a TLS handshake and the WebSocket upgrade, three round trips, seen as 0.7-2 s from a
//! far target. The registration loop owns the stream, so messages reach it by a bounded queue
//! (`install`) it writes between its own messages.

use hbb_common::{
    anyhow::{anyhow, bail},
    rendezvous_proto::RendezvousMessage,
    tokio::{
        self,
        sync::mpsc,
        task::JoinHandle,
    },
    ResultType, Stream,
};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

/// A registration stream that has not been heard from for this long is not trusted with a
/// message: a stream gone half dead takes writes for as long as its buffers last. It is the
/// server's keep-alive (60 s); the loop gives the stream up itself at one and a half times that.
pub const FRESH: Duration = Duration::from_secs(60);
/// Messages the queue holds: an answer and the rounds' hints, with room to spare.
pub const QUEUE: usize = 16;

struct Slot {
    generation: u64,
    tx: mpsc::Sender<RendezvousMessage>,
    heard: Instant,
}

static SLOT: Mutex<Option<Slot>> = Mutex::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(1);

/// The registration loop's claim on the slot; the slot is free again when it is dropped (the
/// stream is gone), unless a newer registration has taken it.
pub struct Registration(u64);

impl Drop for Registration {
    fn drop(&mut self) {
        let mut slot = SLOT.lock().unwrap();
        if slot.as_ref().map_or(false, |s| s.generation == self.0) {
            *slot = None;
        }
    }
}

/// Offer the registration stream, whose loop reads `tx`'s queue. Only for a stream that is
/// encrypted (the answer names this end's mapping).
pub fn install(tx: mpsc::Sender<RendezvousMessage>) -> Registration {
    let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
    *SLOT.lock().unwrap() = Some(Slot { generation, tx, heard: Instant::now() });
    Registration(generation)
}

/// The loop heard from the server.
pub fn heard() {
    if let Some(slot) = SLOT.lock().unwrap().as_mut() {
        slot.heard = Instant::now();
    }
}

fn available_at(now: Instant) -> bool {
    SLOT.lock().unwrap().as_ref().map_or(false, |s| {
        !s.tx.is_closed() && now.saturating_duration_since(s.heard) < FRESH
    })
}

/// Whether the registration stream can take a message now.
pub fn available() -> bool {
    available_at(Instant::now())
}

/// Queue `msg` for the registration loop; false if there is no stream, it is stale, or the queue
/// is full or closed (the caller then uses a connection of its own).
pub fn try_send(msg: RendezvousMessage) -> bool {
    let slot = SLOT.lock().unwrap();
    match slot.as_ref() {
        Some(s) if s.heard.elapsed() < FRESH => s.tx.try_send(msg).is_ok(),
        _ => false,
    }
}

type Connect = Pin<Box<dyn Future<Output = ResultType<Stream>> + Send>>;

enum Own {
    /// Not made (the registration stream is used, `connect` kept for a failure of it).
    Waiting(Connect),
    /// Being made, since the session began.
    Making(JoinHandle<ResultType<Stream>>),
    Up(Stream),
    /// Registered mode, nothing of our own.
    None,
}

/// A session's way out. With the registration stream available it is that, and the connection
/// of its own is made only if a message cannot go on it; without, the connection is begun at
/// once, beside the session's other work, and ready by the time the first message is.
pub struct Outgoing {
    own: Own,
    registered: bool,
}

impl Outgoing {
    pub fn new(connect: impl Future<Output = ResultType<Stream>> + Send + 'static) -> Self {
        Self::with(connect, available())
    }

    /// `new` with the registration stream's availability given (for a test).
    pub fn with(
        connect: impl Future<Output = ResultType<Stream>> + Send + 'static,
        registered: bool,
    ) -> Self {
        let own = if registered {
            Own::Waiting(Box::pin(connect))
        } else {
            Own::Making(tokio::spawn(connect))
        };
        Self { own, registered }
    }

    /// Whether messages go by the registration stream now.
    pub fn is_registered(&self) -> bool {
        self.registered && !matches!(self.own, Own::Up(_) | Own::Making(_))
    }

    async fn stream(&mut self) -> ResultType<&mut Stream> {
        match std::mem::replace(&mut self.own, Own::None) {
            Own::Making(handle) => {
                let stream = handle
                    .await
                    .map_err(|e| anyhow!("the connection for the symmetric punch: {e}"))??;
                self.own = Own::Up(stream);
            }
            Own::Waiting(connect) => self.own = Own::Up(connect.await?),
            other => self.own = other,
        }
        match &mut self.own {
            Own::Up(stream) => Ok(stream),
            _ => bail!("no connection for the symmetric punch"),
        }
    }

    /// Send `msg`: by the registration stream if that is the way and it takes it, else on the
    /// connection of our own (made now if it was not).
    pub async fn send(&mut self, msg: RendezvousMessage) -> ResultType<()> {
        if self.is_registered() {
            if try_send(msg.clone()) {
                return Ok(());
            }
            hbb_common::log::info!("sym punch: the registration stream took no message, a connection of its own");
        }
        self.stream().await?.send(&msg).await
    }

    /// Resolves when the connection of our own is closed by the other end or fails; pending for
    /// as long as there is none.
    pub async fn closed(&mut self) {
        match &mut self.own {
            Own::Up(stream) => loop {
                match stream.next().await {
                    None | Some(Err(_)) => return,
                    // whatever the server writes on it is of no use here
                    Some(Ok(_)) => {}
                }
            },
            _ => std::future::pending().await,
        }
    }
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        if let Own::Making(handle) = &self.own {
            handle.abort();
        }
    }
}

/// What the registration loop does with a message from the queue: write it on the stream.
pub async fn forward_queued(stream: &mut Stream, msg: RendezvousMessage) -> ResultType<()> {
    stream.send(&msg).await
}

#[cfg(test)]
pub(crate) static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::{
        rendezvous_proto::PunchHoleSent,
        tcp::FramedStream,
        tokio::net::TcpListener,
    };

    fn msg(id: &str) -> RendezvousMessage {
        let mut m = RendezvousMessage::new();
        m.set_punch_hole_sent(PunchHoleSent { id: id.to_owned(), ..Default::default() });
        m
    }

    fn id_of(m: &RendezvousMessage) -> String {
        m.punch_hole_sent().id.clone()
    }

    /// A stand-in server end: connections accepted, the first message on each reported.
    async fn listener() -> (std::net::SocketAddr, mpsc::UnboundedReceiver<RendezvousMessage>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((tcp, from)) = l.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut s = Stream::Tcp(FramedStream::from(tcp, from));
                    while let Some(Ok(bytes)) = s.next().await {
                        if let Ok(m) = hbb_common::protobuf::Message::parse_from_bytes(&bytes) {
                            let _ = tx.send(m);
                        }
                    }
                });
            }
        });
        (addr, rx)
    }

    async fn dial(addr: std::net::SocketAddr) -> ResultType<Stream> {
        Ok(Stream::Tcp(FramedStream::new(addr, None, 2000).await?))
    }

    #[tokio::test]
    async fn the_registration_loop_writes_what_is_queued() {
        let (addr, mut seen) = listener().await;
        let mut stream = dial(addr).await.unwrap();
        forward_queued(&mut stream, msg("queued")).await.unwrap();
        assert_eq!(id_of(&seen.recv().await.unwrap()), "queued");
    }

    #[tokio::test]
    async fn a_registered_stream_takes_the_message_and_no_connection_is_made() {
        let _turn = TEST_LOCK.lock().await;
        let (addr, mut seen) = listener().await;
        let (tx, mut queue) = mpsc::channel(QUEUE);
        let registration = install(tx);
        assert!(available());
        let mut out = Outgoing::with(dial(addr), true);
        assert!(out.is_registered());
        out.send(msg("answer")).await.unwrap();
        // it is on the registration queue, which the loop writes; nothing reached the server by
        // a connection of ours
        assert_eq!(id_of(&queue.recv().await.unwrap()), "answer");
        assert!(tokio::time::timeout(Duration::from_millis(200), seen.recv()).await.is_err());
        assert!(out.is_registered());
        drop(registration);
        assert!(!available(), "the slot is free once the registration ends");
    }

    #[tokio::test]
    async fn without_a_registration_stream_the_connection_is_begun_at_once() {
        let _turn = TEST_LOCK.lock().await;
        assert!(!available());
        let (addr, mut seen) = listener().await;
        let began = std::sync::Arc::new(Mutex::new(None));
        let b = began.clone();
        let mut out = Outgoing::with(
            async move {
                *b.lock().unwrap() = Some(Instant::now());
                dial(addr).await
            },
            false,
        );
        // begun before anything is sent
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(began.lock().unwrap().is_some());
        out.send(msg("own")).await.unwrap();
        assert_eq!(id_of(&seen.recv().await.unwrap()), "own");
    }

    #[tokio::test]
    async fn a_full_or_closed_queue_falls_back_on_a_connection() {
        let _turn = TEST_LOCK.lock().await;
        let (addr, mut seen) = listener().await;
        // a queue of one, filled
        let (tx, queue) = mpsc::channel(1);
        let registration = install(tx);
        assert!(try_send(msg("fills")));
        let mut out = Outgoing::with(dial(addr), true);
        out.send(msg("overflow")).await.unwrap();
        assert_eq!(id_of(&seen.recv().await.unwrap()), "overflow");
        assert!(!out.is_registered(), "now on the connection of its own");
        // and the next ones stay there
        out.send(msg("next")).await.unwrap();
        assert_eq!(id_of(&seen.recv().await.unwrap()), "next");
        // a closed queue is no way out either
        drop(queue);
        assert!(!available());
        assert!(!try_send(msg("lost")));
        drop(registration);
    }

    #[tokio::test]
    async fn a_stream_not_heard_from_for_long_is_not_used() {
        let _turn = TEST_LOCK.lock().await;
        let (tx, _queue) = mpsc::channel(QUEUE);
        let registration = install(tx);
        let now = Instant::now();
        assert!(available_at(now));
        assert!(!available_at(now + FRESH + Duration::from_secs(1)));
        heard();
        assert!(available_at(Instant::now()));
        drop(registration);
    }

    #[tokio::test]
    async fn an_older_registrations_end_leaves_a_newer_one_in_place() {
        let _turn = TEST_LOCK.lock().await;
        let (tx1, _q1) = mpsc::channel(QUEUE);
        let first = install(tx1);
        let (tx2, mut q2) = mpsc::channel(QUEUE);
        let second = install(tx2);
        drop(first);
        assert!(try_send(msg("to the newer")));
        assert_eq!(id_of(&q2.recv().await.unwrap()), "to the newer");
        drop(second);
        assert!(!available());
    }
}
