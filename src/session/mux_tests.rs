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
    actor::{self, Timing},
    mux::*,
    path::{PathId, PathKind},
};

/// What an end of a link remembers, for the test to look at.
#[derive(Default)]
struct Log {
    written: Mutex<Vec<Bytes>>,
    events: Mutex<Vec<String>>,
    swallow_control: AtomicBool,
    /// After this long without traffic either way the link is closed (a relay server's idle timeout).
    idle_limit: Mutex<Option<Duration>>,
    /// A message arriving slowly: its bytes show in `pending_rx_bytes`, and it is delivered at the
    /// end (never, if there is none).
    trickle: Mutex<Option<Trickle>>,
    /// Writes are accepted and go nowhere (a path whose packets are dropped).
    mute_writes: AtomicBool,
    /// Switch markers (not acks) are lost on reading.
    swallow_markers: AtomicBool,
    /// Senders kept so that the peer's reading never sees this end close (a path whose closing
    /// the transport does not show).
    keep: Mutex<Vec<mpsc::UnboundedSender<BytesMut>>>,
    /// Reading stalls while set (a link that holds everything back, in order).
    stall: AtomicBool,
    /// Writes hang until `fail` is notified, and then fail.
    block_writes: AtomicBool,
    fail: tokio::sync::Notify,
    /// Set when the end is dropped (its path task ended).
    dropped: AtomicBool,
    send_timeouts: Mutex<Vec<u64>>,
    /// Reading hands on one message per this many milliseconds (a slow link: what is queued
    /// behind it, probes included, waits its turn; the writing end is not held back).
    delay_ms: std::sync::atomic::AtomicU64,
    progress: Mutex<Option<u64>>,
    /// Each write takes this many milliseconds (a busy writer).
    write_delay_ms: std::sync::atomic::AtomicU64,
    lingers: AtomicUsize,
}

impl Drop for End {
    fn drop(&mut self) {
        self.log.dropped.store(true, Ordering::SeqCst);
    }
}

struct Trickle {
    start: tokio::time::Instant,
    bytes_per_s: u64,
    /// The bytes stop coming after this long.
    stop_after: Option<Duration>,
    /// The message is whole at this time after the start.
    deliver_at: Option<Duration>,
    frame_len: usize,
}

struct End {
    /// When the link last carried anything either way (shared by its two ends), and the idle
    /// time after which a relay server would close it.
    activity: Arc<Mutex<tokio::time::Instant>>,
    tx: mpsc::UnboundedSender<BytesMut>,
    rx: mpsc::UnboundedReceiver<BytesMut>,
    log: Arc<Log>,
    /// A message taken from the link and not handed on yet (a slow link): reading must survive
    /// being cancelled (the path task selects between reading and writing), so it waits here.
    stash: Option<(tokio::time::Instant, BytesMut)>,
}

fn pair() -> ((End, Arc<Log>), (End, Arc<Log>)) {
    let (a_tx, b_rx) = mpsc::unbounded_channel();
    let (b_tx, a_rx) = mpsc::unbounded_channel();
    let (la, lb) = (Arc::new(Log::default()), Arc::new(Log::default()));
    let activity = Arc::new(Mutex::new(tokio::time::Instant::now()));
        (
        (End { activity: activity.clone(), tx: a_tx, rx: a_rx, log: la.clone(), stash: None }, la),
        (End { activity, tx: b_tx, rx: b_rx, log: lb.clone(), stash: None }, lb),
    )
}

fn is_marker(b: &[u8]) -> bool {
    use base::message_proto::multipath_message::Union;
    is_control(b)
        && Message::parse_from_bytes(b).ok().is_some_and(|m| {
            matches!(
                super::wire::multipath(&m).and_then(|m| m.union.as_ref()),
                Some(Union::SwitchMarker(mk)) if !mk.abort
            )
        })
}

fn is_control(b: &[u8]) -> bool {
    b.len() >= 2 && b[0] == 0xA2 && b[1] == 0x06
}

impl PathIo for End {
    fn send_message(&mut self, bytes: Bytes) -> BoxFuture<'_, ResultType<()>> {
        Box::pin(async move {
            if self.log.block_writes.load(Ordering::SeqCst) {
                self.log.fail.notified().await;
                return Err(anyhow!("write timed out"));
            }
            let wd = self.log.write_delay_ms.load(Ordering::SeqCst);
            if wd > 0 {
                sleep(Duration::from_millis(wd)).await;
            }
            self.log.written.lock().unwrap().push(bytes.clone());
            *self.activity.lock().unwrap() = tokio::time::Instant::now();
            if self.log.mute_writes.load(Ordering::SeqCst) {
                return Ok(());
            }
            self.tx.send(BytesMut::from(&bytes[..])).map_err(|_| anyhow!("peer gone"))
        })
    }

    fn next_message(&mut self) -> BoxFuture<'_, Option<Result<BytesMut, io::Error>>> {
        Box::pin(async move {
            if let Some((at, _)) = &self.stash {
                tokio::time::sleep_until(*at).await;
                return self.stash.take().map(|(_, m)| Ok(m));
            }
            loop {
                // A message that is still coming in.
                let tr = self.log.trickle.lock().unwrap().as_ref().map(|t| (t.start, t.deliver_at, t.frame_len));
                if let Some((start, deliver_at, len)) = tr {
                    match deliver_at {
                        Some(at) => {
                            tokio::time::sleep_until(start + at).await;
                            *self.log.trickle.lock().unwrap() = None;
                            return Some(Ok(BytesMut::from(&vec![0u8; len][..])));
                        }
                        None => std::future::pending::<()>().await,
                    }
                }
                while self.log.stall.load(Ordering::SeqCst) {
                    sleep(Duration::from_millis(5)).await;
                }
                // A relay server closes a link that has been idle both ways for too long.
                let idle = *self.log.idle_limit.lock().unwrap();
                let m = match idle {
                    Some(limit) => {
                        let at = *self.activity.lock().unwrap() + limit;
                        match tokio::time::timeout_at(at, self.rx.recv()).await {
                            Ok(m) => m?,
                            Err(_) if *self.activity.lock().unwrap() + limit > tokio::time::Instant::now() => continue,
                            Err(_) => return None,
                        }
                    }
                    None => self.rx.recv().await?,
                };
                *self.activity.lock().unwrap() = tokio::time::Instant::now();
                // The peer asked for its control frames to be lost on this link (our log tells).
                if self.log.swallow_control.load(Ordering::SeqCst) && is_control(&m) {
                    continue;
                }
                if self.log.swallow_markers.load(Ordering::SeqCst) && is_marker(&m) {
                    continue;
                }
                // A slow link: what arrives is handed on one message per `delay_ms`, in order.
                let delay = self.log.delay_ms.load(Ordering::SeqCst);
                if delay > 0 {
                    let at = tokio::time::Instant::now() + Duration::from_millis(delay);
                    self.stash = Some((at, m));
                    tokio::time::sleep_until(at).await;
                    return self.stash.take().map(|(_, m)| Ok(m));
                }
                return Some(Ok(m));
            }
        })
    }

    fn set_send_timeout(&mut self, ms: u64) {
        self.log.send_timeouts.lock().unwrap().push(ms);
    }

    fn pending_rx_bytes(&self) -> usize {
        match &*self.log.trickle.lock().unwrap() {
            Some(t) => {
                let el = t.start.elapsed();
                let el = t.stop_after.map_or(el, |s| el.min(s));
                (el.as_secs_f64() * t.bytes_per_s as f64) as usize
            }
            None => 0,
        }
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
    Timing { ack_timeout: Duration::from_millis(300), ..Timing::default() }
}

struct Duo {
    c: SessionMux,
    s: SessionMux,
    ec: mpsc::UnboundedReceiver<MuxEvent>,
    es: mpsc::UnboundedReceiver<MuxEvent>,
    relay_logs: (Arc<Log>, Arc<Log>),
}

/// Like `pair`, but neither end's closing is ever seen by the other.
fn pair_no_eof() -> ((End, Arc<Log>), (End, Arc<Log>)) {
    let ((a, la), (b, lb)) = pair();
    la.keep.lock().unwrap().push(a.tx.clone());
    lb.keep.lock().unwrap().push(b.tx.clone());
    ((a, la), (b, lb))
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
async fn the_relay_stays_as_a_warm_standby_after_the_switch() {
    let mut d = duo(fast());
    let _ = add_direct(&d);
    let mut n = 0;
    while n < 2 {
        let e = event(&mut d.ec).await;
        if matches!(e, MuxEvent::OutSwitched { .. } | MuxEvent::InSwitched { .. }) {
            n += 1;
        }
    }
    sleep(Duration::from_millis(600)).await;
    assert_eq!((d.c.path_count(), d.s.path_count()), (2, 2), "the relay was kept");
    let data_on_relay = |l: &Log| l.written.lock().unwrap().iter().filter(|b| !is_control(b)).count();
    let before = data_on_relay(&d.relay_logs.0);
    // The session goes on over the direct path, and the relay carries nothing of it.
    d.c.send_bytes(Bytes::from("x")).await.unwrap();
    d.s.send_bytes(Bytes::from("y")).await.unwrap();
    assert_eq!(recv_n(&mut d.s, 1).await, ["x"]);
    assert_eq!(recv_n(&mut d.c, 1).await, ["y"]);
    assert_eq!(data_on_relay(&d.relay_logs.0), before);
}

#[tokio::test]
async fn a_new_path_that_dies_right_after_the_switch_sends_the_session_back_to_the_relay() {
    let mut d = duo(fast());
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
    let ((extra, _), _x) = pair();
    let init = MuxInit { role: Role::Server, initial: PathKind::Tcp, version: 1, initial_guard: None, events: mpsc::unbounded_channel().0, replay: Vec::new() };
    assert!(io.add_path(init, PathId(2), PathKind::Tcp, extra, None));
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
    let fell = |d| MuxEvent::FellBack { dir: d, to: PathId(1), kind: PathKind::Relay };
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


// ---- review fixes ----

/// A pair of muxes on one relay path of the given kind, with a second path of `kind2` added.
fn duo_kind(kind: PathKind, t: Timing) -> (Duo, (Arc<Log>, Arc<Log>)) {
    let ((ca, la), (sa, lb)) = pair();
    let ((etc, ec), (ets, es)) = (mpsc::unbounded_channel(), mpsc::unbounded_channel());
    let d = Duo {
        c: SessionMux::with_timing(Role::Client, kind, ca, etc, t),
        s: SessionMux::with_timing(Role::Server, kind, sa, ets, t),
        ec,
        es,
        relay_logs: (la, lb),
    };
    let ((ca, l2a), (sa, l2b)) = pair();
    d.c.add_path(PathId(2), PathKind::Tcp, ca, None);
    d.s.add_path(PathId(2), PathKind::Tcp, sa, None);
    (d, (l2a, l2b))
}

#[tokio::test]
async fn a_marker_that_arrives_after_the_sender_gave_up_is_undone_and_nothing_is_lost() {
    let mut d = duo(fast());
    // The server's reading of the relay stalls: the marker (and all behind it) is late.
    d.relay_logs.1.stall.store(true, Ordering::SeqCst);
    let _ = add_direct(&d);
    sleep(Duration::from_millis(20)).await;
    for i in 0..5 {
        d.c.send_bytes(Bytes::from(format!("k{i}"))).await.unwrap();
    }
    sleep(Duration::from_millis(500)).await; // the client gives the switch up (300 ms)
    d.c.send_bytes(Bytes::from("k5")).await.unwrap();
    // Now the link delivers: marker, abort, then the held messages and k5, in order.
    d.relay_logs.1.stall.store(false, Ordering::SeqCst);
    assert_eq!(recv_n(&mut d.s, 6).await, ["k0", "k1", "k2", "k3", "k4", "k5"]);
    // Both ends are on the relay; a later switch (epoch 2) works.
    sleep(Duration::from_millis(100)).await;
    let ((ca, _), (sa, _)) = pair();
    d.c.add_path(PathId(3), PathKind::Tcp, ca, None);
    d.s.add_path(PathId(3), PathKind::Tcp, sa, None);
    loop {
        if matches!(event(&mut d.ec).await, MuxEvent::OutSwitched { to: PathId(3), .. }) {
            break;
        }
    }
    d.c.send_bytes(Bytes::from("after")).await.unwrap();
    assert_eq!(recv_n(&mut d.s, 1).await, ["after"]);
}

#[tokio::test]
async fn when_the_old_path_dies_mid_switch_what_the_new_path_held_is_not_lost() {
    let mut d = duo(fast());
    // The server never sees the marker; the client's relay goes away mid-switch.
    d.relay_logs.1.swallow_control.store(true, Ordering::SeqCst);
    let _ = add_direct(&d);
    sleep(Duration::from_millis(20)).await;
    for i in 0..3 {
        d.c.send_bytes(Bytes::from(format!("k{i}"))).await.unwrap();
    }
    sleep(Duration::from_millis(30)).await;
    d.c.close_path_for_test(PathId(1));
    // The held messages go out on the new path and arrive while the server still has the relay
    // as its inbound path: they are held there, and released when it falls back.
    assert_eq!(recv_n(&mut d.s, 3).await, ["k0", "k1", "k2"]);
}

#[test]
fn the_controlled_side_lets_go_of_input_when_its_input_path_broke() {
    use super::path::Direction::*;
    let fell = |d| MuxEvent::FellBack { dir: d, to: PathId(1), kind: PathKind::Relay };
    let sw = MuxEvent::OutSwitched { to: PathId(2), kind: PathKind::Tcp };
    let isw = MuxEvent::InSwitched { to: PathId(2), kind: PathKind::Tcp };
    assert!(fell(ClientToServer).may_have_lost_input(Role::Server));
    assert!(!fell(ServerToClient).may_have_lost_input(Role::Server), "that is the video");
    assert!(!sw.may_have_lost_input(Role::Server));
    assert!(!isw.may_have_lost_input(Role::Server), "a clean switch loses nothing");
    assert!(fell(ServerToClient).may_have_lost_input(Role::Client));
}

#[tokio::test]
async fn a_dead_path_is_noticed_while_the_session_takes_no_messages() {
    let (mut d, (_l2a, _l2b)) = duo_kind(PathKind::Tcp, fast());
    // The client's path 1 will not write: what it is given piles up.
    d.relay_logs.0.block_writes.store(true, Ordering::SeqCst);
    let big = Bytes::from(vec![7u8; 1024 * 1024]);
    let mut sent = 0;
    while timeout(Duration::from_millis(200), d.c.send_bytes(big.clone())).await.is_ok() {
        sent += 1;
        assert!(sent < 500, "the writer's limit must stop the session's sends");
    }
    // The server sends more than the client's queue holds, and the client does not read it:
    // the actor has an overflow and stops reading messages.
    for i in 0..150 {
        d.s.send_bytes(Bytes::from(format!("s{i}"))).await.unwrap();
    }
    sleep(Duration::from_millis(100)).await;
    // The write times out: the path ends. The end must be seen in spite of all that.
    d.relay_logs.0.fail.notify_one();
    let mut fell = false;
    for _ in 0..10 {
        if matches!(event(&mut d.ec).await, MuxEvent::FellBack { dir, to: PathId(2), .. } if dir == Role::Client.out_dir()) {
            fell = true;
            break;
        }
    }
    assert!(fell, "the client fell back to path 2 while its inbound side was backed up");
    // And the session is usable again: sends flow on path 2 and reach the server.
    timeout(Duration::from_secs(2), d.c.send_bytes(Bytes::from("alive"))).await.unwrap().unwrap();
    // What was queued behind the dead writer comes first (on path 2), then this.
    loop {
        let m = recv_n(&mut d.s, 1).await;
        if m[0] == "alive" {
            break;
        }
    }
}

#[tokio::test]
async fn dropping_the_mux_ends_a_path_task_stuck_in_a_write() {
    let ((a, la), (_b, _)) = pair();
    la.block_writes.store(true, Ordering::SeqCst);
    let mut m = SessionMux::new(Role::Client, PathKind::Tcp, a, mpsc::unbounded_channel().0);
    m.send_bytes(Bytes::from("stuck")).await.unwrap();
    sleep(Duration::from_millis(50)).await;
    assert!(!la.dropped.load(Ordering::SeqCst), "the stream is held by the stuck write");
    drop(m);
    sleep(Duration::from_millis(100)).await;
    assert!(la.dropped.load(Ordering::SeqCst), "the stream was released with the mux");
}

#[tokio::test]
async fn the_switch_hold_is_capped_in_bytes() {
    let mut t = fast();
    t.hold_bytes = 2_000;
    let mut d = duo(t);
    d.relay_logs.1.stall.store(true, Ordering::SeqCst); // no ack comes
    let _ = add_direct(&d);
    sleep(Duration::from_millis(20)).await;
    let msg = Bytes::from(vec![1u8; 600]);
    let mut accepted = 0;
    while timeout(Duration::from_millis(50), d.c.send_bytes(msg.clone())).await.is_ok() {
        accepted += 1;
        assert!(accepted < 400);
    }
    // Held: the cap's worth, and what the session's own queue (64) takes; not unbounded.
    assert!(accepted < 100, "{accepted}");
    // The switch is given up: the rest is let in and everything is delivered.
    sleep(Duration::from_millis(400)).await;
    d.relay_logs.1.stall.store(false, Ordering::SeqCst);
    d.c.send_bytes(Bytes::from("end")).await.unwrap();
    let got = recv_n(&mut d.s, accepted + 1).await;
    assert_eq!(got.last().unwrap(), "end");
}

/// An injector into what a link end reads, to hand the mux frames no honest peer would write.
fn injectable() -> (End, Arc<Log>, mpsc::UnboundedSender<BytesMut>, End, Arc<Log>) {
    let (a_tx, b_rx) = mpsc::unbounded_channel();
    let (b_tx, a_rx) = mpsc::unbounded_channel();
    let inject_a = b_tx.clone();
    let (la, lb) = (Arc::new(Log::default()), Arc::new(Log::default()));
    (
        End { activity: Arc::new(Mutex::new(tokio::time::Instant::now())), tx: a_tx, rx: a_rx, log: la.clone(), stash: None },
        la,
        inject_a,
        End { activity: Arc::new(Mutex::new(tokio::time::Instant::now())), tx: b_tx, rx: b_rx, log: lb.clone(), stash: None },
        lb,
    )
}

#[tokio::test]
async fn a_marker_that_names_another_path_than_it_came_on_is_refused() {
    use super::{path::Direction, wire};
    let (a, _, inject, _peer_end, _) = injectable();
    let mut m = SessionMux::new(Role::Server, PathKind::Tcp, a, mpsc::unbounded_channel().0);
    let (x, _, inject_x, _px, _) = injectable();
    m.add_path(PathId(2), PathKind::Tcp, x, None);
    sleep(Duration::from_millis(30)).await;
    // A marker on path 1 that says it was written on path 7.
    let bad = wire::switch_marker(Direction::ClientToServer, 1, PathId(7), PathId(2));
    inject.send(BytesMut::from(&bad.write_to_bytes().unwrap()[..])).unwrap();
    inject_x.send(BytesMut::from(&b"on-two"[..])).unwrap();
    inject.send(BytesMut::from(&b"on-one"[..])).unwrap();
    assert_eq!(recv_n(&mut m, 1).await, ["on-one"]);
    assert!(timeout(Duration::from_millis(100), m.next()).await.is_err(), "path 2 stays held");
}

#[tokio::test]
async fn an_ack_on_the_wrong_path_does_not_commit_the_switch() {
    use super::wire;
    let mut d = duo(fast());
    d.relay_logs.1.stall.store(true, Ordering::SeqCst); // the real ack never comes
    let ((ca, _), _y) = pair();
    // Path 2 of the client is one we can inject into.
    let (x, _, inject_x, _px, _) = injectable();
    let _ = ca;
    d.c.add_path(PathId(2), PathKind::Tcp, x, None);
    sleep(Duration::from_millis(30)).await;
    let ack = wire::switch_marker_ack(Role::Client.out_dir(), 1);
    inject_x.send(BytesMut::from(&ack.write_to_bytes().unwrap()[..])).unwrap();
    sleep(Duration::from_millis(100)).await;
    while let Ok(e) = d.ec.try_recv() {
        assert!(!matches!(e, MuxEvent::OutSwitched { .. }), "committed on a forged ack: {e:?}");
    }
}

// ---- the review of field run 4: switches of the two directions meet ----

/// What both ends see once things have settled: where each direction is.
fn settled(d: &Duo) -> ((PathId, PathId), (PathId, PathId)) {
    (d.c.active_paths(), d.s.active_paths())
}

/// Both ends keep sending numbered messages while the paths come and go; nothing may be lost,
/// repeated or reordered in either direction.
async fn exchange(d: &mut Duo, from: usize, n: usize, got_c: &mut Vec<String>, got_s: &mut Vec<String>) {
    for i in from..from + n {
        d.c.send_bytes(Bytes::from(format!("c{i}"))).await.unwrap();
        d.s.send_bytes(Bytes::from(format!("s{i}"))).await.unwrap();
        sleep(Duration::from_millis(3)).await;
        while let Ok(Some(Ok(b))) = timeout(Duration::ZERO, d.s.next()).await {
            got_s.push(String::from_utf8(b.to_vec()).unwrap());
        }
        while let Ok(Some(Ok(b))) = timeout(Duration::ZERO, d.c.next()).await {
            got_c.push(String::from_utf8(b.to_vec()).unwrap());
        }
    }
}

async fn finish(d: &mut Duo, total: usize, mut got_c: Vec<String>, mut got_s: Vec<String>) {
    got_s.extend(recv_n(&mut d.s, total - got_s.len()).await);
    got_c.extend(recv_n(&mut d.c, total - got_c.len()).await);
    assert_eq!(got_s, (0..total).map(|i| format!("c{i}")).collect::<Vec<_>>(), "client to server");
    assert_eq!(got_c, (0..total).map(|i| format!("s{i}")).collect::<Vec<_>>(), "server to client");
}

#[tokio::test]
async fn the_controlled_side_starting_its_switch_before_it_took_the_controllers_marker() {
    // (a) the server has the path and begins its own switch first; the client's marker comes later.
    let mut d = duo(fast());
    let (mut gc, mut gs) = (Vec::new(), Vec::new());
    exchange(&mut d, 0, 10, &mut gc, &mut gs).await;
    let ((sa, _la), (ca, _lb)) = pair();
    d.s.add_path(PathId(2), PathKind::Tcp, sa, None);
    sleep(Duration::from_millis(100)).await;
    d.c.add_path(PathId(2), PathKind::Tcp, ca, None);
    exchange(&mut d, 10, 40, &mut gc, &mut gs).await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(settled(&d), ((PathId(2), PathId(2)), (PathId(2), PathId(2))));
    exchange(&mut d, 50, 10, &mut gc, &mut gs).await;
    finish(&mut d, 60, gc, gs).await;
    assert_eq!((d.c.path_count(), d.s.path_count()), (2, 2), "no path was closed under a direction");
}

#[tokio::test]
async fn the_controlled_side_starting_its_switch_after_it_took_the_controllers_marker() {
    // (b) the client's marker is in before the server has the path (it waits), so the server's
    // own switch begins after its inbound moved.
    let mut d = duo(fast());
    let (mut gc, mut gs) = (Vec::new(), Vec::new());
    exchange(&mut d, 0, 10, &mut gc, &mut gs).await;
    let ((ca, _la), (sa, _lb)) = pair();
    d.c.add_path(PathId(2), PathKind::Tcp, ca, None);
    sleep(Duration::from_millis(100)).await;
    d.s.add_path(PathId(2), PathKind::Tcp, sa, None);
    exchange(&mut d, 10, 40, &mut gc, &mut gs).await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(settled(&d), ((PathId(2), PathId(2)), (PathId(2), PathId(2))));
    exchange(&mut d, 50, 10, &mut gc, &mut gs).await;
    finish(&mut d, 60, gc, gs).await;
    assert_eq!((d.c.path_count(), d.s.path_count()), (2, 2));
}

#[tokio::test]
async fn a_marker_that_comes_after_the_other_side_gave_up_leaves_both_on_the_old_path() {
    // (c) the client reads nothing from the relay while the server's switch is out, so the
    // server gives up (and takes its path away); the client's own marker comes after that.
    let mut d = duo(fast());
    d.relay_logs.0.stall.store(true, Ordering::SeqCst);
    let (mut gc, mut gs) = (Vec::new(), Vec::new());
    let ((sa, _la), (ca, _lb)) = pair();
    d.s.add_path(PathId(2), PathKind::Tcp, sa, None);
    for i in 0..6 {
        d.s.send_bytes(Bytes::from(format!("s{i}"))).await.unwrap();
    }
    sleep(Duration::from_millis(500)).await; // the server gave its switch up and closed path 2
    assert_eq!(d.s.path_count(), 1);
    d.c.add_path(PathId(2), PathKind::Tcp, ca, None);
    sleep(Duration::from_millis(50)).await;
    d.relay_logs.0.stall.store(false, Ordering::SeqCst);
    for i in 0..6 {
        d.c.send_bytes(Bytes::from(format!("c{i}"))).await.unwrap();
    }
    sleep(Duration::from_millis(600)).await;
    exchange(&mut d, 6, 10, &mut gc, &mut gs).await;
    // Both ends agree, and it is the old path: the client's switch could not stand without a path.
    let (c, s) = settled(&d);
    assert_eq!((c, s), ((PathId(1), PathId(1)), (PathId(1), PathId(1))));
    // What was sent before the stall ended is all there, in order, on both sides.
    let want_c: Vec<String> = (0..16).map(|i| format!("s{i}")).collect();
    let want_s: Vec<String> = (0..16).map(|i| format!("c{i}")).collect();
    gs.extend(recv_n(&mut d.s, 16 - gs.len()).await);
    gc.extend(recv_n(&mut d.c, 16 - gc.len()).await);
    assert_eq!(gs, want_s);
    assert_eq!(gc, want_c);
}

#[tokio::test]
async fn giving_a_switch_up_does_not_close_a_path_the_other_direction_uses() {
    // The client never sees the server's marker, so the server's switch is given up; the
    // client's own already moved to the new path, which the server must therefore keep.
    let mut d = duo(fast());
    d.relay_logs.0.swallow_markers.store(true, Ordering::SeqCst);
    let (_, _) = add_direct(&d);
    sleep(Duration::from_millis(700)).await;
    assert_eq!(d.s.active_paths(), (PathId(1), PathId(2)), "server sends on the relay, takes on 2");
    assert_eq!(d.s.path_count(), 2, "path 2 stays, the client sends on it");
    assert_eq!(d.c.active_paths().0, PathId(2));
    // The client's data still arrives, and the server's goes on the relay.
    for i in 0..5 {
        d.c.send_bytes(Bytes::from(format!("c{i}"))).await.unwrap();
        d.s.send_bytes(Bytes::from(format!("s{i}"))).await.unwrap();
    }
    assert_eq!(recv_n(&mut d.s, 5).await, ["c0", "c1", "c2", "c3", "c4"]);
    assert_eq!(recv_n(&mut d.c, 5).await, ["s0", "s1", "s2", "s3", "s4"]);
}

// A peer that began a switch the moment it had the new path reaches a session that is still a
// plain stream: its marker is kept and the switch completes when the mux comes (the field's
// four failures out of five).
#[tokio::test]
async fn a_marker_that_comes_before_the_mux_exists_is_kept_and_the_switch_completes() {
    use hbb_common::Stream;
    for keep_early in [true, false] {
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false).await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let peer = hbb_common::socket_client::connect_tcp(host, 3000).await.unwrap();
        let (accepted, addr) = listener.accept().await.unwrap();
        let served = Stream::Tcp(hbb_common::tcp::FramedStream::from(accepted, addr));
        let (ets, mut es) = mpsc::unbounded_channel();
        let server = SessionMux::with_timing(Role::Server, PathKind::Relay, served, ets, fast());
        // The client is still a plain stream.
        let mut client = SessionIo::from(peer);
        let ((sa, _), (ca, _)) = pair();
        server.add_path(PathId(2), PathKind::Tcp, sa, None); // the server switches at once
        let mut early = EarlyControl::default();
        let frame = timeout(Duration::from_secs(2), client.next()).await.unwrap().unwrap().unwrap();
        assert_eq!(early.offer(&frame), Offered::Kept, "it is a control frame");
        // The client has the second path now and becomes a mux.
        let (ect, mut ec) = mpsc::unbounded_channel();
        let init = MuxInit {
            role: Role::Client,
            initial: PathKind::Relay,
            version: 1,
            initial_guard: None,
            events: ect,
            replay: if keep_early { early.take() } else { Vec::new() },
        };
        assert!(client.add_path(init, PathId(2), PathKind::Tcp, ca, None));
        let moved = timeout(Duration::from_secs(1), async {
            loop {
                if let Some(MuxEvent::InSwitched { .. }) = ec.recv().await {
                    return true;
                }
            }
        })
        .await
        .is_ok();
        assert_eq!(moved, keep_early, "the replayed marker moves the inbound path (kept: {keep_early})");
        if keep_early {
            let out = timeout(Duration::from_secs(1), async {
                loop {
                    if let Some(MuxEvent::OutSwitched { .. }) = es.recv().await {
                        return true;
                    }
                }
            })
            .await
            .is_ok();
            assert!(out, "the server's switch was acked and committed");
        }
    }
}

// ---- liveness: a direct path that goes silent, a relay kept as standby ----

impl Log {
    /// Nothing gets through this end any more, either way.
    fn blackhole(&self) {
        self.stall.store(true, Ordering::SeqCst);
        self.mute_writes.store(true, Ordering::SeqCst);
    }
}

/// Waits until both directions of both ends have moved to the direct path.
async fn until_switched(d: &mut Duo) {
    let mut seen = [false; 4];
    while !seen.iter().all(|x| *x) {
        tokio::select! {
            Some(e) = d.ec.recv() => match e {
                MuxEvent::OutSwitched { .. } => seen[0] = true,
                MuxEvent::InSwitched { .. } => seen[1] = true,
                _ => {}
            },
            Some(e) = d.es.recv() => match e {
                MuxEvent::OutSwitched { .. } => seen[2] = true,
                MuxEvent::InSwitched { .. } => seen[3] = true,
                _ => {}
            },
        }
    }
}

/// Messages sent after the fall-back arrive once and in order, both ways.
async fn works_on_the_relay_again(d: &mut Duo) {
    for i in 0..20 {
        d.c.send_bytes(Bytes::from(format!("c{i}"))).await.unwrap();
        d.s.send_bytes(Bytes::from(format!("s{i}"))).await.unwrap();
    }
    assert_eq!(recv_n(&mut d.s, 20).await, (0..20).map(|i| format!("c{i}")).collect::<Vec<_>>());
    assert_eq!(recv_n(&mut d.c, 20).await, (0..20).map(|i| format!("s{i}")).collect::<Vec<_>>());
}

#[tokio::test(start_paused = true)]
async fn a_direct_path_that_goes_silent_long_after_the_switch_sends_both_directions_back_to_the_relay() {
    let mut d = duo(fast());
    let (lc, ls) = add_direct(&d);
    until_switched(&mut d).await;
    sleep(Duration::from_secs(10)).await;
    assert_eq!(settled(&d), ((PathId(2), PathId(2)), (PathId(2), PathId(2))));
    let t = tokio::time::Instant::now();
    lc.blackhole();
    ls.blackhole();
    sleep(Duration::from_secs(4)).await;
    assert_eq!(settled(&d), ((PathId(1), PathId(1)), (PathId(1), PathId(1))), "back on the relay");
    assert!(t.elapsed() < Duration::from_secs(5));
    assert_eq!((d.c.path_count(), d.s.path_count()), (1, 1));
    works_on_the_relay_again(&mut d).await;
}

#[tokio::test(start_paused = true)]
async fn a_direct_path_that_goes_silent_half_a_second_after_the_commit_does_the_same() {
    let mut d = duo(fast());
    let (lc, ls) = add_direct(&d);
    until_switched(&mut d).await;
    sleep(Duration::from_millis(500)).await;
    lc.blackhole();
    ls.blackhole();
    sleep(Duration::from_secs(4)).await;
    assert_eq!(settled(&d), ((PathId(1), PathId(1)), (PathId(1), PathId(1))));
    works_on_the_relay_again(&mut d).await;
}

#[tokio::test(start_paused = true)]
async fn when_every_path_goes_silent_the_session_ends_within_seconds() {
    let mut d = duo(fast());
    let (lc, ls) = add_direct(&d);
    until_switched(&mut d).await;
    sleep(Duration::from_secs(2)).await;
    let t = tokio::time::Instant::now();
    for l in [&lc, &ls, &d.relay_logs.0, &d.relay_logs.1] {
        l.blackhole();
    }
    let r = timeout(Duration::from_secs(8), d.c.next()).await.expect("the stream ends");
    assert!(matches!(r, Some(Err(_)) | None), "{r:?}");
    assert!(t.elapsed() <= Duration::from_secs(6), "ended after {:?}", t.elapsed());
    assert!(t.elapsed() >= Duration::from_secs(3), "not before a path could be called dead");
    let r = timeout(Duration::from_secs(8), d.s.next()).await.expect("the server's stream ends too");
    assert!(matches!(r, Some(Err(_)) | None), "{r:?}");
}

#[tokio::test(start_paused = true)]
async fn the_standby_relay_is_kept_alive_by_pings_for_a_minute_without_data() {
    let mut d = duo(fast());
    // The relay server closes a link that was idle (both ways) for 30 s.
    *d.relay_logs.0.idle_limit.lock().unwrap() = Some(Duration::from_secs(30));
    *d.relay_logs.1.idle_limit.lock().unwrap() = Some(Duration::from_secs(30));
    let _ = add_direct(&d);
    until_switched(&mut d).await;
    sleep(Duration::from_secs(60)).await;
    assert_eq!((d.c.path_count(), d.s.path_count()), (2, 2), "neither the relay nor the direct path was lost");
    assert_eq!(settled(&d), ((PathId(2), PathId(2)), (PathId(2), PathId(2))));
    // The relay carried pings, about one per 10 s each way, and nothing else.
    let n = d.relay_logs.0.written.lock().unwrap().iter().filter(|b| is_control(b)).count();
    assert!(n >= 6 && n <= 40, "{n} control frames on the standby");
    // And it is the way back: the direct path dies now.
    d.c.close_path_for_test(PathId(2));
    sleep(Duration::from_secs(1)).await;
    assert_eq!(d.c.active_paths(), (PathId(1), PathId(1)));
}

#[tokio::test(start_paused = true)]
async fn a_path_given_up_on_is_let_go_by_the_peer_at_once_even_if_its_closing_does_not_show() {
    let ((ca, la), (sa, lb)) = pair();
    let ((etc, _ec), (ets, _es)) = (mpsc::unbounded_channel(), mpsc::unbounded_channel());
    let c = SessionMux::with_timing(Role::Client, PathKind::Relay, ca, etc, fast());
    let s = SessionMux::with_timing(Role::Server, PathKind::Relay, sa, ets, fast());
    let ((c2, lc2), (s2, ls2)) = pair_no_eof();
    c.add_path(PathId(2), PathKind::Tcp, c2, None);
    s.add_path(PathId(2), PathKind::Tcp, s2, None);
    sleep(Duration::from_secs(1)).await;
    assert_eq!((c.path_count(), s.path_count()), (2, 2));
    // The client hears nothing on path 2 (the server's side still hears the client for a while).
    lc2.stall.store(true, Ordering::SeqCst);
    let _ = (&la, &lb, &ls2);
    sleep(Duration::from_millis(4200)).await;
    assert_eq!(c.path_count(), 1, "the client gave the path up");
    assert_eq!(s.path_count(), 1, "and told the server, which let go at once, not after its own patience");
}

// A session that never got a second path is a plain stream: no mux, no pings.
#[tokio::test]
async fn a_single_session_sends_nothing_of_its_own() {
    use hbb_common::Stream;
    let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false).await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let mut peer = hbb_common::socket_client::connect_tcp(host, 3000).await.unwrap();
    let (accepted, addr) = listener.accept().await.unwrap();
    let io = SessionIo::from(Stream::Tcp(hbb_common::tcp::FramedStream::from(accepted, addr)));
    // Longer than the first ping would take (1 s) if there were a mux.
    assert!(timeout(Duration::from_millis(2500), peer.next()).await.is_err(), "nothing was sent");
    assert!(matches!(io, SessionIo::Single(_)));
}

// ---- liveness counts bytes arriving, not only whole messages ----

#[tokio::test(start_paused = true)]
async fn a_large_message_that_takes_six_seconds_does_not_make_a_healthy_path_look_dead() {
    let mut d = duo(fast());
    *d.relay_logs.0.trickle.lock().unwrap() = Some(Trickle {
        start: tokio::time::Instant::now(),
        bytes_per_s: 1_700_000,
        stop_after: None,
        deliver_at: Some(Duration::from_secs(6)),
        frame_len: 10_000_000,
    });
    // The only path is busy taking a 10 MB frame for 6 s (pongs wait behind it).
    let r = timeout(Duration::from_secs(10), d.c.next()).await.expect("in time").unwrap().unwrap();
    assert_eq!(r.len(), 10_000_000);
    assert_eq!(d.c.path_count(), 1, "the path was not given up on");
    d.s.send_bytes(Bytes::from("after")).await.unwrap();
    assert_eq!(recv_n(&mut d.c, 1).await, ["after"]);
}

#[tokio::test(start_paused = true)]
async fn a_path_whose_bytes_stop_for_three_seconds_is_dead_all_the_same() {
    let mut d = duo(fast());
    let t = tokio::time::Instant::now();
    *d.relay_logs.0.trickle.lock().unwrap() = Some(Trickle {
        start: t,
        bytes_per_s: 1_000_000,
        stop_after: Some(Duration::from_secs(1)), // bytes for a second, then nothing
        deliver_at: None,
        frame_len: 10_000_000,
    });
    let r = timeout(Duration::from_secs(10), d.c.next()).await.expect("the stream ends");
    assert!(matches!(r, Some(Err(_)) | None), "{r:?}");
    let el = t.elapsed();
    assert!(el >= Duration::from_secs(3) && el <= Duration::from_secs(6), "ended after {el:?}");
}

#[test]
fn the_early_control_buffer_is_bounded_and_says_so() {
    use super::wire;
    let marker = |e: u64| {
        wire::switch_marker(Role::Server.out_dir(), e, PathId(1), PathId(2)).write_to_bytes().unwrap()
    };
    let mut b = EarlyControl::default();
    for e in 1..=16 {
        assert_eq!(b.offer(&marker(e)), Offered::Kept);
    }
    assert_eq!(b.offer(&marker(17)), Offered::Dropped, "the count is capped");
    assert_eq!(b.take().len(), 16);
    // By bytes: a frame that is mostly text.
    let big = wire::path_event(PathId(2), base::message_proto::mp_path_event::Kind::Closed, &"x".repeat(70_000))
        .write_to_bytes()
        .unwrap();
    assert_eq!(b.offer(&big), Offered::Dropped);
    // What is not for the buffer is not claimed.
    assert_eq!(b.offer(b"plain business message"), Offered::NotControl);
    assert_eq!(b.offer(&marker(1)), Offered::Kept, "and it has room again");
}

#[test]
fn mp2_early_path_select_is_kept_for_v2_sessions_only() {
    let frame = super::wire::path_select(1, PathId(1), None).write_to_bytes().unwrap();
    assert_eq!(EarlyControl::default().offer(&frame), Offered::NotControl, "v1 does not know it");
    assert_eq!(EarlyControl::default().offer_v(&frame, 1), Offered::NotControl);
    let mut b = EarlyControl::default();
    assert_eq!(b.offer_v(&frame, 2), Offered::Kept);
    // The same caps as for any other early frame.
    for _ in 0..15 {
        assert_eq!(b.offer_v(&frame, 2), Offered::Kept);
    }
    assert_eq!(b.offer_v(&frame, 2), Offered::Dropped);
}

// ---- multipath phase 2 ----

fn ids(s: &PathSnapshot) -> Vec<(u32, PathKind, bool, bool)> {
    s.paths.iter().map(|p| (p.id.0, p.kind, p.out, p.inbound)).collect()
}

/// Waits (on the paused clock) until the snapshot satisfies `f`.
async fn snapshot_until(
    rx: &mut tokio::sync::watch::Receiver<PathSnapshot>,
    f: impl Fn(&PathSnapshot) -> bool,
) -> PathSnapshot {
    timeout(Duration::from_secs(5), async {
        loop {
            if f(&rx.borrow_and_update()) {
                return rx.borrow().clone();
            }
            rx.changed().await.unwrap();
        }
    })
    .await
    .expect("snapshot in time")
}

#[tokio::test(start_paused = true)]
async fn mp2_topology_tracks_attach_close() {
    bounded(async {
        let d = duo(fast());
        let mut rx = d.c.topology();
        let s = snapshot_until(&mut rx, |s| !s.paths.is_empty()).await;
        assert_eq!(ids(&s), [(1, PathKind::Relay, true, true)]);
        assert_eq!(s.free_slots, 3);
        // A direct path is attached: both directions move to it, the relay stays as a standby.
        let _ = add_direct(&d);
        let s = snapshot_until(&mut rx, |s| s.paths.iter().any(|p| p.id == PathId(2) && p.out && p.inbound)).await;
        assert_eq!(
            ids(&s),
            [(1, PathKind::Relay, false, false), (2, PathKind::Tcp, true, true)]
        );
        assert_eq!(s.free_slots, 2);
        // The direct path closes: the directions are back on the relay and the slot is free.
        d.c.close_path_for_test(PathId(2));
        let s = snapshot_until(&mut rx, |s| s.paths.len() == 1).await;
        assert_eq!(ids(&s), [(1, PathKind::Relay, true, true)]);
        assert_eq!(s.free_slots, 3);
    })
    .await
}

/// Gives a reserved place back when dropped, as a delivered path's slot does.
struct Release(std::sync::Arc<super::registry::AttachHandle>, PathId);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.release(self.1);
    }
}

#[tokio::test(start_paused = true)]
async fn mp2_initial_and_attached_slots_are_reusable() {
    bounded(async {
        use super::{bind::{server_accept, ClientBind}, registry::Registry};
        use super::auth::AttachError;
        let client = ClientBind::start(2, 2).unwrap();
        let b = super::wire::multipath(&client.message()).unwrap().bind().clone();
        let bound = server_accept(2, 2, false, &b).unwrap();
        let r = Registry::new();
        // Room for the login path and one more.
        let (reg, _rx) = r.register(bound, "peer".into(), 1, 2, PathKind::Relay, Default::default()).unwrap();
        let h = reg.handle().clone();
        let initial = h.take_initial_slot().expect("the login path's slot, once");
        assert!(h.take_initial_slot().is_none(), "handed out once");
        // Full: the login path and the second one hold the two places.
        let second = h.reserve(PathKind::Tcp).unwrap();
        assert_eq!(h.reserve(PathKind::Udp).unwrap_err(), AttachError::PathLimit);

        let ((ca, _), _k1) = pair();
        let ((cb, _), _k2) = pair();
        let (ect, _ec) = mpsc::unbounded_channel();
        let c = SessionMux::new_with(
            Role::Server, PathKind::Relay, ca, ect, Vec::new(), fast(), 2, Some(Box::new(initial)),
        );
        assert!(c.add_path(second, PathKind::Tcp, cb, Some(Box::new(Release(h.clone(), second)))));
        sleep(Duration::from_millis(50)).await;
        assert_eq!(h.path_count(), 2, "a single live login path never gives its place back early");
        assert_eq!(h.reserve(PathKind::Udp).unwrap_err(), AttachError::PathLimit);

        // The login path ends: its place is free again, the session is still registered.
        c.close_path_for_test(INITIAL_PATH);
        sleep(Duration::from_millis(50)).await;
        assert_eq!(h.path_count(), 1);
        assert!(!h.is_closing());
        // Reserve and give back far more often than the path limit (the ids only grow).
        let mut last = second;
        for _ in 0..10 {
            let id = h.reserve(PathKind::Udp).expect("a place is free again");
            assert!(id > last);
            last = id;
            h.release(id);
        }
    })
    .await
}

/// A duo whose two ends were bound at `version`.
fn duo_v(t: Timing, version: u32) -> Duo {
    let ((ca, la), (sa, lb)) = pair();
    let ((etc, ec), (ets, es)) = (mpsc::unbounded_channel(), mpsc::unbounded_channel());
    Duo {
        c: SessionMux::with_version(Role::Client, PathKind::Relay, ca, etc, t, version),
        s: SessionMux::with_version(Role::Server, PathKind::Relay, sa, ets, t, version),
        ec,
        es,
        relay_logs: (la, lb),
    }
}

/// Pings written on an end, as (path id, seq).
fn pings_written(l: &Log) -> Vec<(u32, u64)> {
    use base::message_proto::multipath_message::Union;
    l.written
        .lock()
        .unwrap()
        .iter()
        .filter(|b| is_control(b))
        .filter_map(|b| {
            let m = Message::parse_from_bytes(b).ok()?;
            match super::wire::multipath(&m)?.union.as_ref()? {
                Union::PathPing(p) => Some((p.path_id, p.seq)),
                _ => None,
            }
        })
        .collect()
}

/// Busy video from the server for `secs` seconds, the client taking it all.
async fn busy_video(d: &mut Duo, secs: u64) {
    for i in 0..secs * 100 {
        d.s.send_bytes(Bytes::from(format!("v{i}"))).await.unwrap();
        sleep(Duration::from_millis(10)).await;
        while let Ok(Some(Ok(_))) = timeout(Duration::ZERO, d.c.next()).await {}
    }
}

#[tokio::test(start_paused = true)]
async fn mp2_standby_has_fresh_samples_under_busy_video() {
    bounded(async {
        let mut d = duo_v(fast(), 2);
        let (direct_c, _) = add_direct(&d);
        // The direct path earns the session's traffic (samples, sustain); then watch ten seconds.
        busy_video(&mut d, 15).await;
        assert_eq!(d.c.active_paths().0, PathId(2), "the session is on the direct path");
        let relay_c = d.relay_logs.0.clone();
        let seqs = |l: &Log, path: u32| -> Vec<u64> {
            pings_written(l).into_iter().filter(|(p, _)| *p == path).map(|(_, s)| s).collect()
        };
        let (a0, s0) = (seqs(&direct_c, 2).len(), seqs(&relay_c, 1).len());
        let (sa0, ss0) = (d.c.probe_samples(PathId(2)), d.c.probe_samples(PathId(1)));
        busy_video(&mut d, 10).await;
        let active = seqs(&direct_c, 2);
        let standby = seqs(&relay_c, 1);
        // Active: about one a second although the path is never quiet; standby: about one per 2 s.
        assert!(active.len() - a0 >= 8, "active probes: {active:?}");
        assert!(standby.len() - s0 >= 4, "standby probes: {standby:?}");
        assert!(standby.len() - s0 <= 6, "standby is not probed like the active path: {standby:?}");
        for s in [&active, &standby] {
            assert!(s.iter().all(|x| *x != 0), "every probe has a seq of its own");
            assert!(s.windows(2).all(|w| w[0] < w[1]), "and they rise: {s:?}");
        }
        // The answers were taken, on both paths.
        assert!(d.c.probe_samples(PathId(2)) - sa0 >= 8, "{}", d.c.probe_samples(PathId(2)));
        assert!(d.c.probe_samples(PathId(1)) - ss0 >= 4, "{}", d.c.probe_samples(PathId(1)));
        // The controlled side does not probe.
        assert!(pings_written(&d.relay_logs.1).iter().all(|(_, s)| *s == 0));
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn mp2_v1_session_pings_as_before() {
    bounded(async {
        let mut d = duo_v(fast(), 1);
        let (direct_c, _) = add_direct(&d);
        until_switched(&mut d).await;
        busy_video(&mut d, 10).await;
        // The phase 1 pings: the client writes nothing, so its active path is pinged when
        // written-to-idle; the standby every 10 s; all with seq 0 and none measured.
        let active = pings_written(&direct_c);
        assert!(active.iter().all(|(_, s)| *s == 0), "{active:?}");
        let standby = pings_written(&d.relay_logs.0);
        assert!(standby.len() <= 1 && standby.iter().all(|(_, s)| *s == 0), "{standby:?}");
        assert_eq!(d.c.probe_samples(PathId(1)) + d.c.probe_samples(PathId(2)), 0);
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn mp2_busy_writer_does_not_starve_the_reader() {
    bounded(async {
        let mut d = duo_v(fast(), 2);
        // Every write on the server's relay end takes 5 ms; it is fed one message per ms, so its
        // command queue does not empty for the whole 10 s while the client keeps pinging it.
        d.relay_logs.1.write_delay_ms.store(5, Ordering::SeqCst);
        let mut got = 0usize;
        for i in 0..10_000 {
            d.s.send_bytes(Bytes::from(format!("v{i}"))).await.unwrap();
            sleep(Duration::from_millis(1)).await;
            use hbb_common::futures::FutureExt;
            while let Some(Some(Ok(_))) = d.c.next().now_or_never() {
                got += 1;
            }
            while let Some(Some(Ok(_))) = d.s.next().now_or_never() {}
            assert_eq!(d.s.path_count(), 1, "the busy side gave up its path at message {i}");
        }
        assert!(got > 0, "the stream flows");
        assert!(!pings_written(&d.relay_logs.0).is_empty(), "the client pinged");
        assert_eq!(d.s.path_count(), 1);
        assert_eq!(d.c.path_count(), 1);
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn mp2_close_is_prompt_while_the_reader_is_busy_and_stays_behind_earlier_sends() {
    bounded(async {
        let ((a, la), (mut b, _lb)) = pair();
        la.write_delay_ms.store(5, Ordering::SeqCst);
        let (ev_tx, mut ev_rx) = mpsc::channel(1);
        let (life_tx, mut life_rx) = mpsc::unbounded_channel();
        let h = spawn_path(PathId(7), a, ev_tx, life_tx, Arc::new(tokio::sync::Notify::new()));
        // The peer floods; the events are taken as they come, so the reader is always busy.
        let flood = tokio::spawn(async move {
            loop {
                if b.send_message(Bytes::from_static(b"x")).await.is_err() {
                    break;
                }
                sleep(Duration::from_millis(1)).await;
            }
        });
        let eat = tokio::spawn(async move { while ev_rx.recv().await.is_some() {} });
        for i in 0..40 {
            h.send(Bytes::from(format!("m{i}")));
        }
        h.close();
        let t = tokio::time::Instant::now();
        let life = timeout(Duration::from_secs(2), life_rx.recv()).await.expect("close is handled").unwrap();
        assert!(matches!(life.reason, CloseReason::Requested), "{:?}", life.reason);
        assert!(t.elapsed() < Duration::from_secs(1), "closed after {:?}", t.elapsed());
        // The 40 sends before the close were all written, in order.
        let w: Vec<String> = la.written.lock().unwrap().iter().map(|b| String::from_utf8(b.to_vec()).unwrap()).collect();
        assert_eq!(w, (0..40).map(|i| format!("m{i}")).collect::<Vec<_>>());
        flood.abort();
        eat.abort();
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn mp2_slow_writes_do_not_kill_a_path() {
    bounded(async {
        // The controlled side's relay takes 4 s per write; a backlog keeps it writing for 20 s+.
        // Its reads wait behind each write, yet the peer is pinging all along. The peer itself is
        // patient (its view of the slow sender is not what is tested).
        let ((ca, la), (sa, lb)) = pair();
        let ((etc, _ec), (ets, _es)) = (mpsc::unbounded_channel(), mpsc::unbounded_channel());
        let patient = Timing { dead_after: Duration::from_secs(120), ..fast() };
        let mut c = SessionMux::with_version(Role::Client, PathKind::Relay, ca, etc, patient, 2);
        let mut s = SessionMux::with_version(Role::Server, PathKind::Relay, sa, ets, fast(), 2);
        lb.write_delay_ms.store(4000, Ordering::SeqCst);
        for i in 0..6 {
            s.send_bytes(Bytes::from(format!("v{i}"))).await.unwrap();
        }
        use hbb_common::futures::FutureExt;
        for _ in 0..260 {
            sleep(Duration::from_millis(100)).await;
            while let Some(Some(Ok(_))) = c.next().now_or_never() {}
            while let Some(Some(Ok(_))) = s.next().now_or_never() {}
            assert_eq!(s.path_count(), 1, "the slow writer's path was declared dead");
        }
        assert!(!pings_written(&la).is_empty(), "the peer pinged");
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn mp2_a_write_that_never_completes_kills_the_path() {
    bounded(async {
        let mut d = duo(fast());
        // The client's writes hang for good; the server says nothing.
        d.relay_logs.0.block_writes.store(true, Ordering::SeqCst);
        d.relay_logs.1.mute_writes.store(true, Ordering::SeqCst);
        let t = tokio::time::Instant::now();
        d.c.send_bytes(Bytes::from("stuck")).await.unwrap();
        let r = timeout(Duration::from_secs(60), d.c.next()).await.expect("the stream ends");
        assert!(matches!(r, Some(Err(_)) | None), "{r:?}");
        let el = t.elapsed();
        assert!(el >= Duration::from_secs(10) && el <= Duration::from_secs(12), "ended after {el:?}");
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn mp2_idle_silent_path_still_dies_in_3s() {
    bounded(async {
        let mut d = duo(fast());
        // Nothing is read; the pings the client writes complete but are not progress when nothing
        // is queued.
        d.relay_logs.0.mute_writes.store(true, Ordering::SeqCst);
        d.relay_logs.1.mute_writes.store(true, Ordering::SeqCst);
        let t = tokio::time::Instant::now();
        let r = timeout(Duration::from_secs(60), d.c.next()).await.expect("the stream ends");
        assert!(matches!(r, Some(Err(_)) | None), "{r:?}");
        let el = t.elapsed();
        assert!(el >= Duration::from_secs(3) && el <= Duration::from_millis(4500), "ended after {el:?}");
    })
    .await
}

fn set_delay(logs: &[&Arc<Log>], ms: u64) {
    for l in logs {
        l.delay_ms.store(ms, Ordering::SeqCst);
    }
}

/// Numbered messages both ways, one each per 100 ms, everything received kept.
#[derive(Default)]
struct Flow {
    sent: usize,
    got_c: Vec<String>,
    got_s: Vec<String>,
}

impl Flow {
    async fn run(&mut self, d: &mut Duo, ms: u64) {
        for _ in 0..ms / 100 {
            d.c.send_bytes(Bytes::from(format!("c{}", self.sent))).await.unwrap();
            d.s.send_bytes(Bytes::from(format!("s{}", self.sent))).await.unwrap();
            self.sent += 1;
            sleep(Duration::from_millis(100)).await;
            self.drain(d);
        }
    }

    fn drain(&mut self, d: &mut Duo) {
        use hbb_common::futures::FutureExt;
        while let Some(Some(Ok(b))) = d.s.next().now_or_never() {
            self.got_s.push(String::from_utf8(b.to_vec()).unwrap());
        }
        while let Some(Some(Ok(b))) = d.c.next().now_or_never() {
            self.got_c.push(String::from_utf8(b.to_vec()).unwrap());
        }
    }

    /// Runs until `done` holds (at most `max_ms`); the time it took.
    async fn until(&mut self, d: &mut Duo, max_ms: u64, done: impl Fn(&Duo) -> bool) -> u64 {
        let mut t = 0;
        while !done(d) {
            assert!(t < max_ms, "not in {max_ms} ms: paths {:?} / {:?}", d.c.active_paths(), d.s.active_paths());
            self.run(d, 100).await;
            t += 100;
        }
        t
    }

    /// Everything sent arrived, once, in order, both ways.
    async fn assert_whole(mut self, d: &mut Duo) {
        sleep(Duration::from_secs(3)).await;
        self.drain(d);
        let want = |p: &str| (0..self.sent).map(|i| format!("{p}{i}")).collect::<Vec<_>>();
        for (got, want, what) in [(&self.got_s, want("c"), "client to server"), (&self.got_c, want("s"), "server to client")] {
            let first_diff = got.iter().zip(&want).position(|(a, b)| a != b);
            assert!(*got == want, "{what}: once, in order; {} of {} arrived, first difference at {first_diff:?}", got.len(), want.len());
        }
    }
}

fn out_in(m: &SessionMux) -> (u32, u32) {
    let (o, i) = m.active_paths();
    (o.0, i.0)
}

#[tokio::test(start_paused = true)]
async fn mp2_live_direct_switches_to_better_relay_in_order() {
    bounded(async {
        let mut d = duo_v(Timing::default(), 2);
        let (dc, ds) = add_direct(&d);
        let mut f = Flow::default();
        // A fresh direct path does not take the session at once: it has to earn it.
        f.run(&mut d, 1500).await;
        assert_eq!((out_in(&d.c), out_in(&d.s)), ((1, 1), (1, 1)));
        // It does earn it (as good as the relay, and direct): both directions, both ends.
        f.until(&mut d, 30_000, |d| out_in(&d.c) == (2, 2) && out_in(&d.s) == (2, 2)).await;
        f.run(&mut d, 20_000).await;
        assert_eq!(out_in(&d.c), (2, 2), "no flapping on an equal pair");
        // Now the direct path slows down, its queue growing step by step, bytes still coming.
        for ms in [20, 40, 60] {
            set_delay(&[&dc, &ds], ms);
            f.run(&mut d, 2_000).await;
        }
        f.until(&mut d, 40_000, |d| out_in(&d.c) == (1, 1) && out_in(&d.s) == (1, 1)).await;
        f.run(&mut d, 3_000).await;
        f.assert_whole(&mut d).await;
        assert_eq!(out_in(&d.c), (1, 1), "and it stays on the healthy relay");
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn mp2_new_direct_beats_a_slow_relay_and_dwell_prevents_flapping() {
    bounded(async {
        let mut d = duo_v(Timing::default(), 2);
        let (rc, rs) = (d.relay_logs.0.clone(), d.relay_logs.1.clone());
        set_delay(&[&rc, &rs], 60); // a slow relay
        let (dc, ds) = add_direct(&d);
        let mut f = Flow::default();
        f.until(&mut d, 40_000, |d| out_in(&d.c) == (2, 2) && out_in(&d.s) == (2, 2)).await;
        // Right after the switch the picture turns round: the direct path is slow, the relay fine.
        set_delay(&[&rc, &rs], 0);
        set_delay(&[&dc, &ds], 60);
        let mut since = 0;
        while out_in(&d.c).0 == 2 {
            assert!(since < 60_000, "never went back");
            f.run(&mut d, 100).await;
            since += 100;
        }
        assert!(since >= 14_000, "the dwell holds the session on the new path for 15 s, not {since} ms");
        f.until(&mut d, 20_000, |d| out_in(&d.c) == (1, 1) && out_in(&d.s) == (1, 1)).await;
        f.assert_whole(&mut d).await;
    })
    .await
}

fn drain_events(rx: &mut mpsc::UnboundedReceiver<MuxEvent>) -> Vec<MuxEvent> {
    let mut v = Vec::new();
    while let Ok(e) = rx.try_recv() {
        v.push(e);
    }
    v
}

/// A session on the direct path (2) after the dwell, the relay (1) a healthy standby.
async fn on_direct_and_settled(f: &mut Flow) -> (Duo, Arc<Log>, Arc<Log>) {
    let mut d = duo_v(Timing::default(), 2);
    let (dc, ds) = add_direct(&d);
    f.until(&mut d, 30_000, |d| out_in(&d.c) == (2, 2) && out_in(&d.s) == (2, 2)).await;
    f.run(&mut d, 20_000).await;
    (d, dc, ds)
}

/// The indices of the numbered messages (`c7` -> 7).
fn indices(v: &[String]) -> Vec<usize> {
    v.iter().map(|s| s[1..].parse().unwrap()).collect()
}

#[tokio::test(start_paused = true)]
async fn mp2_trickling_congested_path_cannot_block_takeover() {
    bounded(async {
        use super::path::Direction;
        let mut f = Flow::default();
        let (mut d, dc, ds) = on_direct_and_settled(&mut f).await;
        drain_events(&mut d.ec);
        drain_events(&mut d.es);
        // The direct path turns into a trickle: a message gets through every 1.5 s (so bytes keep
        // arriving and the path is never silent for the 3 s that would make it dead), everything
        // queued behind them, the switch marker included, waits.
        set_delay(&[&dc, &ds], 1500);
        let began = f.sent;
        let took = f.until(&mut d, 20_000, |d| out_in(&d.c) == (1, 1) && out_in(&d.s) == (1, 1)).await;
        assert!(took <= 12_000, "the session was back on the relay after {took} ms");
        // The old path is closed on both ends; the target stays.
        f.run(&mut d, 1_000).await;
        assert_eq!((d.c.path_count(), d.s.path_count()), (1, 1));
        // Not by liveness: the trickle kept the path alive the whole time.
        for e in [&mut d.ec, &mut d.es] {
            let evs = drain_events(e);
            assert!(evs.iter().all(|e| !matches!(e, MuxEvent::OutSwitched { .. } | MuxEvent::InSwitched { .. })), "{evs:?}");
            for dir in Direction::ALL {
                assert!(
                    evs.iter().any(|e| matches!(e, MuxEvent::FellBack { dir: d, to: PathId(1), .. } if *d == dir)),
                    "a fall-back to the announced target for {dir:?}: {evs:?}"
                );
            }
        }
        // The controlled side lets go of held input and asks for key frames, as for any fall-back.
        let fb = |dir| MuxEvent::FellBack { dir, to: PathId(1), kind: PathKind::Relay };
        assert!(fb(Direction::ClientToServer).may_have_lost_input(Role::Server));
        assert!(fb(Direction::ServerToClient).moves(Role::Server, Direction::ServerToClient));
        // The session works on the target: what is sent from now on arrives, once, in order.
        let resume = f.sent;
        f.run(&mut d, 5_000).await;
        sleep(Duration::from_secs(3)).await;
        f.drain(&mut d);
        for got in [&f.got_s, &f.got_c] {
            let idx = indices(got);
            assert!(idx.windows(2).all(|w| w[0] < w[1]), "in order, no duplicate");
            let tail: Vec<usize> = idx.iter().copied().filter(|i| *i >= resume).collect();
            assert_eq!(tail, (resume..f.sent).collect::<Vec<_>>(), "everything after the takeover arrived");
            assert!(idx.iter().filter(|i| **i < began).count() > 0);
        }
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn mp2_shared_bottleneck_dip_does_not_switch() {
    bounded(async {
        let mut f = Flow::default();
        let (mut d, dc, _ds) = on_direct_and_settled(&mut f).await;
        drain_events(&mut d.ec);
        drain_events(&mut d.es);
        // Eight seconds (longer than the sustain, and long enough for the direct path's queue to
        // pass four times the relay's) of one narrow link on the way to the client, under both
        // paths: the direct path carries the session and builds a queue of seconds (bytes still
        // coming, so it is not dead); the idle relay carries only probes, and they meet the link's
        // queue of 460 ms.
        let rc = d.relay_logs.0.clone();
        set_delay(&[&dc], 300);
        set_delay(&[&rc], 460);
        let stay = |d: &Duo, when: &str| {
            assert_eq!(
                (out_in(&d.c), out_in(&d.s)),
                ((2, 2), (2, 2)),
                "{when}: the session left the direct path"
            );
        };
        for _ in 0..80 {
            f.run(&mut d, 100).await;
            stay(&d, "in the dip");
        }
        // The link widens again: the direct path's queue drains, and the averages that remember
        // it are no reason to move either.
        set_delay(&[&dc, &rc], 0);
        for _ in 0..250 {
            f.run(&mut d, 100).await;
            stay(&d, "after the dip");
        }
        for e in [&mut d.ec, &mut d.es] {
            let evs = drain_events(e);
            assert!(
                evs.iter().all(|e| !matches!(
                    e,
                    MuxEvent::OutSwitched { .. }
                        | MuxEvent::InSwitched { .. }
                        | MuxEvent::FellBack { .. }
                )),
                "{evs:?}"
            );
        }
        f.assert_whole(&mut d).await;
    })
    .await
}

/// A further path on both ends of a duo.
fn add_path_pair(d: &Duo, id: u32, kind: PathKind) -> (Arc<Log>, Arc<Log>) {
    let ((ca, la), (sa, lb)) = pair();
    assert!(d.c.add_path(PathId(id), kind, ca, None));
    assert!(d.s.add_path(PathId(id), kind, sa, None));
    (la, lb)
}

#[tokio::test(start_paused = true)]
async fn mp2_three_paths_use_announced_target() {
    bounded(async {
        let mut f = Flow::default();
        let mut d = duo_v(Timing::default(), 2);
        // Path 3 is a direct path that is never good enough to be picked (80 ms per message).
        let (l3c, l3s) = add_path_pair(&d, 3, PathKind::Udp);
        set_delay(&[&l3c, &l3s], 80);
        let (l2c, l2s) = add_path_pair(&d, 2, PathKind::Tcp);
        f.until(&mut d, 40_000, |d| out_in(&d.c) == (2, 2) && out_in(&d.s) == (2, 2)).await;
        f.run(&mut d, 20_000).await;
        // Path 2 turns into a trickle. The relay (1) is clearly the best path left, and the
        // selection names it; the best path "left" by the old rule would be the direct path 3.
        set_delay(&[&l2c, &l2s], 1500);
        f.until(&mut d, 20_000, |d| out_in(&d.c) != (2, 2) && out_in(&d.s) != (2, 2)).await;
        f.run(&mut d, 3_000).await;
        assert_eq!((out_in(&d.c), out_in(&d.s)), ((1, 1), (1, 1)), "both ends use the announced target");
        assert_eq!((d.c.path_count(), d.s.path_count()), (2, 2));
    })
    .await
}

/// A controlled side (v2) whose paths are fed by hand: path 1 is the login path (a relay).
struct Srv {
    m: SessionMux,
    ev: mpsc::UnboundedReceiver<MuxEvent>,
    inject: Vec<mpsc::UnboundedSender<BytesMut>>,
    logs: Vec<Arc<Log>>,
    _peers: Vec<End>,
}

impl Srv {
    async fn new(kinds: &[PathKind]) -> Srv {
        let (ev_tx, ev) = mpsc::unbounded_channel();
        let mut s = Srv { m: closed_mux(), ev, inject: vec![], logs: vec![], _peers: vec![] };
        for (i, kind) in kinds.iter().enumerate() {
            let (a, la, inj, b, _lb) = injectable();
            s.inject.push(inj);
            s.logs.push(la);
            s._peers.push(b);
            if i == 0 {
                s.m = SessionMux::with_version(Role::Server, *kind, a, ev_tx.clone(), Timing::default(), 2);
            } else {
                assert!(s.m.add_path(PathId(i as u32 + 1), *kind, a, None));
            }
        }
        sleep(Duration::from_millis(50)).await;
        s
    }

    /// A frame the client wrote on path `id`.
    fn on(&self, id: u32, m: &Message) {
        let _ = self.inject[id as usize - 1].send(BytesMut::from(&m.write_to_bytes().unwrap()[..]));
    }

    async fn settle(&self) {
        sleep(Duration::from_millis(100)).await;
    }

    fn paths(&self) -> (u32, u32) {
        out_in(&self.m)
    }

    fn data_written(&self, id: u32) -> usize {
        self.logs[id as usize - 1].written.lock().unwrap().iter().filter(|b| !is_control(b)).count()
    }
}

fn closed_mux() -> SessionMux {
    SessionMux::new(Role::Server, PathKind::Relay, injectable().0, mpsc::unbounded_channel().0)
}

#[tokio::test(start_paused = true)]
async fn mp2_retire_during_marker_and_target_failure() {
    bounded(async {
        use super::{path::Direction, wire};
        let sel = wire::path_select;
        let marker = |e, from, to| wire::switch_marker(Direction::ClientToServer, e, PathId(from), PathId(to));
        let kinds = [PathKind::Relay, PathKind::Tcp, PathKind::Udp];

        // The marker came before the retire: the inbound direction is on the target already.
        let mut s = Srv::new(&kinds).await;
        s.on(1, &marker(1, 1, 2));
        s.settle().await;
        assert_eq!(s.paths(), (1, 2), "the marker moved the inbound direction");
        s.on(2, &sel(1, PathId(2), Some(PathId(1))));
        s.settle().await;
        assert_eq!(s.paths(), (2, 2));
        s.on(2, &wire::path_ping(PathId(2), 0, 0)); // keeps path 2 quiet-proof, nothing else
        s.inject[1].send(BytesMut::from(&b"after"[..])).unwrap();
        assert_eq!(recv_n(&mut s.m, 1).await, ["after"]);
        assert_eq!(s.m.path_count(), 2, "the old path is gone, the other two stay");

        // The marker comes after the retire (its path is cut by then: it is lost, not obeyed).
        let mut s = Srv::new(&kinds).await;
        s.on(2, &sel(1, PathId(2), Some(PathId(1))));
        s.on(1, &marker(1, 1, 3)); // names path 3, not the announced target
        s.settle().await;
        assert_eq!(s.paths(), (2, 2), "the announced target, whatever the old path says later");
        // The retired id is not taken again, and a repeated retire changes nothing.
        let (x, _, _inj, _peer, _) = injectable();
        assert!(s.m.add_path(PathId(1), PathKind::Relay, x, None));
        s.on(2, &sel(1, PathId(2), Some(PathId(1))));
        s.on(2, &sel(0, PathId(2), Some(PathId(3))));
        s.settle().await;
        assert_eq!((s.paths(), s.m.path_count()), ((2, 2), 2));

        // The target dies right after: the directions go on to a path that is left.
        let mut s = Srv::new(&kinds).await;
        s.on(2, &sel(1, PathId(2), Some(PathId(1))));
        s.settle().await;
        assert_eq!(s.paths(), (2, 2));
        s.m.close_path_for_test(PathId(2));
        s.settle().await;
        assert_eq!(s.paths(), (3, 3));
        s.m.send_bytes(Bytes::from("z")).await.unwrap();
        s.settle().await;
        assert_eq!((s.data_written(3), s.data_written(1)), (1, 0));
        let mut fell = 0;
        while let Ok(e) = s.ev.try_recv() {
            fell += matches!(e, MuxEvent::FellBack { to: PathId(3), .. }) as usize;
        }
        assert_eq!(fell, 2, "both directions fell back to 3 in the end");

        // Several paths, the retire names the third: not the lowest direct one.
        let s = Srv::new(&kinds).await;
        s.on(3, &sel(1, PathId(3), Some(PathId(1))));
        s.settle().await;
        assert_eq!(s.paths(), (3, 3), "the announced target, not best_remaining() (path 2)");
    })
    .await
}

fn markers_written(l: &Log) -> usize {
    l.written.lock().unwrap().iter().filter(|b| is_marker(b)).count()
}

#[tokio::test(start_paused = true)]
async fn mp2_a_slow_relay_is_never_retired() {
    bounded(async {
        let mut f = Flow::default();
        let mut d = duo_v(Timing::default(), 2);
        let (rc, rs) = (d.relay_logs.0.clone(), d.relay_logs.1.clone());
        // The session starts on a relay that is a trickle: a message every 1.5 s, so it is alive
        // but its marker will take far longer than the 2 s after which a direct path would be cut.
        set_delay(&[&rc, &rs], 1500);
        let _ = add_direct(&d);
        let mut t = 0;
        while markers_written(&rc) == 0 {
            assert!(t < 60_000, "no selection began");
            f.run(&mut d, 100).await;
            t += 100;
        }
        f.run(&mut d, 6_000).await;
        assert_eq!((d.c.path_count(), d.s.path_count()), (2, 2), "the relay is waited for, not retired");
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn mp2_a_selection_ends_when_a_path_dies_under_it() {
    bounded(async {
        let mut f = Flow::default();
        let mut d = duo_v(Timing::default(), 2);
        let (l3c, l3s) = add_path_pair(&d, 3, PathKind::Udp);
        set_delay(&[&l3c, &l3s], 80); // a direct path that is never picked
        let (l2c, l2s) = add_path_pair(&d, 2, PathKind::Tcp);
        f.until(&mut d, 40_000, |d| out_in(&d.c) == (2, 2) && out_in(&d.s) == (2, 2)).await;
        f.run(&mut d, 20_000).await;
        // Path 2 slows down; the selection to the relay begins, its marker goes out on path 2 ...
        set_delay(&[&l2c, &l2s], 60);
        let mut t = 0;
        while markers_written(&l2c) == 0 {
            assert!(t < 40_000, "no selection began");
            f.run(&mut d, 100).await;
            t += 100;
        }
        assert!(d.c.selecting());
        // ... and path 2 dies before it is through: the directions fall back (to path 3), the
        // selection, which was about path 2, is over.
        d.c.close_path_for_test(PathId(2));
        f.run(&mut d, 300).await;
        assert!(!d.c.selecting(), "a selection about a path that is gone is dropped");
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn mp2_a_select_during_the_servers_own_switch_is_applied_afterwards() {
    bounded(async {
        use super::{path::Direction, wire};
        let kinds = [PathKind::Relay, PathKind::Tcp, PathKind::Udp];
        let s = Srv::new(&kinds).await;
        s.on(2, &wire::path_select(1, PathId(2), None));
        s.settle().await;
        assert_eq!(markers_written(&s.logs[0]), 1, "the first select starts a switch 1 -> 2");
        // Another select, for path 3, while that switch waits for its ack.
        s.on(3, &wire::path_select(2, PathId(3), None));
        s.settle().await;
        assert_eq!(markers_written(&s.logs[1]), 0, "not started yet");
        s.on(1, &wire::switch_marker_ack(Direction::ServerToClient, 1));
        s.settle().await;
        assert_eq!(s.paths().0, 2);
        assert_eq!(markers_written(&s.logs[1]), 1, "the remembered select is applied once the switch is over");
        s.on(2, &wire::switch_marker_ack(Direction::ServerToClient, 2));
        s.settle().await;
        assert_eq!(s.paths().0, 3);
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn mp2_directions_that_stayed_apart_are_brought_together() {
    bounded(async {
        let mut f = Flow::default();
        let mut d = duo_v(Timing::default(), 2);
        let (dc, ds) = add_direct(&d);
        f.until(&mut d, 40_000, |d| out_in(&d.c) == (2, 2) && out_in(&d.s) == (2, 2)).await;
        f.run(&mut d, 20_000).await;
        // The server's markers do not reach the client on the direct path, which then slows down:
        // the client's switch to the relay goes through, the server's never gets its ack.
        dc.swallow_markers.store(true, Ordering::SeqCst);
        for ms in [20, 40, 60] {
            set_delay(&[&dc, &ds], ms);
            f.run(&mut d, 2_000).await;
        }
        let mut waited = 0;
        while markers_written(&dc) == 0 {
            assert!(waited < 40_000, "no selection began");
            f.run(&mut d, 100).await;
            waited += 100;
        }
        // The direct path is only slow for as long as it takes to be given up on, not congested.
        set_delay(&[&dc, &ds], 0);
        f.run(&mut d, 16_000).await;
        assert_eq!(out_in(&d.c), (1, 2), "the client sends on the relay but still receives on the direct path");
        // The loss ends; the client asks again and both directions come together on the relay.
        dc.swallow_markers.store(false, Ordering::SeqCst);
        f.until(&mut d, 60_000, |d| out_in(&d.c) == (1, 1) && out_in(&d.s) == (1, 1)).await;
        f.run(&mut d, 2_000).await;
        f.assert_whole(&mut d).await;
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn mp2_a_retire_whose_old_path_ended_first_still_converges_on_the_target() {
    bounded(async {
        use super::{path::Direction, wire};
        let kinds = [PathKind::Relay, PathKind::Tcp, PathKind::Udp];
        let mut s = Srv::new(&kinds).await;
        // The login path (1) ends on this side before the retire frame, which comes on path 3, is
        // read: both directions fall back to the best path left, path 2 ...
        s.m.close_path_for_test(PathId(1));
        s.settle().await;
        assert_eq!(s.paths(), (2, 2));
        // ... and then the controlling side's retire of path 1 in favour of path 3 arrives.
        s.on(3, &wire::path_select(1, PathId(3), Some(PathId(1))));
        s.settle().await;
        assert_eq!(s.paths().1, 3, "what the peer sends on path 3 is not held for a marker that never comes");
        s.inject[2].send(BytesMut::from(&b"x"[..])).unwrap();
        assert_eq!(recv_n(&mut s.m, 1).await, ["x"]);
        // The sending direction follows by the usual marker (written on path 2, acked there).
        assert_eq!(markers_written(&s.logs[1]), 1);
        s.on(2, &wire::switch_marker_ack(Direction::ServerToClient, 1));
        s.settle().await;
        assert_eq!(s.paths(), (3, 3));
        // The id of that retire was taken; a repeat is stale.
        s.on(3, &wire::path_select(1, PathId(3), Some(PathId(1))));
        s.settle().await;
        assert_eq!(s.paths(), (3, 3));
    })
    .await
}

/// Control frames of each kind written on the logs, by the name of the multipath message.
fn controls_written(logs: &[&Arc<Log>]) -> Vec<String> {
    logs.iter()
        .flat_map(|l| l.written.lock().unwrap().clone())
        .filter(|b| is_control(b))
        .filter_map(|b| {
            let m = Message::parse_from_bytes(&b).ok()?;
            Some(format!("{:?}", super::wire::multipath(&m)?.union.as_ref()?).split('(').next()?.to_owned())
        })
        .collect()
}

/// A session bound at v1 never writes what only v2 knows: no `path_select`, no numbered probes
/// (the pings of phase 1 stay seq 0), no measuring, however the direct path behaves; and its
/// application data is on the wire exactly as it was sent.
#[tokio::test(start_paused = true)]
async fn mp2_v1_bound_session_sends_nothing_of_v2() {
    bounded(async {
        let mut f = Flow::default();
        let mut d = duo_v(Timing::default(), 1);
        let (dc, ds) = add_direct(&d);
        f.run(&mut d, 20_000).await;
        // The direct path slows down step by step, as it would for a v2 session's selection.
        for ms in [20, 40, 60, 100] {
            set_delay(&[&dc, &ds], ms);
            f.run(&mut d, 5_000).await;
        }
        f.run(&mut d, 20_000).await;
        let logs = [&dc, &ds, &d.relay_logs.0, &d.relay_logs.1];
        let kinds = controls_written(&logs);
        assert!(kinds.iter().all(|k| k != "PathSelect"), "{kinds:?}");
        for l in logs {
            assert!(pings_written(l).iter().all(|(_, seq)| *seq == 0), "numbered probes on a v1 session");
        }
        assert_eq!(d.c.probe_samples(PathId(1)) + d.c.probe_samples(PathId(2)), 0);
        assert_eq!(d.s.probe_samples(PathId(1)) + d.s.probe_samples(PathId(2)), 0);
        // Data frames are the sent bytes, nothing wrapped or added.
        let data: Vec<String> = logs
            .iter()
            .flat_map(|l| l.written.lock().unwrap().clone())
            .filter(|b| !is_control(b))
            .map(|b| String::from_utf8(b.to_vec()).expect("a data frame is the payload as sent"))
            .collect();
        assert!(!data.is_empty() && data.iter().all(|m| m.starts_with('c') || m.starts_with('s')), "{data:?}");
    })
    .await
}

/// A session that never got a second path (multipath off, or not used) writes exactly the bytes
/// the plain stream wrote before the mux existed: the message, and nothing of its own, not even
/// after the time the first ping would have gone.
#[tokio::test]
async fn mp2_a_session_without_multipath_writes_exactly_the_old_bytes() {
    use hbb_common::Stream;
    let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false).await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let mut peer = hbb_common::socket_client::connect_tcp(host, 3000).await.unwrap();
    let (accepted, addr) = listener.accept().await.unwrap();
    let mut io = SessionIo::from(Stream::Tcp(hbb_common::tcp::FramedStream::from(accepted, addr)));
    let mut msg = Message::new();
    msg.set_test_delay(TestDelay { time: 7, ..Default::default() });
    io.send(&msg).await.unwrap();
    io.send_bytes(Bytes::from_static(b"raw")).await.unwrap();
    let got = timeout(Duration::from_secs(3), peer.next()).await.expect("in time").unwrap().unwrap();
    assert_eq!(&got[..], &msg.write_to_bytes().unwrap()[..]);
    let got = timeout(Duration::from_secs(3), peer.next()).await.expect("in time").unwrap().unwrap();
    assert_eq!(&got[..], b"raw");
    assert!(timeout(Duration::from_millis(1500), peer.next()).await.is_err(), "nothing else was written");
    assert!(matches!(io, SessionIo::Single(_)));
}

/// What the events of one end say a switch of its sending direction asks of the connection: key
/// frames (the sending direction moved), a release of held input (its input path broke), and
/// whether what it wrote may be lost (its path broke under it).
#[derive(Debug, Default, PartialEq)]
struct Asked {
    key_frames: usize,
    release_input: usize,
    may_have_lost_output: usize,
    fell_back: usize,
}

fn asked(evs: &[MuxEvent], role: Role) -> Asked {
    let mut a = Asked::default();
    for e in evs {
        a.key_frames += e.moves(role, role.out_dir()) as usize;
        a.release_input += e.may_have_lost_input(role) as usize;
        a.may_have_lost_output += e.may_have_lost_output(role) as usize;
        a.fell_back += matches!(e, MuxEvent::FellBack { .. }) as usize;
    }
    a
}

/// relay -> a direct path is found -> it gets a queue, and the session goes back to the relay by
/// quality -> a direct path is found again -> it trickles, and is retired -> direct once more.
#[tokio::test(start_paused = true)]
async fn mp2_relay_direct_relay_direct_cycle() {
    bounded(async {
        let mut f = Flow::default();
        let mut d = duo_v(Timing::default(), 2);

        // 1. Direct is found and taken over: a switch through its marker.
        let (c2, s2) = add_path_pair(&d, 2, PathKind::Tcp);
        f.until(&mut d, 40_000, |d| out_in(&d.c) == (2, 2) && out_in(&d.s) == (2, 2)).await;
        f.run(&mut d, 20_000).await;
        let (es, ec) = (drain_events(&mut d.es), drain_events(&mut d.ec));
        let a = asked(&es, Role::Server);
        assert!(a.key_frames >= 1 && a.fell_back == 0 && a.release_input == 0 && a.may_have_lost_output == 0, "{es:?}");
        assert!(asked(&ec, Role::Client).fell_back == 0, "{ec:?}");

        // 2. The direct path gets a queue; by quality, the session goes back to the relay. A
        // switch through its marker loses nothing, so every message arrived, once, in order.
        for ms in [20, 40, 60] {
            set_delay(&[&c2, &s2], ms);
            f.run(&mut d, 2_000).await;
        }
        f.until(&mut d, 40_000, |d| out_in(&d.c) == (1, 1) && out_in(&d.s) == (1, 1)).await;
        f.run(&mut d, 3_000).await;
        let es = drain_events(&mut d.es);
        let a = asked(&es, Role::Server);
        assert!(a.key_frames >= 1, "key frames asked for the relay: {es:?}");
        assert!(a.fell_back == 0 && a.release_input == 0 && a.may_have_lost_output == 0, "input is not let go of for a marker switch: {es:?}");
        drain_events(&mut d.ec);
        // The slow path is let go of; the session is on the relay alone, with nothing lost.
        d.c.close_path_for_test(PathId(2));
        d.s.close_path_for_test(PathId(2));
        f.run(&mut d, 1_000).await;
        assert_eq!((d.c.path_count(), d.s.path_count()), (1, 1));
        let delivered = f.sent;
        sleep(Duration::from_secs(3)).await;
        f.drain(&mut d);
        let want = |p: &str| (0..delivered).map(|i| format!("{p}{i}")).collect::<Vec<_>>();
        assert_eq!(f.got_s[..delivered], want("c")[..], "client to server: whole and in order");
        assert_eq!(f.got_c[..delivered], want("s")[..], "server to client: whole and in order");
        drain_events(&mut d.es);
        drain_events(&mut d.ec);

        // 3. Direct is found again, and taken over.
        let (c3, s3) = add_path_pair(&d, 3, PathKind::Tcp);
        f.until(&mut d, 40_000, |d| out_in(&d.c) == (3, 3) && out_in(&d.s) == (3, 3)).await;
        f.run(&mut d, 20_000).await;
        assert_eq!(asked(&drain_events(&mut d.es), Role::Server).fell_back, 0);
        drain_events(&mut d.ec);

        // 4. It turns into a trickle, a message every 1.5 s: the marker cannot come through, and
        // the path is retired. What it had taken may be lost; input is let go of, key frames are
        // asked for, and what was sent from the takeover on arrives.
        set_delay(&[&c3, &s3], 1500);
        let began = f.sent;
        f.until(&mut d, 20_000, |d| out_in(&d.c) == (1, 1) && out_in(&d.s) == (1, 1)).await;
        f.run(&mut d, 1_000).await;
        let (es, ec) = (drain_events(&mut d.es), drain_events(&mut d.ec));
        let (a, b) = (asked(&es, Role::Server), asked(&ec, Role::Client));
        assert!(a.key_frames >= 1 && a.release_input >= 1 && a.may_have_lost_output >= 1, "{es:?}");
        assert!(b.key_frames >= 1 && b.fell_back >= 1, "{ec:?}");
        let resume = f.sent;
        f.run(&mut d, 5_000).await;

        // 5. Direct again.
        let (_c4, _s4) = add_path_pair(&d, 4, PathKind::Tcp);
        f.until(&mut d, 40_000, |d| out_in(&d.c) == (4, 4) && out_in(&d.s) == (4, 4)).await;
        f.run(&mut d, 5_000).await;
        sleep(Duration::from_secs(3)).await;
        f.drain(&mut d);
        assert_eq!(asked(&drain_events(&mut d.es), Role::Server).fell_back, 0);

        // The whole run: once, in order; whole except across the lossy retire (what was written
        // in the few seconds before it may be missing).
        for got in [&f.got_s, &f.got_c] {
            let idx = indices(got);
            assert!(idx.windows(2).all(|w| w[0] < w[1]), "in order, no duplicate");
            assert!((0..began.saturating_sub(3)).all(|i| idx.contains(&i)), "everything before the trickle arrived");
            let tail: Vec<usize> = idx.iter().copied().filter(|i| *i >= resume).collect();
            assert_eq!(tail, (resume..f.sent).collect::<Vec<_>>(), "everything after the retire arrived");
        }
    })
    .await
}

/// A pair of muxes bound at v2 whose login path (1) is of `kind`.
fn duo_v_on(kind: PathKind, t: Timing) -> Duo {
    let ((ca, la), (sa, lb)) = pair();
    let ((etc, ec), (ets, es)) = (mpsc::unbounded_channel(), mpsc::unbounded_channel());
    Duo {
        c: SessionMux::with_version(Role::Client, kind, ca, etc, t, 2),
        s: SessionMux::with_version(Role::Server, kind, sa, ets, t, 2),
        ec,
        es,
        relay_logs: (la, lb),
    }
}

#[tokio::test(start_paused = true)]
async fn mp2_direct_first_session_keeps_the_relay_as_standby() {
    bounded(async {
        // The race was won by a direct path (1); the initial connect's relay leg attaches later
        // as path 2, of the relay kind.
        let mut d = duo_v_on(PathKind::Tcp, Timing::default());
        let mut f = Flow::default();
        f.run(&mut d, 1_000).await;
        let (rc, rs) = add_path_pair(&d, 2, PathKind::Relay);
        sleep(Duration::from_millis(50)).await;
        assert_eq!((d.c.path_count(), d.s.path_count()), (2, 2));
        // The standby does not take the session while the direct path is healthy (a relay needs
        // a clear gain), and it is probed all the same.
        f.run(&mut d, 30_000).await;
        assert_eq!((out_in(&d.c), out_in(&d.s)), ((1, 1), (1, 1)), "no quality switch to the standby");
        assert!(!pings_written(&rc).is_empty() && !pings_written(&rs).is_empty(), "probed");
        // A standby that is merely there is not retired for being slow either.
        drain_events(&mut d.ec);
        drain_events(&mut d.es);
        // The direct path dies: the session falls back to the relay; no end of the session.
        d.c.close_path_for_test(PathId(1));
        d.s.close_path_for_test(PathId(1));
        f.until(&mut d, 10_000, |d| out_in(&d.c) == (2, 2) && out_in(&d.s) == (2, 2)).await;
        f.run(&mut d, 3_000).await;
        assert_eq!((d.c.path_count(), d.s.path_count()), (1, 1));
        let (ec, es) = (drain_events(&mut d.ec), drain_events(&mut d.es));
        assert!(
            ec.iter().chain(es.iter()).any(|e| matches!(e, MuxEvent::FellBack { to: PathId(2), kind: PathKind::Relay, .. })),
            "fell back to the standby: {ec:?} {es:?}"
        );
        // And the stream carries on over the relay, whole after the fall-back.
        let from = f.sent;
        f.run(&mut d, 3_000).await;
        sleep(Duration::from_secs(3)).await;
        f.drain(&mut d);
        for got in [&f.got_s, &f.got_c] {
            let tail: Vec<usize> = indices(got).into_iter().filter(|i| *i >= from).collect();
            assert_eq!(tail, (from..f.sent).collect::<Vec<_>>());
        }
    })
    .await
}

/// Runs a scenario so that a broken implementation fails it instead of hanging it: the limit is
/// generous, on the paused clock.
async fn bounded(f: impl std::future::Future<Output = ()>) {
    timeout(Duration::from_secs(900), f).await.expect("the scenario is stuck");
}
