//! Tests of the mux over fake paths: in-memory links that can be cut or made to lose markers.

use std::{
    io,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use hbb_common::{
    anyhow::anyhow,
    bytes::{Bytes, BytesMut},
    futures::future::BoxFuture,
    tokio::{
        self,
        sync::mpsc,
        time::{sleep, timeout},
    },
    ResultType,
};

use super::{
    actor::Timing,
    mux::*,
    path::{PathId, PathKind},
};

/// What an end of a link remembers, for the test to look at.
#[derive(Default)]
struct Log {
    written: Mutex<Vec<Bytes>>,
    events: Mutex<Vec<String>>,
    swallow_control: AtomicBool,
    send_timeouts: Mutex<Vec<u64>>,
    progress: Mutex<Option<u64>>,
    lingers: AtomicUsize,
}

struct End {
    tx: mpsc::UnboundedSender<BytesMut>,
    rx: mpsc::UnboundedReceiver<BytesMut>,
    log: Arc<Log>,
}

fn pair() -> ((End, Arc<Log>), (End, Arc<Log>)) {
    let (a_tx, b_rx) = mpsc::unbounded_channel();
    let (b_tx, a_rx) = mpsc::unbounded_channel();
    let (la, lb) = (Arc::new(Log::default()), Arc::new(Log::default()));
    (
        (End { tx: a_tx, rx: a_rx, log: la.clone() }, la),
        (End { tx: b_tx, rx: b_rx, log: lb.clone() }, lb),
    )
}

fn is_control(b: &[u8]) -> bool {
    b.len() >= 2 && b[0] == 0xA2 && b[1] == 0x06
}

impl PathIo for End {
    fn send_message(&mut self, bytes: Bytes) -> BoxFuture<'_, ResultType<()>> {
        Box::pin(async move {
            self.log.written.lock().unwrap().push(bytes.clone());
            self.tx.send(BytesMut::from(&bytes[..])).map_err(|_| anyhow!("peer gone"))
        })
    }

    fn next_message(&mut self) -> BoxFuture<'_, Option<Result<BytesMut, io::Error>>> {
        Box::pin(async move {
            loop {
                let m = self.rx.recv().await?;
                // The peer asked for its control frames to be lost on this link (our log tells).
                if self.log.swallow_control.load(Ordering::SeqCst) && is_control(&m) {
                    continue;
                }
                return Some(Ok(m));
            }
        })
    }

    fn set_send_timeout(&mut self, ms: u64) {
        self.log.send_timeouts.lock().unwrap().push(ms);
    }

    fn linger(&mut self, _: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.log.lingers.fetch_add(1, Ordering::SeqCst);
            let n = self.log.written.lock().unwrap().len();
            self.log.events.lock().unwrap().push(format!("linger after {n} writes"));
        })
    }

    fn rx_progress(&self) -> Option<u64> {
        *self.log.progress.lock().unwrap()
    }
}

fn fast() -> Timing {
    Timing { ack_timeout: Duration::from_millis(300), grace: Duration::from_millis(150) }
}

struct Duo {
    c: SessionMux,
    s: SessionMux,
    ec: mpsc::UnboundedReceiver<MuxEvent>,
    es: mpsc::UnboundedReceiver<MuxEvent>,
    relay_logs: (Arc<Log>, Arc<Log>),
}

fn duo(t: Timing) -> Duo {
    let ((ca, la), (sa, lb)) = pair();
    let ((etc, ec), (ets, es)) = (mpsc::unbounded_channel(), mpsc::unbounded_channel());
    Duo {
        c: SessionMux::with_timing(Role::Client, PathKind::Relay, ca, etc, t),
        s: SessionMux::with_timing(Role::Server, PathKind::Relay, sa, ets, t),
        ec,
        es,
        relay_logs: (la, lb),
    }
}

/// The direct path, added on both sides; returns the two logs.
fn add_direct(d: &Duo) -> (Arc<Log>, Arc<Log>) {
    let ((ca, la), (sa, lb)) = pair();
    assert!(d.c.add_path(PathId(2), PathKind::Tcp, ca, None));
    assert!(d.s.add_path(PathId(2), PathKind::Tcp, sa, None));
    (la, lb)
}

async fn recv_n(m: &mut SessionMux, n: usize) -> Vec<String> {
    let mut v = Vec::new();
    while v.len() < n {
        match timeout(Duration::from_secs(5), m.next()).await {
            Ok(Some(Ok(b))) => v.push(String::from_utf8(b.to_vec()).unwrap()),
            other => panic!("after {} messages: {other:?}", v.len()),
        }
    }
    v
}

async fn event(m: &mut mpsc::UnboundedReceiver<MuxEvent>) -> MuxEvent {
    timeout(Duration::from_secs(5), m.recv()).await.expect("event in time").unwrap()
}

#[test]
fn initial_path_is_one() {
    // Both sides assume it; `MpBindAck` does not carry it.
    assert_eq!(INITIAL_PATH, PathId(1));
}

#[tokio::test]
async fn both_directions_switch_without_loss_duplication_or_reordering() {
    let mut d = duo(fast());
    const N: usize = 300;
    let (mut got_c, mut got_s) = (Vec::new(), Vec::new());
    let mut direct_logs = None;
    for i in 0..N {
        if i == N / 4 {
            direct_logs = Some(add_direct(&d));
        }
        d.c.send_bytes(Bytes::from(format!("c{i}"))).await.unwrap();
        d.s.send_bytes(Bytes::from(format!("s{i}"))).await.unwrap();
        if i % 7 == 0 {
            sleep(Duration::from_millis(1)).await;
        }
        while let Ok(Some(Ok(b))) = timeout(Duration::ZERO, d.s.next()).await {
            got_s.push(String::from_utf8(b.to_vec()).unwrap());
        }
        while let Ok(Some(Ok(b))) = timeout(Duration::ZERO, d.c.next()).await {
            got_c.push(String::from_utf8(b.to_vec()).unwrap());
        }
    }
    got_s.extend(recv_n(&mut d.s, N - got_s.len()).await);
    got_c.extend(recv_n(&mut d.c, N - got_c.len()).await);
    let want_c: Vec<String> = (0..N).map(|i| format!("c{i}")).collect();
    let want_s: Vec<String> = (0..N).map(|i| format!("s{i}")).collect();
    assert_eq!(got_s, want_c, "client to server: once, in order");
    assert_eq!(got_c, want_s, "server to client: once, in order");
    // Both directions moved on both sides, and the data that followed went over the direct path.
    let mut seen = Vec::new();
    for _ in 0..200 {
        tokio::select! {
            Some(e) = d.ec.recv() => seen.push(("c", e)),
            Some(e) = d.es.recv() => seen.push(("s", e)),
            _ = sleep(Duration::from_millis(20)) => break,
        }
    }
    for who in ["c", "s"] {
        assert!(seen.iter().any(|(w, e)| *w == who && matches!(e, MuxEvent::OutSwitched { .. })), "{who} out: {seen:?}");
        assert!(seen.iter().any(|(w, e)| *w == who && matches!(e, MuxEvent::InSwitched { .. })), "{who} in: {seen:?}");
    }
    let (lc, ls) = direct_logs.unwrap();
    let data_on = |l: &Log| l.written.lock().unwrap().iter().filter(|b| !is_control(b)).count();
    assert!(data_on(&lc) > 0 && data_on(&ls) > 0, "the direct path carried data both ways");
}

#[tokio::test]
async fn video_like_burst_after_commit_goes_on_the_new_path_only() {
    let mut d = duo(fast());
    let (lc, _ls) = add_direct(&d);
    loop {
        if matches!(event(&mut d.ec).await, MuxEvent::OutSwitched { to: PathId(2), .. }) {
            break;
        }
    }
    let before = d.relay_logs.0.written.lock().unwrap().len();
    for i in 0..20 {
        d.c.send_bytes(Bytes::from(format!("v{i}"))).await.unwrap();
    }
    let got = recv_n(&mut d.s, 20).await;
    assert_eq!(got[0], "v0");
    let after = d.relay_logs.0.written.lock().unwrap().len();
    assert_eq!(before, after, "nothing more on the relay after the commit");
    assert_eq!(lc.written.lock().unwrap().iter().filter(|b| !is_control(b)).count(), 20);
}

#[tokio::test]
async fn a_lost_marker_rolls_back_and_the_relay_stays() {
    let mut d = duo(fast());
    // The server's end of the relay loses control frames: the marker never arrives.
    d.relay_logs.1.swallow_control.store(true, Ordering::SeqCst);
    let _ = add_direct(&d);
    sleep(Duration::from_millis(20)).await;
    // Sent during the switch: held, then released on the relay when the switch is given up.
    for i in 0..5 {
        d.c.send_bytes(Bytes::from(format!("k{i}"))).await.unwrap();
    }
    let got = recv_n(&mut d.s, 5).await;
    assert_eq!(got, ["k0", "k1", "k2", "k3", "k4"]);
    sleep(Duration::from_millis(100)).await;
    // The direct path was closed on the client; the session is on the relay alone.
    assert_eq!(d.c.path_count(), 1);
    d.c.send_bytes(Bytes::from("after")).await.unwrap();
    assert_eq!(recv_n(&mut d.s, 1).await, ["after"]);
    let on_relay = d.relay_logs.0.written.lock().unwrap().iter().filter(|b| !is_control(b)).count();
    assert_eq!(on_relay, 6);
}

#[tokio::test]
async fn the_old_relay_is_closed_after_the_grace_period() {
    let mut d = duo(fast());
    let _ = add_direct(&d);
    // Both directions move on both sides, then the grace runs out.
    let mut n = 0;
    while n < 2 {
        let e = event(&mut d.ec).await;
        if matches!(e, MuxEvent::OutSwitched { .. } | MuxEvent::InSwitched { .. }) {
            n += 1;
        }
    }
    sleep(Duration::from_millis(600)).await;
    assert_eq!((d.c.path_count(), d.s.path_count()), (1, 1), "the relay is gone");
    // The session goes on over the direct path.
    d.c.send_bytes(Bytes::from("x")).await.unwrap();
    d.s.send_bytes(Bytes::from("y")).await.unwrap();
    assert_eq!(recv_n(&mut d.s, 1).await, ["x"]);
    assert_eq!(recv_n(&mut d.c, 1).await, ["y"]);
}

#[tokio::test]
async fn a_new_path_that_dies_in_the_grace_period_sends_the_session_back_to_the_relay() {
    let mut t = fast();
    t.grace = Duration::from_millis(800);
    let mut d = duo(t);
    let ((ca, _la), (sa, _lb)) = pair();
    d.c.add_path(PathId(2), PathKind::Tcp, ca, None);
    // Keep the server's end of the direct link in a way that can be dropped: the mux owns it,
    // so cut it from the client side instead.
    d.s.add_path(PathId(2), PathKind::Tcp, sa, None);
    let mut n = 0;
    while n < 2 {
        if matches!(event(&mut d.ec).await, MuxEvent::OutSwitched { .. } | MuxEvent::InSwitched { .. }) {
            n += 1;
        }
    }
    // Close the direct path on the server side by dropping the client's mux path: the simplest
    // cut is to ask the client's own path to close, which ends its stream.
    d.c.close_path_for_test(PathId(2));
    let mut fell = false;
    for _ in 0..4 {
        if matches!(event(&mut d.ec).await, MuxEvent::FellBack { to: PathId(1), .. }) {
            fell = true;
            break;
        }
    }
    assert!(fell, "the client fell back to the relay");
    // The server notices the cut too, and the relay carries both ways again.
    sleep(Duration::from_millis(100)).await;
    d.c.send_bytes(Bytes::from("back")).await.unwrap();
    d.s.send_bytes(Bytes::from("back2")).await.unwrap();
    assert_eq!(recv_n(&mut d.s, 1).await, ["back"]);
    assert_eq!(recv_n(&mut d.c, 1).await, ["back2"]);
    assert_eq!((d.c.path_count(), d.s.path_count()), (1, 1));
}

#[tokio::test]
async fn drain_runs_behind_the_data_on_the_active_path() {
    let mut d = duo(fast());
    d.c.send_bytes(Bytes::from("close-reason")).await.unwrap();
    d.c.drain(Duration::from_millis(200), true).await;
    let ev = d.relay_logs.0.events.lock().unwrap().clone();
    assert_eq!(ev, ["linger after 1 writes"], "the linger came after the message was written");
    assert_eq!(recv_n(&mut d.s, 1).await, ["close-reason"]);
}

#[tokio::test]
async fn knobs_reach_every_path_including_later_ones() {
    let d = duo(fast());
    d.c.set_knob(Knob::SendTimeout(1234));
    let (la, _) = add_direct(&d);
    sleep(Duration::from_millis(50)).await;
    assert_eq!(*d.relay_logs.0.send_timeouts.lock().unwrap(), [1234]);
    assert_eq!(*la.send_timeouts.lock().unwrap(), [1234], "a path added later gets it too");
}

#[tokio::test]
async fn rx_progress_comes_from_the_inbound_path() {
    let d = duo(fast());
    assert_eq!(d.c.rx_progress(), None);
    *d.relay_logs.0.progress.lock().unwrap() = Some(7);
    sleep(Duration::from_millis(600)).await;
    assert_eq!(d.c.rx_progress(), Some(7));
}

#[tokio::test]
async fn a_path_id_in_use_is_refused_and_the_last_path_ending_ends_the_stream() {
    let ((a, _), (b, _)) = pair();
    let mut m = SessionMux::new(Role::Client, PathKind::Relay, a, mpsc::unbounded_channel().0);
    let ((x, _), _y) = pair();
    assert!(m.add_path(INITIAL_PATH, PathKind::Tcp, x, None)); // sent; the actor refuses it
    sleep(Duration::from_millis(30)).await;
    assert_eq!(m.path_count(), 1);
    m.send_bytes(Bytes::from("hi")).await.unwrap();
    drop(b); // the peer hangs up
    // The stream ends, as an error when the write of "hi" was what noticed the peer gone.
    let r = timeout(Duration::from_secs(2), m.next()).await.unwrap();
    assert!(matches!(r, None | Some(Err(_))), "{r:?}");
}

#[tokio::test]
async fn a_failing_last_path_surfaces_as_an_error() {
    let ((a, la), (mut b, _)) = pair();
    let mut m = SessionMux::new(Role::Server, PathKind::Relay, a, mpsc::unbounded_channel().0);
    la.swallow_control.store(false, Ordering::SeqCst);
    // Make the peer's receiving side go away: writes then fail.
    b.rx.close();
    m.send_bytes(Bytes::from("x")).await.unwrap();
    let r = timeout(Duration::from_secs(2), m.next()).await.unwrap();
    assert!(matches!(r, Some(Err(_))), "{r:?}");
}

#[tokio::test]
async fn a_single_session_becomes_multipath_on_its_first_extra_path() {
    use hbb_common::Stream;
    let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false).await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let mut peer = hbb_common::socket_client::connect_tcp(host, 3000).await.unwrap();
    let (accepted, addr) = listener.accept().await.unwrap();
    let mut io = SessionIo::from(Stream::Tcp(hbb_common::tcp::FramedStream::from(accepted, addr)));
    assert!(io.single_mut().is_some());
    io.ensure_multipath(Role::Server, PathKind::Tcp, mpsc::unbounded_channel().0);
    let ((extra, _), _x) = pair();
    assert!(io.add_path(PathId(2), PathKind::Tcp, extra, None));
    assert!(io.single_mut().is_none());
    // The login path goes on carrying the session, now through the mux.
    peer.send_raw(b"hello".to_vec()).await.unwrap();
    assert_eq!(&io.next().await.unwrap().unwrap()[..], b"hello");
    io.send_raw(b"back".to_vec()).await.unwrap();
    assert_eq!(&peer.next().await.unwrap().unwrap()[..], b"back");
}

// ---- what the session code does through a `SessionIo::Multipath` ----

use base::message_proto::{message, Message, TestDelay};
use hbb_common::protobuf::Message as _;

async fn next_msg(m: &mut SessionMux) -> Message {
    let b = timeout(Duration::from_secs(5), m.next()).await.unwrap().unwrap().unwrap();
    Message::parse_from_bytes(&b).unwrap()
}

#[tokio::test]
async fn test_delay_round_trips_over_the_mux_before_and_after_the_switch() {
    let d = duo(fast());
    let (mut cio, mut s) = (SessionIo::Multipath(d.c), d.s);
    for after_switch in [false, true] {
        if after_switch {
            let ((ca, _), (sa, _)) = pair();
            if let SessionIo::Multipath(c) = &cio {
                c.add_path(PathId(2), PathKind::Tcp, ca, None);
            }
            s.add_path(PathId(2), PathKind::Tcp, sa, None);
            sleep(Duration::from_millis(100)).await; // the switch commits
        }
        // The controlled side sent a probe; the client's reply path is the Interface's.
        let probe = TestDelay { time: 42, from_client: false, ..Default::default() };
        crate::client::handle_test_delay(probe, &mut cio).await;
        let got = next_msg(&mut s).await;
        match got.union {
            Some(message::Union::TestDelay(t)) => assert_eq!(t.time, 42),
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn a_file_read_job_runs_through_the_mux() {
    use base::fs::{DataSource, JobType, TransferJob};
    let dir = std::env::temp_dir().join(format!("mp-fs-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.bin");
    std::fs::write(&file, b"hello over the mux").unwrap();
    let d = duo(fast());
    let (mut cio, mut s) = (SessionIo::Multipath(d.c), d.s);
    let mut jobs = vec![TransferJob::new_read(
        1,
        JobType::Generic,
        String::new(),
        DataSource::FilePath(file.clone()),
        0,
        false,
        false,
        false,
    )
    .unwrap()];
    let mut data = Vec::new();
    for _ in 0..20 {
        cio.handle_read_jobs(&mut jobs).await.unwrap();
        while let Ok(Some(Ok(b))) = timeout(Duration::from_millis(50), s.next()).await {
            let m = Message::parse_from_bytes(&b).unwrap();
            if let Some(message::Union::FileResponse(r)) = m.union {
                if let Some(base::message_proto::file_response::Union::Block(b)) = r.union {
                    data.extend_from_slice(&b.data);
                }
            }
        }
        if !data.is_empty() {
            break;
        }
    }
    assert_eq!(data, b"hello over the mux");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn which_events_move_the_video_direction() {
    use super::path::Direction::*;
    let out = MuxEvent::OutSwitched { to: PathId(2), kind: PathKind::Tcp };
    let inn = MuxEvent::InSwitched { to: PathId(2), kind: PathKind::Tcp };
    let fell = |d| MuxEvent::FellBack { dir: d, to: PathId(1) };
    // The server sends the video: its own switch and the fall-back of S2C move it.
    assert!(out.moves(Role::Server, ServerToClient));
    assert!(!inn.moves(Role::Server, ServerToClient));
    assert!(fell(ServerToClient).moves(Role::Server, ServerToClient));
    assert!(!fell(ClientToServer).moves(Role::Server, ServerToClient));
    // The client receives it: the peer's marker moves it.
    assert!(inn.moves(Role::Client, ServerToClient));
    assert!(!out.moves(Role::Client, ServerToClient));
}

// What the server does when its sending path changes: the queued video is dropped (and key frames
// are asked through the existing refresh path), so what follows on the new path starts fresh.
#[tokio::test]
async fn stale_video_is_dropped_when_the_sending_path_changes() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    for i in 0..5 {
        tx.send(i).unwrap();
    }
    assert_eq!(drain_stale(&mut rx), 5);
    tx.send(99).unwrap(); // the first frame after the change
    assert_eq!(rx.recv().await, Some(99));
}

#[tokio::test]
async fn the_server_event_for_the_video_direction_arrives_after_the_commit() {
    let mut d = duo(fast());
    let _ = add_direct(&d);
    // The server's sending direction (the video) moved: this is what makes it drop and refresh.
    loop {
        let e = event(&mut d.es).await;
        if e.moves(Role::Server, super::path::Direction::ServerToClient) {
            break;
        }
    }
    // Everything sent after it is on the new path, in order.
    d.s.send_bytes(Bytes::from("key-frame")).await.unwrap();
    assert_eq!(recv_n(&mut d.c, 1).await, ["key-frame"]);
}
