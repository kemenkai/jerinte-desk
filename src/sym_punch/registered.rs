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

/// When the loop last wrote a queued message on the stream.
static LAST_WRITE: Mutex<Option<Instant>> = Mutex::new(None);
/// A registration that ends within this of such a write is news: the message may be why.
const SUSPICIOUS: Duration = Duration::from_secs(5);

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(at) = *LAST_WRITE.lock().unwrap() {
            if at.elapsed() < SUSPICIOUS {
                hbb_common::log::info!(
                    "sym punch: the registration stream ended {:?} after a queued message was written on it",
                    at.elapsed()
                );
            }
        }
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
type Factory = Box<dyn Fn() -> Connect + Send + Sync>;

/// A connection of the session's own: not made, being made (since the session began), or up.
enum Lane {
    Idle,
    Making(JoinHandle<ResultType<Stream>>),
    Up(Stream),
}

impl Lane {
    fn begin(&mut self, factory: &Factory) {
        if matches!(self, Lane::Idle) {
            *self = Lane::Making(tokio::spawn(factory()));
        }
    }

    /// The stream, made now if it was not begun.
    async fn stream(&mut self, factory: &Factory) -> ResultType<&mut Stream> {
        match std::mem::replace(self, Lane::Idle) {
            Lane::Making(handle) => {
                let stream = handle
                    .await
                    .map_err(|e| anyhow!("the connection for the symmetric punch: {e}"))??;
                *self = Lane::Up(stream);
            }
            Lane::Idle => *self = Lane::Up(factory().await?),
            up => *self = up,
        }
        match self {
            Lane::Up(stream) => Ok(stream),
            _ => bail!("no connection for the symmetric punch"),
        }
    }
}

/// A session's way out for its two kinds of message, which a server treats differently:
///
/// * the answer (`PunchHoleSent`) goes on the registration stream only if the server keeps that
///   stream open after it (`keeps_open`, a server whose `PunchHole` field is version 2; an older
///   one closes the connection an answer came on, a registration stream included); else on a
///   connection of the session's own, begun at once beside the session's other work;
/// * the hints of the S role (`IceCandidate`, which no server closes over) go on the registration
///   stream whatever the server, else on the answer's connection if the server keeps it open
///   after the answer, else on a second connection of their own: an older server has closed the
///   answer's.
///
/// A message the registration stream does not take (no stream, stale, queue full) goes on a
/// connection of the session's own, made then if it was not.
pub struct Outgoing {
    factory: Factory,
    keeps_open: bool,
    answer_registered: bool,
    hints_registered: bool,
    answer: Lane,
    hints: Lane,
}

impl Outgoing {
    /// `hints`: the session sends hints (the S role). `keeps_open`: the server's `PunchHole`
    /// field was version 2 or later.
    pub fn new<F>(
        connect: impl Fn() -> F + Send + Sync + 'static,
        keeps_open: bool,
        hints: bool,
    ) -> Self
    where
        F: Future<Output = ResultType<Stream>> + Send + 'static,
    {
        Self::with(connect, available(), keeps_open, hints)
    }

    /// `new` with the registration stream's availability given (for a test).
    pub fn with<F>(
        connect: impl Fn() -> F + Send + Sync + 'static,
        registered: bool,
        keeps_open: bool,
        hints: bool,
    ) -> Self
    where
        F: Future<Output = ResultType<Stream>> + Send + 'static,
    {
        let factory: Factory = Box::new(move || Box::pin(connect()));
        let answer_registered = registered && keeps_open;
        let hints_registered = registered && hints;
        let mut answer = Lane::Idle;
        let mut hints_lane = Lane::Idle;
        if !answer_registered {
            answer.begin(&factory);
        }
        // an older server has closed the answer's connection by the time the first hint is
        // written: its hints need one of their own
        if hints && !hints_registered && !keeps_open {
            hints_lane.begin(&factory);
        }
        Self {
            factory,
            keeps_open,
            answer_registered,
            hints_registered,
            answer,
            hints: hints_lane,
        }
    }

    /// Whether the answer goes by the registration stream.
    pub fn is_registered(&self) -> bool {
        self.answer_registered
    }

    pub async fn send_answer(&mut self, msg: RendezvousMessage) -> ResultType<()> {
        if self.answer_registered {
            if try_send(msg.clone()) {
                return Ok(());
            }
            self.answer_registered = false;
            hbb_common::log::info!(
                "sym punch: the registration stream took no answer, a connection of its own"
            );
        }
        self.answer.stream(&self.factory).await?.send(&msg).await
    }

    pub async fn send_hint(&mut self, msg: RendezvousMessage) -> ResultType<()> {
        if self.hints_registered {
            if try_send(msg.clone()) {
                return Ok(());
            }
            self.hints_registered = false;
            hbb_common::log::info!(
                "sym punch: the registration stream took no hint, a connection of its own"
            );
        }
        let lane = if self.keeps_open { &mut self.answer } else { &mut self.hints };
        lane.stream(&self.factory).await?.send(&msg).await
    }

    /// Resolves when the answer's connection is closed by the other end or fails; pending for
    /// as long as there is none up.
    pub async fn closed(&mut self) {
        match &mut self.answer {
            Lane::Up(stream) => loop {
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
        for lane in [&self.answer, &self.hints] {
            if let Lane::Making(handle) = lane {
                handle.abort();
            }
        }
    }
}

/// What the registration loop does with a message from the queue: write it on the stream.
pub async fn forward_queued(stream: &mut Stream, msg: RendezvousMessage) -> ResultType<()> {
    stream.send(&msg).await?;
    *LAST_WRITE.lock().unwrap() = Some(Instant::now());
    Ok(())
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

    fn dialer(
        addr: std::net::SocketAddr,
        count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> impl Fn() -> std::pin::Pin<Box<dyn Future<Output = ResultType<Stream>> + Send>> + Send + Sync
    {
        move || {
            count.fetch_add(1, Ordering::SeqCst);
            Box::pin(dial(addr))
        }
    }

    fn counter() -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        Default::default()
    }

    #[tokio::test]
    async fn a_registered_stream_takes_the_answer_of_a_newer_server_and_no_connection_is_made() {
        let _turn = TEST_LOCK.lock().await;
        let (addr, mut seen) = listener().await;
        let (tx, mut queue) = mpsc::channel(QUEUE);
        let registration = install(tx);
        assert!(available());
        let made = counter();
        let mut out = Outgoing::with(dialer(addr, made.clone()), true, true, false);
        assert!(out.is_registered());
        out.send_answer(msg("answer")).await.unwrap();
        assert_eq!(id_of(&queue.recv().await.unwrap()), "answer");
        assert!(tokio::time::timeout(Duration::from_millis(200), seen.recv()).await.is_err());
        assert_eq!(made.load(Ordering::SeqCst), 0);
        drop(registration);
        assert!(!available(), "the slot is free once the registration ends");
    }

    #[tokio::test]
    async fn an_older_server_gets_the_answer_on_a_connection_begun_at_once() {
        let _turn = TEST_LOCK.lock().await;
        let (addr, mut seen) = listener().await;
        let (tx, mut queue) = mpsc::channel(QUEUE);
        let registration = install(tx);
        let made = counter();
        // a registration stream is there, but the server closes a connection after an answer
        let mut out = Outgoing::with(dialer(addr, made.clone()), true, false, false);
        assert!(!out.is_registered());
        // `with` spawns the connection from the dial closure itself, so the count is already
        // final here: no waiting needed
        assert_eq!(made.load(Ordering::SeqCst), 1, "begun before anything is sent");
        out.send_answer(msg("answer")).await.unwrap();
        assert_eq!(id_of(&seen.recv().await.unwrap()), "answer");
        assert!(queue.try_recv().is_err(), "nothing on the registration queue");
        drop(registration);
    }

    #[tokio::test]
    async fn hints_follow_the_registration_stream_whatever_the_server() {
        let _turn = TEST_LOCK.lock().await;
        for keeps_open in [true, false] {
            let (addr, mut seen) = listener().await;
            let (tx, mut queue) = mpsc::channel(QUEUE);
            let registration = install(tx);
            let made = counter();
            let mut out = Outgoing::with(dialer(addr, made.clone()), true, keeps_open, true);
            out.send_hint(msg("hint")).await.unwrap();
            assert_eq!(id_of(&queue.recv().await.unwrap()), "hint", "keeps_open={keeps_open}");
            assert!(tokio::time::timeout(Duration::from_millis(100), seen.recv()).await.is_err());
            drop(registration);
        }
    }

    #[tokio::test]
    async fn without_a_registration_stream_hints_share_the_answers_connection_only_on_a_newer_server() {
        let _turn = TEST_LOCK.lock().await;
        assert!(!available());
        // newer: one connection carries the answer and the hints
        let (addr, mut seen) = listener().await;
        let made = counter();
        let mut out = Outgoing::with(dialer(addr, made.clone()), false, true, true);
        out.send_answer(msg("answer")).await.unwrap();
        out.send_hint(msg("hint")).await.unwrap();
        assert_eq!(id_of(&seen.recv().await.unwrap()), "answer");
        assert_eq!(id_of(&seen.recv().await.unwrap()), "hint");
        assert_eq!(made.load(Ordering::SeqCst), 1);
        // older: the answer's connection is closed after the answer, the hints have their own,
        // begun at once beside it
        let (addr, mut seen) = listener().await;
        let made = counter();
        let mut out = Outgoing::with(dialer(addr, made.clone()), false, false, true);
        assert_eq!(made.load(Ordering::SeqCst), 2, "two connections begun at once");
        out.send_answer(msg("answer")).await.unwrap();
        out.send_hint(msg("hint")).await.unwrap();
        let mut got = vec![id_of(&seen.recv().await.unwrap()), id_of(&seen.recv().await.unwrap())];
        got.sort();
        assert_eq!(got, ["answer", "hint"]);
        assert_eq!(made.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_full_queue_falls_back_on_a_connection() {
        let _turn = TEST_LOCK.lock().await;
        let (addr, mut seen) = listener().await;
        let (tx, queue) = mpsc::channel(1);
        let registration = install(tx);
        assert!(try_send(msg("fills")));
        let made = counter();
        let mut out = Outgoing::with(dialer(addr, made.clone()), true, true, false);
        out.send_answer(msg("overflow")).await.unwrap();
        assert_eq!(id_of(&seen.recv().await.unwrap()), "overflow");
        assert!(!out.is_registered(), "now on the connection of its own");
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
