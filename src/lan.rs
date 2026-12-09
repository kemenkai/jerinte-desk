#[cfg(not(target_os = "ios"))]
use hbb_common::whoami;
use hbb_common::{
    allow_err,
    anyhow::bail,
    config::Config,
    config::{self, RENDEZVOUS_PORT},
    log,
    protobuf::Message as _,
    rendezvous_proto::*,
    tokio::{
        self,
        sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
    },
    ResultType,
};

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket},
    sync::Mutex,
    time::{Duration, Instant},
};

type Message = RendezvousMessage;

/// Which ID server this client is on, as discovery messages carry it (`misc`); see
/// `LanPeers::server_mark`. The stored list is kept per server there too.
fn server_mark() -> String {
    config::LanPeers::server_mark()
}

/// Whether a discovery message marked `theirs` is from a client on the server marked `ours`.
fn same_server(ours: &str, theirs: &str) -> bool {
    ours.is_empty() || ours == theirs
}

/// What to make of a discovery answer marked `theirs`.
#[derive(Debug, PartialEq)]
enum Answer {
    /// On our server, or discovery is everyone's.
    Ours,
    /// Says nothing: an older build that sends no mark. Listed only if our server knows it.
    Unmarked,
    /// Marked for another server.
    Other,
}

fn judge_answer(ours: &str, theirs: &str) -> Answer {
    if same_server(ours, theirs) {
        Answer::Ours
    } else if theirs.is_empty() {
        Answer::Unmarked
    } else {
        Answer::Other
    }
}

/// The unmarked answers our server reports online. Without its report, none: an answer from
/// an unmarked client proves nothing by itself.
fn confirmed(
    candidates: Vec<config::DiscoveryPeer>,
    online: Option<&HashSet<String>>,
) -> Vec<config::DiscoveryPeer> {
    match online {
        Some(online) => candidates
            .into_iter()
            .filter(|p| online.contains(&p.id))
            .collect(),
        None => Vec::new(),
    }
}

/// How often a discovery run sends its probe, and the gap between: one broadcast is easily lost.
const QUERY_ROUNDS: u32 = 3;
const QUERY_GAP: std::time::Duration = std::time::Duration::from_millis(300);
/// Longest wait for our server's word on unmarked candidates.
const CONFIRM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// At most this often does a client ask the API for the devices behind the same public exit;
/// between asks the last answer is reused.
const EXIT_PEERS_INTERVAL: Duration = Duration::from_secs(30);
/// Longest wait for the API's answer.
const EXIT_PEERS_TIMEOUT: Duration = Duration::from_secs(5);
/// The API lists at most this many; anything beyond is ignored.
const EXIT_PEERS_MAX: usize = 64;

/// The last answer of the API's same-exit list, and when it was asked for.
#[derive(Default)]
struct ExitPeersCache {
    url: String,
    asked_at: Option<Instant>,
    peers: Vec<config::DiscoveryPeer>,
}

impl ExitPeersCache {
    /// The cached list if `url` was asked less than `EXIT_PEERS_INTERVAL` before `now`.
    /// A failed ask is cached as an empty list: the API is not retried before the interval is up.
    fn fresh(&self, url: &str, now: Instant) -> Option<Vec<config::DiscoveryPeer>> {
        let asked_at = self.asked_at?;
        (self.url == url && now.saturating_duration_since(asked_at) < EXIT_PEERS_INTERVAL)
            .then(|| self.peers.clone())
    }

    fn remember(&mut self, url: &str, now: Instant, peers: Vec<config::DiscoveryPeer>) {
        self.url = url.to_owned();
        self.asked_at = Some(now);
        self.peers = peers;
    }
}

static EXIT_PEERS: Mutex<Option<ExitPeersCache>> = Mutex::new(None);

/// The devices of our server that share this client's public exit and are online now. Empty
/// when the API is not configured, cannot be reached, or answers anything but a list.
async fn exit_peers(own_id: String) -> Vec<config::DiscoveryPeer> {
    let url = crate::hbbs_http::sync::heartbeat_url().replace("/api/heartbeat", "/api/lan-peers");
    if url.is_empty() || own_id.is_empty() {
        return Vec::new();
    }
    let now = Instant::now();
    if let Some(peers) = EXIT_PEERS
        .lock()
        .unwrap()
        .get_or_insert_with(Default::default)
        .fresh(&url, now)
    {
        return peers;
    }
    let body = serde_json::json!({
        "id": own_id,
        "uuid": crate::encode64(hbb_common::get_uuid()),
    })
    .to_string();
    let request = crate::post_request_with_status(url.clone(), body, "");
    let peers = match tokio::time::timeout(EXIT_PEERS_TIMEOUT, request).await {
        Ok(Ok((200, text))) => parse_exit_peers(&text, &own_id),
        Ok(Ok((status, _))) => {
            log::info!("lan discovery: same-exit list answered {status}");
            Vec::new()
        }
        Ok(Err(err)) => {
            log::info!("lan discovery: same-exit list failed: {err}");
            Vec::new()
        }
        Err(_) => {
            log::info!("lan discovery: same-exit list timed out");
            Vec::new()
        }
    };
    EXIT_PEERS
        .lock()
        .unwrap()
        .get_or_insert_with(Default::default)
        .remember(&url, Instant::now(), peers.clone());
    peers
}

/// Reads the API's `{"peers": [...]}` leniently: a body that is no such object gives none, an
/// entry without a usable id is skipped, and a field that is missing or no string is empty.
/// Entries are online by the API's word and have no addresses.
fn parse_exit_peers(body: &str, own_id: &str) -> Vec<config::DiscoveryPeer> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let Some(list) = value.get("peers").and_then(|p| p.as_array()) else {
        return Vec::new();
    };
    let text = |item: &serde_json::Value, key: &str| {
        item.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let mut seen = HashSet::new();
    let mut peers = Vec::new();
    for item in list {
        let id = text(item, "id");
        if id == own_id
            || !crate::common::is_valid_untrusted_peer_id(&id)
            || !seen.insert(id.clone())
        {
            continue;
        }
        peers.push(config::DiscoveryPeer {
            hostname: text(item, "hostname"),
            username: text(item, "username"),
            platform: text(item, "platform"),
            online: true,
            ip_mac: HashMap::new(),
            id,
        });
        if peers.len() >= EXIT_PEERS_MAX {
            break;
        }
    }
    peers
}

/// Adds the same-exit devices to `peers`. One the run already heard on the LAN stays as it is:
/// that entry has addresses for wake-on-LAN. One only remembered from an earlier run is marked
/// online again, keeping its addresses; any other goes in at the head. Run after the LAN
/// answers, so `response_set` holds every id they gave.
fn merge_exit_peers(
    peers: &mut Vec<config::DiscoveryPeer>,
    response_set: &mut HashSet<String>,
    exit: Vec<config::DiscoveryPeer>,
) {
    for peer in exit {
        if !response_set.insert(peer.id.clone()) {
            continue;
        }
        let mut found = false;
        for stored in peers.iter_mut().filter(|p| p.id == peer.id) {
            found = true;
            stored.online = true;
            for (own, theirs) in [
                (&mut stored.hostname, &peer.hostname),
                (&mut stored.username, &peer.username),
                (&mut stored.platform, &peer.platform),
            ] {
                if !theirs.is_empty() {
                    *own = theirs.clone();
                }
            }
        }
        if !found {
            peers.insert(0, peer);
        }
    }
}

/// This client's own ID; see `prepare_query` for why it differs by platform.
fn own_id() -> String {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return crate::ui_interface::get_id();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return Config::get_id();
}

static DISCOVERING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct DiscoveringGuard;

impl DiscoveringGuard {
    fn enter() -> Option<Self> {
        (!DISCOVERING.swap(true, std::sync::atomic::Ordering::SeqCst)).then_some(Self)
    }
}

impl Drop for DiscoveringGuard {
    fn drop(&mut self) {
        DISCOVERING.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(not(target_os = "ios"))]
pub(super) fn start_listening() -> ResultType<()> {
    let addr = SocketAddr::from(([0, 0, 0, 0], get_broadcast_port()));
    let socket = std::net::UdpSocket::bind(addr)?;
    socket.set_read_timeout(Some(std::time::Duration::from_millis(1000)))?;
    log::info!("lan discovery listener started");
    loop {
        let mut buf = [0; 2048];
        if let Ok((len, addr)) = socket.recv_from(&mut buf) {
            if let Ok(msg_in) = Message::parse_from_bytes(&buf[0..len]) {
                match msg_in.union {
                    Some(rendezvous_message::Union::PeerDiscovery(p)) => {
                        if p.cmd == "ping"
                            && config::option2bool(
                                "enable-lan-discovery",
                                &Config::get_option("enable-lan-discovery"),
                            )
                            && same_server(&server_mark(), &p.misc)
                        {
                            let id = Config::get_id();
                            if p.id == id {
                                continue;
                            }
                            if let Some(self_addr) = get_ipaddr_by_peer(&addr) {
                                let mut msg_out = Message::new();
                                let mut hostname = crate::whoami_hostname();
                                // The default hostname is "localhost" which is a bit confusing
                                if hostname == "localhost" {
                                    hostname = "unknown".to_owned();
                                }
                                let peer = PeerDiscovery {
                                    cmd: "pong".to_owned(),
                                    mac: get_mac(&self_addr),
                                    id,
                                    hostname,
                                    username: crate::platform::get_active_username(),
                                    platform: whoami::platform().to_string(),
                                    misc: server_mark(),
                                    ..Default::default()
                                };
                                msg_out.set_peer_discovery(peer);
                                socket.send_to(&msg_out.write_to_bytes()?, addr).ok();
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn discover() -> ResultType<()> {
    // Runs overlap when a refresh comes in during the periodic one: the second does nothing.
    let Some(_guard) = DiscoveringGuard::enter() else {
        return Ok(());
    };
    let (sockets, probe) = prepare_query()?;
    // Runs beside the LAN round on this runtime; its failure never reaches the LAN part.
    let exit = tokio::spawn(exit_peers(own_id()));
    let senders: Vec<UdpSocket> = sockets.iter().filter_map(|s| s.try_clone().ok()).collect();
    let rx = spawn_wait_responses(sockets);
    let dest = SocketAddr::from(([255, 255, 255, 255], get_broadcast_port()));
    send_rounds(&senders, &probe, dest, QUERY_ROUNDS, QUERY_GAP).await;
    log::info!("discover ping sent");
    handle_received_peers(rx, exit).await?;

    log::info!("discover ping done");
    Ok(())
}

pub fn send_wol(id: String) {
    let interfaces = default_net::get_interfaces();
    for peer in &config::LanPeers::load().peers {
        if peer.id == id {
            for (_, mac) in peer.ip_mac.iter() {
                if let Ok(mac_addr) = mac.parse() {
                    for interface in &interfaces {
                        for ipv4 in &interface.ipv4 {
                            // remove below mask check to avoid unexpected bug
                            // if (u32::from(ipv4.addr) & u32::from(ipv4.netmask)) == (u32::from(peer_ip) & u32::from(ipv4.netmask))
                            log::info!("Send wol to {mac_addr} of {}", ipv4.addr);
                            allow_err!(wol::send_wol(mac_addr, None, Some(IpAddr::V4(ipv4.addr))));
                        }
                    }
                }
            }
            break;
        }
    }
}

#[inline]
fn get_broadcast_port() -> u16 {
    (RENDEZVOUS_PORT + 3) as _
}

fn get_mac(_ip: &IpAddr) -> String {
    #[cfg(not(target_os = "ios"))]
    if let Ok(mac) = get_mac_by_ip(_ip) {
        mac.to_string()
    } else {
        "".to_owned()
    }
    #[cfg(target_os = "ios")]
    "".to_owned()
}

#[cfg(not(target_os = "ios"))]
fn get_mac_by_ip(ip: &IpAddr) -> ResultType<String> {
    for interface in default_net::get_interfaces() {
        match ip {
            IpAddr::V4(local_ipv4) => {
                if interface.ipv4.iter().any(|x| x.addr == *local_ipv4) {
                    if let Some(mac_addr) = interface.mac_addr {
                        return Ok(mac_addr.address());
                    }
                }
            }
            IpAddr::V6(local_ipv6) => {
                if interface.ipv6.iter().any(|x| x.addr == *local_ipv6) {
                    if let Some(mac_addr) = interface.mac_addr {
                        return Ok(mac_addr.address());
                    }
                }
            }
        }
    }
    bail!("No interface found for ip: {:?}", ip);
}

// Mainly from https://github.com/shellrow/default-net/blob/cf7ca24e7e6e8e566ed32346c9cfddab3f47e2d6/src/interface/shared.rs#L4
fn get_ipaddr_by_peer<A: ToSocketAddrs>(peer: A) -> Option<IpAddr> {
    let socket = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(_) => return None,
    };

    match socket.connect(peer) {
        Ok(()) => (),
        Err(_) => return None,
    };

    match socket.local_addr() {
        Ok(addr) => return Some(addr.ip()),
        Err(_) => return None,
    };
}

fn create_broadcast_sockets() -> Vec<UdpSocket> {
    let mut ipv4s = Vec::new();
    // TODO: maybe we should use a better way to get ipv4 addresses.
    // But currently, it's ok to use `[Ipv4Addr::UNSPECIFIED]` for discovery.
    // `default_net::get_interfaces()` causes undefined symbols error when `flutter build` on iOS simulator x86_64
    #[cfg(not(any(target_os = "ios")))]
    for interface in default_net::get_interfaces() {
        for ipv4 in &interface.ipv4 {
            ipv4s.push(ipv4.addr.clone());
        }
    }
    ipv4s.push(Ipv4Addr::UNSPECIFIED); // for robustness
    let mut sockets = Vec::new();
    for v4_addr in ipv4s {
        // removing v4_addr.is_private() check, https://github.com/rustdesk/rustdesk/issues/4663
        if let Ok(s) = UdpSocket::bind(SocketAddr::from((v4_addr, 0))) {
            if s.set_broadcast(true).is_ok() {
                sockets.push(s);
            }
        }
    }
    sockets
}

fn prepare_query() -> ResultType<(Vec<UdpSocket>, Vec<u8>)> {
    let sockets = create_broadcast_sockets();
    if sockets.is_empty() {
        bail!("Found no bindable ipv4 addresses");
    }

    let mut msg_out = Message::new();
    // We may not be able to get the mac address on mobile platforms.
    // So we need to use the id to avoid discovering ourselves.
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let id = crate::ui_interface::get_id();
    // `crate::ui_interface::get_id()` will cause error:
    // `get_id()` uses async code with `current_thread`, which is not allowed in this context.
    //
    // No need to get id for desktop platforms.
    // We can use the mac address to identify the device.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let id = "".to_owned();
    let peer = PeerDiscovery {
        cmd: "ping".to_owned(),
        id,
        misc: server_mark(),
        ..Default::default()
    };
    msg_out.set_peer_discovery(peer);
    let out = msg_out.write_to_bytes()?;
    Ok((sockets, out))
}

async fn send_rounds(
    sockets: &[UdpSocket],
    probe: &[u8],
    dest: SocketAddr,
    rounds: u32,
    gap: std::time::Duration,
) {
    for round in 0..rounds {
        if round > 0 {
            tokio::time::sleep(gap).await;
        }
        for socket in sockets {
            allow_err!(socket.send_to(probe, dest));
        }
    }
}

/// Which of `ids` our server reports online. None when it could not be asked in time.
async fn query_online(ids: Vec<String>) -> Option<HashSet<String>> {
    let mut onlines = None;
    let query = crate::client::peer_online::query_online_states(ids, |on, _| {
        onlines = Some(on.into_iter().collect::<HashSet<_>>());
    });
    if tokio::time::timeout(CONFIRM_TIMEOUT, query).await.is_err() {
        log::info!("lan discovery: online query timed out, unmarked answers dropped");
        return None;
    }
    if onlines.is_none() {
        log::info!("lan discovery: online query failed, unmarked answers dropped");
    }
    onlines
}

fn wait_response(
    socket: UdpSocket,
    timeout: Option<std::time::Duration>,
    tx: UnboundedSender<(config::DiscoveryPeer, bool)>,
) -> ResultType<()> {
    let mut last_recv_time = Instant::now();

    let local_addr = socket.local_addr();
    let try_get_ip_by_peer = match local_addr.as_ref() {
        Err(..) => true,
        Ok(addr) => addr.ip().is_unspecified(),
    };
    let mut mac: Option<String> = None;
    let server = server_mark();

    socket.set_read_timeout(timeout)?;
    loop {
        let mut buf = [0; 2048];
        if let Ok((len, addr)) = socket.recv_from(&mut buf) {
            if let Ok(msg_in) = Message::parse_from_bytes(&buf[0..len]) {
                match msg_in.union {
                    Some(rendezvous_message::Union::PeerDiscovery(p)) => {
                        last_recv_time = Instant::now();
                        if p.cmd == "pong" {
                            let verdict = judge_answer(&server, &p.misc);
                            if verdict == Answer::Other {
                                continue;
                            }
                            if !crate::common::is_valid_untrusted_peer_id(&p.id) {
                                log::warn!(
                                    "Ignoring LAN discovery response from {} with invalid peer id",
                                    addr
                                );
                                continue;
                            }

                            let local_mac = if try_get_ip_by_peer {
                                if let Some(self_addr) = get_ipaddr_by_peer(&addr) {
                                    get_mac(&self_addr)
                                } else {
                                    "".to_owned()
                                }
                            } else {
                                match mac.as_ref() {
                                    Some(m) => m.clone(),
                                    None => {
                                        let m = if let Ok(local_addr) = local_addr {
                                            get_mac(&local_addr.ip())
                                        } else {
                                            "".to_owned()
                                        };
                                        mac = Some(m.clone());
                                        m
                                    }
                                }
                            };

                            if local_mac.is_empty() && p.mac.is_empty() || local_mac != p.mac {
                                let peer = config::DiscoveryPeer {
                                    id: p.id.clone(),
                                    ip_mac: HashMap::from([(addr.ip().to_string(), p.mac.clone())]),
                                    username: p.username.clone(),
                                    hostname: p.hostname.clone(),
                                    platform: p.platform.clone(),
                                    online: true,
                                };
                                allow_err!(tx.send((peer, verdict == Answer::Unmarked)));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if last_recv_time.elapsed().as_millis() > 3_000 {
            break;
        }
    }
    Ok(())
}

fn spawn_wait_responses(
    sockets: Vec<UdpSocket>,
) -> UnboundedReceiver<(config::DiscoveryPeer, bool)> {
    let (tx, rx) = unbounded_channel::<_>();
    for socket in sockets {
        let tx_clone = tx.clone();
        std::thread::spawn(move || {
            allow_err!(wait_response(
                socket,
                Some(std::time::Duration::from_millis(10)),
                tx_clone
            ));
        });
    }
    rx
}

/// Puts an answer at the head of `peers`, joining the addresses of answers from the same run.
fn merge_peer(
    peers: &mut Vec<config::DiscoveryPeer>,
    response_set: &mut HashSet<String>,
    mut peer: config::DiscoveryPeer,
) {
    let in_response_set = !response_set.insert(peer.id.clone());
    if let Some(pos) = peers.iter().position(|x| x.is_same_peer(&peer)) {
        let peer1 = peers.remove(pos);
        if in_response_set {
            peer.ip_mac.extend(peer1.ip_mac);
            peer.online = true;
        }
    }
    peers.insert(0, peer);
}

async fn handle_received_peers(
    mut rx: UnboundedReceiver<(config::DiscoveryPeer, bool)>,
    exit: tokio::task::JoinHandle<Vec<config::DiscoveryPeer>>,
) -> ResultType<()> {
    // Only peers found on this client's server: `LanPeers::load` leaves out a list found elsewhere.
    let config::LanPeers { server, mut peers } = config::LanPeers::load();
    // `store` marks the list with the server of the moment: should the client move to another
    // server while this run lasts, the peers of the old one are not stored as the new one's.
    // A machine with several interfaces can hear its own answer on one whose MAC is not the one
    // it compared: this client never lists itself.
    let own = own_id();
    peers.retain(|peer| peer.id != own);
    let store = |peers: &[config::DiscoveryPeer]| {
        if config::LanPeers::server_mark() == server {
            let others: Vec<_> = peers
                .iter()
                .filter(|peer| peer.id != own)
                .cloned()
                .collect();
            config::LanPeers::store(&others);
        }
    };
    peers.iter_mut().for_each(|peer| {
        peer.online = false;
    });

    let mut response_set = HashSet::new();
    let mut last_write_time: Option<Instant> = None;
    let mut candidates = Vec::new();
    loop {
        tokio::select! {
            data = rx.recv() => match data {
                Some((peer, true)) => candidates.push(peer),
                Some((peer, false)) => {
                    merge_peer(&mut peers, &mut response_set, peer);
                    if last_write_time.map(|t| t.elapsed().as_millis() > 300).unwrap_or(true)  {
                        store(&peers);
                        #[cfg(feature = "flutter")]
                        crate::flutter_ffi::main_load_lan_peers();
                        last_write_time = Some(Instant::now());
                    }
                }
                None => {
                    break
                }
            }
        }
    }

    if !candidates.is_empty() {
        let mut ids: Vec<String> = candidates.iter().map(|p| p.id.clone()).collect();
        ids.sort();
        ids.dedup();
        let online = query_online(ids).await;
        for peer in confirmed(candidates, online.as_ref()) {
            merge_peer(&mut peers, &mut response_set, peer);
        }
    }

    // Devices behind the same public exit, asked for while the LAN answers came in.
    merge_exit_peers(
        &mut peers,
        &mut response_set,
        exit.await.unwrap_or_default(),
    );

    store(&peers);
    #[cfg(feature = "flutter")]
    crate::flutter_ffi::main_load_lan_peers();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        confirmed, judge_answer, merge_exit_peers, parse_exit_peers, same_server, send_rounds,
        Answer, ExitPeersCache, EXIT_PEERS_INTERVAL, EXIT_PEERS_MAX,
    };
    use hbb_common::config::{DiscoveryPeer, LanPeers};
    use std::{
        collections::{HashMap, HashSet},
        net::UdpSocket,
        time::{Duration, Instant},
    };

    fn peer(id: &str) -> DiscoveryPeer {
        DiscoveryPeer {
            id: id.to_owned(),
            ..Default::default()
        }
    }

    fn lan_peer(id: &str, addr: &str, host: &str) -> DiscoveryPeer {
        DiscoveryPeer {
            id: id.to_owned(),
            hostname: host.to_owned(),
            online: true,
            ip_mac: HashMap::from([(addr.to_owned(), "aa:bb:cc:dd:ee:ff".to_owned())]),
            ..Default::default()
        }
    }

    #[test]
    fn exit_peers_parse_leniently() {
        let body = r#"{"peers":[
            {"id":"111111111","hostname":"h1","username":"u1","platform":"Linux","extra":1},
            {"id":"222222222"},
            {"id":"333333333","hostname":7,"username":null},
            {"id":"111111111","hostname":"again"},
            {"hostname":"no id"},
            {"id":"bad id"},
            {"id":"999999999"},
            "junk", 5, null
        ],"more":true}"#;
        let peers = parse_exit_peers(body, "999999999");
        let ids: Vec<_> = peers.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["111111111", "222222222", "333333333"]);
        assert_eq!(peers[0].hostname, "h1");
        assert_eq!(peers[0].username, "u1");
        assert_eq!(peers[0].platform, "Linux");
        assert_eq!(peers[1].hostname, "");
        assert_eq!(peers[2].hostname, "");
        assert!(peers.iter().all(|p| p.online && p.ip_mac.is_empty()));
    }

    #[test]
    fn exit_peers_answers_that_are_no_list_give_none() {
        for body in [
            "",
            "not json",
            "[]",
            "{}",
            r#"{"peers":null}"#,
            r#"{"peers":{"id":"111111111"}}"#,
            r#"{"peers":"111111111"}"#,
        ] {
            assert!(parse_exit_peers(body, "1").is_empty(), "{body}");
        }
        assert!(parse_exit_peers(r#"{"peers":[]}"#, "1").is_empty());
    }

    #[test]
    fn exit_peers_are_capped() {
        let items: Vec<String> = (0..EXIT_PEERS_MAX + 20)
            .map(|i| format!(r#"{{"id":"{}"}}"#, 100000000 + i))
            .collect();
        let body = format!(r#"{{"peers":[{}]}}"#, items.join(","));
        assert_eq!(parse_exit_peers(&body, "1").len(), EXIT_PEERS_MAX);
    }

    #[test]
    fn exit_peers_merge_keeps_the_lan_entry() {
        let mut peers = vec![lan_peer("111111111", "192.0.2.5", "lan-name")];
        let mut heard: HashSet<String> = ["111111111".to_owned()].into();
        let exit = parse_exit_peers(
            r#"{"peers":[{"id":"111111111","hostname":"api-name"},{"id":"222222222","hostname":"far","platform":"Windows"}]}"#,
            "1",
        );
        merge_exit_peers(&mut peers, &mut heard, exit);
        assert_eq!(peers.len(), 2);
        // The new one goes in at the head; the LAN one is untouched.
        assert_eq!(peers[0].id, "222222222");
        assert!(peers[0].online && peers[0].ip_mac.is_empty());
        assert_eq!(peers[1].hostname, "lan-name");
        assert_eq!(peers[1].ip_mac.len(), 1);
    }

    #[test]
    fn exit_peers_merge_revives_a_remembered_entry_with_its_addresses() {
        let mut stored = lan_peer("111111111", "203.0.113.7", "old");
        stored.online = false;
        let mut peers = vec![stored];
        let exit = parse_exit_peers(
            r#"{"peers":[{"id":"111111111","hostname":"new","username":"","platform":"Mac OS"}]}"#,
            "1",
        );
        merge_exit_peers(&mut peers, &mut HashSet::new(), exit);
        assert_eq!(peers.len(), 1);
        assert!(peers[0].online);
        assert_eq!(peers[0].hostname, "new");
        assert_eq!(peers[0].platform, "Mac OS");
        assert_eq!(peers[0].ip_mac.len(), 1);
    }

    #[test]
    fn exit_peers_that_vanish_are_not_online_next_run() {
        // A run marks every stored entry offline first; an exit device the API no longer lists
        // therefore stays in the list as offline, as a silent LAN device does.
        let mut peers = vec![lan_peer("111111111", "198.51.100.2", "gone")];
        peers.iter_mut().for_each(|p| p.online = false);
        merge_exit_peers(&mut peers, &mut HashSet::new(), Vec::new());
        assert_eq!(peers.len(), 1);
        assert!(!peers[0].online);
    }

    #[test]
    fn exit_peers_are_asked_for_at_most_every_30_seconds() {
        let url = "http://203.0.113.9/api/lan-peers";
        let t0 = Instant::now();
        let mut cache = ExitPeersCache::default();
        assert!(cache.fresh(url, t0).is_none());
        cache.remember(url, t0, vec![peer("111111111")]);
        let later = t0 + EXIT_PEERS_INTERVAL - Duration::from_secs(1);
        assert_eq!(cache.fresh(url, later).unwrap().len(), 1);
        assert!(cache.fresh(url, t0 + EXIT_PEERS_INTERVAL).is_none());
        // Another API address is not answered from this cache.
        assert!(cache
            .fresh("http://203.0.113.10/api/lan-peers", t0)
            .is_none());
        // A failed ask counts as an ask: it is reused, empty, until the interval is up.
        cache.remember(url, t0, Vec::new());
        assert!(cache.fresh(url, later).unwrap().is_empty());
    }

    #[test]
    fn answers_are_ours_unmarked_or_another_servers() {
        let ours = LanPeers::server_mark_of("key of our server");
        let other = LanPeers::server_mark_of("key of another server");
        assert_eq!(judge_answer(&ours, &ours), Answer::Ours);
        assert_eq!(judge_answer(&ours, &other), Answer::Other);
        assert_eq!(judge_answer(&ours, ""), Answer::Unmarked);
        // Without a key of our own nothing needs confirming.
        assert_eq!(judge_answer("", ""), Answer::Ours);
        assert_eq!(judge_answer("", &other), Answer::Ours);
    }

    #[test]
    fn unmarked_candidates_need_our_server_to_report_them_online() {
        let online: HashSet<String> = ["111111111".to_owned()].into();
        let kept = confirmed(vec![peer("111111111"), peer("222222222")], Some(&online));
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, "111111111");
        assert!(confirmed(vec![peer("111111111")], Some(&HashSet::new())).is_empty());
        // The query failed or timed out.
        assert!(confirmed(vec![peer("111111111")], None).is_empty());
    }

    #[test]
    fn a_run_sends_its_probe_in_every_round() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let dest = rx.local_addr().unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let runtime = hbb_common::tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(send_rounds(
            &[tx],
            b"probe",
            dest,
            3,
            Duration::from_millis(1),
        ));
        let mut buf = [0; 16];
        for _ in 0..3 {
            let (len, _) = rx.recv_from(&mut buf).unwrap();
            assert_eq!(&buf[..len], b"probe");
        }
        assert!(rx.recv_from(&mut buf).is_err());
    }

    #[test]
    fn only_clients_on_our_server_count_once_we_have_one() {
        let ours = LanPeers::server_mark_of("key of our server");
        assert!(same_server(&ours, &ours));
        // Another server's client, and one that says nothing: stock RustDesk, or an older build.
        assert!(!same_server(
            &ours,
            &LanPeers::server_mark_of("key of another server")
        ));
        assert!(!same_server(&ours, ""));
        // Without a key of our own, discovery is everyone's.
        assert!(same_server("", ""));
        assert!(same_server("", &ours));
    }
}
