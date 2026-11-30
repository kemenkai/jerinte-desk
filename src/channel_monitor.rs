//! Fork: the quality monitor's channel table. Ten fixed channels, the ways this client talks to
//! the servers and to the peer, each with a state: the ones that are the servers' (ID server
//! over WSS, TCP and UDP, relay over TCP and WSS, the API, WebRTC's STUN) probed now and then
//! while a session shows the monitor, the ones that are the peer's (WebRTC, KCP, UDP punch, direct
//! TCP) as the session's own connection went.
//!
//! A probe never registers, never asks for a relay, never punches and never connects to the peer:
//! the ID server is connected to and its first message read, a relay is connected to and left,
//! the API is asked for its public login options, a STUN server for one binding. Addresses go out
//! as host and port, never with a URL's path, which may be a prefix the servers' proxy keeps
//! unlisted.
//!
//! Probing runs only while at least one session shows the monitor (a lease each), one probing for
//! all of them.

use crate::{
    client::{ConnPathInfo, LoginConfigHandler},
    service_status::{proxy_host_port, url_host_port, without_paths},
};
use hbb_common::{
    config::{use_ws, Config, ServerEntry, RELAY_PORT, RENDEZVOUS_PORT},
    futures::future::BoxFuture,
    log,
    protobuf::Message as _,
    rand::{self, Rng},
    rendezvous_proto::*,
    socket_client::{check_port, connect_tcp, connect_tcp_local},
    sodiumoxide::crypto::sign,
    tokio::{
        self,
        net::UdpSocket,
        sync::watch,
        task::JoinHandle,
        time::{sleep, timeout},
    },
    websocket::is_ws_endpoint,
    ResultType,
};
use serde::Serialize;
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

/// The option a session is told by that its monitor is shown or not (the Android app in the
/// background hides it). Not saved with the peer's options.
pub const VISIBLE_OPTION: &str = "quality-monitor-visible";
const TOGGLE_OPTION: &str = "show-quality-monitor";

const PROBE_PERIOD: Duration = Duration::from_secs(10);
const NEAR_TIMEOUT: Duration = Duration::from_millis(1_500);
const FAR_TIMEOUT: Duration = Duration::from_secs(3);
/// The STUN servers asked in a round, one binding each, until one answers.
const STUN_TRIES: usize = 2;
const MAX_DETAIL: usize = 160;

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
    pub local_addr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_addr: Option<String>,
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

/// The server channels' targets: the first entry of each kind, in order of the entries, or the
/// single servers when there are no entries.
pub fn resolve_targets(inputs: &Inputs) -> Targets {
    let mut t = Targets::default();
    let name = |e: &ServerEntry| (!e.name.trim().is_empty()).then(|| e.name.trim().to_owned());
    for e in &inputs.entries {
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
        if let Some((ws, target)) =
            relay.and_then(|r| target_of(entry.as_deref(), &r, RELAY_PORT))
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

    fn udp(&self) -> Option<&'static str> {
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

#[derive(Clone, Debug)]
pub struct DirectRace {
    pub peer: SocketAddr,
    pub tried: Tried,
    /// Why the race ended without a winner.
    pub failure: Option<String>,
    pub ms: u64,
}

/// What the session's connection recorded on its way, kept with its login handler.
#[derive(Clone, Default, Debug)]
pub struct SessionChannelRecord {
    /// The port the ID server saw the UDP NAT test from, 0 when it did not answer.
    pub udp_nat_port: u16,
    /// The ID server the session connected to, as dialed, and how long that took.
    pub rendezvous: Option<(String, u64)>,
    pub race: Option<DirectRace>,
    /// The monitor is hidden by the app, whatever the toggle says.
    pub paused: bool,
}

/// A new connection round: what the last one recorded is no longer so.
pub fn begin_session(lc: &RwLock<LoginConfigHandler>) {
    let record = lc.read().unwrap().channel_record.clone();
    let mut record = record.lock().unwrap();
    *record = SessionChannelRecord {
        paused: record.paused,
        ..Default::default()
    };
}

pub fn note_udp_nat(lc: &RwLock<LoginConfigHandler>, port: u16) {
    let record = lc.read().unwrap().channel_record.clone();
    record.lock().unwrap().udp_nat_port = port;
}

pub fn note_rendezvous(lc: &RwLock<LoginConfigHandler>, dial: &str, took: Duration) {
    let record = lc.read().unwrap().channel_record.clone();
    record.lock().unwrap().rendezvous = Some((dial.to_owned(), took.as_millis() as u64));
}

/// How a round of direct transports ended: the winner's name, or why none won.
pub fn note_direct_race(
    lc: &RwLock<LoginConfigHandler>,
    peer: SocketAddr,
    tried: Tried,
    outcome: Result<&str, String>,
    took: Duration,
) {
    let record = lc.read().unwrap().channel_record.clone();
    record.lock().unwrap().race = Some(DirectRace {
        peer,
        tried,
        failure: outcome.err().map(|e| clip(&without_paths(&e))),
        ms: took.as_millis() as u64,
    });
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
    let record = lc.read().unwrap().channel_record.clone();
    record.lock().unwrap().paused = value.trim().eq_ignore_ascii_case("N");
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
}

fn ago(at: Instant, now: Instant) -> u64 {
    now.saturating_duration_since(at).as_secs()
}

/// `(is WebSocket, host, port)` of an address as dialed, for telling whether two are one.
fn identity(dial: &str) -> Option<(bool, String, u16)> {
    let ws = is_ws_endpoint(dial);
    let hp = if ws {
        crate::common::ws_url_host_port(dial).ok()?
    } else {
        check_port(dial.trim(), RENDEZVOUS_PORT)
    };
    let (host, port) = split_host_port(&hp)?;
    Some((ws, host.to_ascii_lowercase(), port))
}

fn is_dial_of(dial: &str, target: &Target) -> bool {
    identity(dial)
        == identity(&target.dial).map(|(ws, host, port)| (ws, host.to_ascii_lowercase(), port))
}

/// A server channel: probed, or the one the session went through.
fn server_item(
    id: ChannelId,
    target: Option<&Target>,
    probe: Option<&ProbeResult>,
    used: Option<Option<u64>>,
    proxy: Option<&str>,
    now: Instant,
) -> ChannelItem {
    let Some(target) = target else {
        return ChannelItem::new(id, ChannelState::NotTried, "config").detail("not_configured");
    };
    let mut item = ChannelItem::new(id, ChannelState::Checking, "probe").at(target);
    item.proxy = proxy.map(str::to_owned);
    if let Some(p) = probe {
        item.state = p.state;
        item.detail = p.detail.clone();
        item.rtt_ms = p.rtt_ms;
        item.checked_ago_s = Some(ago(p.at, now));
    }
    if let Some(session_ms) = used {
        item.state = ChannelState::InUse;
        item.detail = None;
        item.source = "session";
        if item.rtt_ms.is_none() {
            item.rtt_ms = session_ms;
        }
    }
    item
}

fn blocked_item(id: ChannelId, reason: &'static str) -> ChannelItem {
    ChannelItem::new(id, ChannelState::Disabled, "config").detail(reason)
}

fn peer_item(id: ChannelId, view: &SessionView, tried: bool) -> ChannelItem {
    let mut item = ChannelItem::new(id, ChannelState::NotTried, "session").detail("not_used");
    let Some(race) = &view.record.race else {
        return item;
    };
    item.host = Some(race.peer.ip().to_string());
    item.port = Some(race.peer.port());
    if tried {
        if let Some(failure) = &race.failure {
            item.state = ChannelState::Unreachable;
            item.detail = Some(failure.clone());
            item.rtt_ms = Some(race.ms);
        }
    }
    item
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
    let transport = view.conn.as_ref().map_or("", |c| c.transport.as_str());
    let connect_ms = view.conn.as_ref().map_or(0, |c| c.connect_ms);
    let direct = view.conn.as_ref().map_or(false, |c| c.direct);
    let proxy = Config::get_socks().and_then(|s| proxy_host_port(&s.proxy));
    let probe = |id: ChannelId| probes.channels.get(&id);
    let used_rendezvous = |t: &Option<Target>| {
        let (dial, ms) = view.record.rendezvous.as_ref()?;
        is_dial_of(dial, t.as_ref()?).then_some(Some(*ms))
    };

    let mut channels = Vec::with_capacity(ChannelId::ALL.len());
    for id in ChannelId::ALL {
        let item = match id {
            ChannelId::RendezvousWss => server_item(
                id,
                targets.rendezvous_wss.as_ref(),
                probe(id),
                used_rendezvous(&targets.rendezvous_wss),
                proxy.as_deref(),
                now,
            ),
            ChannelId::RendezvousTcp => server_item(
                id,
                targets.rendezvous_tcp.as_ref(),
                probe(id),
                used_rendezvous(&targets.rendezvous_tcp),
                proxy.as_deref(),
                now,
            ),
            // Our ID server does not answer a UDP probe, so none is made: what the session's own
            // NAT test found, when it was made.
            ChannelId::RendezvousUdp => match (&targets.rendezvous_udp, g.udp()) {
                (None, _) => server_item(id, None, None, None, None, now),
                (Some(t), Some(reason)) => blocked_item(id, reason).at(t),
                (Some(t), None) if view.record.udp_nat_port > 0 => {
                    ChannelItem::new(id, ChannelState::Reachable, "session").at(t)
                }
                (Some(t), None) => ChannelItem::new(id, ChannelState::NotTried, "config")
                    .at(t)
                    .detail("udp_probe_unsupported"),
            },
            ChannelId::RelayTcp => server_item(
                id,
                targets.relay_tcp.as_ref(),
                probe(id),
                (transport == "Relay").then_some(None),
                proxy.as_deref(),
                now,
            ),
            ChannelId::RelayWss => server_item(
                id,
                targets.relay_wss.as_ref(),
                probe(id),
                (transport == "WebSocket").then_some(None),
                proxy.as_deref(),
                now,
            ),
            ChannelId::ApiHttps => match &targets.api {
                None => server_item(id, None, None, None, None, now),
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
                    server_item(id, Some(&t), probe(id), None, proxy.as_deref(), now)
                }
            },
            ChannelId::Webrtc => webrtc_item(targets, probes, view, transport, direct, now),
            ChannelId::Kcp => {
                if let Some(reason) = g.udp() {
                    blocked_item(id, reason)
                } else if matches!(transport, "UDP" | "IPv6") {
                    ChannelItem::new(id, ChannelState::InUse, "session")
                } else {
                    ChannelItem::new(id, ChannelState::NotTried, "session")
                        .detail("udp_punch_not_used")
                }
            }
            ChannelId::UdpPunch => {
                let tried = view.record.race.as_ref().map_or(false, |r| r.tried.udp || r.tried.ipv6);
                let mut item = peer_item(id, view, tried);
                if matches!(transport, "UDP" | "IPv6") {
                    item.state = ChannelState::InUse;
                    item.detail = None;
                    item.rtt_ms = Some(connect_ms);
                } else if let Some(reason) = g.udp() {
                    item.state = ChannelState::Disabled;
                    item.detail = Some(reason.to_owned());
                    item.rtt_ms = None;
                }
                item
            }
            ChannelId::DirectTcp => {
                let tried = view.record.race.as_ref().map_or(false, |r| r.tried.tcp);
                let mut item = peer_item(id, view, tried);
                if transport == "TCP" {
                    item.state = ChannelState::InUse;
                    item.detail = None;
                    item.rtt_ms = Some(connect_ms);
                } else if let Some(reason) = g.tcp() {
                    item.state = ChannelState::Disabled;
                    item.detail = Some(reason.to_owned());
                    item.rtt_ms = None;
                }
                item
            }
        };
        channels.push(item);
    }
    ChannelSnapshot {
        active_transport: transport.to_owned(),
        direct,
        connect_ms,
        probe_interval_s: PROBE_PERIOD.as_secs(),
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
    let id = ChannelId::Webrtc;
    let g = &view.gates;
    let in_use = transport.starts_with("WebRTC");
    let mut item = ChannelItem::new(id, ChannelState::NotTried, "session").detail("not_used");
    let mut ice = IceInfo {
        state: ChannelState::NotTried,
        local_addr: None,
        remote_addr: None,
        relayed: None,
    };
    if in_use {
        item.state = ChannelState::InUse;
        item.detail = None;
        item.rtt_ms = view.conn.as_ref().map(|c| c.connect_ms);
        ice.state = ChannelState::InUse;
        ice.relayed = Some(!direct);
    } else if let Some(reason) = g.webrtc() {
        item.state = ChannelState::Disabled;
        item.detail = Some(reason.to_owned());
        item.source = "config";
        ice.state = ChannelState::Disabled;
    } else if let Some(race) = view.record.race.as_ref().filter(|r| r.tried.webrtc) {
        if let Some(failure) = &race.failure {
            item.state = ChannelState::Unreachable;
            item.detail = Some(failure.clone());
            ice.state = ChannelState::Unreachable;
        }
    }
    let hint = targets.stun.first().cloned().unwrap_or_default();
    item.stun = Some(match (&probes.stun, g.webrtc()) {
        (_, Some(_)) => StunInfo {
            server: hint,
            state: ChannelState::Disabled,
            rtt_ms: None,
            mapped_family: None,
            error: None,
            checked_ago_s: None,
        },
        (None, None) => StunInfo {
            server: hint,
            state: ChannelState::Checking,
            rtt_ms: None,
            mapped_family: None,
            error: None,
            checked_ago_s: None,
        },
        (Some(s), None) => StunInfo {
            server: s.server.clone(),
            state: s.state,
            rtt_ms: s.rtt_ms,
            mapped_family: s.family,
            error: s.error.clone(),
            checked_ago_s: Some(ago(s.at, now)),
        },
    });
    item.ice = Some(ice);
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

fn found(res: Result<ResultType<()>, tokio::time::error::Elapsed>, started: Instant) -> ProbeResult {
    let took = started.elapsed().as_millis() as u64;
    let (state, detail) = match res {
        Ok(Ok(())) => (ChannelState::Reachable, None),
        Ok(Err(e)) => (
            ChannelState::Unreachable,
            Some(clip(&without_paths(&e.to_string()))),
        ),
        Err(_) => (ChannelState::Unreachable, Some("timeout".to_owned())),
    };
    ProbeResult {
        state,
        rtt_ms: Some(took),
        detail,
        at: Instant::now(),
    }
}

/// The ID server answers as itself: connected to, and with a key configured its first message is
/// its key exchange signed with that key, which a TUN proxy answering every connection on its
/// own cannot produce. Nothing is sent.
async fn hbbs_answer(target: &Target, key: Option<&str>, budget: Duration) -> ResultType<()> {
    let ms = budget.as_millis() as u64;
    let mut stream = if is_ws_endpoint(&target.dial) {
        connect_tcp(target.dial.as_str(), ms).await?
    } else {
        // Not `connect_tcp`, which under a WebSocket setting would make a WebSocket URL of this.
        connect_tcp_local(target.dial.as_str(), None, ms).await?
    };
    let Some(key) = key else {
        return Ok(());
    };
    let bytes = match stream.next().await {
        Some(Ok(bytes)) => bytes,
        Some(Err(err)) => return Err(err.into()),
        None => hbb_common::bail!("closed"),
    };
    let Some(rendezvous_message::Union::KeyExchange(ex)) =
        RendezvousMessage::parse_from_bytes(&bytes)?.union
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

pub async fn probe_hbbs(target: &Target, key: Option<&str>) -> ProbeResult {
    let budget = budget_for(&target.host);
    let started = Instant::now();
    found(timeout(budget, hbbs_answer(target, key, budget)).await, started)
}

/// A relay: connected to over TCP, or its WebSocket handshake made, and left. Nothing is sent,
/// above all no relay request, which the relay would wait on for half a minute.
pub async fn probe_relay(target: &Target) -> ProbeResult {
    let budget = budget_for(&target.host);
    let ms = budget.as_millis() as u64;
    let started = Instant::now();
    let connect = async {
        if is_ws_endpoint(&target.dial) {
            connect_tcp(target.dial.as_str(), ms).await.map(drop)
        } else {
            let addr = check_port(&target.dial, RELAY_PORT);
            connect_tcp_local(addr.as_str(), None, ms).await.map(drop)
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
        let client = crate::hbbs_http::create_http_client_async_with_url(&url).await;
        let status = client.get(&url).timeout(budget).send().await?.status();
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
        let (state, error, family) = match asked {
            Ok(Ok(addr)) => (
                ChannelState::Reachable,
                None,
                Some(if addr.is_ipv6() { "ipv6" } else { "ipv4" }),
            ),
            Ok(Err(e)) => (
                ChannelState::Unreachable,
                Some(clip(&without_paths(&e.to_string()))),
                None,
            ),
            Err(_) => (ChannelState::Unreachable, Some("timeout".to_owned()), None),
        };
        let result = StunResult {
            server: server.clone(),
            state,
            rtt_ms: Some(took),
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

/// Where a round writes what it finds.
#[derive(Clone)]
pub struct Sink(Arc<Prober>);

impl Sink {
    pub fn channel(&self, id: ChannelId, result: ProbeResult) {
        self.0.state.lock().unwrap().cache.channels.insert(id, result);
        self.0.changed();
    }

    pub fn stun(&self, result: StunResult) {
        self.0.state.lock().unwrap().cache.stun = Some(result);
        self.0.changed();
    }
}

type Round = Arc<dyn Fn(Sink) -> BoxFuture<'static, ()> + Send + Sync>;

struct ProberState {
    leases: usize,
    task: Option<JoinHandle<()>>,
    cache: ProbeCache,
}

/// The probing, one for the process: rounds every `period` (a fifth either way) while a lease is
/// held, from the first lease to the last.
pub struct Prober {
    period: Duration,
    round: Round,
    state: Mutex<ProberState>,
    tx: watch::Sender<u64>,
}

impl Prober {
    pub fn new(period: Duration, round: Round) -> Arc<Self> {
        Arc::new(Self {
            period,
            round,
            state: Mutex::new(ProberState {
                leases: 0,
                task: None,
                cache: Default::default(),
            }),
            tx: watch::channel(0).0,
        })
    }

    fn changed(&self) {
        self.tx.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Needs a runtime, for the first lease.
    pub fn acquire(self: &Arc<Self>) -> Lease {
        let mut state = self.state.lock().unwrap();
        state.leases += 1;
        if state.leases == 1 {
            let prober = self.clone();
            state.task = Some(tokio::spawn(async move {
                loop {
                    (prober.round)(Sink(prober.clone())).await;
                    let jitter = rand::thread_rng().gen_range(0.8..1.2);
                    sleep(prober.period.mul_f64(jitter)).await;
                }
            }));
        }
        Lease(self.clone())
    }

    pub fn snapshot(&self) -> ProbeCache {
        self.state.lock().unwrap().cache.clone()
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
            if let Some(task) = state.task.take() {
                task.abort();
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
/// each time the probes find something.
#[derive(Default)]
pub struct SessionMonitor {
    active: Mutex<Option<Active>>,
}

impl SessionMonitor {
    /// Shows or hides. Showing pushes at once, hiding and a session's end stop it all.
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
    let relay = Config::get_server_entry()
        .map(|e| e.relay)
        .unwrap_or_else(|| Config::get_option("relay-server"));
    let ws = use_ws();
    Inputs {
        entries: Config::get_server_entries(),
        ws_rendezvous: ws
            .then(|| hbb_common::websocket::check_ws(&rendezvous))
            .filter(|w| is_ws_endpoint(w)),
        ws_relay: (ws && !relay.is_empty())
            .then(|| hbb_common::websocket::check_ws(&check_port(&relay, RELAY_PORT)))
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
    let webrtc = crate::get_webrtc_enabled();
    Gates {
        udp_punch: udp,
        tcp_punch: crate::get_tcp_punch_enabled() || !(udp || crate::get_ipv6_punch_enabled() || webrtc),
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

/// A round against the real servers. The ID server's two entries one after the other, so one
/// client holds one of its connections at a time; the rest together.
async fn real_round(sink: Sink) {
    let targets = resolve_targets(&current_inputs());
    let gates = current_gates(false);
    let key = {
        let key = crate::get_key(true).await;
        (key != hbb_common::config::RS_PUB_KEY || !Config::get_option("key").is_empty())
            .then_some(key)
    };
    let hbbs = async {
        for (id, target) in [
            (ChannelId::RendezvousWss, &targets.rendezvous_wss),
            (ChannelId::RendezvousTcp, &targets.rendezvous_tcp),
        ] {
            if let Some(target) = target {
                sink.channel(id, probe_hbbs(target, key.as_deref()).await);
            }
        }
    };
    let relay_tcp = async {
        if let Some(target) = &targets.relay_tcp {
            sink.channel(ChannelId::RelayTcp, probe_relay(target).await);
        }
    };
    let relay_wss = async {
        if let Some(target) = &targets.relay_wss {
            sink.channel(ChannelId::RelayWss, probe_relay(target).await);
        }
    };
    let api = async {
        if let Some(api) = targets.api.as_ref().filter(|a| !a.public) {
            sink.channel(ChannelId::ApiHttps, probe_api(api).await);
        }
    };
    let stun = async {
        if gates.webrtc().is_none() {
            if let Some(result) = probe_stun(&targets.stun).await {
                sink.stun(result);
            }
        }
    };
    tokio::join!(hbbs, relay_tcp, relay_wss, api, stun);
    log::trace!("channel monitor: round done");
}

lazy_static::lazy_static! {
    static ref PROBER: Arc<Prober> =
        Prober::new(PROBE_PERIOD, Arc::new(|sink| Box::pin(real_round(sink))));
}

/// Shows or hides the session's monitor: a lease on the probing, and `push` called with the
/// snapshot's JSON now and whenever the probes find something.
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
        io::AsyncReadExt,
        net::TcpListener,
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

    #[test]
    fn entries_lan_and_wan_fill_their_channels() {
        let targets = resolve_targets(&Inputs {
            entries: vec![
                entry("lan", "10.0.0.2", "10.0.0.2:21117"),
                entry("wan", "wss://example.com:8443/secret/id", "wss://example.com:8443/secret/relay"),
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
            (Some("wan"), "example.com", 8443)
        );
        assert_eq!(targets.relay_tcp.unwrap().port, 21117);
        assert_eq!(targets.relay_wss.unwrap().host, "example.com");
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
            stun_servers("turn:t.example.com:3478, stun:s.example.com:19302,stun:bare.example.com", &defaults),
            vec!["s.example.com:19302", "bare.example.com:3478"]
        );
    }

    #[test]
    fn ten_channels_in_a_fixed_order_and_none_missing() {
        let s = build_snapshot(
            &Targets::default(),
            &ProbeCache::default(),
            &SessionView::default(),
            Instant::now(),
        );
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
    }

    #[test]
    fn errors_lose_their_paths() {
        let found = found(
            Ok(Err(hbb_common::anyhow::anyhow!(
                "connect to wss://example.com:8443/abcd/efgh failed"
            ))),
            Instant::now(),
        );
        let detail = found.detail.unwrap();
        assert!(detail.contains("wss://example.com:8443"));
        assert!(!detail.contains("abcd") && !detail.contains("efgh"));
        let lc = RwLock::new(LoginConfigHandler::default());
        note_direct_race(
            &lc,
            "127.0.0.1:1".parse().unwrap(),
            Tried { tcp: true, ..Default::default() },
            Err("failed https://example.com/secret/path".to_owned()),
            Duration::from_millis(5),
        );
        let failure = lc.read().unwrap().channel_record.lock().unwrap().race.clone().unwrap().failure.unwrap();
        assert!(failure.contains("https://example.com:443") && !failure.contains("secret"));
    }

    #[test]
    fn session_states() {
        let targets = resolve_targets(&Inputs {
            entries: vec![entry("lan", "10.0.0.2", "10.0.0.2")],
            ..Default::default()
        });
        let now = Instant::now();
        let probes = ProbeCache::default();

        // Won over WebRTC, not relayed: in use, with ICE and its STUN still being looked at.
        let s = build_snapshot(&targets, &probes, &view("WebRTC", true), now);
        let w = item(&s, ChannelId::Webrtc);
        assert_eq!(w.state, ChannelState::InUse);
        assert_eq!(w.ice.as_ref().unwrap().relayed, Some(false));
        assert_eq!(w.stun.as_ref().unwrap().state, ChannelState::Checking);
        assert_eq!(item(&s, ChannelId::UdpPunch).state, ChannelState::NotTried);

        // Won over the relay, the direct ones failed: failed, with the reason.
        let mut v = view("Relay", false);
        v.record.race = Some(DirectRace {
            peer: "192.0.2.7:21118".parse().unwrap(),
            tried: Tried { tcp: true, udp: true, ..Default::default() },
            failure: Some("timed out".to_owned()),
            ms: 900,
        });
        let s = build_snapshot(&targets, &probes, &v, now);
        assert_eq!(item(&s, ChannelId::RelayTcp).state, ChannelState::InUse);
        let d = item(&s, ChannelId::DirectTcp);
        assert_eq!(
            (d.state, d.detail.as_deref(), d.port),
            (ChannelState::Unreachable, Some("timed out"), Some(21118))
        );
        assert_eq!(item(&s, ChannelId::UdpPunch).state, ChannelState::Unreachable);
        assert_eq!(item(&s, ChannelId::Kcp).state, ChannelState::NotTried);
        assert_eq!(item(&s, ChannelId::Webrtc).state, ChannelState::NotTried);

        // Won over UDP: the punch and KCP in use.
        let s = build_snapshot(&targets, &probes, &view("UDP", true), now);
        assert_eq!(item(&s, ChannelId::UdpPunch).state, ChannelState::InUse);
        assert_eq!(item(&s, ChannelId::Kcp).state, ChannelState::InUse);

        // Switches off: disabled, whatever was or was not tried.
        let mut v = view("Relay", false);
        v.gates = Gates::default();
        let s = build_snapshot(&targets, &probes, &v, now);
        assert_eq!(item(&s, ChannelId::UdpPunch).state, ChannelState::Disabled);
        assert_eq!(item(&s, ChannelId::UdpPunch).detail.as_deref(), Some("disabled_by_option"));
        assert_eq!(item(&s, ChannelId::DirectTcp).detail.as_deref(), Some("disabled_by_option"));
        assert_eq!(item(&s, ChannelId::Webrtc).detail.as_deref(), Some("disabled_by_option"));
        assert_eq!(item(&s, ChannelId::Webrtc).stun.as_ref().unwrap().state, ChannelState::Disabled);
        v.gates.policy_relay = true;
        let s = build_snapshot(&targets, &probes, &v, now);
        assert_eq!(item(&s, ChannelId::UdpPunch).detail.as_deref(), Some("force_relay"));
        assert_eq!(item(&s, ChannelId::DirectTcp).detail.as_deref(), Some("force_relay"));
    }

    #[test]
    fn rendezvous_udp_has_no_probe_only_the_sessions_test() {
        let targets = resolve_targets(&Inputs {
            rendezvous: "10.0.0.2".to_owned(),
            ..Default::default()
        });
        let now = Instant::now();
        let s = build_snapshot(&targets, &ProbeCache::default(), &view("Relay", false), now);
        let u = item(&s, ChannelId::RendezvousUdp);
        assert_eq!(
            (u.state, u.detail.as_deref()),
            (ChannelState::NotTried, Some("udp_probe_unsupported"))
        );
        let mut v = view("Relay", false);
        v.record.udp_nat_port = 5000;
        let s = build_snapshot(&targets, &ProbeCache::default(), &v, now);
        assert_eq!(item(&s, ChannelId::RendezvousUdp).state, ChannelState::Reachable);
        assert_eq!(item(&s, ChannelId::RendezvousUdp).source, "session");
    }

    #[test]
    fn probes_and_the_session_fill_the_server_rows() {
        let targets = resolve_targets(&Inputs {
            entries: vec![entry("lan", "10.0.0.2", "10.0.0.2")],
            ..Default::default()
        });
        let now = Instant::now();
        let mut probes = ProbeCache::default();
        probes.channels.insert(
            ChannelId::RelayTcp,
            ProbeResult {
                state: ChannelState::Unreachable,
                rtt_ms: Some(1500),
                detail: Some("timeout".to_owned()),
                at: now,
            },
        );
        let s = build_snapshot(&targets, &probes, &view("TCP", true), now);
        let r = item(&s, ChannelId::RelayTcp);
        assert_eq!((r.state, r.detail.as_deref(), r.checked_ago_s), (ChannelState::Unreachable, Some("timeout"), Some(0)));
        assert_eq!(item(&s, ChannelId::RendezvousTcp).state, ChannelState::Checking);
        assert_eq!(item(&s, ChannelId::DirectTcp).state, ChannelState::InUse);
        // Went through the ID server at that address: in use.
        let mut v = view("Relay", false);
        v.record.rendezvous = Some(("10.0.0.2:21116".to_owned(), 7));
        let s = build_snapshot(&targets, &probes, &v, now);
        let t = item(&s, ChannelId::RendezvousTcp);
        assert_eq!((t.state, t.rtt_ms, t.source), (ChannelState::InUse, Some(7), "session"));
    }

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

    #[tokio::test]
    async fn no_probes_without_a_lease_one_for_two_sessions_and_stop_with_the_last() {
        let count = Arc::new(AtomicUsize::new(0));
        let prober = Prober::new(Duration::from_millis(20), counting(count.clone()));
        sleep(Duration::from_millis(80)).await;
        assert_eq!(count.load(Ordering::SeqCst), 0);

        let (a, pushed_a) = mirrored();
        let (b, pushed_b) = mirrored();
        for (m, p) in [(&a, &pushed_a), (&b, &pushed_b)] {
            let p = p.clone();
            m.set_visible(true, &prober, |_| "{}".to_owned(), move |j| p.lock().unwrap().push(j));
        }
        assert_eq!(prober.leases(), 2);
        // Pushed at once on showing.
        sleep(Duration::from_millis(10)).await;
        assert_eq!(pushed_a.lock().unwrap().len(), 1);
        sleep(Duration::from_millis(150)).await;
        let n = count.load(Ordering::SeqCst);
        // One prober, rounds every ~20ms: far from two sessions' worth.
        assert!((2..=9).contains(&n), "rounds: {n}");

        a.stop();
        assert_eq!(prober.leases(), 1);
        sleep(Duration::from_millis(60)).await;
        let before = count.load(Ordering::SeqCst);
        assert!(before > n);
        b.set_visible(false, &prober, |_| String::new(), |_| {});
        assert_eq!(prober.leases(), 0);
        sleep(Duration::from_millis(30)).await;
        let stopped = count.load(Ordering::SeqCst);
        sleep(Duration::from_millis(100)).await;
        assert_eq!(count.load(Ordering::SeqCst), stopped);
    }

    #[tokio::test]
    async fn a_round_that_finds_something_pushes() {
        let round: Round = Arc::new(|sink| {
            Box::pin(async move {
                sink.channel(
                    ChannelId::RelayTcp,
                    ProbeResult { state: ChannelState::Reachable, rtt_ms: Some(1), detail: None, at: Instant::now() },
                );
            })
        });
        let prober = Prober::new(Duration::from_secs(60), round);
        let (m, pushed) = mirrored();
        let p = pushed.clone();
        m.set_visible(
            true,
            &prober,
            |cache| format!("{}", cache.channels.len()),
            move |j| p.lock().unwrap().push(j),
        );
        timeout(Duration::from_secs(2), async {
            while pushed.lock().unwrap().last().map(String::as_str) != Some("1") {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(!pushed.lock().unwrap().is_empty());
    }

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

    #[tokio::test]
    async fn the_id_servers_key_exchange_is_read_and_verified_and_nothing_is_sent() {
        use hbb_common::{protobuf::Message as _, tcp::FramedStream};
        let (pk, sk) = sign::gen_keypair();
        let key = crate::encode64(pk.0);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = tokio::spawn(async move {
            let (conn, addr) = listener.accept().await.unwrap();
            let mut stream = FramedStream::from(conn, addr);
            let mut msg = RendezvousMessage::new();
            msg.set_key_exchange(KeyExchange {
                keys: vec![sign::sign(b"server", &sk).into()],
                ..Default::default()
            });
            stream.send_raw(msg.write_to_bytes().unwrap()).await.unwrap();
            // What the prober sends back, until it closes.
            timeout(Duration::from_secs(3), stream.next()).await.ok().flatten().is_none()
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
            let mut msg = RendezvousMessage::new();
            msg.set_key_exchange(KeyExchange {
                keys: vec![sign::sign(b"server", &sk2).into()],
                ..Default::default()
            });
            stream.send_raw(msg.write_to_bytes().unwrap()).await.unwrap();
            sleep(Duration::from_millis(300)).await;
        });
        let r = probe_hbbs(&local(port), Some(&crate::encode64(other.0))).await;
        assert_eq!(r.state, ChannelState::Unreachable);
    }

    #[tokio::test]
    async fn the_api_is_asked_for_its_login_options_and_never_the_login() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = tokio::spawn(async move {
            use hbb_common::tokio::io::AsyncWriteExt;
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = conn.read(&mut buf).await.unwrap();
            conn.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n[]")
                .await
                .unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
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
}
