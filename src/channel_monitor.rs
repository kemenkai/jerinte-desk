//! Fork: the quality monitor's channel table. Ten fixed channels, the ways this client talks to
//! the servers and to the peer, each with a state: the ones that are the servers' (ID server
//! over WSS, TCP and UDP, relay over TCP and WSS, the API, WebRTC's STUN) probed now and then
//! while a session shows the monitor, the ones that are the peer's (WebRTC, KCP, UDP punch, direct
//! TCP) as the session's own connection went.
//!
//! A probe never registers, never asks for a relay, never punches and never connects to the peer:
//! the ID server is connected to and its first message read, a relay is connected to and left,
//! the API is asked for its public login options, a STUN server for one binding. A probe makes
//! one attempt, reads the TLS choice the connections cached and never writes it, and logs no URL.
//! Addresses go out as host and port, never with a URL's path, which may be a prefix the servers'
//! proxy keeps unlisted.
//!
//! Probing runs on a thread of its own, from the first session that shows the monitor (a lease
//! each) to the last, one probing for all of them, one server at a time.

use crate::{
    client::{ConnPathInfo, LoginConfigHandler},
    service_status::{proxy_host_port, url_host_port, without_paths},
};
use hbb_common::{
    config::{use_ws, Config, ServerEntry, RELAY_PORT, RENDEZVOUS_PORT},
    futures::future::{join_all, BoxFuture},
    log,
    protobuf::Message as _,
    rand::{self, Rng},
    rendezvous_proto::*,
    socket_client::{check_port, connect_tcp_local_single},
    sodiumoxide::crypto::sign,
    tls::{get_cached_tls_accept_invalid_cert, get_cached_tls_type, TlsType},
    tokio::{
        self,
        io::{AsyncRead, AsyncReadExt},
        net::UdpSocket,
        sync::{oneshot, watch},
        task::JoinHandle,
        time::{sleep, timeout},
    },
    websocket::{check_ws, is_ws_endpoint},
    ResultType,
};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap},
    fmt::Display,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

/// The option a session is told by that its monitor is shown or not (the Android app in the
/// background hides it). Not saved with the peer's options.
pub const VISIBLE_OPTION: &str = "quality-monitor-visible";
const TOGGLE_OPTION: &str = "show-quality-monitor";

const PROBE_PERIOD: Duration = Duration::from_secs(10);
/// The least between the starts of two rounds, however often probing is stopped and started.
const MIN_ROUND_GAP: Duration = Duration::from_secs(3);
const NEAR_TIMEOUT: Duration = Duration::from_millis(1_500);
const FAR_TIMEOUT: Duration = Duration::from_secs(3);
/// The STUN servers asked in a round, one binding each, until one answers.
const STUN_TRIES: usize = 2;
const MAX_DETAIL: usize = 160;
/// The most of a WebSocket frame read from an ID server: its key exchange is a few hundred bytes.
const MAX_FRAME: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ChannelId {
    RendezvousWss,
    RendezvousTcp,
    RendezvousUdp,
    RelayTcp,
    RelayWss,
    ApiHttps,
    Webrtc,
    Kcp,
    UdpPunch,
    DirectTcp,
}

impl ChannelId {
    pub const ALL: [ChannelId; 10] = [
        ChannelId::RendezvousWss,
        ChannelId::RendezvousTcp,
        ChannelId::RendezvousUdp,
        ChannelId::RelayTcp,
        ChannelId::RelayWss,
        ChannelId::ApiHttps,
        ChannelId::Webrtc,
        ChannelId::Kcp,
        ChannelId::UdpPunch,
        ChannelId::DirectTcp,
    ];
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChannelState {
    InUse,
    Reachable,
    Unreachable,
    NotTried,
    Disabled,
    Checking,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct StunInfo {
    pub server: String,
    pub state: ChannelState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mapped_family: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_ago_s: Option<u64>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct IceInfo {
    pub state: ChannelState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relayed: Option<bool>,
}

/// Fields that are unknown are left out of the JSON, not sent as null.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct ChannelItem {
    pub id: ChannelId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    pub state: ChannelState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_ago_s: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcp_race_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcp_handshake_ms: Option<u64>,
    /// `session`, `probe` or `config`.
    pub source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stun: Option<StunInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ice: Option<IceInfo>,
}

impl ChannelItem {
    fn new(id: ChannelId, state: ChannelState, source: &'static str) -> Self {
        Self {
            id,
            entry: None,
            host: None,
            port: None,
            proxy: None,
            state,
            detail: None,
            rtt_ms: None,
            checked_ago_s: None,
            tcp_race_count: None,
            tcp_handshake_ms: None,
            source,
            stun: None,
            ice: None,
        }
    }

    fn at(mut self, target: &Target) -> Self {
        self.entry = target.entry.clone();
        self.host = Some(target.host.clone());
        self.port = Some(target.port);
        self
    }

    fn detail(mut self, detail: &str) -> Self {
        self.detail = Some(detail.to_owned());
        self
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct ChannelSnapshot {
    pub active_transport: String,
    pub direct: bool,
    pub connect_ms: u64,
    pub probe_interval_s: u64,
    /// Always ten, in the order of `ChannelId::ALL`.
    pub channels: Vec<ChannelItem>,
}

/// An ID server or a relay as it is dialed, and the host and port it is shown by.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub entry: Option<String>,
    pub dial: String,
    pub host: String,
    pub port: u16,
}

#[derive(Clone, PartialEq)]
pub struct ApiTarget {
    /// With the path it may have; never shown.
    url: String,
    pub host: String,
    pub port: u16,
    /// One of the project's own, not asked.
    pub public: bool,
}

#[derive(Default, Clone, PartialEq)]
pub struct Targets {
    pub rendezvous_wss: Option<Target>,
    pub rendezvous_tcp: Option<Target>,
    pub rendezvous_udp: Option<Target>,
    pub relay_tcp: Option<Target>,
    pub relay_wss: Option<Target>,
    pub api: Option<ApiTarget>,
    pub stun: Vec<String>,
}

/// What `resolve_targets` reads, so that it reads nothing itself.
#[derive(Default)]
pub struct Inputs {
    pub entries: Vec<ServerEntry>,
    /// The entry the connections use, which comes before the others.
    pub in_use: Option<ServerEntry>,
    pub rendezvous: String,
    pub relay: String,
    /// What the single servers are dialed as when WebSocket is forced on them.
    pub ws_rendezvous: Option<String>,
    pub ws_relay: Option<String>,
    pub api: String,
    pub ice_servers: String,
    pub default_stun: Vec<String>,
}

fn split_host_port(addr: &str) -> Option<(String, u16)> {
    let (host, port) = addr.rsplit_once(':')?;
    let host = host.trim_matches(|c| c == '[' || c == ']');
    (!host.is_empty()).then_some(())?;
    Some((host.to_owned(), port.parse().ok()?))
}

fn native_target(entry: Option<&str>, addr: &str, default_port: i32) -> Option<Target> {
    let dial = check_port(addr.trim(), default_port);
    let (host, port) = split_host_port(&dial)?;
    Some(Target {
        entry: entry.map(str::to_owned),
        dial,
        host,
        port,
    })
}

fn ws_target(entry: Option<&str>, url: &str) -> Option<Target> {
    let (host, port) = split_host_port(&crate::common::ws_url_host_port(url).ok()?)?;
    Some(Target {
        entry: entry.map(str::to_owned),
        dial: url.to_owned(),
        host,
        port,
    })
}

/// The target `addr` is, and whether it is a WebSocket one.
fn target_of(entry: Option<&str>, addr: &str, default_port: i32) -> Option<(bool, Target)> {
    let addr = addr.trim();
    if addr.is_empty() {
        return None;
    }
    if is_ws_endpoint(addr) {
        Some((true, ws_target(entry, addr)?))
    } else {
        Some((false, native_target(entry, addr, default_port)?))
    }
}

/// The STUN servers a connection asks, as `host:port`: the configured ones, the defaults only
/// when none is.
fn stun_servers(ice_servers: &str, defaults: &[String]) -> Vec<String> {
    let configured: Vec<String> = ice_servers
        .split(',')
        .filter_map(|u| u.trim().strip_prefix("stun:"))
        .map(|s| s.trim_start_matches("//").trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            if split_host_port(s).is_some() {
                s.to_owned()
            } else {
                format!("{s}:3478")
            }
        })
        .collect();
    if configured.is_empty() {
        defaults.to_vec()
    } else {
        configured
    }
}

/// The server channels' targets: of each kind the entry in use, else the first of the entries in
/// order; or the single servers when there are no entries.
pub fn resolve_targets(inputs: &Inputs) -> Targets {
    let mut t = Targets::default();
    let name = |e: &ServerEntry| (!e.name.trim().is_empty()).then(|| e.name.trim().to_owned());
    let in_use = inputs
        .in_use
        .iter()
        .filter(|e| inputs.entries.contains(e));
    let rest = inputs
        .entries
        .iter()
        .filter(|e| inputs.in_use.as_ref() != Some(*e));
    for e in in_use.chain(rest) {
        let entry = name(e);
        if let Some((ws, target)) = target_of(entry.as_deref(), &e.id, RENDEZVOUS_PORT) {
            if ws {
                t.rendezvous_wss.get_or_insert(target);
            } else {
                t.rendezvous_udp.get_or_insert_with(|| target.clone());
                t.rendezvous_tcp.get_or_insert(target);
            }
        }
        // A native entry that names no relay has it on its ID server's host.
        let relay = if e.relay.trim().is_empty() && !is_ws_endpoint(&e.id) {
            split_host_port(&check_port(e.id.trim(), RENDEZVOUS_PORT)).map(|(h, _)| h)
        } else {
            Some(e.relay.clone())
        };
        if let Some((ws, target)) = relay.and_then(|r| target_of(entry.as_deref(), &r, RELAY_PORT))
        {
            if ws {
                t.relay_wss.get_or_insert(target);
            } else {
                t.relay_tcp.get_or_insert(target);
            }
        }
    }
    if inputs.entries.is_empty() {
        if let Some((ws, target)) = target_of(None, &inputs.rendezvous, RENDEZVOUS_PORT) {
            if ws {
                t.rendezvous_wss = Some(target);
            } else {
                t.rendezvous_udp = Some(target.clone());
                t.rendezvous_tcp = Some(target);
            }
        }
        if let Some(ws) = inputs.ws_rendezvous.as_deref() {
            if t.rendezvous_wss.is_none() {
                t.rendezvous_wss = target_of(None, ws, RENDEZVOUS_PORT).map(|(_, t)| t);
            }
        }
        let relay = if inputs.relay.trim().is_empty() {
            // Not named: on the ID server's host, as the server hands it out.
            t.rendezvous_tcp.as_ref().map(|t| t.host.clone())
        } else {
            Some(inputs.relay.clone())
        };
        if let Some((ws, target)) = relay.and_then(|r| target_of(None, &r, RELAY_PORT)) {
            if ws {
                t.relay_wss = Some(target);
            } else {
                t.relay_tcp = Some(target);
            }
        }
        if let Some(ws) = inputs.ws_relay.as_deref() {
            if t.relay_wss.is_none() {
                t.relay_wss = target_of(None, ws, RELAY_PORT).map(|(_, t)| t);
            }
        }
    }
    let api = inputs.api.trim();
    if !api.is_empty() {
        t.api = url_host_port(api).map(|(host, port)| ApiTarget {
            url: api.trim_end_matches('/').to_owned(),
            host,
            port,
            public: crate::is_public(api),
        });
    }
    t.stun = stun_servers(&inputs.ice_servers, &inputs.default_stun);
    t
}

/// The switches that decide which of a session's transports were open to it.
#[derive(Clone, Copy, Default, Debug)]
pub struct Gates {
    pub udp_punch: bool,
    pub ipv6_punch: bool,
    /// TCP punch on, or all the others off.
    pub tcp_punch: bool,
    pub webrtc: bool,
    pub proxy: bool,
    pub use_ws: bool,
    pub policy_relay: bool,
    pub has_turn: bool,
    pub ws_lan_direct: bool,
}

impl Gates {
    fn force_relay(&self) -> bool {
        self.policy_relay || self.use_ws
    }

    /// The UDP NAT test, which asks the ID server.
    fn udp_nat(&self) -> Option<&'static str> {
        if self.proxy {
            Some("proxy")
        } else if self.force_relay() {
            Some("force_relay")
        } else if !self.udp_punch {
            Some("disabled_by_option")
        } else {
            None
        }
    }

    /// The punch over UDP, to the peer's NAT port or its IPv6 address.
    fn udp_punch(&self) -> Option<&'static str> {
        if self.proxy {
            Some("proxy")
        } else if self.force_relay() {
            Some("force_relay")
        } else if !self.udp_punch && !self.ipv6_punch {
            Some("disabled_by_option")
        } else {
            None
        }
    }

    fn tcp(&self) -> Option<&'static str> {
        if self.policy_relay || (self.use_ws && !self.ws_lan_direct) {
            Some("force_relay")
        } else if !self.use_ws && !self.tcp_punch {
            Some("disabled_by_option")
        } else {
            None
        }
    }

    fn webrtc(&self) -> Option<&'static str> {
        if !self.webrtc {
            Some("disabled_by_option")
        } else if self.proxy {
            Some("proxy")
        } else if self.policy_relay && !self.has_turn {
            Some("force_relay")
        } else {
            None
        }
    }
}

/// Which of the direct transports a punch round raced.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Tried {
    pub tcp: bool,
    pub udp: bool,
    pub ipv6: bool,
    pub webrtc: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchId {
    Tcp,
    Udp,
    Ipv6,
    Webrtc,
}

impl BranchId {
    /// The branch a connection's transport name is the win of.
    pub fn of(transport: &str) -> Option<Self> {
        match transport {
            "TCP" => Some(Self::Tcp),
            "UDP" => Some(Self::Udp),
            "IPv6" => Some(Self::Ipv6),
            "WebRTC" => Some(Self::Webrtc),
            _ => None,
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// How one branch of a connection's race went: not tried, tried and lost (no error of its own to
/// tell, it was dropped when another won), won, or failed with its own error.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct BranchRecord {
    pub tried: bool,
    pub won: bool,
    pub failure: Option<String>,
    pub ms: Option<u64>,
    /// Fork: why a branch that could have run was not started (a detail code), e.g. the UDP leg
    /// without a NAT test answer.
    pub skipped: Option<&'static str>,
    pub webrtc_progress: Option<WebrtcProgress>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebrtcProgress {
    pub connected: bool,
    pub ice_state: ChannelState,
    pub relayed: Option<bool>,
}

/// The UDP NAT test the ID server is asked in, as it went.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub enum UdpNat {
    #[default]
    NotRun,
    TimedOut,
    Answered(u16),
}

/// The relay a connection dialed, as it was.
#[derive(Clone, Debug, PartialEq)]
pub struct RelayDialed {
    pub dial: String,
    pub tcp_race: Option<(usize, u64)>,
}

/// What the session's connection recorded on its way, kept with its login handler. Each note
/// adds to what the others recorded and never takes it away: the connection runs two attempts
/// at once, and one that did not do something is not to erase what the other did.
#[derive(Clone, Default, Debug)]
pub struct SessionChannelRecord {
    pub udp_nat: UdpNat,
    /// The ID server as it was dialed, WebSocket conversion included, and how long the
    /// connection that succeeded took.
    pub rendezvous: Option<(String, u64, Option<(usize, u64)>)>,
    pub relay: Option<RelayDialed>,
    pub peer: Option<SocketAddr>,
    pub branches: [BranchRecord; 4],
    /// The monitor is hidden by the app, whatever the toggle says.
    pub paused: bool,
}

impl SessionChannelRecord {
    fn branch(&self, id: BranchId) -> &BranchRecord {
        &self.branches[id.index()]
    }

    fn tried(&mut self, tried: Tried) {
        for (id, yes) in [
            (BranchId::Tcp, tried.tcp),
            (BranchId::Udp, tried.udp),
            (BranchId::Ipv6, tried.ipv6),
            (BranchId::Webrtc, tried.webrtc),
        ] {
            self.branches[id.index()].tried |= yes;
        }
    }

    fn won(&mut self, id: BranchId) {
        let b = &mut self.branches[id.index()];
        b.tried = true;
        b.won = true;
        b.failure = None;
    }

    fn failed(&mut self, id: BranchId, error: String, took: Duration) {
        let b = &mut self.branches[id.index()];
        b.tried = true;
        if !b.won {
            b.failure = Some(error);
            b.ms = Some(took.as_millis() as u64);
        }
    }

    fn skipped(&mut self, id: BranchId, reason: &'static str) {
        let b = &mut self.branches[id.index()];
        if !b.tried || reason == "no_webrtc_answer" {
            b.skipped = Some(reason);
        }
    }

    fn udp_nat(&mut self, answered_port: u16) {
        self.udp_nat = match (self.udp_nat, answered_port) {
            (_, p) if p > 0 => UdpNat::Answered(p),
            (UdpNat::Answered(p), _) => UdpNat::Answered(p),
            _ => UdpNat::TimedOut,
        };
    }
}

fn with_record(lc: &RwLock<LoginConfigHandler>, f: impl FnOnce(&mut SessionChannelRecord)) {
    let record = lc.read().unwrap().channel_record.clone();
    f(&mut record.lock().unwrap());
}

/// A new connection round: what the last one recorded is no longer so.
pub fn begin_session(lc: &RwLock<LoginConfigHandler>) {
    with_record(lc, |r| {
        *r = SessionChannelRecord {
            paused: r.paused,
            ..Default::default()
        }
    });
}

/// The UDP NAT test ended, with the port the ID server saw it from, 0 when it did not answer in
/// time. Not called by an attempt that ran no test.
pub fn note_udp_nat(lc: &RwLock<LoginConfigHandler>, port: u16) {
    with_record(lc, |r| r.udp_nat(port));
}

/// The connection to the ID server `dialed` succeeded, after `took`.
pub fn note_rendezvous(
    lc: &RwLock<LoginConfigHandler>,
    dialed: &str,
    took: Duration,
    tcp_race: Option<(usize, u64)>,
) {
    let dial = check_ws(dialed);
    with_record(lc, |r| {
        r.rendezvous = Some((
            dial,
            took.as_millis() as u64,
            tcp_race.filter(|(ways, _)| *ways > 1),
        ))
    });
}

/// The relay `relay_server`, as the ID server named it, is the one the connection dials.
pub fn note_relay(
    lc: &RwLock<LoginConfigHandler>,
    relay_server: &str,
    tcp_race: Option<(usize, u64)>,
) {
    let dial = check_ws(&check_port(relay_server, RELAY_PORT));
    with_record(lc, |r| {
        let tcp_race = tcp_race.filter(|(ways, _)| *ways > 1);
        r.relay = Some(RelayDialed { dial, tcp_race });
    });
}

pub fn note_peer(lc: &RwLock<LoginConfigHandler>, peer: SocketAddr, tried: Tried) {
    with_record(lc, |r| {
        r.peer = Some(peer);
        r.tried(tried);
    });
}

/// Fork: the branch `id` was not started, for the reason `reason` (a detail code).
pub fn note_skipped(lc: &RwLock<LoginConfigHandler>, id: BranchId, reason: &'static str) {
    with_record(lc, |r| r.skipped(id, reason));
}

pub fn note_webrtc_progress(lc: &RwLock<LoginConfigHandler>, progress: WebrtcProgress) {
    with_record(lc, |r| {
        r.branches[BranchId::Webrtc.index()].webrtc_progress = Some(progress)
    });
}

pub fn note_tried(lc: &RwLock<LoginConfigHandler>, tried: Tried) {
    with_record(lc, |r| r.tried(tried));
}

pub fn note_won(lc: &RwLock<LoginConfigHandler>, transport: &str) {
    if let Some(id) = BranchId::of(transport) {
        with_record(lc, |r| r.won(id));
    }
}

/// A branch ended with its own error `error` after `took`.
pub fn note_failed(
    lc: &RwLock<LoginConfigHandler>,
    id: BranchId,
    error: &dyn Display,
    took: Duration,
) {
    let error = clip(&without_paths(&error.to_string()));
    with_record(lc, |r| r.failed(id, error, took));
}

/// The branch `transport` named won the race, and then failed to be secured.
pub fn note_failed_after_win(
    lc: &RwLock<LoginConfigHandler>,
    transport: &str,
    error: &dyn Display,
    took: Duration,
) {
    if let Some(id) = BranchId::of(transport) {
        let error = clip(&without_paths(&error.to_string()));
        with_record(lc, |r| {
            r.branches[id.index()].won = false;
            r.failed(id, error, took);
        });
    }
}

/// `result` as it is, a failure noted as the branch's own, after the time `took` tells.
pub fn track<T, E: Display>(
    lc: &RwLock<LoginConfigHandler>,
    id: BranchId,
    result: Result<T, E>,
    took: impl FnOnce() -> Duration,
) -> Result<T, E> {
    if let Err(e) = &result {
        note_failed(lc, id, e, took());
    }
    result
}

fn clip(text: &str) -> String {
    text.chars().take(MAX_DETAIL).collect()
}

/// Whether the monitor is to be shown and probed for: the toggle on and the app not hiding it.
pub fn effective_visible(lc: &RwLock<LoginConfigHandler>) -> bool {
    let lc = lc.read().unwrap();
    let paused = lc.channel_record.lock().unwrap().paused;
    lc.get_toggle_option(TOGGLE_OPTION) && !paused
}

/// The app says whether it shows the monitor (`quality-monitor-visible`: `Y` or `N`).
pub fn set_app_visible(lc: &RwLock<LoginConfigHandler>, value: &str) {
    let paused = value.trim().eq_ignore_ascii_case("N");
    with_record(lc, |r| r.paused = paused);
}

/// The session as it is: what the connection ended up as and what it recorded on the way.
#[derive(Clone, Default)]
pub struct SessionView {
    pub conn: Option<ConnPathInfo>,
    pub record: SessionChannelRecord,
    pub gates: Gates,
}

#[derive(Clone, Debug)]
pub struct ProbeResult {
    pub state: ChannelState,
    pub rtt_ms: Option<u64>,
    pub detail: Option<String>,
    pub at: Instant,
}

#[derive(Clone, Debug)]
pub struct StunResult {
    pub server: String,
    pub state: ChannelState,
    pub rtt_ms: Option<u64>,
    pub family: Option<&'static str>,
    pub error: Option<String>,
    pub at: Instant,
}

/// What the probes found, as of their last round.
#[derive(Clone, Default, Debug)]
pub struct ProbeCache {
    pub channels: HashMap<ChannelId, ProbeResult>,
    pub stun: Option<StunResult>,
    /// The seconds between rounds.
    pub period_s: u64,
}

fn ago(at: Instant, now: Instant) -> u64 {
    now.saturating_duration_since(at).as_secs()
}

/// `(is WebSocket, host, port)` of an address as dialed, for telling whether two are one.
fn identity(dial: &str, default_port: i32) -> Option<(bool, String, u16)> {
    let ws = is_ws_endpoint(dial);
    let hp = if ws {
        crate::common::ws_url_host_port(dial).ok()?
    } else {
        check_port(dial.trim(), default_port)
    };
    let (host, port) = split_host_port(&hp)?;
    Some((ws, host.to_ascii_lowercase(), port))
}

fn is_dial_of(dial: &str, target: &Target, default_port: i32) -> bool {
    identity(dial, default_port).is_some()
        && identity(dial, default_port) == identity(&target.dial, default_port)
}

/// A server channel the session went through.
struct Used {
    dial: Option<String>,
    ms: Option<u64>,
    tcp_race: Option<(usize, u64)>,
}

/// A server channel: probed, or the one the session went through.
fn server_item(
    id: ChannelId,
    target: Option<&Target>,
    probe: Option<&ProbeResult>,
    used: Option<Used>,
    default_port: i32,
    proxy: Option<&str>,
    now: Instant,
) -> ChannelItem {
    let mut shown = target.cloned();
    let mut probe = probe;
    if let Some(Used { dial: Some(d), .. }) = &used {
        if !target.map_or(false, |t| is_dial_of(d, t, default_port)) {
            // Not the configured one: the one dialed, whatever the probes found of another.
            shown = target_of(None, d, default_port)
                .map(|(_, t)| t)
                .or(shown);
            probe = None;
        }
    }
    let Some(shown) = shown else {
        return ChannelItem::new(id, ChannelState::NotTried, "config").detail("not_configured");
    };
    let mut item = ChannelItem::new(id, ChannelState::Checking, "probe").at(&shown);
    item.proxy = proxy.map(str::to_owned);
    if let Some(p) = probe {
        item.state = p.state;
        item.detail = p.detail.clone();
        item.rtt_ms = p.rtt_ms;
        item.checked_ago_s = Some(ago(p.at, now));
    }
    if let Some(used) = used {
        item.state = ChannelState::InUse;
        item.detail = None;
        item.source = "session";
        item.rtt_ms = used.ms;
        item.checked_ago_s = None;
        if let Some((ways, ms)) = used.tcp_race.filter(|(ways, _)| *ways > 1) {
            item.tcp_race_count = Some(ways);
            item.tcp_handshake_ms = Some(ms);
        }
    }
    item
}

fn blocked_item(id: ChannelId, reason: &'static str) -> ChannelItem {
    ChannelItem::new(id, ChannelState::Disabled, "config").detail(reason)
}

/// A channel of the peer's: in use, failed with its own error, lost to another that won, shut
/// off by a switch, or not used.
fn peer_item(
    id: ChannelId,
    view: &SessionView,
    branches: &[BranchId],
    in_use: bool,
    gate: Option<&'static str>,
) -> ChannelItem {
    let rec = &view.record;
    let mut item = ChannelItem::new(id, ChannelState::NotTried, "session");
    let tried = branches.iter().any(|b| rec.branch(*b).tried);
    if in_use || tried {
        if let Some(peer) = rec.peer {
            item.host = Some(peer.ip().to_string());
            item.port = Some(peer.port());
        }
    }
    if in_use {
        item.state = ChannelState::InUse;
        item.rtt_ms = view.conn.as_ref().map(|c| c.connect_ms);
        return item;
    }
    if tried {
        if let Some(reason) = branches
            .iter()
            .map(|b| rec.branch(*b))
            .find_map(|b| b.skipped.filter(|reason| *reason == "no_webrtc_answer"))
        {
            return item.detail(reason);
        }
        let failed = branches
            .iter()
            .map(|b| rec.branch(*b))
            .find(|b| b.failure.is_some());
        return match failed {
            Some(b) => {
                item.state = ChannelState::Unreachable;
                item.detail = b.failure.clone();
                item.rtt_ms = b.ms;
                item
            }
            None => {
                item.state = ChannelState::Checking;
                item.detail("lost_race")
            }
        };
    }
    match gate {
        Some(reason) => {
            item.state = ChannelState::Disabled;
            item.source = "config";
            item.detail(reason)
        }
        None => match branches.iter().find_map(|b| rec.branch(*b).skipped) {
            Some(reason) => item.detail(reason),
            None => item.detail("not_used"),
        },
    }
}

/// The channels as of now: the probes' findings for the servers', the session's record for the
/// peer's.
pub fn build_snapshot(
    targets: &Targets,
    probes: &ProbeCache,
    view: &SessionView,
    now: Instant,
) -> ChannelSnapshot {
    let g = &view.gates;
    let rec = &view.record;
    let transport = view.conn.as_ref().map_or("", |c| c.transport.as_str());
    let connect_ms = view.conn.as_ref().map_or(0, |c| c.connect_ms);
    let direct = view.conn.as_ref().map_or(false, |c| c.direct);
    let proxy = Config::get_socks().and_then(|s| proxy_host_port(&s.proxy));
    let probe = |id: ChannelId| probes.channels.get(&id);
    let rendezvous_used = |ws: bool| {
        let (dial, ms, tcp_race) = rec.rendezvous.as_ref()?;
        (is_ws_endpoint(dial) == ws).then(|| Used {
            dial: Some(dial.clone()),
            ms: Some(*ms),
            tcp_race: *tcp_race,
        })
    };
    let relay_used = |ws: bool| {
        if !matches!(transport, "Relay" | "WebSocket") {
            return None;
        }
        match &rec.relay {
            Some(r) => (is_ws_endpoint(&r.dial) == ws).then(|| Used {
                dial: Some(r.dial.clone()),
                ms: None,
                tcp_race: r.tcp_race,
            }),
            // The relay was not told: by its name, over the target configured.
            None => ((transport == "WebSocket") == ws).then(|| Used {
                dial: None,
                ms: None,
                tcp_race: None,
            }),
        }
    };
    let in_use_udp = matches!(transport, "UDP" | "IPv6");

    let mut channels = Vec::with_capacity(ChannelId::ALL.len());
    for id in ChannelId::ALL {
        let item = match id {
            ChannelId::RendezvousWss => server_item(
                id,
                targets.rendezvous_wss.as_ref(),
                probe(id),
                rendezvous_used(true),
                RENDEZVOUS_PORT,
                proxy.as_deref(),
                now,
            ),
            ChannelId::RendezvousTcp => server_item(
                id,
                targets.rendezvous_tcp.as_ref(),
                probe(id),
                rendezvous_used(false),
                RENDEZVOUS_PORT,
                proxy.as_deref(),
                now,
            ),
            // Our ID server does not answer a UDP probe, so none is made: what the session's own
            // NAT test found, when it ran one.
            ChannelId::RendezvousUdp => match (&targets.rendezvous_udp, g.udp_nat()) {
                (None, _) => server_item(id, None, None, None, RENDEZVOUS_PORT, None, now),
                (Some(t), Some(reason)) => blocked_item(id, reason).at(t),
                (Some(t), None) => match rec.udp_nat {
                    UdpNat::Answered(_) => {
                        ChannelItem::new(id, ChannelState::Reachable, "session").at(t)
                    }
                    UdpNat::TimedOut => {
                        ChannelItem::new(id, ChannelState::Unreachable, "session")
                            .at(t)
                            .detail("udp_nat_timeout")
                    }
                    UdpNat::NotRun => ChannelItem::new(id, ChannelState::NotTried, "config")
                        .at(t)
                        .detail("udp_probe_unsupported"),
                },
            },
            ChannelId::RelayTcp => server_item(
                id,
                targets.relay_tcp.as_ref(),
                probe(id),
                relay_used(false),
                RELAY_PORT,
                proxy.as_deref(),
                now,
            ),
            ChannelId::RelayWss => server_item(
                id,
                targets.relay_wss.as_ref(),
                probe(id),
                relay_used(true),
                RELAY_PORT,
                proxy.as_deref(),
                now,
            ),
            ChannelId::ApiHttps => match &targets.api {
                None => server_item(id, None, None, None, RENDEZVOUS_PORT, None, now),
                Some(api) if api.public => {
                    let mut item = ChannelItem::new(id, ChannelState::NotTried, "config")
                        .detail("public_api");
                    item.host = Some(api.host.clone());
                    item.port = Some(api.port);
                    item
                }
                Some(api) => {
                    let t = Target {
                        entry: None,
                        dial: String::new(),
                        host: api.host.clone(),
                        port: api.port,
                    };
                    server_item(
                        id,
                        Some(&t),
                        probe(id),
                        None,
                        RENDEZVOUS_PORT,
                        proxy.as_deref(),
                        now,
                    )
                }
            },
            ChannelId::Webrtc => webrtc_item(targets, probes, view, transport, direct, now),
            ChannelId::Kcp => {
                if in_use_udp {
                    ChannelItem::new(id, ChannelState::InUse, "session")
                } else if let Some(reason) = g.udp_punch() {
                    blocked_item(id, reason)
                } else {
                    ChannelItem::new(id, ChannelState::NotTried, "session")
                        .detail("udp_punch_not_used")
                }
            }
            ChannelId::UdpPunch => peer_item(
                id,
                view,
                &[BranchId::Udp, BranchId::Ipv6],
                in_use_udp,
                g.udp_punch(),
            ),
            ChannelId::DirectTcp => {
                peer_item(id, view, &[BranchId::Tcp], transport == "TCP", g.tcp())
            }
        };
        channels.push(item);
    }
    ChannelSnapshot {
        active_transport: transport.to_owned(),
        direct,
        connect_ms,
        probe_interval_s: probes.period_s,
        channels,
    }
}

fn webrtc_item(
    targets: &Targets,
    probes: &ProbeCache,
    view: &SessionView,
    transport: &str,
    direct: bool,
    now: Instant,
) -> ChannelItem {
    let g = &view.gates;
    let mut item = peer_item(
        ChannelId::Webrtc,
        view,
        &[BranchId::Webrtc],
        transport.starts_with("WebRTC"),
        g.webrtc(),
    );
    // WebRTC has no address of its own to show: the peer's is the punch's.
    item.host = None;
    item.port = None;
    let in_use = item.state == ChannelState::InUse;
    let progress = view.record.branch(BranchId::Webrtc).webrtc_progress;
    if !in_use && item.detail.as_deref() == Some("lost_race") {
        if let Some(progress) = progress {
            item.state = if progress.connected {
                ChannelState::Reachable
            } else {
                ChannelState::Checking
            };
        }
    }
    item.ice = Some(IceInfo {
        state: if in_use {
            item.state
        } else {
            progress.map_or(item.state, |p| p.ice_state)
        },
        relayed: if in_use {
            Some(!direct)
        } else {
            progress.and_then(|p| p.relayed)
        },
    });
    let hint = targets.stun.first().cloned().unwrap_or_default();
    let blank = |state| StunInfo {
        server: hint.clone(),
        state,
        rtt_ms: None,
        mapped_family: None,
        error: None,
        checked_ago_s: None,
    };
    item.stun = Some(match (&probes.stun, g.webrtc()) {
        (_, Some(_)) => blank(ChannelState::Disabled),
        (None, None) => blank(ChannelState::Checking),
        (Some(s), None) => StunInfo {
            server: s.server.clone(),
            state: s.state,
            rtt_ms: s.rtt_ms,
            mapped_family: s.family,
            error: s.error.clone(),
            checked_ago_s: Some(ago(s.at, now)),
        },
    });
    item
}

fn budget_for(host: &str) -> Duration {
    let near = match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        Ok(IpAddr::V6(ip)) => ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00,
        Err(_) => false,
    };
    if near {
        NEAR_TIMEOUT
    } else {
        FAR_TIMEOUT
    }
}

fn found(
    res: Result<ResultType<()>, tokio::time::error::Elapsed>,
    started: Instant,
) -> ProbeResult {
    let took = started.elapsed().as_millis() as u64;
    let (state, detail, rtt_ms) = match res {
        Ok(Ok(())) => (ChannelState::Reachable, None, Some(took)),
        Ok(Err(e)) => (
            ChannelState::Unreachable,
            Some(clip(&without_paths(&e.to_string()))),
            Some(took),
        ),
        Err(_) => (ChannelState::Unreachable, Some("timeout".to_owned()), None),
    };
    if let Some(detail) = &detail {
        hbb_common::throttled_log!(
            Duration::from_secs(60),
            debug,
            "channel monitor probe failed: {}",
            detail
        );
    }
    ProbeResult {
        state,
        rtt_ms,
        detail,
        at: Instant::now(),
    }
}

/// The ID server's key exchange, the first message it sends, signed with `key`: which a TUN proxy
/// answering every connection on its own cannot produce.
fn check_key_exchange(bytes: &[u8], key: &str) -> ResultType<()> {
    let Some(rendezvous_message::Union::KeyExchange(ex)) =
        RendezvousMessage::parse_from_bytes(bytes)?.union
    else {
        hbb_common::bail!("not the ID server's key exchange");
    };
    let pk = crate::common::get_rs_pk(key)
        .ok_or_else(|| hbb_common::anyhow::anyhow!("invalid key"))?;
    if ex.keys.len() != 1 || sign::verify(&ex.keys[0], &pk).is_err() {
        hbb_common::bail!("not signed with the ID server's key");
    }
    Ok(())
}

fn client_for(url: &str) -> reqwest::Client {
    lazy_static::lazy_static! {
        static ref CLIENTS: Mutex<HashMap<(u8, bool, String), reqwest::Client>> = Default::default();
    }
    // The TLS choice the connections cached, read and never written, else the first they try.
    let tls = get_cached_tls_type(url).unwrap_or(TlsType::Rustls);
    let danger = get_cached_tls_accept_invalid_cert(url).unwrap_or(false);
    let code = match tls {
        TlsType::Plain => 0,
        TlsType::NativeTls => 1,
        TlsType::Rustls => 2,
    };
    let proxy = Config::get_socks().map(|s| s.proxy).unwrap_or_default();
    CLIENTS
        .lock()
        .unwrap()
        .entry((code, danger, proxy))
        .or_insert_with(|| crate::hbbs_http::create_http_client_async(tls, danger))
        .clone()
}

fn http_error(e: reqwest::Error) -> hbb_common::anyhow::Error {
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        text = format!("{text}: {s}");
        source = s.source();
    }
    // reqwest names the URL, path and all, in its own text; the details go through
    // `without_paths`, but the URL is left out here as well.
    hbb_common::anyhow::anyhow!(without_paths(&text))
}

/// One GET, one attempt.
async fn http_get(
    url: &str,
    headers: &[(&str, String)],
    budget: Duration,
) -> ResultType<reqwest::Response> {
    let mut request = client_for(url).get(url).timeout(budget);
    for (k, v) in headers {
        request = request.header(*k, v);
    }
    request.send().await.map_err(http_error)
}

/// A WebSocket frame's payload, the first of the data ones.
async fn read_ws_frame(r: &mut (impl AsyncRead + Unpin)) -> ResultType<Vec<u8>> {
    for _ in 0..4 {
        let mut head = [0u8; 2];
        r.read_exact(&mut head).await?;
        let mut len = (head[1] & 0x7f) as usize;
        if len == 126 {
            let mut b = [0u8; 2];
            r.read_exact(&mut b).await?;
            len = u16::from_be_bytes(b) as usize;
        } else if len == 127 {
            let mut b = [0u8; 8];
            r.read_exact(&mut b).await?;
            len = usize::try_from(u64::from_be_bytes(b)).unwrap_or(usize::MAX);
        }
        if len > MAX_FRAME {
            hbb_common::bail!("frame too long");
        }
        if head[1] & 0x80 != 0 {
            r.read_exact(&mut [0u8; 4]).await?;
        }
        let mut payload = vec![0u8; len];
        r.read_exact(&mut payload).await?;
        match head[0] & 0x0f {
            1 | 2 => return Ok(payload),
            // Control frames: skipped.
            8 => hbb_common::bail!("closed"),
            _ => {}
        }
    }
    hbb_common::bail!("no message")
}

/// The WebSocket handshake with `dial`, a `ws://` or `wss://` URL, and with `want_message` the
/// first message the server sends.
async fn ws_handshake(
    dial: &str,
    want_message: bool,
    budget: Duration,
) -> ResultType<Option<Vec<u8>>> {
    let url = match dial.split_once("://") {
        Some(("wss", rest)) => format!("https://{rest}"),
        Some(("ws", rest)) => format!("http://{rest}"),
        _ => hbb_common::bail!("not a WebSocket address"),
    };
    let nonce: [u8; 16] = rand::thread_rng().gen();
    let headers = [
        ("Upgrade", "websocket".to_owned()),
        ("Connection", "Upgrade".to_owned()),
        ("Sec-WebSocket-Version", "13".to_owned()),
        ("Sec-WebSocket-Key", crate::encode64(nonce)),
    ];
    let response = http_get(&url, &headers, budget).await?;
    if response.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
        hbb_common::bail!("http_{}", response.status().as_u16());
    }
    if !want_message {
        return Ok(None);
    }
    let mut upgraded = response.upgrade().await.map_err(http_error)?;
    Ok(Some(read_ws_frame(&mut upgraded).await?))
}

/// The ID server answers as itself: connected to, and with a key configured its first message is
/// its key exchange signed with that key. Nothing is sent.
async fn hbbs_answer(target: &Target, key: Option<&str>, budget: Duration) -> ResultType<()> {
    let ms = budget.as_millis() as u64;
    let first = if is_ws_endpoint(&target.dial) {
        ws_handshake(&target.dial, key.is_some(), budget).await?
    } else {
        let mut stream = connect_tcp_local_single(target.dial.as_str(), None, ms).await?;
        if key.is_none() {
            return Ok(());
        }
        match stream.next().await {
            Some(Ok(bytes)) => Some(bytes.to_vec()),
            Some(Err(err)) => return Err(err.into()),
            None => hbb_common::bail!("closed"),
        }
    };
    match (key, first) {
        (Some(key), Some(bytes)) => check_key_exchange(&bytes, key),
        _ => Ok(()),
    }
}

pub async fn probe_hbbs(target: &Target, key: Option<&str>) -> ProbeResult {
    let budget = budget_for(&target.host);
    let started = Instant::now();
    found(
        timeout(budget, hbbs_answer(target, key, budget)).await,
        started,
    )
}

/// A relay: connected to over TCP, or its WebSocket handshake made, and left. Nothing is sent,
/// above all no relay request, which the relay would wait on for half a minute.
pub async fn probe_relay(target: &Target) -> ProbeResult {
    let budget = budget_for(&target.host);
    let ms = budget.as_millis() as u64;
    let started = Instant::now();
    let connect = async {
        if is_ws_endpoint(&target.dial) {
            ws_handshake(&target.dial, false, budget).await.map(drop)
        } else {
            let addr = check_port(&target.dial, RELAY_PORT);
            connect_tcp_local_single(addr.as_str(), None, ms).await.map(drop)
        }
    };
    found(timeout(budget, connect).await, started)
}

/// The API's public login options: read-only, answered without a login, and not the login itself.
pub async fn probe_api(target: &ApiTarget) -> ProbeResult {
    let budget = budget_for(&target.host);
    let url = format!("{}/api/login-options", target.url);
    let started = Instant::now();
    let request = async {
        let status = http_get(&url, &[], budget).await?.status();
        if status.is_server_error() {
            hbb_common::bail!("http_{}", status.as_u16());
        }
        Ok(())
    };
    found(timeout(budget, request).await, started)
}

/// One binding request, to the first of the servers that answers.
pub async fn probe_stun(servers: &[String]) -> Option<StunResult> {
    let mut last = None;
    for server in servers.iter().take(STUN_TRIES) {
        let started = Instant::now();
        let asked = timeout(FAR_TIMEOUT, stun_query(server)).await;
        let took = started.elapsed().as_millis() as u64;
        let (state, error, family, rtt_ms) = match asked {
            Ok(Ok(addr)) => (
                ChannelState::Reachable,
                None,
                Some(if addr.is_ipv6() { "ipv6" } else { "ipv4" }),
                Some(took),
            ),
            Ok(Err(e)) => (
                ChannelState::Unreachable,
                Some(clip(&without_paths(&e.to_string()))),
                None,
                Some(took),
            ),
            Err(_) => (
                ChannelState::Unreachable,
                Some("timeout".to_owned()),
                None,
                None,
            ),
        };
        let result = StunResult {
            server: server.clone(),
            state,
            rtt_ms,
            family,
            error,
            at: Instant::now(),
        };
        if state == ChannelState::Reachable {
            return Some(result);
        }
        last = Some(result);
    }
    last
}

async fn stun_query(server: &str) -> ResultType<SocketAddr> {
    use stunclient::StunClient;
    let addr = tokio::net::lookup_host(server)
        .await?
        .next()
        .ok_or_else(|| hbb_common::anyhow::anyhow!("no address"))?;
    let local: SocketAddr = if addr.is_ipv6() {
        ([0u16; 8], 0).into()
    } else {
        ([0u8; 4], 0).into()
    };
    let socket = UdpSocket::bind(local).await?;
    Ok(StunClient::new(addr)
        .query_external_address_async(&socket)
        .await?)
}

/// Where a round writes what it finds. A sink from an earlier run of the probing writes nothing.
#[derive(Clone)]
pub struct Sink {
    prober: Arc<Prober>,
    generation: u64,
}

impl Sink {
    fn write(&self, f: impl FnOnce(&mut ProbeCache)) {
        let mut state = self.prober.state.lock().unwrap();
        if state.generation == self.generation && state.leases > 0 {
            f(&mut state.cache);
        }
    }

    pub fn channel(&self, id: ChannelId, result: ProbeResult) {
        self.write(|cache| {
            cache.channels.insert(id, result);
        });
    }

    pub fn stun(&self, result: StunResult) {
        self.write(|cache| cache.stun = Some(result));
    }
}

type Round = Arc<dyn Fn(Sink) -> BoxFuture<'static, ()> + Send + Sync>;

struct ProberState {
    leases: usize,
    /// Counts the runs of the probing, one from the first lease to the last.
    generation: u64,
    stop: Option<oneshot::Sender<()>>,
    cache: ProbeCache,
}

/// The probing, one for the process: rounds every `period` (a fifth either way) on a thread and
/// runtime of its own, from the first lease to the last, which no session's runtime ending can
/// take down.
pub struct Prober {
    period: Duration,
    min_gap: Duration,
    round: Round,
    state: Mutex<ProberState>,
    last_round: Mutex<Option<Instant>>,
    tx: watch::Sender<u64>,
}

impl Prober {
    pub fn new(period: Duration, min_gap: Duration, round: Round) -> Arc<Self> {
        Arc::new(Self {
            period,
            min_gap,
            round,
            state: Mutex::new(ProberState {
                leases: 0,
                generation: 0,
                stop: None,
                cache: Default::default(),
            }),
            last_round: Mutex::new(None),
            tx: watch::channel(0).0,
        })
    }

    fn is_current(&self, generation: u64) -> bool {
        self.state.lock().unwrap().generation == generation
    }

    fn changed(&self) {
        self.tx.send_modify(|n| *n = n.wrapping_add(1));
    }

    async fn run(self: Arc<Self>, generation: u64, stop: oneshot::Receiver<()>) {
        let rounds = async {
            loop {
                // However often it is stopped and started, a round starts at most this often.
                let wait = {
                    let mut last = self.last_round.lock().unwrap();
                    let now = Instant::now();
                    let wait = last.map_or(Duration::ZERO, |l| {
                        (l + self.min_gap).saturating_duration_since(now)
                    });
                    *last = Some(now + wait);
                    wait
                };
                if !wait.is_zero() {
                    sleep(wait).await;
                }
                let sink = Sink {
                    prober: self.clone(),
                    generation,
                };
                (self.round)(sink).await;
                if !self.is_current(generation) {
                    return;
                }
                self.changed();
                let jitter = rand::thread_rng().gen_range(0.8..1.2);
                sleep(self.period.mul_f64(jitter)).await;
            }
        };
        tokio::select! {
            _ = stop => {}
            _ = rounds => {}
        }
    }

    /// From any thread, with a runtime or without.
    pub fn acquire(self: &Arc<Self>) -> Lease {
        let mut state = self.state.lock().unwrap();
        state.leases += 1;
        if state.leases == 1 {
            state.generation += 1;
            state.cache = Default::default();
            let generation = state.generation;
            let (tx, rx) = oneshot::channel();
            state.stop = Some(tx);
            let prober = self.clone();
            let spawned = std::thread::Builder::new()
                .name("channel-monitor".to_owned())
                .spawn(move || {
                    match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => runtime.block_on(prober.run(generation, rx)),
                        Err(e) => log::warn!("channel monitor: no runtime: {}", e),
                    }
                });
            if let Err(e) = spawned {
                log::warn!("channel monitor: no thread: {}", e);
            }
        }
        Lease(self.clone())
    }

    pub fn snapshot(&self) -> ProbeCache {
        let mut cache = self.state.lock().unwrap().cache.clone();
        cache.period_s = self.period.as_secs();
        cache
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.tx.subscribe()
    }

    #[cfg(test)]
    pub fn leases(&self) -> usize {
        self.state.lock().unwrap().leases
    }
}

/// A session showing the monitor; probing goes on while one is held.
pub struct Lease(Arc<Prober>);

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.leases -= 1;
        if state.leases == 0 {
            state.generation += 1;
            if let Some(stop) = state.stop.take() {
                let _ = stop.send(());
            }
            // What was found is not to be shown as current when it is looked at again.
            state.cache = Default::default();
        }
    }
}

struct Active {
    _lease: Lease,
    task: JoinHandle<()>,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// One session's side: a lease while its monitor is shown, and the task that pushes the snapshot
/// each time a round ends.
#[derive(Default)]
pub struct SessionMonitor {
    active: Mutex<Option<Active>>,
}

impl SessionMonitor {
    /// Shows or hides. Showing pushes at once, hiding and a session's end stop it all. Needs the
    /// session's runtime, for the task that pushes.
    pub fn set_visible(
        &self,
        visible: bool,
        prober: &Arc<Prober>,
        build: impl Fn(&ProbeCache) -> String + Send + 'static,
        push: impl Fn(String) + Send + 'static,
    ) {
        let mut active = self.active.lock().unwrap();
        if !visible {
            *active = None;
            return;
        }
        if active.is_some() {
            return;
        }
        let lease = prober.acquire();
        let mut rx = prober.subscribe();
        let prober = prober.clone();
        let task = tokio::spawn(async move {
            rx.borrow_and_update();
            push(build(&prober.snapshot()));
            while rx.changed().await.is_ok() {
                push(build(&prober.snapshot()));
            }
        });
        *active = Some(Active {
            _lease: lease,
            task,
        });
    }

    pub fn stop(&self) {
        *self.active.lock().unwrap() = None;
    }
}

fn current_inputs() -> Inputs {
    let rendezvous = Config::get_rendezvous_server();
    let in_use = Config::get_server_entry();
    let relay = in_use
        .as_ref()
        .map(|e| e.relay.clone())
        .unwrap_or_else(|| Config::get_option("relay-server"));
    let ws = use_ws();
    Inputs {
        entries: Config::get_server_entries(),
        in_use,
        ws_rendezvous: ws
            .then(|| check_ws(&rendezvous))
            .filter(|w| is_ws_endpoint(w)),
        ws_relay: (ws && !relay.is_empty())
            .then(|| check_ws(&check_port(&relay, RELAY_PORT)))
            .filter(|w| is_ws_endpoint(w)),
        rendezvous,
        relay,
        api: crate::common::get_api_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
        ),
        ice_servers: Config::get_option(hbb_common::config::keys::OPTION_ICE_SERVERS),
        default_stun: hbb_common::webrtc::WebRTCStream::default_stun_servers(),
    }
}

fn current_gates(policy_relay: bool) -> Gates {
    let udp = crate::get_udp_punch_enabled();
    let ipv6 = crate::get_ipv6_punch_enabled();
    let webrtc = crate::get_webrtc_enabled();
    Gates {
        udp_punch: udp,
        ipv6_punch: ipv6,
        tcp_punch: crate::get_tcp_punch_enabled() || !(udp || ipv6 || webrtc),
        webrtc,
        proxy: Config::is_proxy(),
        use_ws: use_ws(),
        policy_relay,
        has_turn: hbb_common::webrtc::WebRTCStream::has_turn_server(),
        ws_lan_direct: crate::ws_lan_direct_allowed(),
    }
}

fn session_view(lc: &RwLock<LoginConfigHandler>) -> SessionView {
    let lc = lc.read().unwrap();
    let record = lc.channel_record.lock().unwrap().clone();
    SessionView {
        conn: lc.conn_path.clone(),
        record,
        gates: current_gates(lc.policy_relay),
    }
}

/// The snapshot as JSON, for the UI.
pub fn snapshot_json(lc: &RwLock<LoginConfigHandler>, probes: &ProbeCache) -> String {
    let snapshot = build_snapshot(
        &resolve_targets(&current_inputs()),
        probes,
        &session_view(lc),
        Instant::now(),
    );
    serde_json::to_string(&snapshot).unwrap_or_default()
}

/// One probe of a round.
enum Job {
    Hbbs(ChannelId, Target),
    Relay(ChannelId, Target),
    Api(ApiTarget),
    Stun(Vec<String>),
}

impl Job {
    fn host(&self) -> String {
        let host = match self {
            Job::Hbbs(_, t) | Job::Relay(_, t) => t.host.clone(),
            Job::Api(a) => a.host.clone(),
            Job::Stun(servers) => servers
                .first()
                .and_then(|s| split_host_port(s))
                .map(|(h, _)| h)
                .unwrap_or_default(),
        };
        host.to_ascii_lowercase()
    }

    /// The order within a server: the ID server's entries, the relay's, the API, STUN.
    fn rank(&self) -> u8 {
        match self {
            Job::Hbbs(ChannelId::RendezvousWss, _) => 0,
            Job::Hbbs(..) => 1,
            Job::Relay(ChannelId::RelayTcp, _) => 2,
            Job::Relay(..) => 3,
            Job::Api(_) => 4,
            Job::Stun(_) => 5,
        }
    }
}

/// The probes of a round grouped by server, the host compared without regard to case: a server
/// that is the ID server, the relay and the API at once is not to be asked by all at once.
fn plan(targets: &Targets, stun: bool) -> Vec<Vec<Job>> {
    let mut jobs = Vec::new();
    for (id, t) in [
        (ChannelId::RendezvousWss, &targets.rendezvous_wss),
        (ChannelId::RendezvousTcp, &targets.rendezvous_tcp),
    ] {
        jobs.extend(t.iter().map(|t| Job::Hbbs(id, t.clone())));
    }
    for (id, t) in [
        (ChannelId::RelayTcp, &targets.relay_tcp),
        (ChannelId::RelayWss, &targets.relay_wss),
    ] {
        jobs.extend(t.iter().map(|t| Job::Relay(id, t.clone())));
    }
    jobs.extend(
        targets
            .api
            .iter()
            .filter(|a| !a.public)
            .map(|a| Job::Api(a.clone())),
    );
    if stun && !targets.stun.is_empty() {
        jobs.push(Job::Stun(targets.stun.clone()));
    }
    let mut groups: BTreeMap<String, Vec<Job>> = BTreeMap::new();
    for job in jobs {
        groups.entry(job.host()).or_default().push(job);
    }
    groups
        .into_values()
        .map(|mut g| {
            g.sort_by_key(Job::rank);
            g
        })
        .collect()
}

/// The groups at once, the jobs of a group one after the other.
async fn run_groups<J, F, Fut>(groups: Vec<Vec<J>>, run: F)
where
    F: Fn(J) -> Fut + Clone,
    Fut: std::future::Future<Output = ()>,
{
    join_all(groups.into_iter().map(|group| {
        let run = run.clone();
        async move {
            for job in group {
                run(job).await;
            }
        }
    }))
    .await;
}

/// A round against the real servers.
async fn real_round(sink: Sink) {
    let targets = resolve_targets(&current_inputs());
    let gates = current_gates(false);
    let key = {
        let key = crate::get_key(true).await;
        (key != hbb_common::config::RS_PUB_KEY || !Config::get_option("key").is_empty())
            .then_some(key)
    };
    let key = key.as_deref();
    let sink = &sink;
    run_groups(plan(&targets, gates.webrtc().is_none()), |job| {
        run_job(job, key, sink)
    })
    .await;
}

async fn run_job(job: Job, key: Option<&str>, sink: &Sink) {
    match job {
        Job::Hbbs(id, t) => sink.channel(id, probe_hbbs(&t, key).await),
        Job::Relay(id, t) => sink.channel(id, probe_relay(&t).await),
        Job::Api(a) => sink.channel(ChannelId::ApiHttps, probe_api(&a).await),
        Job::Stun(servers) => {
            if let Some(result) = probe_stun(&servers).await {
                sink.stun(result);
            }
        }
    }
}

lazy_static::lazy_static! {
    static ref PROBER: Arc<Prober> = Prober::new(
        PROBE_PERIOD,
        MIN_ROUND_GAP,
        Arc::new(|sink| Box::pin(real_round(sink))),
    );
}

/// Shows or hides the session's monitor: a lease on the probing, and `push` called with the
/// snapshot's JSON now and whenever a round ends.
pub fn set_visible(
    monitor: &SessionMonitor,
    visible: bool,
    lc: Arc<RwLock<LoginConfigHandler>>,
    push: impl Fn(String) + Send + 'static,
) {
    monitor.set_visible(
        visible,
        &PROBER,
        move |probes| snapshot_json(&lc, probes),
        push,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        time::{sleep, timeout},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn entry(name: &str, id: &str, relay: &str) -> ServerEntry {
        ServerEntry {
            name: name.to_owned(),
            id: id.to_owned(),
            relay: relay.to_owned(),
        }
    }

    fn view(transport: &str, direct: bool) -> SessionView {
        SessionView {
            conn: Some(ConnPathInfo {
                transport: transport.to_owned(),
                direct,
                connect_ms: 120,
                ..Default::default()
            }),
            gates: Gates {
                udp_punch: true,
                tcp_punch: true,
                webrtc: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn item(s: &ChannelSnapshot, id: ChannelId) -> &ChannelItem {
        s.channels.iter().find(|c| c.id == id).unwrap()
    }

    fn snapshot(targets: &Targets, probes: &ProbeCache, v: &SessionView) -> ChannelSnapshot {
        build_snapshot(targets, probes, v, Instant::now())
    }

    #[test]
    fn entries_lan_and_wan_fill_their_channels() {
        let targets = resolve_targets(&Inputs {
            entries: vec![
                entry("lan", "10.0.0.2", "10.0.0.2:21117"),
                entry(
                    "wan",
                    "wss://example.com:4443/pfx/id",
                    "wss://example.com:4443/pfx/relay",
                ),
            ],
            ..Default::default()
        });
        let tcp = targets.rendezvous_tcp.unwrap();
        assert_eq!(
            (tcp.entry.as_deref(), tcp.host.as_str(), tcp.port),
            (Some("lan"), "10.0.0.2", 21116)
        );
        assert_eq!(targets.rendezvous_udp.unwrap().port, 21116);
        let wss = targets.rendezvous_wss.unwrap();
        assert_eq!(
            (wss.entry.as_deref(), wss.host.as_str(), wss.port),
            (Some("wan"), "example.com", 4443)
        );
        assert_eq!(targets.relay_tcp.unwrap().port, 21117);
        assert_eq!(targets.relay_wss.unwrap().host, "example.com");
    }

    #[test]
    fn of_several_entries_of_a_kind_the_one_in_use_shows() {
        let first = entry("a", "10.0.0.2", "");
        let second = entry("b", "10.0.0.3", "");
        let inputs = |in_use: Option<ServerEntry>| Inputs {
            entries: vec![first.clone(), second.clone()],
            in_use,
            ..Default::default()
        };
        let t = resolve_targets(&inputs(None));
        assert_eq!(t.rendezvous_tcp.unwrap().entry.as_deref(), Some("a"));
        let t = resolve_targets(&inputs(Some(second.clone())));
        assert_eq!(t.rendezvous_tcp.as_ref().unwrap().entry.as_deref(), Some("b"));
        assert_eq!(t.relay_tcp.unwrap().host, "10.0.0.3");
    }

    #[test]
    fn single_server_and_none() {
        let targets = resolve_targets(&Inputs {
            rendezvous: "example.com".to_owned(),
            ..Default::default()
        });
        assert!(targets.rendezvous_wss.is_none());
        assert_eq!(targets.rendezvous_tcp.as_ref().unwrap().port, 21116);
        assert!(targets.rendezvous_tcp.as_ref().unwrap().entry.is_none());
        // The relay is on the ID server's host when none is named.
        let relay = targets.relay_tcp.unwrap();
        assert_eq!((relay.host.as_str(), relay.port), ("example.com", 21117));
        let none = resolve_targets(&Inputs::default());
        assert!(none.rendezvous_tcp.is_none() && none.relay_tcp.is_none() && none.api.is_none());
    }

    #[test]
    fn stun_servers_are_the_configured_ones_else_the_defaults() {
        let defaults = vec!["stun.example.com:3478".to_owned()];
        assert_eq!(stun_servers("", &defaults), defaults);
        assert_eq!(
            stun_servers(
                "turn:t.example.com:3478, stun:s.example.com:19302,stun:bare.example.com",
                &defaults
            ),
            vec!["s.example.com:19302", "bare.example.com:3478"]
        );
    }

    #[test]
    fn ten_channels_in_a_fixed_order_and_none_missing() {
        let probes = ProbeCache {
            period_s: 10,
            ..Default::default()
        };
        let s = snapshot(&Targets::default(), &probes, &SessionView::default());
        let ids: Vec<_> = s.channels.iter().map(|c| c.id).collect();
        assert_eq!(ids, ChannelId::ALL.to_vec());
        let json = serde_json::to_value(&s).unwrap();
        let names: Vec<_> = json["channels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            names,
            [
                "rendezvous_wss",
                "rendezvous_tcp",
                "rendezvous_udp",
                "relay_tcp",
                "relay_wss",
                "api_https",
                "webrtc",
                "kcp",
                "udp_punch",
                "direct_tcp"
            ]
        );
        assert_eq!(json["probe_interval_s"], 10);
        // Nothing unknown is sent as null, and ICE has no addresses.
        assert!(!json.to_string().contains("null"));
        let w = &json["channels"][6]["ice"];
        assert!(w.get("local_addr").is_none() && w.get("remote_addr").is_none());
    }

    #[test]
    fn errors_lose_their_paths() {
        let found = found(
            Ok(Err(hbb_common::anyhow::anyhow!(
                "connect to wss://example.com:8443/pfx-a/pfx-b failed"
            ))),
            Instant::now(),
        );
        let detail = found.detail.unwrap();
        assert!(detail.contains("wss://example.com:8443"));
        assert!(!detail.contains("pfx-a") && !detail.contains("pfx-b"));
        let lc = RwLock::new(LoginConfigHandler::default());
        note_failed(
            &lc,
            BranchId::Tcp,
            &"failed https://example.com/pfx-c/pfx-d",
            Duration::from_millis(5),
        );
        let record = lc.read().unwrap().channel_record.lock().unwrap().clone();
        let failure = record.branch(BranchId::Tcp).failure.clone().unwrap();
        assert!(failure.contains("https://example.com:443") && !failure.contains("pfx-c"));
    }

    fn lost_view(transport: &str) -> SessionView {
        let mut v = view(transport, false);
        v.record.peer = Some("192.0.2.7:21118".parse().unwrap());
        v
    }

    #[test]
    fn session_states_in_use_failed_lost_not_tried_and_disabled() {
        let targets = resolve_targets(&Inputs {
            entries: vec![entry("lan", "10.0.0.2", "10.0.0.2")],
            ..Default::default()
        });
        let probes = ProbeCache::default();

        // Won over WebRTC, not relayed.
        let mut v = view("WebRTC", true);
        v.record.won(BranchId::Webrtc);
        let s = snapshot(&targets, &probes, &v);
        let w = item(&s, ChannelId::Webrtc);
        assert_eq!(w.state, ChannelState::InUse);
        assert_eq!(w.ice.as_ref().unwrap().relayed, Some(false));
        assert_eq!(w.stun.as_ref().unwrap().state, ChannelState::Checking);
        assert_eq!(item(&s, ChannelId::UdpPunch).detail.as_deref(), Some("not_used"));

        // Relay won: TCP failed on its own, UDP was cut off, WebRTC was not tried.
        let mut v = lost_view("Relay");
        v.record.tried(Tried {
            tcp: true,
            udp: true,
            ..Default::default()
        });
        v.record
            .failed(BranchId::Tcp, "refused".to_owned(), Duration::from_millis(900));
        let s = snapshot(&targets, &probes, &v);
        let d = item(&s, ChannelId::DirectTcp);
        assert_eq!(
            (d.state, d.detail.as_deref(), d.port, d.rtt_ms),
            (ChannelState::Unreachable, Some("refused"), Some(21118), Some(900))
        );
        let u = item(&s, ChannelId::UdpPunch);
        assert_eq!(
            (u.state, u.detail.as_deref()),
            (ChannelState::Checking, Some("lost_race"))
        );
        assert_eq!(item(&s, ChannelId::Kcp).detail.as_deref(), Some("udp_punch_not_used"));
        assert_eq!(item(&s, ChannelId::Webrtc).detail.as_deref(), Some("not_used"));

        let mut v = lost_view("Relay");
        v.record.tried(Tried {
            webrtc: true,
            ..Default::default()
        });
        v.record.branches[BranchId::Webrtc.index()].webrtc_progress = Some(WebrtcProgress {
            connected: true,
            ice_state: ChannelState::Reachable,
            relayed: Some(false),
        });
        let s = snapshot(&targets, &probes, &v);
        let w = item(&s, ChannelId::Webrtc);
        assert_eq!(
            (w.state, w.detail.as_deref()),
            (ChannelState::Reachable, Some("lost_race"))
        );
        assert_eq!(w.ice.as_ref().unwrap().state, ChannelState::Reachable);
        assert_eq!(w.ice.as_ref().unwrap().relayed, Some(false));

        v.record.branches[BranchId::Webrtc.index()].webrtc_progress = Some(WebrtcProgress {
            connected: false,
            ice_state: ChannelState::Checking,
            relayed: None,
        });
        let s = snapshot(&targets, &probes, &v);
        let w = item(&s, ChannelId::Webrtc);
        assert_eq!(
            (w.state, w.detail.as_deref()),
            (ChannelState::Checking, Some("lost_race"))
        );
        assert_eq!(w.ice.as_ref().unwrap().state, ChannelState::Checking);

        v.record.skipped(BranchId::Webrtc, "no_webrtc_answer");
        let s = snapshot(&targets, &probes, &v);
        let w = item(&s, ChannelId::Webrtc);
        assert_eq!(
            (w.state, w.detail.as_deref()),
            (ChannelState::NotTried, Some("no_webrtc_answer"))
        );

        // The UDP leg was not started: its reason is the row's detail; a start overrides it.
        let mut v = lost_view("Relay");
        v.record.skipped(BranchId::Udp, "symmetric_nat");
        let s = snapshot(&targets, &probes, &v);
        let u = item(&s, ChannelId::UdpPunch);
        assert_eq!((u.state, u.detail.as_deref()), (ChannelState::NotTried, Some("symmetric_nat")));
        v.record.failed(BranchId::Udp, "refused by server".to_owned(), Duration::from_millis(30));
        let s = snapshot(&targets, &probes, &v);
        let u = item(&s, ChannelId::UdpPunch);
        assert_eq!(
            (u.state, u.detail.as_deref()),
            (ChannelState::Unreachable, Some("refused by server"))
        );

        // Won over UDP: the punch and KCP in use, KCP before any switch.
        let mut v = view("UDP", true);
        v.gates = Gates::default();
        let s = snapshot(&targets, &probes, &v);
        assert_eq!(item(&s, ChannelId::UdpPunch).state, ChannelState::InUse);
        assert_eq!(item(&s, ChannelId::Kcp).state, ChannelState::InUse);

        // Switches off.
        let mut v = view("Relay", false);
        v.gates = Gates::default();
        let s = snapshot(&targets, &probes, &v);
        assert_eq!(item(&s, ChannelId::UdpPunch).detail.as_deref(), Some("disabled_by_option"));
        assert_eq!(item(&s, ChannelId::DirectTcp).detail.as_deref(), Some("disabled_by_option"));
        assert_eq!(item(&s, ChannelId::Webrtc).detail.as_deref(), Some("disabled_by_option"));
        assert_eq!(
            item(&s, ChannelId::Webrtc).stun.as_ref().unwrap().state,
            ChannelState::Disabled
        );
        // IPv6 punching on keeps the UDP punch open though UDP's own switch is off.
        v.gates.ipv6_punch = true;
        let s = snapshot(&targets, &probes, &v);
        assert_eq!(item(&s, ChannelId::UdpPunch).detail.as_deref(), Some("not_used"));
        v.gates.policy_relay = true;
        let s = snapshot(&targets, &probes, &v);
        assert_eq!(item(&s, ChannelId::UdpPunch).detail.as_deref(), Some("force_relay"));
        assert_eq!(item(&s, ChannelId::DirectTcp).detail.as_deref(), Some("force_relay"));
    }

    #[test]
    fn rendezvous_udp_not_run_timed_out_and_answered() {
        let targets = resolve_targets(&Inputs {
            rendezvous: "10.0.0.2".to_owned(),
            ..Default::default()
        });
        let probes = ProbeCache::default();
        let mut v = view("Relay", false);
        let s = snapshot(&targets, &probes, &v);
        let u = item(&s, ChannelId::RendezvousUdp);
        assert_eq!(
            (u.state, u.detail.as_deref()),
            (ChannelState::NotTried, Some("udp_probe_unsupported"))
        );
        v.record.udp_nat(0);
        let s = snapshot(&targets, &probes, &v);
        let u = item(&s, ChannelId::RendezvousUdp);
        assert_eq!(
            (u.state, u.detail.as_deref()),
            (ChannelState::Unreachable, Some("udp_nat_timeout"))
        );
        v.record.udp_nat(5000);
        let s = snapshot(&targets, &probes, &v);
        assert_eq!(item(&s, ChannelId::RendezvousUdp).state, ChannelState::Reachable);
    }

    #[test]
    fn a_row_in_use_shows_the_sessions_time_and_the_server_dialed() {
        let targets = resolve_targets(&Inputs {
            entries: vec![entry("lan", "10.0.0.2", "10.0.0.2")],
            ..Default::default()
        });
        let now = Instant::now();
        let mut probes = ProbeCache::default();
        for id in [ChannelId::RendezvousTcp, ChannelId::RelayTcp] {
            probes.channels.insert(
                id,
                ProbeResult {
                    state: ChannelState::Unreachable,
                    rtt_ms: Some(3000),
                    detail: Some("timeout".to_owned()),
                    at: now,
                },
            );
        }
        let mut v = view("Relay", false);
        v.record.rendezvous = Some(("10.0.0.2:21116".to_owned(), 7, None));
        v.record.relay = Some(RelayDialed {
            dial: "10.0.0.9:21117".to_owned(),
            tcp_race: None,
        });
        let s = snapshot(&targets, &probes, &v);
        let t = item(&s, ChannelId::RendezvousTcp);
        assert_eq!(
            (t.state, t.rtt_ms, t.source, t.entry.as_deref()),
            (ChannelState::InUse, Some(7), "session", Some("lan"))
        );
        // The relay the ID server named is not the configured one: its address shows, and the
        // probe of the other is not its state.
        let r = item(&s, ChannelId::RelayTcp);
        assert_eq!(
            (r.state, r.host.as_deref(), r.rtt_ms, r.checked_ago_s),
            (ChannelState::InUse, Some("10.0.0.9"), None, None)
        );
        // Over WebSocket by its URL, whatever the connection's name for it.
        v.record.relay = Some(RelayDialed {
            dial: "wss://example.com:4443/pfx/relay".to_owned(),
            tcp_race: None,
        });
        v.conn.as_mut().unwrap().transport = "WebSocket".to_owned();
        let s = snapshot(&targets, &probes, &v);
        let r = item(&s, ChannelId::RelayWss);
        assert_eq!((r.state, r.host.as_deref()), (ChannelState::InUse, Some("example.com")));
        assert_eq!(item(&s, ChannelId::RelayTcp).state, ChannelState::Unreachable);
        assert!(!serde_json::to_string(&s).unwrap().contains("pfx"));
    }

    #[test]
    fn in_use_server_rows_keep_only_multi_handshake_stats() {
        let targets = resolve_targets(&Inputs {
            rendezvous: "10.0.0.2".to_owned(),
            ..Default::default()
        });
        let probes = ProbeCache::default();
        let mut v = view("Relay", false);
        v.record.rendezvous = Some((
            "10.0.0.2:21116".to_owned(),
            7,
            Some((3, 5)),
        ));
        v.record.relay = Some(RelayDialed {
            dial: "10.0.0.2:21117".to_owned(),
            tcp_race: Some((4, 8)),
        });
        let s = snapshot(&targets, &probes, &v);
        for (id, expected) in [
            (ChannelId::RendezvousTcp, (3, 5)),
            (ChannelId::RelayTcp, (4, 8)),
        ] {
            let row = item(&s, id);
            assert_eq!(row.tcp_race_count, Some(expected.0));
            assert_eq!(row.tcp_handshake_ms, Some(expected.1));
        }

        v.record.rendezvous = Some(("10.0.0.2:21116".to_owned(), 7, None));
        v.record.relay.as_mut().unwrap().tcp_race = Some((1, 8));
        let s = snapshot(&targets, &probes, &v);
        for id in [ChannelId::RendezvousTcp, ChannelId::RelayTcp] {
            let row = item(&s, id);
            assert_eq!(row.tcp_race_count, None);
            assert_eq!(row.tcp_handshake_ms, None);
            let json = serde_json::to_value(row).unwrap();
            assert!(json.get("tcp_race_count").is_none());
            assert!(json.get("tcp_handshake_ms").is_none());
        }
    }

    #[test]
    fn a_probe_that_timed_out_has_no_time() {
        let r = found(
            timeout_elapsed(),
            Instant::now(),
        );
        assert_eq!((r.state, r.rtt_ms, r.detail.as_deref()), (ChannelState::Unreachable, None, Some("timeout")));
    }

    fn timeout_elapsed() -> Result<ResultType<()>, tokio::time::error::Elapsed> {
        current_thread().block_on(async {
            timeout(
                Duration::from_millis(1),
                std::future::pending::<ResultType<()>>(),
            )
            .await
        })
    }

    #[test]
    fn two_runs_of_the_connection_merge_their_notes() {
        let lc = RwLock::new(LoginConfigHandler::default());
        begin_session(&lc);
        let rec = || lc.read().unwrap().channel_record.lock().unwrap().clone();
        // The preferred run's NAT test answered; the fallback run ran none, or timed out.
        note_udp_nat(&lc, 4000);
        note_udp_nat(&lc, 0);
        assert_eq!(rec().udp_nat, UdpNat::Answered(4000));
        // One run's win is not undone by the other's failure of the same branch.
        note_won(&lc, "TCP");
        note_failed(&lc, BranchId::Tcp, &"late", Duration::from_millis(3));
        let b = rec().branch(BranchId::Tcp).clone();
        assert!(b.won && b.failure.is_none());
        // What one run tried, the other's note does not take back.
        note_tried(&lc, Tried { udp: true, ..Default::default() });
        note_tried(&lc, Tried { tcp: true, ..Default::default() });
        assert!(rec().branch(BranchId::Udp).tried && rec().branch(BranchId::Tcp).tried);
        // Won, then not secured: failed.
        note_failed_after_win(&lc, "TCP", &"bad handshake", Duration::from_millis(9));
        let b = rec().branch(BranchId::Tcp).clone();
        assert!(!b.won && b.failure.as_deref() == Some("bad handshake"));
        // A new round starts clean, keeping what the app said.
        set_app_visible(&lc, "N");
        begin_session(&lc);
        let r = rec();
        assert!(r.paused && r.udp_nat == UdpNat::NotRun && !r.branch(BranchId::Udp).tried);
    }

    // The probing

    fn counting(count: Arc<AtomicUsize>) -> Round {
        Arc::new(move |_sink| {
            let count = count.clone();
            Box::pin(async move {
                count.fetch_add(1, Ordering::SeqCst);
            })
        })
    }

    fn mirrored() -> (SessionMonitor, Arc<Mutex<Vec<String>>>) {
        (SessionMonitor::default(), Default::default())
    }

    fn current_thread() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn no_probes_without_a_lease_one_for_two_sessions_and_stop_with_the_last() {
        let count = Arc::new(AtomicUsize::new(0));
        let prober = Prober::new(
            Duration::from_millis(20),
            Duration::ZERO,
            counting(count.clone()),
        );
        sleep(Duration::from_millis(80)).await;
        assert_eq!(count.load(Ordering::SeqCst), 0);

        let (a, pushed_a) = mirrored();
        let (b, pushed_b) = mirrored();
        for (m, p) in [(&a, &pushed_a), (&b, &pushed_b)] {
            let p = p.clone();
            m.set_visible(true, &prober, |_| "{}".to_owned(), move |j| p.lock().unwrap().push(j));
        }
        assert_eq!(prober.leases(), 2);
        sleep(Duration::from_millis(160)).await;
        assert!(!pushed_a.lock().unwrap().is_empty() && !pushed_b.lock().unwrap().is_empty());
        let n = count.load(Ordering::SeqCst);
        // One prober, rounds every ~20ms: far from two sessions' worth.
        assert!((2..=9).contains(&n), "rounds: {n}");

        a.stop();
        assert_eq!(prober.leases(), 1);
        sleep(Duration::from_millis(60)).await;
        assert!(count.load(Ordering::SeqCst) > n);
        b.set_visible(false, &prober, |_| String::new(), |_| {});
        assert_eq!(prober.leases(), 0);
        sleep(Duration::from_millis(40)).await;
        let stopped = count.load(Ordering::SeqCst);
        sleep(Duration::from_millis(100)).await;
        assert_eq!(count.load(Ordering::SeqCst), stopped);
    }

    #[test]
    fn probing_outlives_the_runtime_of_the_session_that_started_it() {
        let count = Arc::new(AtomicUsize::new(0));
        let prober = Prober::new(
            Duration::from_millis(20),
            Duration::ZERO,
            counting(count.clone()),
        );
        let b = SessionMonitor::default();
        {
            let rt_a = current_thread();
            let a = SessionMonitor::default();
            rt_a.block_on(async {
                a.set_visible(true, &prober, |_| String::new(), |_| {});
            });
            let rt_b = current_thread();
            rt_b.block_on(async {
                b.set_visible(true, &prober, |_| String::new(), |_| {});
            });
            // The first session ends, and with it its runtime; the second keeps its lease on its
            // own runtime, which goes on.
            drop(a);
            drop(rt_a);
            std::mem::forget(rt_b);
        }
        assert_eq!(prober.leases(), 1);
        std::thread::sleep(Duration::from_millis(60));
        let n = count.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(150));
        assert!(count.load(Ordering::SeqCst) > n + 2);
        b.stop();
        assert_eq!(prober.leases(), 0);
    }

    #[test]
    fn a_lease_can_be_taken_from_a_thread_without_a_runtime() {
        let count = Arc::new(AtomicUsize::new(0));
        let prober = Prober::new(
            Duration::from_millis(20),
            Duration::ZERO,
            counting(count.clone()),
        );
        let lease = std::thread::spawn({
            let prober = prober.clone();
            move || prober.acquire()
        })
        .join()
        .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(count.load(Ordering::SeqCst) >= 2);
        drop(lease);
    }

    #[test]
    fn a_stale_run_writes_nothing_and_rounds_keep_their_distance() {
        let held: Arc<Mutex<Option<Sink>>> = Default::default();
        let starts: Arc<Mutex<Vec<Instant>>> = Default::default();
        let round: Round = {
            let (held, starts) = (held.clone(), starts.clone());
            Arc::new(move |sink| {
                *held.lock().unwrap() = Some(sink);
                starts.lock().unwrap().push(Instant::now());
                Box::pin(async {})
            })
        };
        let prober = Prober::new(Duration::from_secs(60), Duration::from_millis(300), round);
        let wait_for_sink = || {
            for _ in 0..200 {
                if let Some(s) = held.lock().unwrap().take() {
                    return s;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no round");
        };
        let probe = |ms| ProbeResult {
            state: ChannelState::Reachable,
            rtt_ms: Some(ms),
            detail: None,
            at: Instant::now(),
        };
        let lease = prober.acquire();
        let old = wait_for_sink();
        drop(lease);
        // Shown and hidden again at once: the new run's round waits out the gap, and what the
        // old run still has to write is dropped.
        let lease = prober.acquire();
        old.channel(ChannelId::RelayTcp, probe(1));
        assert!(prober.snapshot().channels.is_empty());
        let new = wait_for_sink();
        new.channel(ChannelId::RelayTcp, probe(2));
        assert_eq!(prober.snapshot().channels.len(), 1);
        let starts = starts.lock().unwrap().clone();
        assert!(starts[1].duration_since(starts[0]) >= Duration::from_millis(250));
        drop(lease);
        new.channel(ChannelId::RelayWss, probe(3));
        assert!(prober.snapshot().channels.is_empty());
    }

    #[tokio::test]
    async fn a_round_ends_in_one_push_and_showing_pushes_at_once() {
        let round: Round = Arc::new(|sink| {
            Box::pin(async move {
                for id in [ChannelId::RelayTcp, ChannelId::RelayWss, ChannelId::ApiHttps] {
                    sink.channel(
                        id,
                        ProbeResult {
                            state: ChannelState::Reachable,
                            rtt_ms: Some(1),
                            detail: None,
                            at: Instant::now(),
                        },
                    );
                }
            })
        });
        let prober = Prober::new(Duration::from_secs(60), Duration::ZERO, round);
        let (m, pushed) = mirrored();
        let p = pushed.clone();
        m.set_visible(
            true,
            &prober,
            |cache| format!("{}", cache.channels.len()),
            move |j| p.lock().unwrap().push(j),
        );
        timeout(Duration::from_secs(2), async {
            while pushed.lock().unwrap().last().map(String::as_str) != Some("3") {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        sleep(Duration::from_millis(50)).await;
        // The one at showing, and the one at the round's end; none for each of its three results.
        assert!(pushed.lock().unwrap().len() <= 2, "{:?}", pushed.lock().unwrap());
    }

    // The probes against loopback mocks

    /// A listener that records every byte it is sent until the other end closes.
    async fn silent_server() -> (u16, tokio::task::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut got = Vec::new();
            let _ = timeout(Duration::from_secs(3), conn.read_to_end(&mut got)).await;
            got
        });
        (port, task)
    }

    fn local(port: u16) -> Target {
        Target {
            entry: None,
            dial: format!("127.0.0.1:{port}"),
            host: "127.0.0.1".to_owned(),
            port,
        }
    }

    fn ws_local(port: u16) -> Target {
        Target {
            entry: None,
            dial: format!("ws://127.0.0.1:{port}/pfx/ws"),
            host: "127.0.0.1".to_owned(),
            port,
        }
    }

    #[tokio::test]
    async fn probing_the_id_server_and_the_relay_sends_nothing() {
        let (port, got) = silent_server().await;
        let r = probe_hbbs(&local(port), None).await;
        assert_eq!(r.state, ChannelState::Reachable);
        assert!(got.await.unwrap().is_empty());

        let (port, got) = silent_server().await;
        let r = probe_relay(&local(port)).await;
        assert_eq!(r.state, ChannelState::Reachable);
        assert!(got.await.unwrap().is_empty());
    }

    fn signed_key_exchange(sk: &sign::SecretKey) -> Vec<u8> {
        let mut msg = RendezvousMessage::new();
        msg.set_key_exchange(KeyExchange {
            keys: vec![sign::sign(b"server", sk).into()],
            ..Default::default()
        });
        msg.write_to_bytes().unwrap()
    }

    fn ws_frame(payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0x82];
        if payload.len() < 126 {
            frame.push(payload.len() as u8);
        } else {
            frame.push(126);
            frame.extend((payload.len() as u16).to_be_bytes());
        }
        frame.extend(payload);
        frame
    }

    #[tokio::test]
    async fn the_id_servers_key_exchange_is_read_and_verified_and_nothing_is_sent() {
        use hbb_common::tcp::FramedStream;
        let (pk, sk) = sign::gen_keypair();
        let key = crate::encode64(pk.0);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = tokio::spawn(async move {
            let (conn, addr) = listener.accept().await.unwrap();
            let mut stream = FramedStream::from(conn, addr);
            stream.send_raw(signed_key_exchange(&sk)).await.unwrap();
            // What the prober sends back, until it closes.
            timeout(Duration::from_secs(3), stream.next())
                .await
                .ok()
                .flatten()
                .is_none()
        });
        let r = probe_hbbs(&local(port), Some(&key)).await;
        assert_eq!(r.state, ChannelState::Reachable, "{:?}", r.detail);
        assert!(served.await.unwrap());

        // Signed by another key: not the ID server.
        let (other, _) = sign::gen_keypair();
        let (_, sk2) = sign::gen_keypair();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (conn, addr) = listener.accept().await.unwrap();
            let mut stream = FramedStream::from(conn, addr);
            stream.send_raw(signed_key_exchange(&sk2)).await.unwrap();
            sleep(Duration::from_millis(300)).await;
        });
        let r = probe_hbbs(&local(port), Some(&crate::encode64(other.0))).await;
        assert_eq!(r.state, ChannelState::Unreachable);
    }

    #[tokio::test]
    async fn an_id_server_that_accepts_and_never_sends_times_out_within_the_budget() {
        let (pk, _) = sign::gen_keypair();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (_conn, _) = listener.accept().await.unwrap();
            sleep(Duration::from_secs(10)).await;
        });
        let started = Instant::now();
        let r = probe_hbbs(&local(port), Some(&crate::encode64(pk.0))).await;
        assert_eq!(
            (r.state, r.detail.as_deref(), r.rtt_ms),
            (ChannelState::Unreachable, Some("timeout"), None)
        );
        assert!(started.elapsed() < NEAR_TIMEOUT + Duration::from_millis(700));
    }

    #[tokio::test]
    async fn an_id_server_that_does_not_answer_is_unreachable() {
        // A port nothing listens on.
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let r = probe_hbbs(&local(port), None).await;
        assert_eq!(r.state, ChannelState::Unreachable);
        assert!(r.detail.is_some());
    }

    /// The head of the request, answered with `reply`; then what follows is read until the other
    /// end closes.
    async fn http_server(reply: Vec<u8>, then_send: Vec<u8>) -> (u16, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = conn.read(&mut buf).await.unwrap();
            conn.write_all(&reply).await.unwrap();
            if !then_send.is_empty() {
                conn.write_all(&then_send).await.unwrap();
            }
            let _ = timeout(Duration::from_millis(500), conn.read(&mut buf)).await;
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        (port, task)
    }

    const SWITCHING: &[u8] = b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: x\r\n\r\n";

    #[tokio::test]
    async fn the_api_is_asked_for_its_login_options_and_never_the_login() {
        let (port, served) = http_server(
            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n[]".to_vec(),
            vec![],
        )
        .await;
        let api = ApiTarget {
            url: format!("http://127.0.0.1:{port}"),
            host: "127.0.0.1".to_owned(),
            port,
            public: false,
        };
        let r = probe_api(&api).await;
        assert_eq!(r.state, ChannelState::Reachable, "{:?}", r.detail);
        let head = served.await.unwrap();
        assert!(head.starts_with("GET /api/login-options "), "{head}");
        assert!(!head.contains("/api/login "));
    }

    #[tokio::test]
    async fn a_relay_over_websocket_is_handshaken_and_left() {
        let (port, served) = http_server(SWITCHING.to_vec(), vec![]).await;
        let r = probe_relay(&ws_local(port)).await;
        assert_eq!(r.state, ChannelState::Reachable, "{:?}", r.detail);
        let head = served.await.unwrap().to_ascii_lowercase();
        assert!(head.starts_with("get /pfx/ws "), "{head}");
        assert!(head.contains("upgrade: websocket") && head.contains("sec-websocket-key:"));
        // A server that answers anything but the switch is not a relay.
        let (port, _) = http_server(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n".to_vec(), vec![]).await;
        let r = probe_relay(&ws_local(port)).await;
        assert_eq!((r.state, r.detail.as_deref()), (ChannelState::Unreachable, Some("http_404")));
    }

    #[tokio::test]
    async fn an_id_server_over_websocket_has_its_key_exchange_read() {
        let (pk, sk) = sign::gen_keypair();
        let key = crate::encode64(pk.0);
        let (port, _served) =
            http_server(SWITCHING.to_vec(), ws_frame(&signed_key_exchange(&sk))).await;
        let r = probe_hbbs(&ws_local(port), Some(&key)).await;
        assert_eq!(r.state, ChannelState::Reachable, "{:?}", r.detail);
        let (other, _) = sign::gen_keypair();
        let (port, _served) =
            http_server(SWITCHING.to_vec(), ws_frame(&signed_key_exchange(&sk))).await;
        let r = probe_hbbs(&ws_local(port), Some(&crate::encode64(other.0))).await;
        assert_eq!(r.state, ChannelState::Unreachable);
    }

    #[tokio::test]
    async fn a_probe_makes_one_attempt_and_leaves_the_tls_choice_alone() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let seen = connections.clone();
        tokio::spawn(async move {
            loop {
                let Ok((conn, _)) = listener.accept().await else {
                    return;
                };
                seen.fetch_add(1, Ordering::SeqCst);
                drop(conn);
            }
        });
        let url = format!("https://127.0.0.1:{port}");
        assert!(get_cached_tls_type(&url).is_none());
        let accepted = get_cached_tls_accept_invalid_cert(&url);
        let api = ApiTarget {
            url: url.clone(),
            host: "127.0.0.1".to_owned(),
            port,
            public: false,
        };
        let r = probe_api(&api).await;
        assert_eq!(r.state, ChannelState::Unreachable);
        let wss = Target {
            dial: format!("wss://127.0.0.1:{port}/pfx/ws"),
            ..local(port)
        };
        let r = probe_relay(&wss).await;
        assert_eq!(r.state, ChannelState::Unreachable);
        assert!(!r.detail.unwrap().contains("pfx"));
        sleep(Duration::from_millis(100)).await;
        // One connection for each probe, not one for each way of trying TLS.
        assert_eq!(connections.load(Ordering::SeqCst), 2);
        assert!(get_cached_tls_type(&url).is_none());
        assert_eq!(get_cached_tls_accept_invalid_cert(&url), accepted);
    }

    #[tokio::test]
    async fn a_stun_server_is_asked_once_for_a_binding() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        let served = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let (n, from) = socket.recv_from(&mut buf).await.unwrap();
            let mut reply = vec![0x01, 0x01, 0x00, 0x0c, 0x21, 0x12, 0xa4, 0x42];
            reply.extend(&buf[8..20]);
            reply.extend([0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
            reply.extend((4000u16 ^ 0x2112).to_be_bytes());
            reply.extend([192 ^ 0x21, 0 ^ 0x12, 2 ^ 0xa4, 1 ^ 0x42]);
            socket.send_to(&reply, from).await.unwrap();
            n
        });
        let r = probe_stun(&[format!("127.0.0.1:{port}")]).await.unwrap();
        assert_eq!(r.state, ChannelState::Reachable, "{:?}", r.error);
        assert_eq!(r.family, Some("ipv4"));
        // A binding request: at least the 20-byte header.
        assert!(served.await.unwrap() >= 20);
        // A server that does not answer is unreachable, within the budget.
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = silent.local_addr().unwrap().port();
        let r = probe_stun(&[format!("127.0.0.1:{port}")]).await.unwrap();
        assert_eq!(r.state, ChannelState::Unreachable);
    }

    // Probes of one server never overlap

    #[test]
    fn probes_are_grouped_by_host_without_regard_to_case_and_ordered_within() {
        let t = |host: &str, port: u16, dial: &str| Target {
            entry: None,
            dial: dial.to_owned(),
            host: host.to_owned(),
            port,
        };
        let targets = Targets {
            rendezvous_tcp: Some(t("Example.COM", 21116, "Example.COM:21116")),
            rendezvous_wss: Some(t("example.com", 4443, "wss://example.com:4443/p")),
            relay_tcp: Some(t("EXAMPLE.com", 21117, "EXAMPLE.com:21117")),
            relay_wss: Some(t("other.example.org", 4443, "wss://other.example.org:4443/p")),
            api: Some(ApiTarget {
                url: "https://example.COM".to_owned(),
                host: "example.COM".to_owned(),
                port: 443,
                public: false,
            }),
            stun: vec!["stun.example.net:3478".to_owned()],
            ..Default::default()
        };
        let groups = plan(&targets, true);
        assert_eq!(groups.len(), 3);
        let main = groups.iter().find(|g| g.len() == 4).unwrap();
        let ranks: Vec<_> = main.iter().map(Job::rank).collect();
        assert_eq!(ranks, [0, 1, 2, 4]);
        assert!(plan(&targets, false).iter().all(|g| !g.iter().any(|j| matches!(j, Job::Stun(_)))));
    }

    #[tokio::test]
    async fn the_jobs_of_a_group_run_one_after_the_other_and_the_groups_together() {
        let in_group = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        let worst_in_group = Arc::new(AtomicUsize::new(0));
        let across = Arc::new(AtomicUsize::new(0));
        let worst_across = Arc::new(AtomicUsize::new(0));
        let run = {
            let (in_group, worst_in_group, across, worst_across) = (
                in_group.clone(),
                worst_in_group.clone(),
                across.clone(),
                worst_across.clone(),
            );
            move |job: usize| {
                let (in_group, worst_in_group, across, worst_across) = (
                    in_group.clone(),
                    worst_in_group.clone(),
                    across.clone(),
                    worst_across.clone(),
                );
                async move {
                    let g = usize::from(job > 3);
                    let n = in_group[g].fetch_add(1, Ordering::SeqCst) + 1;
                    worst_in_group.fetch_max(n, Ordering::SeqCst);
                    let m = across.fetch_add(1, Ordering::SeqCst) + 1;
                    worst_across.fetch_max(m, Ordering::SeqCst);
                    sleep(Duration::from_millis(20)).await;
                    across.fetch_sub(1, Ordering::SeqCst);
                    in_group[g].fetch_sub(1, Ordering::SeqCst);
                }
            }
        };
        run_groups(vec![vec![1, 2, 3], vec![4, 5]], run).await;
        assert_eq!(worst_in_group.load(Ordering::SeqCst), 1);
        assert_eq!(worst_across.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn real_probes_of_one_host_hold_one_connection_at_a_time() {
        let (pk, sk) = sign::gen_keypair();
        let key = crate::encode64(pk.0);
        let active = Arc::new(AtomicUsize::new(0));
        let worst = Arc::new(AtomicUsize::new(0));
        // Both servers hold a connection for a while: the ID server until it has sent its key
        // exchange, and the relay until its end closes.
        let serve = |listener: TcpListener, kex: Option<Vec<u8>>| {
            let (active, worst) = (active.clone(), worst.clone());
            tokio::spawn(async move {
                loop {
                    let Ok((conn, addr)) = listener.accept().await else {
                        return;
                    };
                    let n = active.fetch_add(1, Ordering::SeqCst) + 1;
                    worst.fetch_max(n, Ordering::SeqCst);
                    let (active, kex) = (active.clone(), kex.clone());
                    tokio::spawn(async move {
                        sleep(Duration::from_millis(120)).await;
                        if let Some(kex) = kex {
                            let mut framed = hbb_common::tcp::FramedStream::from(conn, addr);
                            let _ = framed.send_raw(kex).await;
                            let _ = timeout(Duration::from_millis(300), framed.next()).await;
                        } else {
                            let mut conn = conn;
                            let mut buf = [0u8; 16];
                            let _ = timeout(Duration::from_millis(300), conn.read(&mut buf)).await;
                        }
                        active.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            })
        };
        let hbbs = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (hbbs_port, relay_port) = (
            hbbs.local_addr().unwrap().port(),
            relay.local_addr().unwrap().port(),
        );
        serve(hbbs, Some(signed_key_exchange(&sk)));
        serve(relay, None);
        let targets = Targets {
            rendezvous_tcp: Some(local(hbbs_port)),
            relay_tcp: Some(local(relay_port)),
            ..Default::default()
        };
        let prober = Prober::new(Duration::from_secs(60), Duration::ZERO, counting(Default::default()));
        let _lease = prober.acquire();
        let generation = prober.state.lock().unwrap().generation;
        let sink = Sink {
            prober: prober.clone(),
            generation,
        };
        let (key, sink_ref) = (Some(key.as_str()), &sink);
        run_groups(plan(&targets, false), |job| run_job(job, key, sink_ref)).await;
        assert_eq!(worst.load(Ordering::SeqCst), 1);
        let cache = prober.snapshot();
        assert_eq!(cache.channels.len(), 2, "{cache:?}");
    }
}
