use std::{
    collections::{hash_map::RandomState, HashMap, VecDeque},
    hash::BuildHasher,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use uuid::Uuid;

use hbb_common::{
    allow_err,
    anyhow::{self, bail},
    config::{self, option2bool, use_ws, Config, CONNECT_TIMEOUT, REG_INTERVAL, RENDEZVOUS_PORT},
    futures::future::join_all,
    log,
    protobuf::Message as _,
    rendezvous_proto::*,
    sleep,
    socket_client::{self, connect_tcp, is_ipv4, new_direct_udp_for, new_udp_for},
    tokio::{
        self, select,
        sync::{mpsc, Mutex},
        time::interval,
    },
    udp::FramedSocket,
    webrtc::WebRTCStream,
    AddrMangle, IntoTargetAddr, ResultType, Stream, TargetAddr,
};
use base::config::keys::*;

use crate::{
    check_port,
    server::{check_zombie, new as new_server, ConnectionMeta, ServerPtr},
};

type Message = RendezvousMessage;

const FAST_RETRY_TIMEOUT: u64 = 3_000;

fn connection_meta(
    control_permissions: Option<ControlPermissions>,
    controlled_context: Option<ControlledContext>,
) -> ConnectionMeta {
    ConnectionMeta {
        control_permissions,
        controlled_context,
        ..Default::default()
    }
}

// Relays this peer put in its punch replies, from its `relay-server` option or a rendezvous
// server. A genuine RequestRelay echoes one back; this bounds where a request can send this peer,
// it does not authenticate the request.
static REPORTED_RELAYS: std::sync::Mutex<VecDeque<(String, Instant)>> =
    std::sync::Mutex::new(VecDeque::new());
const MAX_REPORTED_RELAYS: usize = 32;
// Far longer than a controller's direct attempts before it asks for the relay, yet a relay
// dropped from the configuration stops being accepted.
const REPORTED_RELAY_TTL: Duration = Duration::from_secs(600);

fn remember_reported_relay(relay_server: &str, now: Instant) {
    let relay_server = check_port(relay_server, config::RELAY_PORT);
    let mut relays = REPORTED_RELAYS.lock().unwrap();
    relays.retain(|(r, at)| {
        *r != relay_server && now.saturating_duration_since(*at) < REPORTED_RELAY_TTL
    });
    if relays.len() >= MAX_REPORTED_RELAYS {
        relays.pop_front();
    }
    relays.push_back((relay_server, now));
}

fn is_reported_relay(relay_server: &str, now: Instant) -> bool {
    let relay_server = check_port(relay_server, config::RELAY_PORT);
    REPORTED_RELAYS.lock().unwrap().iter().any(|(r, at)| {
        *r == relay_server && now.saturating_duration_since(*at) < REPORTED_RELAY_TTL
    })
}

lazy_static::lazy_static! {
    static ref SOLVING_PK_MISMATCH: Mutex<String> = Default::default();
    static ref LAST_MSG: Mutex<(SocketAddr, Instant)> = Mutex::new((SocketAddr::new([0; 4].into(), 0), Instant::now()));
    static ref LAST_RELAY_MSG: Mutex<(SocketAddr, Instant)> = Mutex::new((SocketAddr::new([0; 4].into(), 0), Instant::now()));
    static ref WEBRTC_ICE_TXS: Mutex<HashMap<String, IceRoute>> = Default::default();
    static ref ICE_DIGEST_STATE: RandomState = Default::default();
}
/// Remote ICE candidates buffered per session while the answerer applies them. Same depth as the
/// controller's own buffer (`Client::MAX_PENDING_WEBRTC_ICE`), though that one evicts its oldest
/// where a full channel here refuses the newest.
const MAX_PENDING_REMOTE_ICE: usize = 64;
/// Queued candidates remembered so the controller's re-send is skipped instead of taking a slot
/// of its own. Far more than an honest peer gathers, at eight bytes each.
const ICE_DEDUP_WINDOW: usize = 256;
/// Answerers between an offer and an open data channel. An offer arrives before any password or
/// accept prompt, and each one builds a peer connection that binds a socket per interface and
/// runs ICE for up to `CONNECT_TIMEOUT`, where a forged TCP punch costs one connect. Past this
/// many the offer is declined, and the controller carries on over punch and relay as it does
/// for a peer without WebRTC. A guard against pathological setup concurrency, above what
/// legitimate controllers reach at once in the seconds ICE takes; once the channel is open the
/// connection is one like any other, and the connection layer bounds unauthenticated
/// connections in number and in time for every transport alike.
const MAX_WEBRTC_ANSWERERS: usize = 16;
static WEBRTC_ANSWERERS: AtomicUsize = AtomicUsize::new(0);

/// One of the `MAX_WEBRTC_ANSWERERS` slots, given back on drop.
struct AnswererSlot;

impl AnswererSlot {
    fn take() -> Option<Self> {
        WEBRTC_ANSWERERS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_WEBRTC_ANSWERERS).then(|| n + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for AnswererSlot {
    fn drop(&mut self) {
        WEBRTC_ANSWERERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Punches in flight: each holds a socket of its own and waits up to `CONNECT_TIMEOUT` for the
/// peer, and neither request behind them needs authentication, anyone who knows this id can ask
/// hbbs to have us open one. A place is given up the moment the peer's session is up, so it
/// stands for that wait and nothing past it: the places turn over on their own, within
/// `CONNECT_TIMEOUT` and the few seconds a punch's phases add to it, and at the limit an arrival
/// is declined rather than an older punch cut short. Declined is the listen alone, never the
/// reply: that carries the WebRTC answer and the v6 address as well, and those go on without a
/// v4 punch.
///
/// Two pools, so that neither transport pays for the other's crowd: a connection costs a place in
/// each, the controller's preferred request punching UDP and its TCP fallback request punching
/// TCP, and the transports that lose the race hold theirs for the whole wait.
struct PunchPool {
    places: AtomicUsize,
    max: usize,
}

/// UDP over v4 and v6. A request that carries a v6 address costs two, until the one the peer
/// does not use times out.
static UDP_PUNCHES: PunchPool = PunchPool::new(32);
/// The TCP punch's listener, and the LAN listen a FetchLocalAddr opens, which is that listener
/// again.
static TCP_PUNCHES: PunchPool = PunchPool::new(32);

impl PunchPool {
    const fn new(max: usize) -> Self {
        Self {
            places: AtomicUsize::new(0),
            max,
        }
    }

    fn take(&'static self) -> Option<PunchSlot> {
        self.places
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.max).then(|| n + 1)
            })
            .ok()
            .map(|_| PunchSlot(self))
    }

    /// For a request that punches over both, v4 first: at the last place it is then the v6
    /// punch that goes without, whatever order the two listens start in - v4 is the one the
    /// peer can count on, v6 the one it may have no route for.
    fn take_pair(&'static self, v4: bool, v6: bool) -> (Option<PunchSlot>, Option<PunchSlot>) {
        let v4 = v4.then(|| self.take()).flatten();
        let v6 = v6.then(|| self.take()).flatten();
        (v4, v6)
    }
}

/// Fork: whether the WebRTC answer is returned over the encrypted TCP channel instead of by the
/// UDP punch reply. True with an offer when there is no UDP port to punch, or when there is one
/// but also an answer to carry (plain UDP must not carry it, and hbbs takes one reply per
/// request). Without an answer the UDP punch goes ahead as it always did.
fn answer_goes_over_tcp(has_offer: bool, udp_port: i32, has_answer: bool) -> bool {
    has_offer && (udp_port <= 0 || has_answer)
}

/// A slot from a private one-place pool, with its counter, so a test can watch the give-back
/// without sharing the global pools with other tests.
#[cfg(test)]
pub(crate) fn test_slot() -> (PunchSlot, &'static AtomicUsize) {
    let pool: &'static PunchPool = Box::leak(Box::new(PunchPool::new(1)));
    let slot = pool.take().expect("a fresh pool has a place");
    (slot, &pool.places)
}

/// One of a pool's places, given back on drop.
pub(crate) struct PunchSlot(&'static PunchPool);

impl Drop for PunchSlot {
    fn drop(&mut self) {
        self.0.places.fetch_sub(1, Ordering::AcqRel);
    }
}
// The rendezvous ICE route is reachable without a prior punch and the peer decides how many
// candidates it sends, so these sites would let someone else set how much this machine writes to
// its log file. One line a minute each, carrying the suppressed count.
const ICE_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
/// A declined punch is one line a minute, carrying the number it stands for, for the same
/// reason: the peer decides how often it asks.
const PUNCH_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
static UNKNOWN_ICE_SESSION_LOG: hbb_common::log_throttle::LogThrottle =
    hbb_common::log_throttle::LogThrottle::new(ICE_LOG_INTERVAL);
static REJECTED_REMOTE_ICE_LOG: hbb_common::log_throttle::LogThrottle =
    hbb_common::log_throttle::LogThrottle::new(ICE_LOG_INTERVAL);
static FULL_ICE_QUEUE_LOG: hbb_common::log_throttle::LogThrottle =
    hbb_common::log_throttle::LogThrottle::new(ICE_LOG_INTERVAL);

struct IceRoute {
    tx: mpsc::Sender<String>,
    recent: VecDeque<u64>,
}

impl IceRoute {
    fn new(tx: mpsc::Sender<String>) -> Self {
        Self {
            tx,
            recent: VecDeque::new(),
        }
    }

    /// Keeps `queue` the only way onto the channel, so nothing reaches it unrecorded.
    fn is_same_channel(&self, other: &mpsc::Sender<String>) -> bool {
        self.tx.same_channel(other)
    }

    /// Skip the controller's re-send of a candidate already queued: the ICE agent that dedups
    /// repeats is downstream of this queue, so the copy would spend a slot of its own.
    /// False means the candidate was dropped.
    fn queue(&mut self, candidate: String) -> bool {
        let digest = ICE_DIGEST_STATE.hash_one(candidate.as_str());
        if self.recent.contains(&digest) {
            // Only honest about the drop if the route is still alive to have taken it.
            return !self.tx.is_closed();
        }
        // Recorded once queued, never before: a refused candidate stays repairable by the re-send.
        if self.tx.try_send(candidate).is_err() {
            return false;
        }
        if self.recent.len() >= ICE_DEDUP_WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back(digest);
        true
    }
}

static SHOULD_EXIT: AtomicBool = AtomicBool::new(false);
static MANUAL_RESTARTED: AtomicBool = AtomicBool::new(false);
// The server accepted the registration during the current round.
static REGISTERED: AtomicBool = AtomicBool::new(false);

fn registered() {
    REGISTERED.store(true, Ordering::SeqCst);
    crate::service_status::registered();
}
static SENT_REGISTER_PK: AtomicBool = AtomicBool::new(false);
pub(crate) static NEEDS_DEPLOY: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "android")]
static NOTIFIED_NEEDS_DEPLOY: AtomicBool = AtomicBool::new(false);
// register_pk retry interval (ms) when device is awaiting deployment
const DEPLOY_RETRY_INTERVAL: i64 = 30_000;
lazy_static::lazy_static! {
    static ref LAST_NOT_DEPLOYED_REGISTER: Mutex<Option<Instant>> = Mutex::new(None);
}

// Single source of truth for the "awaiting deployment" backoff. The server has
// already told us this device is not in its db; until the operator runs
// `rustdesk --deploy --token <api_token>` there is no point re-running the
// register path more often than DEPLOY_RETRY_INTERVAL. Gating in the timer
// loops (rather than only inside register_pk) also avoids the
// last_register_sent / fails / latency / UDP-rebind churn the loop would
// otherwise spin on while no response ever comes back.
async fn deploy_register_throttled() -> bool {
    if !NEEDS_DEPLOY.load(Ordering::SeqCst) {
        return false;
    }
    LAST_NOT_DEPLOYED_REGISTER
        .lock()
        .await
        .map(|t| (t.elapsed().as_millis() as i64) < DEPLOY_RETRY_INTERVAL)
        .unwrap_or(false)
}

#[cfg(target_os = "android")]
fn notify_android_needs_deploy() {
    if NOTIFIED_NEEDS_DEPLOY.load(Ordering::SeqCst) {
        return;
    }
    let event = serde_json::json!({ "name": "android_needs_deploy" }).to_string();
    if matches!(
        crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, event),
        Some(true)
    ) {
        NOTIFIED_NEEDS_DEPLOY.store(true, Ordering::SeqCst);
    }
}

#[cfg(target_os = "android")]
pub(crate) fn reset_needs_deploy_notification() {
    NEEDS_DEPLOY.store(false, Ordering::SeqCst);
    NOTIFIED_NEEDS_DEPLOY.store(false, Ordering::SeqCst);
}

#[derive(Clone)]
pub struct RendezvousMediator {
    addr: TargetAddr<'static>,
    host: String,
    host_prefix: String,
    keep_alive: i32,
}

impl RendezvousMediator {
    pub fn restart() {
        crate::service_status::clear_login_error();
        SHOULD_EXIT.store(true, Ordering::SeqCst);
        MANUAL_RESTARTED.store(true, Ordering::SeqCst);
        // Ends a wait between rounds too, which is where a restart would otherwise sit.
        crate::server_entries::wake();
        // With no registration running, the controller-only app picks again instead, as after
        // a change of the servers or entries.
        #[cfg(target_os = "android")]
        if !crate::server_entries::controller::service_mode() {
            crate::server_entries::controller::request();
        }
        log::info!("server restart");
    }

    pub async fn start_all() {
        #[cfg(target_os = "android")]
        crate::server_entries::controller::ensure_watch();
        // With entries, picking one tests the NAT seen through it.
        if !crate::server_entries::active() {
            crate::test_nat_type();
        }
        if config::is_outgoing_only() {
            loop {
                sleep(1.).await;
            }
        }
        crate::hbbs_http::sync::start();
        #[cfg(target_os = "windows")]
        if crate::platform::is_installed() && crate::is_server() {
            crate::updater::start_auto_update();
        }
        check_zombie();
        let server = new_server();
        if config::option2bool("stop-service", &Config::get_option("stop-service")) {
            crate::test_rendezvous_server();
        }
        let server_cloned = server.clone();
        tokio::spawn(async move {
            direct_server(server_cloned).await;
        });
        #[cfg(target_os = "android")]
        let start_lan_listening = true;
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let start_lan_listening = crate::platform::is_installed();
        if start_lan_listening {
            std::thread::spawn(move || {
                allow_err!(super::lan::start_listening());
            });
        }
        scrap::codec::test_av1();
        *LAST_NOT_DEPLOYED_REGISTER.lock().await = None;
        #[cfg(not(target_os = "android"))]
        tokio::spawn(crate::server_entries::watch());
        // Rounds that end soon back off: 5, 10, 20, 40 s, then every minute, not every 18 s for
        // as long as the server is away (every 3 s for some errors on Windows).
        let mut backoff = crate::server_entries::Backoff::default();
        loop {
            let conn_start_time = Instant::now();
            *SOLVING_PK_MISMATCH.lock().await = "".to_owned();
            // Cleared before anything else, so that a restart from here on is seen, even one
            // while the entry is picked or the service stopped.
            SHOULD_EXIT.store(false, Ordering::SeqCst);
            MANUAL_RESTARTED.store(false, Ordering::SeqCst);
            REGISTERED.store(false, Ordering::SeqCst);
            let stopped = config::option2bool("stop-service", &Config::get_option("stop-service"))
                || crate::platform::installing_service();
            #[cfg(target_os = "android")]
            crate::server_entries::controller::set_service_mode(!stopped).await;
            if !stopped {
                crate::service_status::round(crate::server_entries::active());
                // With entries, each round registers through the one picked for it; when none
                // answers its probe in time, through the one in use, waiting the usual connect
                // timeout. Without them, the single server options apply.
                let entry = if crate::server_entries::active() {
                    match crate::server_entries::pick().await {
                        Some(entry) => Some(entry),
                        None => crate::server_entries::fallback(),
                    }
                } else {
                    Config::set_server_entry(None);
                    None
                };
                if MANUAL_RESTARTED.load(Ordering::SeqCst) {
                    // Restarted while picking: pick again.
                    backoff.reset();
                    crate::server_entries::woken();
                    continue;
                }
                let failed = Arc::new(AtomicBool::new(false));
                let mut futs = Vec::new();
                let servers = Config::get_rendezvous_servers();
                crate::service_status::servers(servers.len());
                for host in servers.clone() {
                    let server = server.clone();
                    let failed = failed.clone();
                    futs.push(tokio::spawn(async move {
                        let result = Self::start(server, host).await;
                        crate::service_status::ended(result.as_ref().err().map(|e| e.to_string()).as_deref());
                        if let Err(err) = result {
                            failed.store(true, Ordering::SeqCst);
                            log::error!("rendezvous mediator error: {err}");
                        }
                        // SHOULD_EXIT here is to ensure once one exits, the others also exit.
                        SHOULD_EXIT.store(true, Ordering::SeqCst);
                    }));
                }
                join_all(futs).await;
                let held = crate::server_entries::held_against(
                    failed.load(Ordering::SeqCst),
                    MANUAL_RESTARTED.load(Ordering::SeqCst),
                    REGISTERED.load(Ordering::SeqCst),
                );
                if let Some(entry) = entry.filter(|_| held) {
                    crate::server_entries::failed(&entry);
                }
            } else {
                crate::service_status::stopped();
                server.write().unwrap().close_connections();
            }
            Config::reset_online();
            use crate::server_entries::Next;
            match crate::server_entries::after_round(
                MANUAL_RESTARTED.load(Ordering::SeqCst),
                stopped,
                REGISTERED.load(Ordering::SeqCst),
                conn_start_time.elapsed(),
            ) {
                Next::Restart => {
                    backoff.reset();
                    crate::server_entries::woken();
                    // https://github.com/rustdesk/rustdesk/issues/12233
                    sleep(0.033).await;
                }
                Next::Stopped => {
                    crate::server_entries::wait(Duration::from_millis(CONNECT_TIMEOUT)).await;
                }
                Next::Again => backoff.reset(),
                Next::BackOff => {
                    let wait = backoff.next();
                    crate::service_status::waiting(wait);
                    if crate::server_entries::wait(wait).await {
                        backoff.reset();
                    }
                }
            }
        }
    }

    fn get_host_prefix(host: &str) -> String {
        host.split(".")
            .next()
            .map(|x| {
                if x.parse::<i32>().is_ok() {
                    host.to_owned()
                } else {
                    x.to_owned()
                }
            })
            .unwrap_or(host.to_owned())
    }

    pub async fn start_udp(server: ServerPtr, host: String) -> ResultType<()> {
        let host = check_port(&host, RENDEZVOUS_PORT);
        log::info!("start udp: {host}");
        crate::service_status::connecting(&host, true);
        let (mut socket, mut addr) = new_udp_for(&host, CONNECT_TIMEOUT).await?;
        let mut rz = Self {
            addr: addr.clone(),
            host: host.clone(),
            host_prefix: Self::get_host_prefix(&host),
            keep_alive: crate::DEFAULT_KEEP_ALIVE,
        };

        let mut timer = crate::rustdesk_interval(interval(crate::TIMER_OUT));
        const MIN_REG_TIMEOUT: i64 = 3_000;
        const MAX_REG_TIMEOUT: i64 = 30_000;
        let mut reg_timeout = MIN_REG_TIMEOUT;
        const MAX_FAILS1: i64 = 2;
        const MAX_FAILS2: i64 = 4;
        const DNS_INTERVAL: i64 = 60_000;
        let mut fails = 0;
        let mut last_register_resp: Option<Instant> = None;
        let mut last_register_sent: Option<Instant> = None;
        let mut last_dns_check = Instant::now();
        let mut old_latency = 0;
        let mut ema_latency = 0;
        loop {
            let mut update_latency = || {
                last_register_resp = Some(Instant::now());
                fails = 0;
                reg_timeout = MIN_REG_TIMEOUT;
                let mut latency = last_register_sent
                    .map(|x| x.elapsed().as_micros() as i64)
                    .unwrap_or(0);
                last_register_sent = None;
                if latency < 0 || latency > 1_000_000 {
                    return;
                }
                if ema_latency == 0 {
                    ema_latency = latency;
                } else {
                    ema_latency = latency / 30 + (ema_latency * 29 / 30);
                    latency = ema_latency;
                }
                let mut n = latency / 5;
                if n < 3000 {
                    n = 3000;
                }
                if (latency - old_latency).abs() > n || old_latency <= 0 {
                    Config::update_latency(&host, latency);
                    log::debug!("Latency of {}: {}ms", host, latency as f64 / 1000.);
                    old_latency = latency;
                }
            };
            select! {
                n = socket.next() => {
                    match n {
                        Some(Ok((bytes, _))) => {
                            if let Ok(msg) = Message::parse_from_bytes(&bytes) {
                                rz.handle_resp(msg.union, Sink::Framed(&mut socket, &addr), &server, &mut update_latency).await?;
                            } else {
                                log::debug!("Non-protobuf message bytes received: {:?}", bytes);
                            }
                        },
                        Some(Err(e)) => bail!("Failed to receive next: {}", e),  // maybe socks5 tcp disconnected
                        None => {
                            bail!("Socket receive none. Maybe socks5 server is down.");
                        },
                    }
                },
                _ = timer.tick() => {
                    if SHOULD_EXIT.load(Ordering::SeqCst) {
                        break;
                    }
                    // The server already told us this device is not deployed. Skip
                    // the whole register / fails / latency / UDP-rebind path until
                    // DEPLOY_RETRY_INTERVAL elapses, otherwise the loop spins every
                    // few seconds (log spam + misapplied network-recovery rebind)
                    // until the operator runs `rustdesk --deploy`.
                    if deploy_register_throttled().await {
                        continue;
                    }
                    let now = Some(Instant::now());
                    let expired = last_register_resp.map(|x| x.elapsed().as_millis() as i64 >= REG_INTERVAL).unwrap_or(true);
                    let timeout = last_register_sent.map(|x| x.elapsed().as_millis() as i64 >= reg_timeout).unwrap_or(false);
                    // temporarily disable exponential backoff for android before we add wakeup trigger to force connect in android
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if crate::using_public_server() { // only turn on this for public server, may help DDNS self-hosting user.
                        if timeout && reg_timeout < MAX_REG_TIMEOUT {
                            reg_timeout += MIN_REG_TIMEOUT;
                        }
                    }
                    if timeout || (last_register_sent.is_none() && expired) {
                        if timeout {
                            fails += 1;
                            if fails >= MAX_FAILS2 {
                                Config::update_latency(&host, -1);
                                old_latency = 0;
                                if last_dns_check.elapsed().as_millis() as i64 > DNS_INTERVAL {
                                    // in some case of network reconnect (dial IP network),
                                    // old UDP socket not work any more after network recover
                                    if let Some((s, new_addr)) = socket_client::rebind_udp_for(&rz.host).await? {
                                        socket = s;
                                        rz.addr = new_addr.clone();
                                        addr = new_addr;
                                    }
                                    last_dns_check = Instant::now();
                                }
                            } else if fails >= MAX_FAILS1 {
                                Config::update_latency(&host, 0);
                                old_latency = 0;
                            }
                        }
                        rz.register_peer(Sink::Framed(&mut socket, &addr)).await?;
                        last_register_sent = now;
                    }
                }
            }
        }
        Ok(())
    }

    #[inline]
    async fn handle_resp(
        &mut self,
        msg: Option<rendezvous_message::Union>,
        sink: Sink<'_>,
        server: &ServerPtr,
        update_latency: &mut impl FnMut(),
    ) -> ResultType<()> {
        match msg {
            Some(rendezvous_message::Union::RegisterPeerResponse(rpr)) => {
                update_latency();
                if rpr.request_pk {
                    log::info!("request_pk received from {}", self.host);
                    self.register_pk(sink).await?;
                } else {
                    registered();
                }
            }
            Some(rendezvous_message::Union::RegisterPkResponse(rpr)) => {
                update_latency();
                match rpr.result.enum_value() {
                    Ok(register_pk_response::Result::OK) => {
                        registered();
                        Config::set_key_confirmed(true);
                        Config::set_host_key_confirmed(&self.host_prefix, true);
                        *SOLVING_PK_MISMATCH.lock().await = "".to_owned();
                        NEEDS_DEPLOY.store(false, Ordering::SeqCst);
                        #[cfg(target_os = "android")]
                        reset_needs_deploy_notification();
                    }
                    Ok(register_pk_response::Result::UUID_MISMATCH) => {
                        crate::client_status::event("uuid_mismatch", serde_json::json!({}));
                        self.handle_uuid_mismatch(sink).await?;
                    }
                    Ok(register_pk_response::Result::NOT_DEPLOYED) => {
                        if !NEEDS_DEPLOY.load(Ordering::SeqCst) {
                            crate::client_status::event("not_deployed", serde_json::json!({}));
                            log::warn!("Server requires deployment. Run `rustdesk --deploy --token <api_token>` on this device.");
                        }
                        NEEDS_DEPLOY.store(true, Ordering::SeqCst);
                        // Clear key_confirmed so the UI reflects the truth: this device is
                        // not currently registered. Covers the case where an online device
                        // was deleted by an admin while running.
                        Config::set_key_confirmed(false);
                        Config::set_host_key_confirmed(&self.host_prefix, false);
                        #[cfg(target_os = "android")]
                        notify_android_needs_deploy();
                    }
                    Ok(register_pk_response::Result::NOT_SUPPORT) => {
                        if let Some(reason) = crate::service_login::parse_reject_reason(&rpr) {
                            log::warn!("Registration rejected by server: {:?}", reason);
                            Config::set_key_confirmed(false);
                            Config::set_host_key_confirmed(&self.host_prefix, false);
                            Config::update_latency(&self.host, -1);
                            crate::service_status::set_login_error(reason);
                            bail!("registration login rejected: {}", reason.as_str());
                        } else {
                            log::error!("unknown RegisterPkResponse");
                        }
                    }
                    _ => {
                        log::error!("unknown RegisterPkResponse");
                    }
                }
                if rpr.keep_alive > 0 {
                    self.keep_alive = rpr.keep_alive * 1000;
                    log::info!("keep_alive: {}ms", self.keep_alive);
                }
            }
            Some(rendezvous_message::Union::PunchHole(ph)) => {
                let rz = self.clone();
                let server = server.clone();
                tokio::spawn(async move {
                    let result = rz.handle_punch_hole(ph, server).await;
                    if let Err(err) = &result {
                        crate::client_status::in_failed("punch", &format!("{err:#}"));
                    }
                    allow_err!(result);
                });
            }
            Some(rendezvous_message::Union::RequestRelay(rr)) => {
                let rz = self.clone();
                let server = server.clone();
                tokio::spawn(async move {
                    let result = rz.handle_request_relay(rr, server).await;
                    if let Err(err) = &result {
                        crate::client_status::in_failed("relay", &format!("{err:#}"));
                    }
                    allow_err!(result);
                });
            }
            Some(rendezvous_message::Union::FetchLocalAddr(fla)) => {
                let rz = self.clone();
                let server = server.clone();
                tokio::spawn(async move {
                    allow_err!(rz.handle_intranet(fla, server).await);
                });
            }
            // Fork: a symmetric punch hint, for the session that is spraying for it.
            Some(rendezvous_message::Union::IceCandidate(ice))
                if ice.session_key == crate::sym_punch::wire::HINT_SESSION_KEY =>
            {
                if !crate::sym_punch::target::HINT_ROUTES.route(&ice.candidate) {
                    if let Some(n) = UNKNOWN_ICE_SESSION_LOG.due() {
                        log::debug!("dropped {} symmetric punch hint(s) nothing waits for", n);
                    }
                }
            }
            Some(rendezvous_message::Union::IceCandidate(ice)) => {
                let queued = {
                    let mut txs = WEBRTC_ICE_TXS.lock().await;
                    txs.get_mut(&ice.session_key)
                        .map(|route| route.queue(ice.candidate))
                };
                match queued {
                    Some(false) => {
                        if let Some(n) = FULL_ICE_QUEUE_LOG.due() {
                            log::debug!("dropped {} ICE candidate(s): queue full or closed", n);
                        }
                    }
                    None => {
                        if let Some(n) = UNKNOWN_ICE_SESSION_LOG.due() {
                            log::debug!(
                                "dropped {} ICE candidate(s) for unknown WebRTC session key, last: {}",
                                n,
                                ice.session_key
                            );
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub async fn start_tcp(server: ServerPtr, host: String) -> ResultType<()> {
        let host = check_port(&host, RENDEZVOUS_PORT);
        log::info!("start tcp: {}", hbb_common::websocket::check_ws(&host));
        crate::service_status::connecting(&host, false);
        let mut conn = connect_tcp(host.clone(), CONNECT_TIMEOUT).await?;
        let key = crate::get_key(true).await;
        crate::secure_tcp(&mut conn, &key).await?;
        let mut rz = Self {
            addr: conn.local_addr().into_target_addr()?,
            host: host.clone(),
            host_prefix: Self::get_host_prefix(&host),
            keep_alive: crate::DEFAULT_KEEP_ALIVE,
        };
        let mut timer = crate::rustdesk_interval(interval(crate::TIMER_OUT));
        let mut last_register_sent: Option<Instant> = None;
        let mut last_recv_msg = Instant::now();
        // we won't support connecting to multiple rendzvous servers any more, so we can use a global variable here.
        Config::set_host_key_confirmed(&rz.host_prefix, false);
        // Fork: the symmetric punch's answer can leave on this stream (encrypted ones only: it
        // names this end's mapping); its messages are queued here and written between the
        // loop's own.
        let (sym_tx, mut sym_rx) = mpsc::channel::<Message>(crate::sym_punch::registered::QUEUE);
        let sym_stream = use_ws() || conn.is_secured();
        let _sym_registration = sym_stream.then(|| crate::sym_punch::registered::install(sym_tx));
        loop {
            let mut update_latency = || {
                let latency = last_register_sent
                    .map(|x| x.elapsed().as_micros() as i64)
                    .unwrap_or(0);
                Config::update_latency(&host, latency);
                log::debug!("Latency of {}: {}ms", host, latency as f64 / 1000.);
            };
            select! {
                res = conn.next() => {
                    last_recv_msg = Instant::now();
                    crate::sym_punch::registered::heard();
                    let bytes = res.ok_or_else(|| anyhow::anyhow!("Rendezvous connection is reset by the peer"))??;
                    if bytes.is_empty() {
                        // After fixing frequent register_pk, for websocket, nginx need to set proxy_read_timeout to more than 60 seconds, eg: 120s
                        // https://serverfault.com/questions/1060525/why-is-my-websocket-connection-gets-closed-in-60-seconds
                        conn.send_bytes(bytes::Bytes::new()).await?;
                        continue; // heartbeat
                    }
                    let msg = Message::parse_from_bytes(&bytes)?;
                    rz.handle_resp(msg.union, Sink::Stream(&mut conn), &server, &mut update_latency).await?
                }
                Some(msg) = sym_rx.recv(), if sym_stream => {
                    crate::sym_punch::registered::forward_queued(&mut conn, msg).await?;
                }
                _ = timer.tick() => {
                    if SHOULD_EXIT.load(Ordering::SeqCst) {
                        break;
                    }
                    // https://www.emqx.com/en/blog/mqtt-keep-alive
                    if last_recv_msg.elapsed().as_millis() as u64 > rz.keep_alive as u64 * 3 / 2 {
                        bail!("Rendezvous connection is timeout");
                    }
                    if (!Config::get_key_confirmed() ||
                        !Config::get_host_key_confirmed(&rz.host_prefix)) &&
                        last_register_sent.map(|x| x.elapsed().as_millis() as i64).unwrap_or(REG_INTERVAL) >= REG_INTERVAL {
                        rz.register_pk(Sink::Stream(&mut conn)).await?;
                        last_register_sent = Some(Instant::now());
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn start(server: ServerPtr, host: String) -> ResultType<()> {
        log::info!("start rendezvous mediator of {}", host);
        //If the investment agent type is http or https, then tcp forwarding is enabled.
        if (cfg!(debug_assertions) && option_env!("TEST_TCP").is_some())
            || Config::is_proxy()
            || use_ws()
            || crate::is_udp_disabled()
            // An entry's native ports too: the way it was probed, and the one the key exchange
            // encrypts, where a replayed UDP registration could take the device's place.
            || Config::get_server_entry().is_some()
        {
            Self::start_tcp(server, host).await
        } else {
            Self::start_udp(server, host).await
        }
    }

    async fn handle_request_relay(&self, rr: RequestRelay, server: ServerPtr) -> ResultType<()> {
        if let Err(err) = self.check_relay_request(&rr, Instant::now()) {
            hbb_common::throttled_log!(PUNCH_LOG_INTERVAL, warn, "Ignored relay request: {}", err);
            return Ok(());
        }
        let addr = AddrMangle::decode(&rr.socket_addr);
        let last = *LAST_RELAY_MSG.lock().await;
        *LAST_RELAY_MSG.lock().await = (addr, Instant::now());
        // skip duplicate relay request messages
        if last.0 == addr && last.1.elapsed().as_millis() < 100 {
            return Ok(());
        }
        let meta = connection_meta(
            rr.control_permissions.into_option(),
            rr.controlled_context.into_option(),
        );

        self.create_relay(
            rr.socket_addr.into(),
            rr.relay_server,
            rr.uuid,
            server,
            rr.secure,
            false,
            None,
            Default::default(),
            String::new(),
            meta,
        )
        .await
    }

    async fn create_relay(
        &self,
        socket_addr: Vec<u8>,
        relay_server: String,
        uuid: String,
        server: ServerPtr,
        secure: bool,
        initiate: bool,
        lan_listener: Option<(tokio::net::TcpListener, PunchSlot)>,
        socket_addr_v6: bytes::Bytes,
        webrtc_sdp_answer: String,
        meta: ConnectionMeta,
    ) -> ResultType<()> {
        let peer_addr = AddrMangle::decode(&socket_addr);
        log::info!(
            "create_relay requested from {:?}, relay_server: {}, uuid: {}, secure: {}, {}",
            peer_addr,
            relay_server,
            uuid,
            secure,
            if initiate {
                "relaying on our own"
            } else {
                "the controlling side asked for it"
            },
        );

        let mut socket = connect_tcp(&*self.host, CONNECT_TIMEOUT).await?;
        // A relay response carrying an answer carries this machine's ICE candidates with it, so
        // that half goes out only on an encrypted channel. A server that does not complete the
        // exchange loses the answer, not the relay: the response goes without it, on a fresh
        // socket since the failed exchange may have consumed a message on this one, and the
        // controller falls back to its other transports.
        let mut webrtc_sdp_answer = webrtc_sdp_answer;
        if !webrtc_sdp_answer.is_empty() {
            let key = crate::get_key(true).await;
            if let Err(err) = crate::secure_tcp_required(&mut socket, &key).await {
                log::warn!("relaying without the WebRTC answer, it cannot be encrypted: {err}");
                webrtc_sdp_answer = String::new();
                socket = connect_tcp(&*self.host, CONNECT_TIMEOUT).await?;
            }
        }

        let mut msg_out = Message::new();
        let mut rr = RelayResponse {
            socket_addr: socket_addr.into(),
            version: crate::VERSION.to_owned(),
            socket_addr_v6,
            webrtc_sdp_answer,
            ..Default::default()
        };
        let lan_listener = lan_listener.and_then(|(listener, slot)| match listener.local_addr() {
            Ok(local_addr) => {
                crate::set_relay_response_lan_addr(&mut rr, local_addr);
                Some((listener, slot))
            }
            Err(err) => {
                log::info!("Failed to inspect WSS LAN race listener: {err}");
                drop(listener);
                drop(slot);
                None
            }
        });
        if initiate {
            rr.uuid = uuid.clone();
            rr.relay_server = relay_server.clone();
            rr.set_id(Config::get_id());
        }
        msg_out.set_relay_response(rr);
        socket.send(&msg_out).await?;
        if let Some((listener, slot)) = lan_listener {
            let server_for_lan = server.clone();
            let meta_for_lan = meta.clone();
            tokio::spawn(async move {
                crate::server::accept_connection_on_timeout(
                    server_for_lan,
                    listener,
                    peer_addr,
                    true,
                    meta_for_lan,
                    slot,
                    5_000,
                )
                .await;
            });
        }
        crate::create_relay_connection(
            server,
            relay_server,
            uuid,
            peer_addr,
            secure,
            is_ipv4(&self.addr),
            meta,
        )
        .await;
        Ok(())
    }

    async fn handle_intranet(&self, fla: FetchLocalAddr, server: ServerPtr) -> ResultType<()> {
        let addr = AddrMangle::decode(&fla.socket_addr);
        let last = *LAST_MSG.lock().await;
        *LAST_MSG.lock().await = (addr, Instant::now());
        // skip duplicate punch hole messages
        if last.0 == addr && last.1.elapsed().as_millis() < 100 {
            return Ok(());
        }
        let peer_addr_v6 = hbb_common::AddrMangle::decode(&fla.socket_addr_v6);
        let relay_server = self.get_relay_server(fla.relay_server.clone());
        remember_reported_relay(&relay_server, Instant::now());
        // Under ws a same-intranet request is answered over the LAN only with
        // `allow-ws-lan-direct`, which is also what this device declared when it registered.
        let relay = crate::ws_forces_relay() || Config::is_proxy();
        let mut socket_addr_v6 = Default::default();
        let meta = connection_meta(
            fla.control_permissions.clone().into_option(),
            fla.controlled_context.clone().into_option(),
        );
        // The v6 punch is a classic path, which ws leaves off whatever it lets through.
        if peer_addr_v6.port() > 0 && !relay && !use_ws() {
            socket_addr_v6 = start_ipv6(
                peer_addr_v6,
                addr,
                server.clone(),
                meta.clone(),
                UDP_PUNCHES.take(),
            )
            .await;
        }
        // Under ws `self.addr` is an end of the connection to the ws server, whose family says
        // nothing about this host's LAN address; `handle_intranet_` picks that one, IPv4, itself.
        if (use_ws() || is_ipv4(&self.addr)) && !relay && !config::is_disable_tcp_listen() {
            if let Err(err) = self
                .handle_intranet_(
                    fla.clone(),
                    server.clone(),
                    relay_server.clone(),
                    socket_addr_v6.clone(),
                    meta.clone(),
                )
                .await
            {
                log::info!("Failed to handle intranet: {:?}, will try relay", err);
            } else {
                return Ok(());
            }
        }
        let uuid = Uuid::new_v4().to_string();
        self.create_relay(
            fla.socket_addr.into(),
            relay_server,
            uuid,
            server,
            true,
            true,
            None,
            socket_addr_v6,
            String::new(),
            meta,
        )
        .await
    }

    async fn handle_intranet_(
        &self,
        fla: FetchLocalAddr,
        server: ServerPtr,
        relay_server: String,
        socket_addr_v6: bytes::Bytes,
        meta: ConnectionMeta,
    ) -> ResultType<()> {
        let peer_addr = AddrMangle::decode(&fla.socket_addr);
        log::debug!("Handle intranet from {:?}", peer_addr);
        // The listen this opens waits for the peer like a TCP punch and is declined like one; the
        // caller then relays, as it does when the listen fails for any other reason.
        let Some(slot) = TCP_PUNCHES.take() else {
            hbb_common::throttled_log!(
                PUNCH_LOG_INTERVAL,
                warn,
                "declined a LAN listen: {} TCP punches already in flight",
                TCP_PUNCHES.max
            );
            bail!("no place among the punches in flight");
        };
        let mut socket = connect_tcp(&*self.host, CONNECT_TIMEOUT).await?;
        // Over ws the connection's `local_addr()` is no address to report: this host's end of a
        // connection through the ws server (the server's end before hbb_common 423fb71), its port
        // one nothing listens on. The listener comes first then, on a fresh port of the address
        // that routes towards the requester, and its address is the one reported.
        let lan_listener = if matches!(socket, Stream::WebSocket(_)) {
            Some(ws_lan_listener(peer_addr, socket.local_addr()).await?)
        } else {
            None
        };
        let local_addr = match &lan_listener {
            Some(listener) => listener.local_addr()?,
            None => socket.local_addr(),
        };
        // we saw invalid local_addr while using proxy, local_addr.ip() == "::1"
        let local_addr: SocketAddr =
            format!("{}:{}", local_addr.ip(), local_addr.port()).parse()?;
        let mut msg_out = Message::new();
        msg_out.set_local_addr(LocalAddr {
            id: Config::get_id(),
            socket_addr: AddrMangle::encode(peer_addr).into(),
            local_addr: AddrMangle::encode(local_addr).into(),
            relay_server,
            version: crate::VERSION.to_owned(),
            socket_addr_v6,
            ..Default::default()
        });
        let bytes = msg_out.write_to_bytes()?;
        socket.send_raw(bytes).await?;
        // Answered: the server has paired the requester with this, and the requester relays on
        // its own if the LAN fails. Nothing below may fall back to a relay of ours, which no one
        // would pair with; failures end in the log, as they do for a TCP punch.
        match lan_listener {
            Some(listener) => {
                drop(socket);
                crate::accept_connection_on(server.clone(), listener, peer_addr, true, meta, slot)
                    .await
            }
            None => {
                crate::accept_connection(server.clone(), socket, peer_addr, true, meta, slot).await
            }
        }
        Ok(())
    }

    /// Build the WebRTC answerer for a punch-hole offer and return the SDP answer that rides in
    /// the punch reply (PunchHoleSent / RelayResponse).
    ///
    /// Awaited inline on the punch-reply path, which only holds because everything here is local
    /// (pc + keygen + SDP; trickle means the answer carries no candidates). Keep network I/O out
    /// — connection setup belongs in the detached task below.
    async fn spawn_webrtc_answerer(
        &self,
        ph: &PunchHole,
        relay_only_ice: bool,
        server: ServerPtr,
        peer_addr: SocketAddr,
        meta: ConnectionMeta,
    ) -> ResultType<String> {
        let Some(slot) = AnswererSlot::take() else {
            hbb_common::throttled_log!(
                ICE_LOG_INTERVAL,
                warn,
                "declined a WebRTC offer: {} answerers already in flight",
                MAX_WEBRTC_ANSWERERS
            );
            return Ok(String::new());
        };
        let mut stream =
            WebRTCStream::new(&ph.webrtc_sdp_offer, relay_only_ice, CONNECT_TIMEOUT).await?;
        let answer = stream.local_endpoint().to_owned();
        let session_key = stream.session_key().to_owned();
        let return_route = ph.socket_addr.clone();

        // A duplicate PunchHole (the offerer re-sends the same request across punch attempts)
        // resolves to the SESSIONS-cached stream. `take_local_ice_rx` yields the receiver
        // exactly once per stream instance, so `None` here means an answerer was already
        // spawned for this offer: return the (identical) cached answer without spawning a
        // second connect task. Otherwise two `create_tcp_connection` tasks would detach and
        // read the same data channel, interleaving the handshake and corrupting the session.
        let Some(mut local_ice_rx) = stream.take_local_ice_rx() else {
            return Ok(answer);
        };

        // Bounded: how many candidates arrive is the sender's choice, while draining one costs a
        // JSON parse and the ICE agent's lock, so an unbounded queue lets whoever can reach this
        // session's route grow it without limit inside a long-lived service process. A full queue
        // drops the newest candidate, and the controller re-sends it once — the digests beside the
        // sender are what keep that re-send from spending a slot of its own.
        let (remote_ice_tx, mut remote_ice_rx) = mpsc::channel::<String>(MAX_PENDING_REMOTE_ICE);
        let own_ice_tx = remote_ice_tx.clone();
        WEBRTC_ICE_TXS
            .lock()
            .await
            .insert(session_key.clone(), IceRoute::new(remote_ice_tx));

        let stream_for_remote_ice = stream.clone();
        tokio::spawn(async move {
            while let Some(candidate) = remote_ice_rx.recv().await {
                if let Err(err) = stream_for_remote_ice.add_remote_ice_candidate(&candidate).await
                {
                    if let Some(n) = REJECTED_REMOTE_ICE_LOG.due() {
                        log::warn!(
                            "failed to add {} remote WebRTC ICE candidate(s), last: {}",
                            n,
                            err
                        );
                    }
                }
            }
        });

        {
            let host = self.host.clone();
            let socket_addr = return_route.clone();
            let session_key_for_ice = session_key.clone();
            tokio::spawn(async move {
                // Candidates ride a dedicated TCP connection to the rendezvous server, like
                // the answer, NOT the mediator channel: that channel is UDP in the default
                // setup, and target deployments front hbbs with websocket/TCP only, where
                // its UDP port is unreachable. The server keeps candidate-carrying TCP
                // connections open, so one lazily-opened connection serves the whole
                // trickle, and TCP reliability replaces the old 400ms duplicate re-send
                // (the controller keeps its own re-send for the server->peer UDP downlink).
                let mut conn = None;
                let key = crate::get_key(true).await;
                while let Some(candidate) = local_ice_rx.recv().await {
                    let mut msg = Message::new();
                    msg.set_ice_candidate(IceCandidate {
                        socket_addr: socket_addr.clone(),
                        session_key: session_key_for_ice.clone(),
                        candidate,
                        ..Default::default()
                    });
                    // One reconnect attempt per candidate: the first send after an hbbs
                    // restart or an idle-killed connection fails on the stale stream.
                    for _ in 0..2 {
                        if conn.is_none() {
                            match connect_tcp(&*host, CONNECT_TIMEOUT).await {
                                Ok(mut s) => {
                                    // Candidates are every interface address of this machine:
                                    // sent only on a channel that is actually encrypted, else
                                    // this WebRTC attempt goes without them.
                                    if let Err(err) = crate::secure_tcp_required(&mut s, &key).await
                                    {
                                        log::warn!(
                                            "failed to secure the WebRTC ICE candidate connection: {}",
                                            err
                                        );
                                        break;
                                    }
                                    conn = Some(s);
                                }
                                Err(err) => {
                                    log::warn!(
                                        "failed to connect for WebRTC ICE candidate: {}",
                                        err
                                    );
                                    break;
                                }
                            }
                        }
                        if let Some(s) = conn.as_mut() {
                            match s.send(&msg).await {
                                Ok(()) => break,
                                Err(err) => {
                                    log::debug!(
                                        "WebRTC ICE candidate send failed, reconnecting: {}",
                                        err
                                    );
                                    conn = None;
                                }
                            }
                        }
                    }
                }
            });
        }

        let session_key_for_cleanup = session_key.clone();
        tokio::spawn(async move {
            let result = stream.wait_connected(CONNECT_TIMEOUT).await;
            // Only evict our own route. The key is the offer's DTLS fingerprint, identical across
            // the controller's punch retries, so a retry that built a fresh answerer has already
            // replaced this entry — removing it blindly would delete the live session's sender and
            // leave it receiving no candidates at all.
            {
                let mut txs = WEBRTC_ICE_TXS.lock().await;
                if txs
                    .get(&session_key_for_cleanup)
                    .is_some_and(|route| route.is_same_channel(&own_ice_tx))
                {
                    txs.remove(&session_key_for_cleanup);
                }
            }
            if let Err(err) = result {
                log::warn!("webrtc wait_connected failed: {}", err);
                // Release the pc now rather than waiting for the ICE agent to time out into a
                // terminal state (~30s); this also drops the SESSIONS entry promptly. The slot
                // goes with it and comes back when the teardown has finished, not when this task
                // gives up on the offer: what it stands for is a peer connection built for an
                // unauthenticated offer, and one that will not die still costs what it costs.
                // `pc.close()` has no timeout of its own, so were the slot freed here a teardown
                // that never finished would leave the pcs to pile up unbounded, with the count
                // reading zero. Detached, the wait is on WEBRTC_RT, which owns the pc, and not on
                // this task.
                stream.close_detached_with(slot);
                return;
            }
            // The channel is open: from here the session is a connection like any other, and the
            // connection layer's own limits apply to it.
            drop(slot);
            // create_tcp_connection takes ownership of the stream; keep a handle to close the pc
            // once the session returns. It runs the whole session and returns Ok on normal end,
            // Err on setup failure — either way the pc must be closed, else it lingers forever in
            // SESSIONS (its state handler only fires on a terminal ICE state, which a cleanly
            // closed session may never reach) leaking the pc, channels, and socket fds.
            // A stream that joins a session as a further path takes this duty with it (the pc
            // must stay up as long as that path does); `closer.run()` below then does nothing.
            let stream_for_cleanup = stream.clone();
            let closer = crate::session::registry::Closer::new(move || {
                Box::pin(async move { stream_for_cleanup.close().await })
            });
            let mut meta = meta;
            meta.closer = Some(closer.clone());
            if let Err(err) = crate::server::create_tcp_connection(
                server,
                Stream::WebRTC(stream),
                peer_addr,
                true,
                meta,
            )
            .await
            {
                log::warn!("failed to create WebRTC server connection: {}", err);
            }
            closer.run().await;
        });

        Ok(answer)
    }

    async fn handle_punch_hole(&self, ph: PunchHole, server: ServerPtr) -> ResultType<()> {
        let mut peer_addr = AddrMangle::decode(&ph.socket_addr);
        let last = *LAST_MSG.lock().await;
        *LAST_MSG.lock().await = (peer_addr, Instant::now());
        // skip duplicate punch hole messages
        if last.0 == peer_addr && last.1.elapsed().as_millis() < 100 {
            return Ok(());
        }
        // Fork: a request that carries a symmetric punch is a direct-only request of its own (the
        // requester's other legs are requests of their own): it gets the punch or no answer at
        // all. The legs below would set up a relay that nobody joins, or answer without the
        // symmetric field, which the requester takes for a peer that cannot punch.
        if crate::sym_punch::wire::SymHole::from_punch_hole(&ph).is_some() {
            if let Some(started) = self.sym_punch_hole(&ph, peer_addr, &server) {
                return started;
            }
            hbb_common::throttled_log!(
                PUNCH_LOG_INTERVAL,
                info,
                "a symmetric punch request this end does not take gets no other answer"
            );
            return Ok(());
        }
        let peer_addr_v6 = hbb_common::AddrMangle::decode(&ph.socket_addr_v6);
        let local_proxy = use_ws() || Config::is_proxy();
        let relay = local_proxy || ph.force_relay;
        let mut socket_addr_v6 = Default::default();
        let meta = connection_meta(
            ph.control_permissions.clone().into_option(),
            ph.controlled_context.clone().into_option(),
        );
        // The controller's force_relay alone does not say whether ICE must be Relay-only; its
        // offer envelope does. `ice_policy: "all"` means the relay was forced by the transport
        // (ws), so answer with full ICE and let a direct pair form.
        let webrtc_relay_only =
            ph.force_relay && !WebRTCStream::endpoint_declares_all_ice(&ph.webrtc_sdp_offer);
        // No enable-webrtc check here: it is LocalConfig, which the UI process writes and never
        // syncs over IPC, so this (server) process would read the private-server default of "N"
        // and refuse to answer in exactly the self-hosted deployments the transport is for.
        // A proxy still rules it out — ICE would bypass it and leak the real IP.
        let webrtc_viable = !ph.webrtc_sdp_offer.is_empty()
            && !Config::is_proxy()
            && (!webrtc_relay_only || WebRTCStream::has_turn_server());
        let webrtc_sdp_answer = if webrtc_viable {
            self.spawn_webrtc_answerer(
                &ph,
                webrtc_relay_only,
                server.clone(),
                peer_addr,
                meta.clone(),
            )
            .await
            .unwrap_or_else(|err| {
                log::warn!("failed to create WebRTC answer: {}", err);
                String::new()
            })
        } else {
            String::new()
        };
        // Whether the v4 legs relay is known here, and decides whether a v4 place is taken at
        // all: the relay branch below runs the whole session, and a place held across it would
        // let ordinary relay traffic use the pool up. The v6 punch is not relayed with them - a
        // symmetric NAT on v4 says nothing about v6 - and its place is taken after the v4 one,
        // or it could be the last and leave the punch the peer counts on with none.
        let relay_v4 = v4_goes_relay(
            ph.nat_type.enum_value() == Ok(NatType::SYMMETRIC),
            Config::get_nat_type() == NatType::SYMMETRIC as i32,
            relay,
            config::is_disable_tcp_listen() && ph.udp_port <= 0,
        );
        // Fork: decided before any UDP place is taken, so a request whose answer goes over TCP
        // (and therefore never punches UDP) neither holds a v4 place nor costs its v6 punch one.
        let answer_over_tcp = answer_goes_over_tcp(
            !ph.webrtc_sdp_offer.is_empty(),
            ph.udp_port,
            !webrtc_sdp_answer.is_empty(),
        );
        let punch_udp = !relay_v4 && ph.udp_port > 0 && !answer_over_tcp;
        let punch_tcp = !relay_v4 && ph.udp_port <= 0 && ph.webrtc_sdp_offer.is_empty();
        let punch_v6 = peer_addr_v6.port() > 0 && !relay;
        let (slot_udp, slot_v6) = UDP_PUNCHES.take_pair(punch_udp, punch_v6);
        let slot_tcp = punch_tcp.then(|| TCP_PUNCHES.take()).flatten();
        let lan_listener = if crate::ws_lan_race_listener_allowed(
            crate::punch_hole_lan_race_allowed(&ph),
            !ph.webrtc_sdp_offer.is_empty(),
            use_ws(),
            crate::ws_lan_direct_allowed(),
            Config::is_proxy(),
            config::is_disable_tcp_listen(),
            ph.force_relay,
        ) {
            let via = match &self.addr {
                TargetAddr::Ip(addr) => Some(*addr),
                _ => None,
            };
            match via.and_then(|_| TCP_PUNCHES.take()).zip(via) {
                Some((slot, via)) => match ws_lan_listener(peer_addr, via).await {
                    Ok(listener) => Some((listener, slot)),
                    Err(err) => {
                        log::info!("Failed to open WSS LAN race listener: {err}");
                        drop(slot);
                        None
                    }
                },
                None => {
                    hbb_common::throttled_log!(
                        PUNCH_LOG_INTERVAL,
                        warn,
                        "declined a WSS LAN race listener: {} TCP punches already in flight",
                        TCP_PUNCHES.max
                    );
                    None
                }
            }
        } else {
            None
        };
        if punch_v6 {
            socket_addr_v6 = start_ipv6(
                peer_addr_v6,
                peer_addr,
                server.clone(),
                meta.clone(),
                slot_v6,
            )
            .await;
        }
        let relay_server = self.get_relay_server(ph.relay_server);
        remember_reported_relay(&relay_server, Instant::now());
        // for ensure, websocket go relay directly
        // A symmetric NAT relays the legacy transports but deliberately not WebRTC: the answer
        // built above rides along on the relay request, and ICE probes the candidate pairs rather
        // than trusting this classification, so a direct WebRTC pair can still form on a
        // connection this branch has already called relay-only. Do not gate the answerer on
        // nat_type to make the two agree.
        if relay_v4 {
            log::info!(
                "Relaying for {:?} rather than punching: {}",
                peer_addr,
                relay_reasons(
                    ph.nat_type.enum_value() == Ok(NatType::SYMMETRIC),
                    Config::get_nat_type() == NatType::SYMMETRIC as i32,
                    local_proxy,
                    ph.force_relay,
                    config::is_disable_tcp_listen() && ph.udp_port <= 0,
                )
            );
            let uuid = Uuid::new_v4().to_string();
            return self
                .create_relay(
                    ph.socket_addr.into(),
                    relay_server,
                    uuid,
                    server,
                    true,
                    true,
                    lan_listener,
                    socket_addr_v6.clone(),
                    webrtc_sdp_answer.clone(),
                    meta,
                )
                .await;
        }
        use hbb_common::protobuf::Enum;
        let nat_type = NatType::from_i32(Config::get_nat_type()).unwrap_or(NatType::UNKNOWN_NAT);
        let msg_punch = PunchHoleSent {
            socket_addr: ph.socket_addr,
            id: Config::get_id(),
            relay_server,
            nat_type: nat_type.into(),
            version: crate::VERSION.to_owned(),
            socket_addr_v6,
            webrtc_sdp_answer,
            ..Default::default()
        };
        // Fork: an answer is never put in the UDP PunchHoleSent: the mediator channel is plain
        // UDP and carries no `secure_tcp_required` guarantee. With an answer to return, the
        // reply goes over the encrypted TCP channel, which hbbs forwards as the one response to
        // the controller (it takes a single PunchHoleSent per request), so the UDP punch is
        // not made for this request and ICE carries the direct path. If that channel cannot be
        // secured, a UDP punch without the answer is still better than nothing.
        if answer_over_tcp {
            let mut msg_out = Message::new();
            msg_out.set_punch_hole_sent(msg_punch.clone());
            // Return the answer over its own short-lived TCP connection rather than the mediator
            // channel: that channel is UDP by default, and hbbs applies UDP-punch semantics
            // (source-address observation) to a PunchHoleSent that arrives on it. No TCP punch
            // is made — the controller keeps its request socket for trickled ICE.
            let sent = async {
                let mut socket = connect_tcp(&*self.host, CONNECT_TIMEOUT).await?;
                // The answer goes out only on a channel that is actually encrypted; otherwise
                // this WebRTC attempt is abandoned and the controller falls back to its other
                // transports.
                crate::secure_tcp_required(&mut socket, &crate::get_key(true).await).await?;
                socket.send(&msg_out).await
            }
            .await;
            match sent {
                Ok(()) => return Ok(()),
                Err(err) if ph.udp_port > 0 => {
                    log::warn!("WebRTC answer not sent over TCP ({err}), UDP punch without it");
                    peer_addr.set_port(ph.udp_port as u16);
                    return self
                        .punch_udp_hole(peer_addr, server, msg_punch, meta, UDP_PUNCHES.take())
                        .await;
                }
                Err(err) => return Err(err),
            }
        }
        if ph.udp_port > 0 {
            peer_addr.set_port(ph.udp_port as u16);
            self.punch_udp_hole(peer_addr, server, msg_punch, meta, slot_udp)
                .await?;
            return Ok(());
        }
        log::debug!("Punch tcp hole to {:?}", peer_addr);
        let mut socket = {
            let socket = connect_tcp(&*self.host, CONNECT_TIMEOUT).await?;
            let local_addr = socket.local_addr();
            // key important here for punch hole to tell my gateway incoming peer is safe.
            // Awaited rather than spawned so the mapping exists before `PunchHoleSent` goes out;
            // `local_addr` itself is shared, not exclusive - every socket here binds it with the
            // reuse flags `new_socket` sets.
            allow_err!(socket_client::connect_tcp_local(peer_addr, Some(local_addr), 30).await);
            socket
        };
        let mut msg_out = Message::new();
        msg_out.set_punch_hole_sent(msg_punch);
        let bytes = msg_out.write_to_bytes()?;
        socket.send_raw(bytes).await?;
        let local_addr = socket.local_addr();
        // The listener inside takes this address over, so the mediator's socket goes first.
        drop(socket);
        // The reply went out above: declined is the listen alone, so the controller's TCP attempt
        // meets nothing and its v6 one goes on.
        let Some(slot) = slot_tcp else {
            hbb_common::throttled_log!(
                PUNCH_LOG_INTERVAL,
                warn,
                "declined a TCP punch: {} TCP punches already in flight",
                TCP_PUNCHES.max
            );
            return Ok(());
        };
        punch_tcp_until_connected(server, peer_addr, local_addr, meta, slot).await;
        Ok(())
    }

    /// The symmetric punch `ph` asks for, if it asks for one this end answers: `Some` once the
    /// session is started (it runs on its own task and holds its place until it ends), `None`
    /// when there is none to start: a request that carries no valid 1006, or one this end does
    /// not answer (option off, a proxy, the relay forced, no capability, a controller that is
    /// not at a public IPv4 address, no place or the source's turn not yet come). The caller
    /// answers a valid one that is not taken with nothing at all. A symmetric controller is answered as the cone end (T); a cone
    /// one, which names the port it is probed at, as the symmetric end (S), if the NAT test says
    /// this end is an easy symmetric one.
    fn sym_punch_hole(
        &self,
        ph: &PunchHole,
        peer_addr: SocketAddr,
        server: &ServerPtr,
    ) -> Option<ResultType<()>> {
        use crate::sym_punch::{plan, wire::{self, SymHole}};
        let hole = SymHole::from_punch_hole(ph)?;
        if !plan::target_answers(
            plan::enabled(),
            ph.force_relay,
            Config::is_proxy(),
            plan::declared_capability(),
            &hole,
        ) {
            return None;
        }
        let std::net::IpAddr::V4(controller) = hbb_common::try_into_v4(peer_addr).ip() else {
            return None;
        };
        if !crate::sym_punch::target::sprayable(controller) {
            return None;
        }
        let s_role = if hole.class == wire::CLASS_CONE {
            Some(self.sym_s_role(&hole, controller)?)
        } else {
            None
        };
        let slot = match try_take_sym_slot(std::net::IpAddr::V4(controller), Instant::now()) {
            Ok(slot) => slot,
            Err(SymDecline::InFlight) => {
                hbb_common::throttled_log!(
                    PUNCH_LOG_INTERVAL,
                    warn,
                    "declined a symmetric punch: {} already in flight",
                    SYM_PUNCHES.max
                );
                return None;
            }
            Err(SymDecline::SourceCooldown) => {
                hbb_common::throttled_log!(
                    PUNCH_LOG_INTERVAL,
                    warn,
                    "declined a symmetric punch: the source asked a moment ago"
                );
                return None;
            }
        };
        let rz = self.clone();
        let (ph, server) = (ph.clone(), server.clone());
        tokio::spawn(async move {
            match s_role {
                Some((controller, class, near, exit_ip)) => allow_err!(
                    rz.serve_sym_punch_s(ph, hole, controller, class, near, exit_ip, slot, server)
                        .await
                ),
                None => {
                    allow_err!(rz.serve_sym_punch(ph, hole, controller, slot, server).await)
                }
            }
        });
        Some(Ok(()))
    }

    /// What this end needs to be the symmetric end of a cone controller at `controller`: the
    /// address to probe (the IP the server vouched for, the port the request declared), this
    /// end's own class and its exit IP, as the NAT test last found them. `None` for anything
    /// else: no port, a NAT that is not one an easy symmetric end can be, or an exit that is not
    /// IPv4 or not one address.
    fn sym_s_role(
        &self,
        hole: &crate::sym_punch::wire::SymHole,
        controller: std::net::Ipv4Addr,
    ) -> Option<(
        SocketAddr,
        crate::sym_punch::classify::NatClass,
        bool,
        std::net::Ipv4Addr,
    )> {
        use crate::sym_punch::classify::{NatClass, NAT_CACHE};
        let port = hole.port?;
        let class = NAT_CACHE.get(std::time::Instant::now(), None)?;
        let std::net::IpAddr::V4(exit_ip) = class.exit_ip? else {
            return None;
        };
        if class.ip_varies || !matches!(class.class, NatClass::EasyInc | NatClass::EasyDec) {
            return None;
        }
        Some((
            SocketAddr::new(std::net::IpAddr::V4(controller), port),
            class.class,
            class.near,
            exit_ip,
        ))
    }

    /// The cone end of a symmetric punch to the end: answer, spray, and on a hit take the KCP
    /// connection like the classic UDP target does.
    async fn serve_sym_punch(
        &self,
        ph: PunchHole,
        hole: crate::sym_punch::wire::SymHole,
        controller: std::net::Ipv4Addr,
        slot: PunchSlot,
        server: ServerPtr,
    ) -> ResultType<()> {
        let meta = connection_meta(
            ph.control_permissions.clone().into_option(),
            ph.controlled_context.clone().into_option(),
        );
        let relay_server = self.get_relay_server(ph.relay_server.clone());
        use hbb_common::protobuf::Enum;
        let nat_type = NatType::from_i32(Config::get_nat_type()).unwrap_or(NatType::UNKNOWN_NAT);
        let host = self.host.clone();
        let tm = Instant::now();
        let served = crate::sym_punch::target::serve(
            &hole,
            std::net::IpAddr::V4(controller),
            Default::default(),
            sym_outgoing(host, hole.version >= crate::sym_punch::wire::HOLE_VERSION_KEEP_OPEN, false),
            |answer| {
                let mut msg_out = Message::new();
                msg_out.set_punch_hole_sent(sym_answer_sent(&ph, relay_server, nat_type, &answer));
                msg_out
            },
        )
        .await?;
        // the S end's session comes from the mapping its win is on: follow that one
        let peer = crate::sym_punch::target::learn_peer(
            &served.socket,
            std::net::IpAddr::V4(controller),
            served.peer,
            crate::sym_punch::target::LEARN_PEER_WAIT,
        )
        .await;
        let accepted = crate::sym_punch::target::accept_kcp(
            served.socket,
            peer,
            crate::sym_punch::target::KCP_ACCEPT,
        )
        .await;
        let (_kcp, stream) = accepted.map_err(|e| {
            anyhow::anyhow!(
                "symmetric punch from {peer}: KCP accept failed after {:?}: {e}",
                tm.elapsed()
            )
        })?;
        // The KCP session is up: from here it is a connection like any other and the connection
        // layer's own limits apply, so the place goes back for the next punch.
        drop(slot);
        let meta = ConnectionMeta {
            transport: Some("kcp"),
            ..meta
        };
        crate::server::create_tcp_connection(server, stream, peer, true, meta).await?;
        Ok(())
    }

    /// The symmetric end of a symmetric punch to a cone controller: probe its declared port,
    /// answer and hint over one connection to the server, and on a hit take the KCP connection
    /// like the classic UDP target does.
    async fn serve_sym_punch_s(
        &self,
        ph: PunchHole,
        hole: crate::sym_punch::wire::SymHole,
        controller: SocketAddr,
        class: crate::sym_punch::classify::NatClass,
        near: bool,
        exit_ip: std::net::Ipv4Addr,
        slot: PunchSlot,
        server: ServerPtr,
    ) -> ResultType<()> {
        use crate::sym_punch::{target, wire};
        let meta = connection_meta(
            ph.control_permissions.clone().into_option(),
            ph.controlled_context.clone().into_option(),
        );
        let relay_server = self.get_relay_server(ph.relay_server.clone());
        use hbb_common::protobuf::Enum;
        let nat_type = NatType::from_i32(Config::get_nat_type()).unwrap_or(NatType::UNKNOWN_NAT);
        let host = self.host.clone();
        let tm = Instant::now();
        let quote = ph.socket_addr.clone();
        let served = target::serve_s(
            &hole,
            controller,
            class,
            near,
            Default::default(),
            quote,
            move |port| {
                let answer = wire::SymAnswer {
                    class: wire::class_to_wire(class).unwrap_or(wire::CLASS_EASY_INC),
                    ip: exit_ip,
                    port,
                };
                sym_answer_sent(&ph, relay_server.clone(), nat_type, &answer)
            },
            sym_outgoing(host, hole.version >= crate::sym_punch::wire::HOLE_VERSION_KEEP_OPEN, true),
        )
        .await?;
        let peer = served.peer;
        log::info!(
            "sym punch: KCP accept from {peer} on {:?}, {:?} since the request",
            served.socket.local_addr().ok(),
            tm.elapsed()
        );
        let accepted = target::accept_kcp(
            served.socket,
            peer,
            crate::sym_punch::target::KCP_ACCEPT,
        )
        .await;
        let (_kcp, stream) = accepted.map_err(|e| {
            anyhow::anyhow!(
                "symmetric punch from {peer}: KCP accept failed after {:?}: {e}",
                tm.elapsed()
            )
        })?;
        log::info!("sym punch: KCP session up with {peer} after {:?}", tm.elapsed());
        drop(slot);
        let meta = ConnectionMeta {
            transport: Some("kcp"),
            ..meta
        };
        crate::server::create_tcp_connection(server, stream, peer, true, meta).await?;
        Ok(())
    }

    async fn punch_udp_hole(
        &self,
        peer_addr: SocketAddr,
        server: ServerPtr,
        mut msg_punch: PunchHoleSent,
        meta: ConnectionMeta,
        slot: Option<PunchSlot>,
    ) -> ResultType<()> {
        // Fork: this datagram is plain UDP; the SDP answer travels only over the encrypted TCP
        // channel (see the caller), never here.
        msg_punch.webrtc_sdp_answer.clear();
        let mut msg_out = Message::new();
        msg_out.set_punch_hole_sent(msg_punch);
        let (socket, addr) = new_direct_udp_for(&self.host).await?;
        let data = msg_out.write_to_bytes()?;
        socket.send_to(&data, addr).await?;
        // The reply is out, and with it the v6 address: declined is the listen
        // alone, and the socket goes at once - a declined request is not worth one kept for its
        // resends, and the controller re-asks on its own. Its v4 attempt at a mapping that no
        // longer answers fails on its own while its other transports go on.
        let Some(slot) = slot else {
            hbb_common::throttled_log!(
                PUNCH_LOG_INTERVAL,
                warn,
                "declined a UDP punch: {} UDP punches already in flight",
                UDP_PUNCHES.max
            );
            return Ok(());
        };
        let socket_cloned = socket.clone();
        tokio::spawn(async move {
            for _ in 0..2 {
                let tm = (hbb_common::time_based_rand() % 20 + 10) as f32 / 1000.;
                hbb_common::sleep(tm).await;
                socket.send_to(&data, addr).await.ok();
            }
        });
        udp_nat_listen(
            socket_cloned.clone(),
            peer_addr,
            peer_addr,
            server,
            meta,
            slot,
        )
        .await?;
        Ok(())
    }

    async fn register_pk(&mut self, socket: Sink<'_>) -> ResultType<()> {
        // Throttle register_pk when the device is awaiting deployment: server
        // already told us we're not in its db; sending more often than every
        // DEPLOY_RETRY_INTERVAL ms is wasted traffic until the operator runs
        // `rustdesk --deploy --token <api_token>`.
        if NEEDS_DEPLOY.load(Ordering::SeqCst) {
            let mut last = LAST_NOT_DEPLOYED_REGISTER.lock().await;
            if let Some(t) = *last {
                if (t.elapsed().as_millis() as i64) < DEPLOY_RETRY_INTERVAL {
                    return Ok(());
                }
            }
            *last = Some(Instant::now());
        } else {
            *LAST_NOT_DEPLOYED_REGISTER.lock().await = None;
        }
        let mut msg_out = Message::new();
        let pk = Config::get_key_pair().1;
        let uuid = hbb_common::get_uuid();
        let id = Config::get_id();
        let mut rk = RegisterPk {
            id,
            uuid: uuid.into(),
            pk: pk.into(),
            no_register_device: Config::no_register_device(),
            ..Default::default()
        };
        // Every registration says it afresh: one without it takes it back on the server. Under ws
        // `self.addr` is an end of the connection to the server, whose route tells whether there
        // is a LAN address.
        let via = match &self.addr {
            TargetAddr::Ip(addr) => Some(*addr),
            _ => None,
        };
        if via.map_or(false, crate::ws_lan_direct_declared) {
            rk.mut_unknown_fields()
                .add_varint(crate::REGISTER_PK_WS_LAN_DIRECT, 1);
        }
        crate::sym_punch::wire::declare_cap(
            &mut rk,
            crate::sym_punch::plan::registration_capability().await,
        );
        let encrypted_stream = match &socket {
            Sink::Framed(_, _) => false,
            Sink::Stream(stream) => stream_allows_login_token(stream, &self.host),
        };
        crate::service_login::mark_register_pk(&mut rk, encrypted_stream);
        msg_out.set_register_pk(rk);
        socket.send(&msg_out).await?;
        SENT_REGISTER_PK.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn handle_uuid_mismatch(&mut self, socket: Sink<'_>) -> ResultType<()> {
        {
            let mut solving = SOLVING_PK_MISMATCH.lock().await;
            if solving.is_empty() || *solving == self.host {
                log::info!("UUID_MISMATCH received from {}", self.host);
                Config::set_key_confirmed(false);
                Config::update_id();
                *solving = self.host.clone();
            } else {
                return Ok(());
            }
        }
        self.register_pk(socket).await
    }

    async fn register_peer(&mut self, socket: Sink<'_>) -> ResultType<()> {
        let solving = SOLVING_PK_MISMATCH.lock().await;
        if !(solving.is_empty() || *solving == self.host) {
            return Ok(());
        }
        drop(solving);
        if !Config::get_key_confirmed() || !Config::get_host_key_confirmed(&self.host_prefix) {
            log::info!(
                "register_pk of {} due to key not confirmed",
                self.host_prefix
            );
            return self.register_pk(socket).await;
        }
        let id = Config::get_id();
        log::trace!(
            "Register my id {:?} to rendezvous server {:?}",
            id,
            self.addr,
        );
        let mut msg_out = Message::new();
        let serial = Config::get_serial();
        msg_out.set_register_peer(RegisterPeer {
            id,
            serial,
            ..Default::default()
        });
        socket.send(&msg_out).await?;
        Ok(())
    }

    fn get_relay_server(&self, provided_by_rendezvous_server: String) -> String {
        // An entry's relay goes with it: the way to the relay through that entry. One that
        // leaves it out leaves it to the ID server, not to the single server options.
        let mut relay_server = match Config::get_server_entry() {
            Some(entry) => entry.relay,
            None => Config::get_option("relay-server"),
        };
        if relay_server.is_empty() {
            relay_server = provided_by_rendezvous_server;
        }
        if relay_server.is_empty() {
            relay_server = crate::increase_port(&self.host, 1);
        }
        relay_server
    }

    fn check_relay_request(&self, rr: &RequestRelay, now: Instant) -> ResultType<()> {
        crate::common::check_relay_uuid(&rr.uuid)?;
        if !is_reported_relay(&rr.relay_server, now)
            && check_port(&rr.relay_server, config::RELAY_PORT)
                != check_port(self.get_relay_server(String::new()), config::RELAY_PORT)
        {
            bail!(
                "relay server {:?} was not offered by this peer",
                rr.relay_server
            );
        }
        Ok(())
    }
}

fn get_direct_port() -> i32 {
    let mut port = Config::get_option("direct-access-port")
        .parse::<i32>()
        .unwrap_or(0);
    if port <= 0 {
        port = RENDEZVOUS_PORT + 2;
    }
    port
}

async fn direct_server(server: ServerPtr) {
    let mut listener = None;
    let mut port = 0;
    loop {
        let disabled = !option2bool(
            OPTION_DIRECT_SERVER,
            &Config::get_option(OPTION_DIRECT_SERVER),
        ) || option2bool("stop-service", &Config::get_option("stop-service"));
        if !disabled && listener.is_none() {
            port = get_direct_port();
            match hbb_common::tcp::listen_any(port as _).await {
                Ok(l) => {
                    listener = Some(l);
                    log::info!(
                        "Direct server listening on: {:?}",
                        listener.as_ref().map(|l| l.local_addr())
                    );
                }
                Err(err) => {
                    // to-do: pass to ui
                    log::error!(
                        "Failed to start direct server on port: {}, error: {}",
                        port,
                        err
                    );
                    loop {
                        if port != get_direct_port() {
                            break;
                        }
                        sleep(1.).await;
                    }
                }
            }
        }
        if let Some(l) = listener.as_mut() {
            if disabled || port != get_direct_port() {
                log::info!("Exit direct access listen");
                listener = None;
                continue;
            }
            if let Ok(Ok((stream, addr))) = hbb_common::timeout(1000, l.accept()).await {
                stream.set_nodelay(true).ok();
                log::info!("direct access from {}", addr);
                let local_addr = stream
                    .local_addr()
                    .unwrap_or(Config::get_any_listen_addr(true));
                let server = server.clone();
                tokio::spawn(async move {
                    allow_err!(
                        crate::server::create_tcp_connection(
                            server,
                            hbb_common::Stream::from(stream, local_addr),
                            addr,
                            false,
                            ConnectionMeta::default(), // Direct connections don't have server-side user context.
                        )
                        .await
                    );
                });
            } else {
                sleep(0.1).await;
            }
        } else {
            sleep(1.).await;
        }
    }
}

enum Sink<'a> {
    Framed(&'a mut FramedSocket, &'a TargetAddr<'a>),
    Stream(&'a mut Stream),
}

fn stream_allows_login_token(stream: &Stream, host: &str) -> bool {
    match stream {
        Stream::WebSocket(_) => stream.is_secured() || ws_endpoint_allows_login_token(host),
        _ => stream.is_secured(),
    }
}

#[inline]
fn ws_endpoint_allows_login_token(host: &str) -> bool {
    hbb_common::websocket::check_ws(host).starts_with("wss://")
}

impl Sink<'_> {
    async fn send(self, msg: &Message) -> ResultType<()> {
        match self {
            Sink::Framed(socket, addr) => socket.send(msg, addr.to_owned()).await,
            Sink::Stream(stream) => stream.send(msg).await,
        }
    }
}

async fn start_ipv6(
    peer_addr_v6: SocketAddr,
    peer_addr_v4: SocketAddr,
    server: ServerPtr,
    meta: ConnectionMeta,
    slot: Option<PunchSlot>,
) -> bytes::Bytes {
    // Declining leaves the v4 path to carry the connection, as it already does wherever this
    // machine has no public IPv6 address.
    let Some(slot) = slot else {
        hbb_common::throttled_log!(
            PUNCH_LOG_INTERVAL,
            warn,
            "declined an IPv6 punch: {} UDP punches already in flight",
            UDP_PUNCHES.max
        );
        return Default::default();
    };
    crate::test_ipv6().await;
    if let Some((socket, local_addr_v6)) = crate::get_ipv6_socket().await {
        let server = server.clone();
        tokio::spawn(async move {
            allow_err!(
                udp_nat_listen(
                    socket.clone(),
                    peer_addr_v6,
                    peer_addr_v4,
                    server,
                    meta,
                    slot
                )
                .await
            );
        });
        return local_addr_v6;
    }
    Default::default()
}

async fn udp_nat_listen(
    socket: Arc<tokio::net::UdpSocket>,
    peer_addr: SocketAddr,
    peer_addr_v4: SocketAddr,
    server: ServerPtr,
    meta: ConnectionMeta,
    slot: PunchSlot,
) -> ResultType<()> {
    let tm = Instant::now();
    let socket_cloned = socket.clone();
    let func = async {
        socket.connect(peer_addr).await?;
        let init_packet = crate::punch_udp(socket.clone(), true).await?;
        let stream = crate::kcp_stream::KcpStream::accept(
            socket,
            Duration::from_millis(CONNECT_TIMEOUT as _),
            init_packet,
        )
        .await?;
        // The KCP session is up: from here it is a connection like any other and the connection
        // layer's own limits apply to it, so the place goes back for the next punch.
        drop(slot);
        let meta = ConnectionMeta {
            transport: Some("kcp"),
            ..meta
        };
        crate::server::create_tcp_connection(server, stream.1, peer_addr_v4, true, meta).await?;
        Ok(())
    };
    func.await.map_err(|e: anyhow::Error| {
        anyhow::anyhow!(
            "Stop listening on {:?} for remote {peer_addr} with KCP, {:?} elapsed: {e}",
            socket_cloned.local_addr(),
            tm.elapsed()
        )
    })?;
    Ok(())
}

/// Where the repeats start, and the factor they slow by. The controller's SYN arrives once, at an
/// instant we are never told, inside a window we are not told either: `Client::connect` sizes its
/// dial only after our PunchHoleSent, from its own rendezvous time and the direct failures it has
/// recorded for us - `CONNECT_TIMEOUT` between two known-asymmetric NATs that never failed, as
/// little as a second once one has. So the repeats cover our own ceiling instead, `CONNECT_TIMEOUT`,
/// which is as long as the accept below has always been willing to take a connection, and back
/// off across it: dense at the start, where every window begins and the short ones end, sparse
/// afterwards, which is `punch_udp`'s shape for the same reason.
const PUNCH_INTERVAL: f32 = 0.15;
const PUNCH_BACKOFF: f32 = 1.5;
const PUNCH_MAX_INTERVAL: f32 = 2.0;

/// The listener a same-intranet answer over ws reports: a fresh port on this host's LAN address
/// (`lan_ipv4_towards`) towards the requester as the server saw it, else on the route of the
/// rendezvous connection, `via` being an end of it. The requester is on this intranet, so the
/// route towards it is the one its connection comes back on; the rendezvous connection's is the
/// next best guess.
async fn ws_lan_listener(
    requester: SocketAddr,
    via: SocketAddr,
) -> ResultType<tokio::net::TcpListener> {
    ws_lan_listener_with(requester, via, crate::lan_ipv4_towards).await
}

async fn ws_lan_listener_with(
    requester: SocketAddr,
    via: SocketAddr,
    lan_ipv4: impl Fn(SocketAddr) -> Option<std::net::Ipv4Addr>,
) -> ResultType<tokio::net::TcpListener> {
    let ip = [requester, via]
        .into_iter()
        .map(hbb_common::try_into_v4)
        .filter(SocketAddr::is_ipv4)
        .find_map(lan_ipv4)
        .ok_or_else(|| anyhow::anyhow!("no LAN address of this host towards {requester}"))?;
    Ok(hbb_common::tcp::new_listener(SocketAddr::from((ip, 0)), false).await?)
}

/// How long a punch in flight may run past the deadline, and the only timer it runs on. A punch
/// is cancel-safe while it is still in SYN_SENT and not once the controller's SYN has crossed it:
/// the socket is then half way through a handshake, and dropping it there cuts the connection the
/// controller is opening - which its `connect` has already returned, so that attempt fails
/// outright rather than falling back to relay. A timer cannot tell the two states apart, so no
/// punch is cut on a schedule of its own, and none needs to be. A gateway that answers with RST
/// fails the connect at once, and the loop punches again. One that drops the SYN in silence
/// leaves the socket in SYN_SENT, where it holds the mapping open and the kernel re-sends the
/// SYN, and any SYN of the controller's that arrives crosses it - a second punch has nothing to
/// add. That leaves the deadline, and this much past it lets a crossing begun just before it
/// complete; Windows gives a SYN up at about 21s anyway.
const PUNCH_GRACE: u64 = 3000;

/// The punch above leaves before hbbs has told the controller where to dial, so it is never in
/// flight at the same time as the controller's SYN: it opens our NAT, meets nothing, and a gateway
/// that answers it with RST takes the mapping down with it - leaving the listener below waiting on
/// a hole that no longer exists. Punching again across the window in which the controller dials
/// rebuilds it, and once the controller sits in SYN_SENT one of those punches meets its SYN and
/// completes as a simultaneous open: a second way in, which a single punch never had.
///
/// `slot` is this punch's place among `TCP_PUNCHES`, given back the moment a connection is in
/// hand and before the session runs on it: from there the connection layer's own limits apply.
async fn punch_tcp_until_connected(
    server: ServerPtr,
    peer_addr: SocketAddr,
    local_addr: SocketAddr,
    meta: ConnectionMeta,
    slot: PunchSlot,
) {
    use hbb_common::tcp::new_listener;
    // Shadows the module's `std::time::Instant`: the deadline is held against tokio's sleeps and
    // timeouts, so it runs on their clock.
    use hbb_common::tokio::time::Instant;

    // Not fatal on its own - the punch below can still meet the controller's SYN without it, and
    // that half is the one a listener the OS refused to bind could not have covered anyway.
    let listener = match new_listener(local_addr, true).await {
        Ok(listener) => {
            log::info!("Server listening on: {local_addr}");
            Some(listener)
        }
        Err(err) => {
            log::warn!("Failed to listen on {local_addr} after punching: {err}");
            None
        }
    };
    // Bounds both halves: the punch keeps the mapping open only while the accept is still
    // willing to take a connection through it.
    let until = Instant::now() + Duration::from_millis(CONNECT_TIMEOUT);
    let punch = punch_until(until, peer_addr, |ms| {
        socket_client::connect_tcp_local(peer_addr, Some(local_addr), ms)
    });
    let Some(listener) = listener else {
        if let Some(stream) = punch.await {
            drop(slot);
            serve_punched(server, stream, peer_addr, meta).await;
        }
        return;
    };
    // Accepting in a loop, not once: a transient `accept` error must not spend the whole window
    // the controller still has to arrive in.
    let accept = async {
        loop {
            let left = until.saturating_duration_since(Instant::now()).as_millis() as u64;
            if left == 0 {
                break;
            }
            match hbb_common::timeout(left, listener.accept()).await {
                // Not filtered by address, as `accept_connection` never did: hbbs saw the
                // controller through one mapping and a NAT that pools its external addresses may
                // dial us from another, and what keeps `meta`'s control permissions from a second
                // peer is the handshake, plus that exactly one connection is ever served.
                Ok(Ok(accepted)) => return Some(accepted),
                Ok(Err(err)) => {
                    log::warn!("Failed to accept from {peer_addr}: {err}");
                    // One that persists - EMFILE, say - would otherwise spin here for the window.
                    sleep(1.).await;
                }
                Err(_) => break,
            }
        }
        log::info!("Nothing connected to the hole punched to {peer_addr}");
        None
    };
    // Only the accept races the punch. Racing `accept_connection` instead would race the whole
    // session it goes on to run, so a punch landing mid-session would tear that session down.
    //
    // Whichever arrives first is the one connection this request produces. Serving the loser too
    // would give a second peer the control permissions hbbs granted for this one controller, and
    // no test on the connection itself can tell the two apart before `create_tcp_connection` has
    // spoken to it - so the invariant is kept here, by there being no second serve.
    let punched = select! {
        // Both ready at once is two connections, not one seen twice - a crossing carries the
        // punch's four-tuple, which the listener never matches - and the punch is the one kept:
        // it is known to have met something at the address hbbs gave, where the accept takes
        // any address, and dropping it would reset the connection the controller is opening.
        biased;
        Some(stream) = punch => stream,
        Some((stream, addr)) = accept => {
            drop(slot);
            return accept_punched_connection(server, stream, addr, meta).await;
        }
        else => return,
    };
    drop(slot);
    serve_punched(server, punched, peer_addr, meta).await;
}

/// The repeats of `punch_tcp_until_connected`, over any punch rather than `connect_tcp_local`
/// alone.
async fn punch_until<T, F, Fut>(
    until: tokio::time::Instant,
    peer_addr: SocketAddr,
    mut punch: F,
) -> Option<T>
where
    F: FnMut(u64) -> Fut,
    Fut: std::future::Future<Output = ResultType<T>>,
{
    use hbb_common::tokio::time::Instant;

    let mut interval = PUNCH_INTERVAL;
    let mut round = 0;
    loop {
        // The deadline decides whether another punch starts, never how long one already in
        // flight may take: that one runs to PUNCH_GRACE past it.
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            log::debug!("None of {round} punches to {peer_addr} was met");
            return None;
        }
        // Cut at the deadline rather than slept out past it, so the window ends on a punch and
        // not on a gap of up to PUNCH_MAX_INTERVAL: the controller's window opened after ours,
        // on the PunchHoleSent hbbs relayed, so one as long as ours is still open through our tail.
        tokio::time::sleep(Duration::from_secs_f32(interval).min(left)).await;
        interval = (interval * PUNCH_BACKOFF).min(PUNCH_MAX_INTERVAL);
        let ms = until.saturating_duration_since(Instant::now()).as_millis() as u64 + PUNCH_GRACE;
        match punch(ms).await {
            // The controller's SYN crossed this punch, so the stream is the connection it
            // dialed, not a spare one: dropping it would reset that connection.
            Ok(stream) => return Some(stream),
            // Not logged one by one, but the count says which gateway it was: RST fails a
            // punch at once and fits a dozen into the window, a silent drop holds the one
            // punch for the whole of it.
            Err(_) => round += 1,
        }
    }
}

async fn serve_punched(
    server: ServerPtr,
    stream: Stream,
    peer_addr: SocketAddr,
    meta: ConnectionMeta,
) {
    log::info!("Punched tcp hole to {peer_addr}, connected on the punch itself");
    if let Err(err) =
        crate::server::create_tcp_connection(server, stream, peer_addr, true, meta).await
    {
        log::warn!("Failed to serve the connection punched to {peer_addr}: {err}");
    }
}

/// The accept half of `accept_connection`, kept here because only the accept may race the punch.
async fn accept_punched_connection(
    server: ServerPtr,
    stream: tokio::net::TcpStream,
    addr: SocketAddr,
    meta: ConnectionMeta,
) {
    use crate::server::create_tcp_connection;

    stream.set_nodelay(true).ok();
    match stream.local_addr() {
        Ok(stream_addr) => {
            let stream = Stream::from(stream, stream_addr);
            if let Err(err) = create_tcp_connection(server, stream, addr, true, meta).await {
                log::warn!("Failed to serve the connection from {addr}: {err}");
            }
        }
        Err(err) => log::warn!("Failed to read the address accepted from {addr}: {err}"),
    }
}

// When config is not yet synced from root, register_pk may have already been sent with a new generated pk.
// After config sync completes, the pk may change. This struct detects pk changes and triggers
// a re-registration by setting key_confirmed to false.
// NOTE:
// This only corrects PK registration for the current ID. If root uses a non-default mac-generated ID,
// this does not resolve the multi-ID issue by itself.
pub struct CheckIfResendPk {
    pk: Option<Vec<u8>>,
}
impl CheckIfResendPk {
    pub fn new() -> Self {
        Self {
            pk: Config::get_cached_pk(),
        }
    }
}
impl Drop for CheckIfResendPk {
    fn drop(&mut self) {
        if SENT_REGISTER_PK.load(Ordering::SeqCst) && Config::get_cached_pk() != self.pk {
            Config::set_key_confirmed(false);
            log::info!("Set key_confirmed to false due to pk changed, will resend register_pk");
        }
    }
}

/// Whether the v4 legs of a punch request are answered with a relay rather than punched: a
/// symmetric NAT on either side, `relay` (a proxy or ws on this side, or the request's own
/// force_relay), or TCP listening off with no UDP port to punch.
fn v4_goes_relay(peer_symmetric: bool, we_symmetric: bool, relay: bool, no_tcp_listen_no_udp: bool) -> bool {
    peer_symmetric || we_symmetric || relay || no_tcp_listen_no_udp
}

/// Symmetric-punch answers in flight: few, as each opens sockets for whoever asks.
static SYM_PUNCHES: PunchPool = PunchPool::new(2);
static SYM_SOURCES: std::sync::Mutex<Option<crate::sym_punch::plan::SourceCooldown>> =
    std::sync::Mutex::new(None);

enum SymDecline {
    InFlight,
    SourceCooldown,
}

/// A place for a symmetric-punch answer to a request from `source`: one per source IP per
/// `SOURCE_COOLDOWN`, and `SYM_PUNCHES` at a time.
fn try_take_sym_slot(source: std::net::IpAddr, now: Instant) -> Result<PunchSlot, SymDecline> {
    let slot = SYM_PUNCHES.take().ok_or(SymDecline::InFlight)?;
    let admitted = SYM_SOURCES
        .lock()
        .unwrap()
        .get_or_insert_with(Default::default)
        .admit(source, now);
    admitted.then_some(slot).ok_or(SymDecline::SourceCooldown)
}

#[cfg(test)]
fn take_sym_slot(source: std::net::IpAddr, now: Instant) -> Option<PunchSlot> {
    try_take_sym_slot(source, now).ok()
}

/// The way a symmetric punch's messages (the answer, the S role's hints) leave this end: the
/// registration stream when it is registered over an encrypted one and heard from lately, else an
/// encrypted connection of its own to the server, begun at once. Never the plain UDP channel: the
/// answer names this end's mapping and the hints its ports.
fn sym_outgoing(
    host: String,
    keeps_open: bool,
    hints: bool,
) -> crate::sym_punch::registered::Outgoing {
    crate::sym_punch::registered::Outgoing::new(
        move || {
            let host = host.clone();
            async move {
                let mut socket = connect_tcp(&*host, CONNECT_TIMEOUT).await?;
                crate::secure_tcp_required(&mut socket, &crate::get_key(true).await).await?;
                Ok(socket)
            }
        },
        keeps_open,
        hints,
    )
}

/// The `PunchHoleSent` that answers `ph` with `answer`: the echoed `socket_addr` is the proof
/// hbbs routes it back by.
pub(crate) fn sym_answer_sent(
    ph: &PunchHole,
    relay_server: String,
    nat_type: NatType,
    answer: &crate::sym_punch::wire::SymAnswer,
) -> PunchHoleSent {
    let mut sent = PunchHoleSent {
        socket_addr: ph.socket_addr.clone(),
        id: Config::get_id(),
        relay_server,
        nat_type: nat_type.into(),
        version: crate::VERSION.to_owned(),
        ..Default::default()
    };
    answer.mark(&mut sent);
    sent
}

/// Why a punch request is answered with a relay, for the log: the terms of `relay_v4` that hold.
fn relay_reasons(
    peer_symmetric: bool,
    we_symmetric: bool,
    local_proxy: bool,
    forced: bool,
    no_tcp_listen: bool,
) -> String {
    [
        (peer_symmetric, "the controlling side is behind a symmetric NAT"),
        (we_symmetric, "this side is behind a symmetric NAT"),
        (local_proxy, "this side goes through WebSocket or a proxy"),
        (forced, "relay is forced"),
        (no_tcp_listen, "TCP listening is off and there is no UDP port"),
    ]
    .iter()
    .filter(|(holds, _)| *holds)
    .map(|(_, why)| *why)
    .collect::<Vec<_>>()
    .join(", ")
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_relay_log_names_every_term_that_holds() {
        assert_eq!(super::relay_reasons(false, false, false, false, false), "");
        assert_eq!(
            super::relay_reasons(true, false, true, false, false),
            "the controlling side is behind a symmetric NAT, \
             this side goes through WebSocket or a proxy"
        );
        assert_eq!(
            super::relay_reasons(false, false, false, false, true),
            "TCP listening is off and there is no UDP port"
        );
    }

    use super::{
        connection_meta, mpsc, tokio, AnswererSlot, Duration, IceRoute, Instant, IntoTargetAddr,
        Ordering, PunchHoleSent, RendezvousMediator, RendezvousMessage, CONNECT_TIMEOUT,
        MANUAL_RESTARTED, MAX_WEBRTC_ANSWERERS,
        SHOULD_EXIT, TCP_PUNCHES, UDP_PUNCHES,
    };
    use hbb_common::protobuf::Message as _;
    use std::net::SocketAddr;

    #[tokio::test]
    async fn manual_restart_interrupts_retry_wait() {
        const WAKE_TIMEOUT: Duration = Duration::from_secs(1);
        // The wait between rounds of registration, as the loop takes it.
        let waiting = crate::server_entries::wait(Duration::from_millis(CONNECT_TIMEOUT));
        tokio::pin!(waiting);
        assert!(hbb_common::futures::poll!(waiting.as_mut()).is_pending());

        RendezvousMediator::restart();
        let result = tokio::time::timeout(WAKE_TIMEOUT, waiting).await;
        MANUAL_RESTARTED.store(false, Ordering::SeqCst);
        SHOULD_EXIT.store(false, Ordering::SeqCst);
        crate::server_entries::woken();
        assert!(
            result.is_ok(),
            "restart must interrupt the pending retry delay"
        );
    }

    // The v4 legs relay when any one of the four holds, and punch only when none does.
    #[test]
    fn v4_relay_truth_table() {
        for bits in 0..16u8 {
            let b = |i: u8| bits & (1 << i) != 0;
            assert_eq!(
                super::v4_goes_relay(b(0), b(1), b(2), b(3)),
                bits != 0,
                "peer_sym={} we_sym={} relay={} no_tcp_no_udp={}",
                b(0),
                b(1),
                b(2),
                b(3)
            );
        }
    }

    // At most two symmetric answers at once, and one per source IP per cooldown.
    #[test]
    fn sym_slots_cap_and_cooldown() {
        use std::net::{IpAddr, Ipv4Addr};
        let ip = |n| IpAddr::V4(Ipv4Addr::new(198, 51, 100, n));
        let now = Instant::now();
        assert_eq!(super::SYM_PUNCHES.max, 2);
        let a = super::take_sym_slot(ip(1), now).expect("first");
        assert!(
            super::take_sym_slot(ip(1), now).is_none(),
            "the same source inside the cooldown"
        );
        assert!(matches!(
            super::try_take_sym_slot(ip(1), now),
            Err(super::SymDecline::SourceCooldown)
        ));
        let b = super::take_sym_slot(ip(2), now).expect("second source, second place");
        assert!(super::take_sym_slot(ip(3), now).is_none(), "both places taken");
        assert!(matches!(
            super::try_take_sym_slot(ip(3), now),
            Err(super::SymDecline::InFlight)
        ));
        drop(a);
        assert!(
            super::take_sym_slot(ip(3), now).is_some(),
            "a place comes back on drop"
        );
        let later = now + crate::sym_punch::plan::SOURCE_COOLDOWN;
        drop(b);
        assert!(super::take_sym_slot(ip(1), later).is_some(), "and the source after its cooldown");
    }

    #[test]
    fn sym_answer_carries_the_proof_and_the_field() {
        use crate::sym_punch::{classify::NatClass, wire::SymAnswer};
        let ph = hbb_common::rendezvous_proto::PunchHole {
            socket_addr: bytes::Bytes::from_static(b"proof"),
            ..Default::default()
        };
        let ans = SymAnswer::new(NatClass::Cone, std::net::Ipv4Addr::new(198, 51, 100, 9), 4000).unwrap();
        let sent = super::sym_answer_sent(&ph, "relay".to_owned(), hbb_common::rendezvous_proto::NatType::UNKNOWN_NAT, &ans);
        assert_eq!(&sent.socket_addr[..], b"proof");
        assert_eq!(SymAnswer::from_sent(&sent), Some(ans));
        assert!(sent.webrtc_sdp_answer.is_empty());
    }

    // The places are the bound and they come back on drop: a punch past the limit is declined
    // while the ones in flight are left alone, and the next one in is admitted only once a
    // place has actually been given back.
    #[test]
    fn test_punch_slots_cap_and_release() {
        for pool in [&UDP_PUNCHES, &TCP_PUNCHES] {
            let held: Vec<_> = (0..pool.max)
                .map(|_| pool.take().expect("a place up to the limit"))
                .collect();
            assert!(pool.take().is_none(), "the limit is the limit");
            drop(held);
            assert!(pool.take().is_some(), "a place comes back on drop");
        }
    }

    // Declined is the listen, never the reply: with no place the PunchHoleSent still goes out,
    // carrying the answer and the v6 address the controller's other transports run on, and the
    // call returns at once - a listen would have waited for the peer's probe and failed without.
    #[tokio::test]
    async fn a_declined_udp_punch_still_replies() {
        let hbbs = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let host = hbbs.local_addr().unwrap();
        let mediator = RendezvousMediator {
            addr: host.into_target_addr().unwrap(),
            host: host.to_string(),
            host_prefix: String::new(),
            keep_alive: 0,
        };
        let msg_punch = PunchHoleSent {
            webrtc_sdp_answer: "answer".to_owned(),
            socket_addr_v6: bytes::Bytes::from_static(b"v6"),
            ..Default::default()
        };
        mediator
            .punch_udp_hole(
                host,
                crate::server::new_for_test(),
                msg_punch,
                connection_meta(None, None),
                None,
            )
            .await
            .expect("declined is not an error, and not a listen");
        let mut buf = [0u8; 4096];
        let (n, _) = hbb_common::timeout(3000, hbbs.recv_from(&mut buf))
            .await
            .expect("the reply must reach hbbs")
            .unwrap();
        let sent = RendezvousMessage::parse_from_bytes(&buf[..n]).unwrap();
        let sent = sent.punch_hole_sent();
        assert!(sent.webrtc_sdp_answer.is_empty(), "the answer must not go in plain UDP");
        assert_eq!(&sent.socket_addr_v6[..], b"v6");
    }

    fn queue(route: &mut IceRoute, candidate: &str) -> bool {
        route.queue(candidate.to_owned())
    }

    #[test]
    fn the_re_sent_copy_does_not_spend_a_queue_slot() {
        // Two slots, three sends: without the dedup the re-send takes the second and "relay",
        // the one that traverses NAT, is the one refused.
        let (tx, mut rx) = mpsc::channel::<String>(2);
        let mut route = IceRoute::new(tx);
        for _ in 0..2 {
            assert!(queue(&mut route, "host"));
        }
        assert!(queue(&mut route, "relay"));
        let mut queued = Vec::new();
        while let Ok(candidate) = rx.try_recv() {
            queued.push(candidate);
        }
        assert_eq!(queued, vec!["host".to_owned(), "relay".to_owned()]);
    }

    #[test]
    fn answer_route_and_udp_slot_order() {
        // (offer, udp_port, answer) -> over TCP
        for (offer, port, answer, tcp) in [
            (false, 0, false, false),
            (false, 5000, false, false),
            (true, 0, true, true),
            (true, 0, false, true),
            (true, 5000, true, true),
            // no answer to protect: the UDP punch keeps its reply
            (true, 5000, false, false),
        ] {
            assert_eq!(super::answer_goes_over_tcp(offer, port, answer), tcp, "{offer} {port} {answer}");
        }
        // With one place left, a request not punching UDP v4 leaves it to its v6 punch.
        static POOL: super::PunchPool = super::PunchPool::new(1);
        let (v4, v6) = POOL.take_pair(false, true);
        assert!(v4.is_none() && v6.is_some());
        drop(v6);
        let (v4, v6) = POOL.take_pair(true, true);
        assert!(v4.is_some() && v6.is_none());
    }

    #[test]
    fn test_answerer_slots_cap_and_release() {
        let held: Vec<_> = (0..MAX_WEBRTC_ANSWERERS)
            .map(|_| AnswererSlot::take().unwrap())
            .collect();
        assert!(AnswererSlot::take().is_none());
        drop(held);
        assert!(AnswererSlot::take().is_some());
    }

    // What a same-intranet answer over ws reports is where it listens: the LAN address towards
    // the requester, a v4-mapped requester taken as the v4 it is, the gateway's when the requester
    // gives none, and no answer at all without a LAN address (the relay takes over). The probe
    // stands in for the host's routes, with loopback as the "LAN" so the listener really binds.
    #[tokio::test]
    async fn test_ws_lan_listener_listens_where_it_reports() {
        let lan: std::net::Ipv4Addr = [127, 0, 0, 1].into();
        let requester: SocketAddr = "203.0.113.7:40001".parse().unwrap();
        let gateway: SocketAddr = "203.0.113.7:4443".parse().unwrap();
        let via = |towards: SocketAddr| {
            move |target: SocketAddr| (target == towards).then_some(lan)
        };
        for (requester, probe_answers_for) in [
            (requester, requester),
            ("[::ffff:203.0.113.7]:40001".parse().unwrap(), requester),
            ("[2001:db8::1]:40001".parse().unwrap(), gateway),
            (requester, gateway),
        ] {
            let listener = super::ws_lan_listener_with(requester, gateway, via(probe_answers_for))
                .await
                .unwrap();
            let at = listener.local_addr().unwrap();
            assert_eq!(at.ip(), std::net::IpAddr::from(lan), "for {requester}");
            assert_ne!(at.port(), 0);
            let dial = tokio::net::TcpStream::connect(at);
            let (dialed, accepted) = tokio::join!(dial, listener.accept());
            dialed.unwrap();
            accepted.unwrap();
        }
        assert!(super::ws_lan_listener_with(requester, gateway, |_| None)
            .await
            .is_err());
    }

    // The declaration is an unknown field to the protocol: it has to reach the wire, as the varint
    // the server reads.
    #[test]
    fn test_register_pk_declaration_reaches_the_wire() {
        use hbb_common::protobuf::UnknownValueRef;
        let mut rk = hbb_common::rendezvous_proto::RegisterPk {
            id: "123456789".to_owned(),
            ..Default::default()
        };
        rk.mut_unknown_fields()
            .add_varint(crate::REGISTER_PK_WS_LAN_DIRECT, 1);
        let mut m = RendezvousMessage::new();
        m.set_register_pk(rk);
        let m = RendezvousMessage::parse_from_bytes(&m.write_to_bytes().unwrap()).unwrap();
        assert_eq!(
            m.register_pk()
                .unknown_fields()
                .get(crate::REGISTER_PK_WS_LAN_DIRECT),
            Some(UnknownValueRef::Varint(1))
        );
    }

    // The "direct only" declaration of the UDP leg is an unknown field of the request: it has to
    // reach the wire as the varint 1 under 1002, and a request without it carries nothing.
    #[test]
    fn test_punch_request_direct_only_reaches_the_wire() {
        use hbb_common::protobuf::UnknownValueRef;
        let plain = hbb_common::rendezvous_proto::PunchHoleRequest::default();
        assert!(plain.unknown_fields().get(1002).is_none());
        let mut req = hbb_common::rendezvous_proto::PunchHoleRequest {
            id: "123456789".to_owned(),
            ..Default::default()
        };
        crate::mark_punch_direct_only(&mut req);
        let mut m = RendezvousMessage::new();
        m.set_punch_hole_request(req);
        let m = RendezvousMessage::parse_from_bytes(&m.write_to_bytes().unwrap()).unwrap();
        assert_eq!(crate::PUNCH_HOLE_REQUEST_DIRECT_ONLY, 1002);
        assert_eq!(
            m.punch_hole_request()
                .unknown_fields()
                .get(crate::PUNCH_HOLE_REQUEST_DIRECT_ONLY),
            Some(UnknownValueRef::Varint(1))
        );
    }

    #[test]
    fn relay_request_must_name_a_relay_this_peer_offered() {
        let host: std::net::SocketAddr = "127.0.0.1:21116".parse().unwrap();
        let mediator = RendezvousMediator {
            addr: host.into_target_addr().unwrap(),
            host: host.to_string(),
            host_prefix: String::new(),
            keep_alive: 0,
        };
        let now = Instant::now();
        super::remember_reported_relay("reported-relay.example", now);
        let request = |relay_server: &str, uuid: &str| super::RequestRelay {
            relay_server: relay_server.to_owned(),
            uuid: uuid.to_owned(),
            ..Default::default()
        };
        let uuid = "e4c181d0-41c7-4ae6-8ef0-36581b6b2b12";
        let reported = request("reported-relay.example:21117", uuid);
        assert!(mediator.check_relay_request(&reported, now).is_ok());
        let unknown = request("other-host.example:21117", uuid);
        assert!(mediator.check_relay_request(&unknown, now).is_err());
        let bad_uuid = request("reported-relay.example", "a\r\nb");
        assert!(mediator.check_relay_request(&bad_uuid, now).is_err());
        let fallback = request(&mediator.get_relay_server(String::new()), uuid);
        assert!(mediator.check_relay_request(&fallback, now).is_ok());
        let expired = now + super::REPORTED_RELAY_TTL;
        assert!(mediator.check_relay_request(&reported, expired).is_err());
        // Not at `expired`: an insert that late would purge what parallel tests just reported.
        super::remember_reported_relay(
            "reported-relay.example",
            now + super::REPORTED_RELAY_TTL / 2,
        );
        assert!(mediator.check_relay_request(&reported, expired).is_ok());
    }

    #[test]
    fn reported_relay_is_refused_once_it_expires() {
        let reported_at = Instant::now();
        super::remember_reported_relay("expiring-relay.example", reported_at);
        let just_before = reported_at + super::REPORTED_RELAY_TTL - Duration::from_secs(1);
        assert!(super::is_reported_relay(
            "expiring-relay.example:21117",
            just_before
        ));
        let expired = reported_at + super::REPORTED_RELAY_TTL;
        assert!(!super::is_reported_relay(
            "expiring-relay.example:21117",
            expired
        ));
    }

    #[test]
    fn reporting_a_relay_again_restarts_its_expiry() {
        let first = Instant::now();
        let again = first + super::REPORTED_RELAY_TTL / 2;
        super::remember_reported_relay("refreshed-relay.example", first);
        super::remember_reported_relay("refreshed-relay.example", again);
        let past_first = first + super::REPORTED_RELAY_TTL;
        assert!(super::is_reported_relay(
            "refreshed-relay.example",
            past_first
        ));
        let past_again = again + super::REPORTED_RELAY_TTL;
        assert!(!super::is_reported_relay(
            "refreshed-relay.example",
            past_again
        ));
    }

    #[tokio::test]
    async fn login_token_requires_encrypted_stream_or_wss() {
        let listener = hbb_common::tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let tcp = hbb_common::tokio::net::TcpStream::connect(addr)
            .await
            .unwrap();
        let mut stream = hbb_common::Stream::Tcp(hbb_common::tcp::FramedStream::from(tcp, addr));
        assert!(!super::stream_allows_login_token(&stream, "127.0.0.1:21116"));

        let key = hbb_common::sodiumoxide::crypto::secretbox::gen_key();
        stream.set_key(key);
        assert!(super::stream_allows_login_token(&stream, "127.0.0.1:21116"));

        assert!(super::ws_endpoint_allows_login_token("wss://id.example.com:4443/ws"));
        assert!(!super::ws_endpoint_allows_login_token("ws://127.0.0.1:21116/ws"));
    }
}
