use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex, RwLock, Weak},
    time::Duration,
};

use bytes::Bytes;

pub use connection::*;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use hbb_common::config::Config2;
use hbb_common::tcp::{self, new_listener};
use hbb_common::{
    allow_err,
    anyhow::Context,
    bail,
    config::{Config, CONNECT_TIMEOUT, RELAY_PORT},
    log,
    protobuf::{Enum, Message as _},
    rendezvous_proto::*,
    socket_client,
    sodiumoxide::crypto::{box_, sign},
    timeout, tokio,
    websocket::{check_ws, is_ws_endpoint},
    ResultType, Stream,
};
use base::message_proto::*;
use scrap::camera;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use service::ServiceTmpl;
use service::{EmptyExtraFieldService, GenericService, Service, Subscriber};
use video_service::VideoSource;

use crate::ipc::Data;

pub mod audio_service;
#[cfg(target_os = "windows")]
pub mod terminal_helper;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod terminal_service;
cfg_if::cfg_if! {
if #[cfg(not(target_os = "ios"))] {
mod clipboard_service;
#[cfg(target_os = "android")]
pub use clipboard_service::is_clipboard_service_ok;
#[cfg(target_os = "linux")]
pub(crate) mod wayland;
#[cfg(target_os = "linux")]
pub(crate) mod mutter;
// Built on macOS too, for its tests.
#[cfg(any(target_os = "linux", all(test, target_os = "macos")))]
mod mutter_policy;
#[cfg(all(target_os = "linux", feature = "drm"))]
pub(crate) mod drm_capturer;
#[cfg(target_os = "linux")]
pub mod uinput;
#[cfg(target_os = "linux")]
pub mod rdp_input;
#[cfg(target_os = "linux")]
pub mod dbus;
#[cfg(not(target_os = "android"))]
pub mod input_service;
// Only a Windows peer reports so far.
#[cfg_attr(not(windows), allow(dead_code))]
mod relative_cursor;
} else {
mod clipboard_service {
pub const NAME: &'static str = "";
}
}
}

#[cfg(any(target_os = "android", target_os = "ios"))]
pub mod input_service {
    pub const NAME_CURSOR: &'static str = "";
    pub const NAME_POS: &'static str = "";
    pub const NAME_WINDOW_FOCUS: &'static str = "";
}

mod connection;
mod login_failure_check;
pub(crate) mod port_forward_mux;
pub mod display_service;
#[cfg(windows)]
pub mod portable_service;
mod service;
mod video_qos;
pub mod video_service;

#[cfg(all(target_os = "windows", feature = "flutter"))]
pub mod printer_service;

pub type Childs = Arc<Mutex<Vec<std::process::Child>>>;
type ConnMap = HashMap<i32, ConnInner>;

#[derive(Clone, Default)]
pub struct ConnectionMeta {
    pub control_permissions: Option<ControlPermissions>,
    pub controlled_context: Option<ControlledContext>,
    /// The connection goes through the relay, a line every relayed session shares.
    pub relayed: bool,
    /// How to end the stream's transport when the connection is over, for a transport that needs
    /// it; a stream handed on as a further path takes the duty with it.
    pub closer: Option<crate::session::registry::Closer>,
    /// What the status report calls the transport, where the stream does not tell: a KCP session
    /// is a `Stream::Tcp` like a TCP one.
    pub transport: Option<&'static str>,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
const CONFIG_SYNC_INTERVAL_SECS: f32 = 0.3;
#[cfg(any(target_os = "macos", target_os = "linux"))]
// 3s is enough for at least one initial sync attempt:
// 0.3s backoff + up to 1s connect timeout + up to 1s response timeout.
const CONFIG_SYNC_INITIAL_WAIT_SECS: u64 = 3;

lazy_static::lazy_static! {
    pub static ref CHILD_PROCESS: Childs = Default::default();
    // A client server used to provide local services(audio, video, clipboard, etc.)
    // for all initiative connections.
    //
    // [Note]
    // ugly
    // Now we use this [`CLIENT_SERVER`] to do following operations:
    // - record local audio, and send to remote
    pub static ref CLIENT_SERVER: ServerPtr = new();
}

pub struct Server {
    connections: ConnMap,
    services: HashMap<String, Box<dyn Service>>,
    id_count: i32,
}

pub type ServerPtr = Arc<RwLock<Server>>;
pub type ServerPtrWeak = Weak<RwLock<Server>>;

#[cfg(test)]
pub fn new_for_test() -> ServerPtr {
    Arc::new(RwLock::new(Server {
        connections: HashMap::new(),
        services: HashMap::new(),
        id_count: 1000,
    }))
}

pub fn new() -> ServerPtr {
    let mut server = Server {
        connections: HashMap::new(),
        services: HashMap::new(),
        id_count: hbb_common::rand::random::<i32>() % 1000 + 1000, // ensure positive
    };
    server.add_service(Box::new(audio_service::new()));
    #[cfg(not(target_os = "ios"))]
    {
        server.add_service(Box::new(display_service::new()));
        server.add_service(Box::new(clipboard_service::new(
            clipboard_service::NAME.to_owned(),
        )));
        #[cfg(feature = "unix-file-copy-paste")]
        server.add_service(Box::new(clipboard_service::new(
            clipboard_service::FILE_NAME.to_owned(),
        )));
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        if !display_service::capture_cursor_embedded() {
            server.add_service(Box::new(input_service::new_cursor()));
            server.add_service(Box::new(input_service::new_pos()));
            #[cfg(target_os = "linux")]
            if scrap::is_x11() {
                // wayland does not support multiple displays currently
                server.add_service(Box::new(input_service::new_window_focus()));
            }
            #[cfg(not(target_os = "linux"))]
            server.add_service(Box::new(input_service::new_window_focus()));
        }
    }
    #[cfg(all(target_os = "windows", feature = "flutter"))]
    {
        match printer_service::init(&crate::get_app_name()) {
            Ok(()) => {
                log::info!("printer service initialized");
                server.add_service(Box::new(printer_service::new(
                    printer_service::NAME.to_owned(),
                )));
            }
            Err(e) => {
                log::error!("printer service init failed: {}", e);
            }
        }
    }
    // Terminal service is created per connection, not globally
    Arc::new(RwLock::new(server))
}

async fn accept_connection_(
    server: ServerPtr,
    socket: Stream,
    secure: bool,
    meta: ConnectionMeta,
    slot: crate::rendezvous_mediator::PunchSlot,
) -> ResultType<()> {
    let local_addr = socket.local_addr();
    drop(socket);
    // even we drop socket, below still may fail if not use reuse_addr,
    // there is TIME_WAIT before socket really released, so sometimes we
    // see "Only one usage of each socket address is normally permitted" on windows sometimes,
    let listener = new_listener(local_addr, true).await?;
    accept_on_listener(server, listener, secure, meta, slot, CONNECT_TIMEOUT, false).await
}

/// Take the one connection the peer was told to make to `listener`.
async fn accept_on_listener(
    server: ServerPtr,
    listener: tokio::net::TcpListener,
    secure: bool,
    meta: ConnectionMeta,
    slot: crate::rendezvous_mediator::PunchSlot,
    wait_ms: u64,
    close_listener_after_accept: bool,
) -> ResultType<()> {
    log::info!("Server listening on: {}", &listener.local_addr()?);
    let Some((stream, addr)) =
        accept_one(listener, slot, wait_ms, close_listener_after_accept).await?
    else {
        return Ok(());
    };
    stream.set_nodelay(true).ok();
    let stream_addr = stream.local_addr()?;
    create_tcp_connection(
        server,
        Stream::from(stream, stream_addr),
        addr,
        secure,
        meta,
    )
    .await?;
    Ok(())
}

/// Wait up to `wait_ms` for the one connection. The punch's place is given back on every exit:
/// the moment the peer is in, as every punch's is, or when the wait ends without one.
async fn accept_one(
    listener: tokio::net::TcpListener,
    slot: crate::rendezvous_mediator::PunchSlot,
    wait_ms: u64,
    close_listener_after_accept: bool,
) -> ResultType<Option<(tokio::net::TcpStream, SocketAddr)>> {
    match timeout(wait_ms, listener.accept()).await? {
        Ok(accepted) => {
            if close_listener_after_accept {
                drop(listener);
            }
            drop(slot);
            Ok(Some(accepted))
        }
        Err(e) => {
            log::warn!("accept on {:?} failed: {}", listener.local_addr().ok(), e);
            Ok(None)
        }
    }
}

pub async fn create_tcp_connection(
    server: ServerPtr,
    stream: Stream,
    addr: SocketAddr,
    secure: bool,
    meta: ConnectionMeta,
) -> ResultType<()> {
    let mut stream = stream;
    // The address the connection layer keys on, whitelist and admission alike.
    let addr = hbb_common::try_into_v4(addr);
    let id = server.write().unwrap().get_new_id();
    // Admitted before the identity handshake, so a peer that stalls in it, or after it without
    // logging in, holds its place the whole time; an address over its share is turned away.
    let Some(unauthorized) = admit_unauthorized(id, addr.ip()) else {
        bail!("too many unauthenticated connections from {}", addr.ip());
    };
    // Before the handshake, so its read is bounded too; lifted again at authorization.
    stream.set_max_packet_length(MAX_UNAUTHORIZED_MESSAGE);
    tokio::select! {
        handshake = identity_handshake(&mut stream, secure) => handshake?,
        _ = unauthorized.evicted() => {
            bail!("evicted to make room for a newer unauthenticated connection");
        }
    }

    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        if let Ok(task) = Command::new("/usr/bin/caffeinate")
            .arg("-u")
            .arg("-t 5")
            .spawn()
        {
            super::CHILD_PROCESS.lock().unwrap().push(task);
        }
        log::info!("wake up macos");
    }
    Connection::start(
        addr,
        stream,
        id,
        Arc::downgrade(&server),
        meta,
        unauthorized,
    )
    .await;
    Ok(())
}

/// Our signed identity goes out and, when `secure`, the controller's reply keys `stream`.
/// Separate so it can be raced against the connection's eviction.
async fn identity_handshake(stream: &mut Stream, secure: bool) -> ResultType<()> {
    let (sk, pk) = Config::get_key_pair();
    if secure && pk.len() == sign::PUBLICKEYBYTES && sk.len() == sign::SECRETKEYBYTES {
        let mut sk_ = [0u8; sign::SECRETKEYBYTES];
        sk_[..].copy_from_slice(&sk);
        let sk = sign::SecretKey(sk_);
        let mut msg_out = Message::new();
        let (our_pk_b, our_sk_b) = box_::gen_keypair();
        // On a WebRTC transport, bind our DTLS certificate fingerprint to our signed identity so
        // the controller can verify the DTLS channel it negotiated actually terminates at us
        // (not a rendezvous/relay that swapped the SDP fingerprint). Empty on other transports.
        // Fail immediately on WebRTC if the local fingerprint is unavailable: signing "" would
        // only make the client fail-closed after a wasted round-trip.
        let dtls_fingerprint = stream.dtls_fingerprint(true).await.unwrap_or_default();
        if stream.is_webrtc() && dtls_fingerprint.is_empty() {
            bail!("WebRTC local DTLS fingerprint unavailable");
        }
        // A WebRTC stream is encrypted by DTLS and takes no stream key of its own, split or
        // not, so what it advertises is what it runs: 0. Saying 1 there would have a future
        // controller that splits keys on WebRTC agree on a version this side never applies.
        let advertised = if stream.is_webrtc() {
            0
        } else {
            tcp::KX_VERSION_LATEST
        };
        msg_out.set_signed_id(SignedId {
            id: sign::sign(
                &IdPk {
                    id: Config::get_id(),
                    pk: Bytes::from(our_pk_b.0.to_vec()),
                    dtls_fingerprint,
                    kx_version: advertised,
                    ..Default::default()
                }
                .write_to_bytes()
                .unwrap_or_default(),
                &sk,
            )
            .into(),
            ..Default::default()
        });
        timeout(CONNECT_TIMEOUT, stream.send(&msg_out)).await??;
        match timeout(CONNECT_TIMEOUT, stream.next()).await? {
            Some(res) => {
                let bytes = res?;
                if let Ok(msg_in) = Message::parse_from_bytes(&bytes) {
                    if let Some(message::Union::PublicKey(pk)) = msg_in.union {
                        if pk.asymmetric_value.len() == box_::PUBLICKEYBYTES {
                            let key = tcp::Encrypt::decode(
                                &pk.symmetric_value,
                                &pk.asymmetric_value,
                                &our_sk_b,
                            )?;
                            if pk.kx_version > advertised {
                                bail!(
                                    "Handshake failed: key exchange version {} not offered, {} was",
                                    pk.kx_version,
                                    advertised
                                );
                            }
                            stream.set_negotiated_key(
                                key,
                                false,
                                &tcp::KxTranscript {
                                    initiator_pk: &pk.asymmetric_value,
                                    responder_pk: &our_pk_b.0,
                                    advertised,
                                    picked: pk.kx_version,
                                },
                            )?;
                        } else if pk.asymmetric_value.is_empty() {
                            Config::set_key_confirmed(false);
                            log::info!("Force to update pk");
                        } else {
                            bail!("Handshake failed: invalid public sign key length from peer");
                        }
                    } else {
                        log::error!("Handshake failed: invalid message type");
                    }
                } else {
                    bail!("Handshake failed: invalid message format");
                }
            }
            None => {
                bail!(RELAY_PEER_NEVER_CAME);
            }
        }
    }

    Ok(())
}

pub(crate) async fn accept_connection(
    server: ServerPtr,
    socket: Stream,
    peer_addr: SocketAddr,
    secure: bool,
    meta: ConnectionMeta,
    slot: crate::rendezvous_mediator::PunchSlot,
) {
    if let Err(err) = accept_connection_(server, socket, secure, meta, slot).await {
        log::warn!("Failed to accept connection from {}: {}", peer_addr, err);
    }
}

/// `accept_connection` on a listener already opened, for an address that is not the rendezvous
/// connection's own (a same-intranet answer over ws).
pub(crate) async fn accept_connection_on(
    server: ServerPtr,
    listener: tokio::net::TcpListener,
    peer_addr: SocketAddr,
    secure: bool,
    meta: ConnectionMeta,
    slot: crate::rendezvous_mediator::PunchSlot,
) {
    if let Err(err) =
        accept_on_listener(server, listener, secure, meta, slot, CONNECT_TIMEOUT, false).await
    {
        log::warn!("Failed to accept connection from {}: {}", peer_addr, err);
    }
}

pub(crate) async fn accept_connection_on_timeout(
    server: ServerPtr,
    listener: tokio::net::TcpListener,
    peer_addr: SocketAddr,
    secure: bool,
    meta: ConnectionMeta,
    slot: crate::rendezvous_mediator::PunchSlot,
    wait_ms: u64,
) {
    if let Err(err) =
        accept_on_listener(server, listener, secure, meta, slot, wait_ms, true).await
    {
        log::warn!("Failed to accept connection from {}: {}", peer_addr, err);
    }
}

/// What a relayed connection ends with when the peer never sent its key on it.
const RELAY_PEER_NEVER_CAME: &str = "Failed to receive public key";

pub async fn create_relay_connection(
    server: ServerPtr,
    relay_server: String,
    uuid: String,
    peer_addr: SocketAddr,
    secure: bool,
    ipv4: bool,
    meta: ConnectionMeta,
) {
    if let Err(err) = create_relay_connection_(
        server,
        relay_server,
        uuid.clone(),
        peer_addr,
        secure,
        ipv4,
        meta,
    )
    .await
    {
        // A relay the peer never came to (it took another path, or gave up) failed nothing here.
        let err_text = format!("{err:#}");
        if !err_text.contains(RELAY_PEER_NEVER_CAME) {
            crate::client_status::in_failed("relay", &err_text);
        }
        log::error!(
            "Failed to create relay connection for {} with uuid {}: {}",
            peer_addr,
            uuid,
            err
        );
    }
}

async fn create_relay_connection_(
    server: ServerPtr,
    relay_server: String,
    uuid: String,
    peer_addr: SocketAddr,
    secure: bool,
    ipv4: bool,
    meta: ConnectionMeta,
) -> ResultType<()> {
    // The proxy's address family does not constrain the relay target.
    let relay_server = crate::check_port(relay_server, RELAY_PORT);
    let use_ws_proxy = Config::is_proxy() && is_ws_endpoint(&check_ws(&relay_server));
    let mut stream = socket_client::connect_tcp(
        socket_client::ipv4_to_ipv6(relay_server, ipv4 || use_ws_proxy),
        CONNECT_TIMEOUT,
    )
    .await?;
    let mut msg_out = RendezvousMessage::new();
    let licence_key = crate::get_key(true).await;
    msg_out.set_request_relay(RequestRelay {
        licence_key,
        uuid,
        ..Default::default()
    });
    stream.send(&msg_out).await?;
    let meta = ConnectionMeta {
        relayed: true,
        ..meta
    };
    create_tcp_connection(server, stream, peer_addr, secure, meta).await?;
    Ok(())
}

impl Server {
    fn is_video_service_name(name: &str) -> bool {
        name.starts_with(VideoSource::Monitor.service_name_prefix())
            || name.starts_with(VideoSource::Camera.service_name_prefix())
    }

    pub fn try_add_primary_camera_service(&mut self) {
        if !camera::primary_camera_exists() {
            return;
        }
        let primary_camera_name =
            video_service::get_service_name(VideoSource::Camera, camera::PRIMARY_CAMERA_IDX);
        if !self.contains(&primary_camera_name) {
            self.add_service(Box::new(video_service::new(
                VideoSource::Camera,
                camera::PRIMARY_CAMERA_IDX,
            )));
        }
    }

    pub fn try_add_monitor_service(&mut self, display_idx: usize) {
        let monitor_service_name =
            video_service::get_service_name(VideoSource::Monitor, display_idx);
        if !self.contains(&monitor_service_name) {
            self.add_service(Box::new(video_service::new(
                VideoSource::Monitor,
                display_idx,
            )));
        }
    }

    pub fn add_camera_connection(&mut self, conn: ConnInner) {
        if camera::primary_camera_exists() {
            let primary_camera_name =
                video_service::get_service_name(VideoSource::Camera, camera::PRIMARY_CAMERA_IDX);
            if let Some(s) = self.services.get(&primary_camera_name) {
                s.on_subscribe(conn.clone());
            }
        }
        self.connections.insert(conn.id(), conn);
    }

    pub fn add_monitor_connection(
        &mut self,
        conn: ConnInner,
        noperms: &Vec<&'static str>,
        display_idx: usize,
    ) {
        let monitor_service_name =
            video_service::get_service_name(VideoSource::Monitor, display_idx);
        for s in self.services.values() {
            let name = s.name();
            if Self::is_video_service_name(&name) && name != monitor_service_name {
                continue;
            }
            if !noperms.contains(&(&name as _)) {
                s.on_subscribe(conn.clone());
            }
        }
        #[cfg(target_os = "macos")]
        self.update_enable_retina();
        self.connections.insert(conn.id(), conn);
    }

    pub fn remove_connection(&mut self, conn: &ConnInner) {
        for s in self.services.values() {
            s.on_unsubscribe(conn.id());
        }
        self.connections.remove(&conn.id());
        #[cfg(target_os = "macos")]
        self.update_enable_retina();
    }

    pub fn close_connections(&mut self) {
        let conn_inners: Vec<_> = self.connections.values_mut().collect();
        for c in conn_inners {
            let mut misc = Misc::new();
            misc.set_stop_service(true);
            let mut msg = Message::new();
            msg.set_misc(misc);
            c.send(Arc::new(msg));
        }
    }

    fn add_service(&mut self, service: Box<dyn Service>) {
        let name = service.name();
        self.services.insert(name, service);
    }

    pub fn contains(&self, name: &str) -> bool {
        self.services.contains_key(name)
    }

    pub fn subscribe(&mut self, name: &str, conn: ConnInner, sub: bool) {
        if let Some(s) = self.services.get(name) {
            if s.is_subed(conn.id()) == sub {
                return;
            }
            if sub {
                s.on_subscribe(conn.clone());
            } else {
                s.on_unsubscribe(conn.id());
            }
            #[cfg(target_os = "macos")]
            self.update_enable_retina();
        }
    }

    // get a new unique id
    pub fn get_new_id(&mut self) -> i32 {
        self.id_count += 1;
        self.id_count
    }

    pub fn set_video_service_opt(
        &self,
        display: Option<(VideoSource, usize)>,
        opt: &str,
        value: &str,
    ) {
        for (k, v) in self.services.iter() {
            if let Some((source, display)) = display {
                if k != &video_service::get_service_name(source, display) {
                    continue;
                }
            }

            if Self::is_video_service_name(k) {
                v.set_option(opt, value);
            }
        }
    }

    fn get_subbed_displays_count(&self, conn_id: i32) -> usize {
        self.services
            .keys()
            .filter(|k| {
                Self::is_video_service_name(k)
                    && self
                        .services
                        .get(*k)
                        .map(|s| s.is_subed(conn_id))
                        .unwrap_or(false)
            })
            .count()
    }

    fn capture_displays(
        &mut self,
        conn: ConnInner,
        source: VideoSource,
        displays: &[usize],
        include: bool,
        exclude: bool,
    ) {
        let displays = displays
            .iter()
            .map(|d| video_service::get_service_name(source, *d))
            .collect::<Vec<_>>();
        let keys = self.services.keys().cloned().collect::<Vec<_>>();
        for name in keys.iter() {
            if Self::is_video_service_name(&name) {
                if displays.contains(&name) {
                    if include {
                        self.subscribe(&name, conn.clone(), true);
                    }
                } else {
                    if exclude {
                        self.subscribe(&name, conn.clone(), false);
                    }
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn update_enable_retina(&self) {
        let mut video_service_count = 0;
        for (name, service) in self.services.iter() {
            if Self::is_video_service_name(&name) && service.ok() {
                video_service_count += 1;
            }
        }
        *scrap::quartz::ENABLE_RETINA.lock().unwrap() = video_service_count < 2;
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        for s in self.services.values() {
            s.join();
        }
        #[cfg(target_os = "linux")]
        wayland::clear();
    }
}

pub fn check_zombie() {
    std::thread::spawn(|| loop {
        let mut lock = CHILD_PROCESS.lock().unwrap();
        let mut i = 0;
        while i != lock.len() {
            let c = &mut (*lock)[i];
            if let Ok(Some(_)) = c.try_wait() {
                lock.remove(i);
            } else {
                i += 1;
            }
        }
        drop(lock);
        std::thread::sleep(Duration::from_millis(100));
    });
}

/// Start the host server that allows the remote peer to control the current machine.
///
/// # Arguments
///
/// * `is_server` - Whether the current client is definitely the server.
/// If true, the server will be started.
/// Otherwise, client will check if there's already a server and start one if not.
#[cfg(any(target_os = "android", target_os = "ios"))]
#[tokio::main]
pub async fn start_server(_is_server: bool) {
    allow_err!(crate::trusted_devices::initialize());
    crate::RendezvousMediator::start_all().await;
}

/// Start the host server that allows the remote peer to control the current machine.
///
/// # Arguments
///
/// * `is_server` - Whether the current client is definitely the server.
/// If true, the server will be started.
/// Otherwise, client will check if there's already a server and start one if not.
/// * `no_server` - If `is_server` is false, whether to start a server if not found.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[tokio::main]
pub async fn start_server(is_server: bool, no_server: bool) {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        #[cfg(target_os = "linux")]
        {
            log::info!("DISPLAY={:?}", std::env::var("DISPLAY"));
            log::info!("XAUTHORITY={:?}", std::env::var("XAUTHORITY"));
        }
        #[cfg(windows)]
        base::platform::windows::start_cpu_performance_monitor();
    });

    if is_server {
        #[cfg(windows)]
        if !crate::is_server() {
            if let Err(err) = start_gui_ipc().await {
                log::error!("Local hosting unavailable: failed to start GUI IPC listener: {err:#}");
                return;
            }
        }
        crate::common::set_server_running(true);
        if !cfg!(windows) || crate::is_server() {
            std::thread::spawn(move || {
                if let Err(err) = crate::ipc::start("") {
                    log::error!("Failed to start ipc: {}", err);
                    if crate::is_server() {
                        #[cfg(windows)]
                        {
                            const MAIN_IPC_STARTUP_GRACE: Duration = Duration::from_secs(1);
                            // Give the GUI time to arrange its replacement before forced takeover.
                            std::thread::sleep(MAIN_IPC_STARTUP_GRACE);
                            match crate::ipc::start("") {
                                Ok(()) => return,
                                Err(err) => log::error!("Failed to retry ipc startup: {err}"),
                            }
                        }
                        log::error!("ipc is occupied by another process, try kill it");
                        std::thread::spawn(stop_main_window_process).join().ok();
                    }
                    std::process::exit(-1);
                }
            });
        }
        // Warm the DRM availability cache before any client connects, so the first connection does
        // not race a cold `_drm` probe and ship an empty display list ("No displays" + retry).
        // X11 is skipped -- probing there makes the root service open DRM readers for a path this
        // session can never take -- but that decision belongs to `warm_availability`, which already
        // makes it, and NOT to this call site. Deciding it here is the same one-shot-at-startup
        // mistake the pre-warm had: `is_x11()` answers "x11" whenever loginctl cannot yet name the
        // seat0 session, which during a boot is exactly when this runs, and nothing revisits it --
        // so a Wayland host that came up slowly skipped the warm for the life of the process and
        // got back the cold-probe "No displays" symptom the warm exists to remove.
        #[cfg(all(target_os = "linux", feature = "drm"))]
        if let Err(err) = std::thread::Builder::new()
            .name("drm-warm".into())
            .spawn(drm_capturer::warm_availability)
        {
            // Same reason as the root service's startup threads: `thread::spawn` panics on EAGAIN
            // and that would abort `start_server`. Skipping the warm costs the first session the
            // cold probe, which is what happened before the warm existed.
            log::warn!("drm: could not spawn the availability warm ({err}); skipping it");
        }
        input_service::fix_key_down_timeout_loop();
        #[cfg(target_os = "linux")]
        if input_service::wayland_use_uinput() {
            allow_err!(input_service::setup_uinput(0, 1920, 0, 1080).await);
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        wait_initial_config_sync().await;
        allow_err!(crate::trusted_devices::initialize());
        crate::password_report::start();
        #[cfg(target_os = "windows")]
        crate::platform::try_kill_broker();
        #[cfg(feature = "hwcodec")]
        scrap::hwcodec::start_check_process();
        if !hbb_common::config::is_outgoing_only() {
            crate::client_status::set_host_running(true);
            crate::client_status::ensure_started("service");
        }
        crate::RendezvousMediator::start_all().await;
        crate::client_status::set_host_running(false);
    } else {
        match crate::ipc::connect(1000, "").await {
            Ok(mut conn) => {
                if conn.send(&Data::SyncConfig(None)).await.is_ok() {
                    if let Ok(Some(data)) = conn.next_timeout(1000).await {
                        match data {
                            Data::SyncConfig(Some(configs)) => {
                                let (config, config2) = *configs;
                                #[cfg(target_os = "windows")]
                                allow_err!(
                                    crate::trusted_devices::config::update(move || {
                                        crate::trusted_devices::config::sync_config(config, config2)
                                    })
                                    .await
                                    .map(|()| crate::client_status::mark_identity_ready())
                                );
                                #[cfg(not(target_os = "windows"))]
                                {
                                    if Config::set(config) {
                                        log::info!("config synced");
                                    }
                                    if Config2::set(config2) {
                                        log::info!("config2 synced");
                                    }
                                    crate::client_status::mark_identity_ready();
                                }
                            }
                            _ => {}
                        }
                    }
                }
                #[cfg(feature = "hwcodec")]
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                crate::ipc::client_get_hwcodec_config_thread(0);
            }
            Err(err) => {
                log::info!("server not started: {err:?}, no_server: {no_server}");
                if no_server {
                    hbb_common::sleep(1.0).await;
                    std::thread::spawn(|| start_server(false, true));
                } else {
                    log::info!("try start server");
                    std::thread::spawn(|| start_server(true, false));
                }
            }
        }
    }
}

#[cfg(windows)]
async fn start_gui_ipc() -> ResultType<()> {
    let incoming = crate::ipc::new_listener("").await?;
    tokio::spawn(crate::ipc::start_with_listener("", incoming));
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::main(flavor = "current_thread")]
pub async fn start_ipc_url_server() {
    log::debug!("Start an ipc server for listening to url schemes");
    match crate::ipc::new_listener("_url").await {
        Ok(mut incoming) => {
            while let Some(Ok(conn)) = incoming.next().await {
                let mut conn = crate::ipc::Connection::new(conn);
                match conn.next_timeout(1000).await {
                    Ok(Some(data)) => match data {
                        #[cfg(feature = "flutter")]
                        Data::UrlLink(url) => {
                            let mut m = HashMap::new();
                            m.insert("name", "on_url_scheme_received");
                            m.insert("url", url.as_str());
                            let event = serde_json::to_string(&m).unwrap_or("".to_owned());
                            match crate::flutter::push_global_event(
                                crate::flutter::APP_TYPE_MAIN,
                                event,
                            ) {
                                None => log::warn!("No main window app found!"),
                                Some(..) => {}
                            }
                        }
                        _ => {
                            log::warn!("An unexpected data was sent to the ipc url server.")
                        }
                    },
                    Err(err) => {
                        log::error!("{}", err);
                    }
                    _ => {}
                }
            }
        }
        Err(err) => {
            log::error!("{}", err);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn wait_initial_config_sync() {
    if crate::platform::is_root() {
        return;
    }

    // Non-server process should not block startup, but still keeps background sync/watch alive.
    if !crate::is_server() {
        tokio::spawn(async move {
            sync_and_watch_config_dir(None).await;
        });
        return;
    }

    let (sync_done_tx, mut sync_done_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        sync_and_watch_config_dir(Some(sync_done_tx)).await;
    });

    // Server process waits up to N seconds for initial root->local sync to reduce stale-start window.
    tokio::select! {
        _ = &mut sync_done_rx => {
        }
        _ = tokio::time::sleep(Duration::from_secs(CONFIG_SYNC_INITIAL_WAIT_SECS)) => {
            log::warn!(
                "timed out waiting {}s for initial config sync, continue startup and keep syncing in background",
                CONFIG_SYNC_INITIAL_WAIT_SECS
            );
        }
    }
}

/// Set once this process has actually received root's config, or once the sync from root has
/// given up for good (after which nothing overwrites the local copy). `wait_initial_config_sync`
/// also stops waiting on a 3 s timeout, so code that must not act on a copy the first sync is
/// about to replace (such as writing the permanent password) checks this instead.
#[cfg(any(target_os = "macos", target_os = "linux"))]
static INITIAL_CONFIG_SYNC_SETTLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn initial_config_sync_settled() -> bool {
    INITIAL_CONFIG_SYNC_SETTLED.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn sync_and_watch_config_dir(sync_done_tx: Option<tokio::sync::oneshot::Sender<()>>) {
    let mut cfg0 = (Config::get(), Config2::get());
    let mut synced = false;
    let mut is_root_config_empty = false;
    let mut sync_done_tx = sync_done_tx;
    let tries = if crate::is_server() { 30 } else { 3 };
    log::debug!("#tries of ipc service connection: {}", tries);
    use hbb_common::sleep;
    for i in 1..=tries {
        sleep(i as f32 * CONFIG_SYNC_INTERVAL_SECS).await;
        match crate::ipc::connect_root_service(1000).await {
            Ok(mut conn) => {
                if !synced {
                    if conn.send(&Data::SyncConfig(None)).await.is_ok() {
                        if let Ok(Some(data)) = conn.next_timeout(1000).await {
                            match data {
                                Data::SyncConfig(Some(configs)) => {
                                    let (config, config2) = *configs;
                                    let _chk = crate::ipc::CheckIfRestart::new();
                                    #[cfg(target_os = "macos")]
                                    let _chk_pk = crate::CheckIfResendPk::new();
                                    if !config.is_empty() {
                                        let result =
                                            crate::trusted_devices::config::update(move || {
                                                crate::trusted_devices::config::sync_config(
                                                    config.clone(),
                                                    config2.clone(),
                                                )?;
                                                Ok((config, config2))
                                            })
                                            .await;
                                        match result {
                                            Ok(configs) => cfg0 = configs,
                                            Err(error) => {
                                                crate::trusted_devices::config::log_sync_error(
                                                    error,
                                                );
                                                continue;
                                            }
                                        }
                                        log::info!("sync config from root");
                                        crate::client_status::mark_identity_ready();
                                    } else {
                                        // only on macos, because this issue was only reproduced on macos
                                        #[cfg(target_os = "macos")]
                                        {
                                            // root config is empty, mark for sync in watch loop
                                            // to prevent root from generating a new config on login screen
                                            is_root_config_empty = true;
                                        }
                                    }
                                    synced = true;
                                    INITIAL_CONFIG_SYNC_SETTLED
                                        .store(true, std::sync::atomic::Ordering::SeqCst);
                                    // Notify startup waiter once initial sync phase finishes successfully.
                                    if let Some(tx) = sync_done_tx.take() {
                                        let _ = tx.send(());
                                    }
                                }
                                _ => {}
                            };
                        };
                    }
                    if !synced {
                        log::warn!(
                            "initial config sync from root failed, reconnecting to ipc_service"
                        );
                        continue;
                    }
                }

                loop {
                    sleep(CONFIG_SYNC_INTERVAL_SECS).await;
                    let cfg = (Config::get(), Config2::get());
                    let should_sync = cfg != cfg0 || (is_root_config_empty && !cfg.0.is_empty());
                    if should_sync {
                        if is_root_config_empty {
                            log::info!("root config is empty, sync our config to root");
                        } else {
                            log::info!("config updated, sync to root");
                        }
                        match conn.send(&Data::SyncConfig(Some(cfg.clone().into()))).await {
                            Err(e) => {
                                log::error!("sync config to root failed: {}", e);
                                match crate::ipc::connect_root_service(1000).await {
                                    Ok(mut _conn) => {
                                        conn = _conn;
                                        log::info!("reconnected to ipc_service");
                                    }
                                    _ => {}
                                }
                            }
                            _ => {
                                match conn.next_timeout(1000).await {
                                    Ok(Some(Data::SyncConfig(None))) => {
                                        cfg0 = cfg;
                                        is_root_config_empty = false;
                                    }
                                    Ok(Some(Data::SecurityConfigError(error))) => {
                                        crate::trusted_devices::config::log_sync_error(error)
                                    }
                                    _ => crate::trusted_devices::config::log_sync_error(
                                        "Host did not confirm configuration sync",
                                    ),
                                }
                            }
                        }
                    }
                }
            }
            Err(_) => {
                log::info!("#{} try: failed to connect to ipc_service", i);
            }
        }
    }
    // Notify startup waiter even when initial sync is skipped/failed, to avoid unnecessary waiting.
    if let Some(tx) = sync_done_tx.take() {
        let _ = tx.send(());
    }
    INITIAL_CONFIG_SYNC_SETTLED.store(true, std::sync::atomic::Ordering::SeqCst);
    log::warn!("skipped config sync");
}

#[tokio::main(flavor = "current_thread")]
pub async fn stop_main_window_process() {
    const IPC_TIMEOUT_MS: u64 = 1_000;
    // this may also kill another --server process,
    // but --server usually can be auto restarted by --service, so it is ok
    if let Ok(mut conn) = crate::ipc::connect(IPC_TIMEOUT_MS, "").await {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if unsafe { hbb_common::libc::geteuid() } != 0 && crate::platform::is_installed() {
            allow_err!(
                conn.send_takeover_close(IPC_TIMEOUT_MS).await,
                "Main IPC takeover failed"
            );
            return;
        }
        conn.send(&crate::ipc::Data::Close).await.ok();
    }
    #[cfg(windows)]
    {
        // in case above failure, e.g. zombie process
        if let Err(e) = crate::platform::try_kill_rustdesk_main_window_process() {
            log::error!("kill failed: {}", e);
        }
    }
}

#[cfg(all(test, windows))]
mod windows_gui_startup_tests {
    use super::*;
    use parity_tokio_ipc::{Endpoint, SecurityAttributes};
    use std::{os::windows::io::AsRawHandle, process::Command};
    use windows::Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        System::Threading::WaitForSingleObject,
    };

    const CHILD_TEST: &str = "RUSTDESK_TEST_GUI_IPC_CHILD";
    const CHILD_TIMEOUT_MS: u32 = 10_000;
    // An unmatched test filter exits with zero without running the child assertions.
    const CHILD_SUCCESS_EXIT_CODE: i32 = 42;

    #[test]
    fn windows_gui_survives_ipc_bind_failure() {
        if std::env::var_os(CHILD_TEST).is_some() {
            *hbb_common::config::APP_NAME.write().unwrap() =
                format!("RustDesk-ipc-test-{}", std::process::id());
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _incoming = runtime.block_on(async {
                let mut endpoint = Endpoint::new(Config::ipc_path(""));
                endpoint
                    .set_security_attributes(SecurityAttributes::allow_everyone_create().unwrap());
                endpoint.incoming().unwrap()
            });
            start_server(true, false);
            assert!(!crate::common::is_server_running());
            std::process::exit(CHILD_SUCCESS_EXIT_CODE);
        }

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "server::windows_gui_startup_tests::windows_gui_survives_ipc_bind_failure",
                "--nocapture",
            ])
            .env(CHILD_TEST, "1")
            .spawn()
            .unwrap();
        let result =
            unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), CHILD_TIMEOUT_MS) };
        if result != WAIT_OBJECT_0 {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("GUI IPC startup test timed out or failed to wait: {result:?}");
        }
        assert_eq!(
            child.wait().unwrap().code(),
            Some(CHILD_SUCCESS_EXIT_CODE),
            "GUI subprocess did not complete the startup assertions"
        );
    }
}

#[cfg(test)]
mod accept_tests {
    use super::accept_one;
    use std::sync::atomic::Ordering;
    use tokio::net::{TcpListener, TcpStream};

    async fn listener() -> (TcpListener, std::net::SocketAddr) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = l.local_addr().unwrap();
        (l, a)
    }

    #[tokio::test]
    async fn one_connection_is_taken_then_listener_closes_and_slot_is_released() {
        let (l, addr) = listener().await;
        let (slot, places) = crate::rendezvous_mediator::test_slot();
        assert_eq!(places.load(Ordering::SeqCst), 1);
        let first = TcpStream::connect(addr).await.unwrap();
        let got = accept_one(l, slot, 2_000, true).await.unwrap();
        assert!(got.is_some());
        assert_eq!(places.load(Ordering::SeqCst), 0, "slot back after accept");
        drop(first);
        // The listener was dropped with the accept: nobody takes a second connection.
        assert!(TcpStream::connect(addr).await.is_err());
    }

    #[tokio::test]
    async fn timeout_returns_after_the_limit_and_releases_the_slot() {
        let (l, _addr) = listener().await;
        let (slot, places) = crate::rendezvous_mediator::test_slot();
        let started = std::time::Instant::now();
        let res = accept_one(l, slot, 100, true).await;
        assert!(res.is_err(), "no peer: the wait times out");
        let took = started.elapsed();
        assert!(took >= std::time::Duration::from_millis(90), "{:?}", took);
        assert!(took < std::time::Duration::from_secs(2), "{:?}", took);
        assert_eq!(places.load(Ordering::SeqCst), 0, "slot back on timeout");
    }
}

#[cfg(test)]
mod accept_path_tests {
    use super::Stream;
    use crate::session::{
        attach::{attach_client, AttachFailure, STEP_TIMEOUT},
        auth::{AttachLimits, SessionId},
        bind::{server_accept, AttachParams, ClientBind},
        path::{PathId, PathKind},
        registry::{AttachedPath, Registration, Registry},
        wire,
    };
    use base::message_proto::{LoginRequest, Message, MpRefusal};
    use hbb_common::{protobuf::Message as _, tokio::sync::mpsc};
    use hbb_common::tokio::time::sleep;
    use std::{net::{IpAddr, Ipv4Addr}, sync::Arc, time::Duration};

    /// A loopback pair: the end the server reads (`served`) and the peer's end.
    async fn pair() -> (Stream, Stream) {
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false).await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let peer = hbb_common::socket_client::connect_tcp(host, 3000).await.unwrap();
        let (accepted, addr) = listener.accept().await.unwrap();
        let (mut served, mut peer) =
            (Stream::Tcp(hbb_common::tcp::FramedStream::from(accepted, addr)), peer);
        // An attach is only served on a connection whose handshake secured it: both ends are
        // keyed the way that handshake leaves them.
        let key = hbb_common::sodiumoxide::crypto::secretbox::gen_key();
        served.set_key(key.clone());
        peer.set_key(key);
        (served, peer)
    }

    fn login() -> Message {
        let mut lr = LoginRequest::new();
        lr.username = "target".into();
        lr.my_id = "me".into();
        let mut m = Message::new();
        m.set_login_request(lr);
        m
    }

    /// A bound session in a registry of its own, the way `Connection` registers one.
    fn session(
        max_paths: u32,
    ) -> (
        Arc<Registry>,
        Registration,
        mpsc::UnboundedReceiver<AttachedPath>,
        AttachParams,
    ) {
        let client = ClientBind::start(1, 1).unwrap();
        let bind = wire::multipath(&client.message()).unwrap().bind().clone();
        let bound = server_accept(1, 1, false, &bind).unwrap();
        let reg = Registry::new();
        let (g, rx) = reg
            .register(bound, "me".into(), 7, max_paths, PathKind::Tcp, AttachLimits::default())
            .unwrap();
        let params = client.attach_params("me".into());
        (reg, g, rx, params)
    }

    /// The unauthorized-connection table is process-wide and bounded; tests that take places in
    /// it run one at a time, as the ones in `connection.rs` do.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        crate::server::connection::test::UNAUTHORIZED_TESTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn slot(n: i32) -> crate::server::UnauthorizedID {
        super::admit_unauthorized(n, IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap()
    }

    /// What the owning `Connection` does with a path handed to it: takes it in (`join`, which
    /// tells the peer it is in) and passes it on.
    fn standin(
        mut rx: mpsc::UnboundedReceiver<AttachedPath>,
    ) -> mpsc::UnboundedReceiver<AttachedPath> {
        let (tx, out) = mpsc::unbounded_channel();
        hbb_common::tokio::spawn(async move {
            while let Some(p) = rx.recv().await {
                if let Ok(p) = crate::session::attach::join(p).await {
                    let _ = tx.send(p);
                }
            }
        });
        out
    }

    /// Runs the attach handling the connection does once it has seen the peer's init, on
    /// `served`, while the peer does `peer_side`. `true` when it ended without an error.
    async fn run_attach(
        reg: &Arc<Registry>,
        _n: i32,
        peer_side: impl std::future::Future<Output = Stream>,
        served: Stream,
    ) -> (bool, Stream) {
        let server = async move {
            let mut served = served;
            let first = served.next().await.expect("the init").expect("readable");
            let msg = Message::parse_from_bytes(&first).unwrap();
            let init = wire::multipath(&msg).unwrap().attach_init().clone();
            crate::session::attach::serve_stream(served, &init, reg, STEP_TIMEOUT, None).await
        };
        let (out, peer) = hbb_common::tokio::join!(server, peer_side);
        (out.is_ok(), peer)
    }

    #[tokio::test]
    async fn attach_joins_the_existing_session_and_starts_no_connection() {
        let _serial = serial();
        let (reg, _g, rx, params) = session(4);
        let mut rx = standin(rx);
        let handle = reg.lookup(&params.session_id).unwrap();
        let (served, mut peer) = pair().await;
        let (none, mut peer) = run_attach(
            &reg,
            9_002,
            async {
                let id = attach_client(&mut peer, &params, PathKind::Tcp, STEP_TIMEOUT).await.unwrap();
                assert_eq!(id, PathId(2));
                peer
            },
            served,
        )
        .await;
        // `None`: nothing was handed to `Connection::start`, so no second connection exists.
        assert!(none);
        // The stream went to the session that owns it: the right id, kind, and a live stream.
        let got = rx.recv().await.expect("handed to the session");
        assert_eq!((got.id, got.kind), (PathId(2), PathKind::Tcp));
        assert_eq!(handle.path_count(), 2);
        let mut path = got.stream;
        peer.send(&login()).await.unwrap();
        assert!(path.next().await.is_some(), "the delivered stream is the peer's");
    }

    #[tokio::test]
    async fn unknown_session_is_refused_and_typed() {
        let _serial = serial();
        let (reg, _g, mut rx, mut params) = session(4);
        params.session_id = SessionId::random();
        let (served, mut peer) = pair().await;
        let (none, peer_out) = run_attach(
            &reg,
            9_003,
            async {
                let e = attach_client(&mut peer, &params, PathKind::Tcp, STEP_TIMEOUT).await.unwrap_err();
                assert!(matches!(e, AttachFailure::Refused(Some(MpRefusal::MpRefusalUnknownSession))), "{e:?}");
                peer
            },
            served,
        )
        .await;
        assert!(none);
        drop(peer_out);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn bad_proof_is_refused_and_nothing_joins() {
        let _serial = serial();
        let (reg, _g, mut rx, mut params) = session(4);
        params.client_id = "someone else".into();
        let handle = reg.lookup(&params.session_id).unwrap();
        let (served, mut peer) = pair().await;
        let (none, _p) = run_attach(
            &reg,
            9_004,
            async {
                let e = attach_client(&mut peer, &params, PathKind::Tcp, STEP_TIMEOUT).await.unwrap_err();
                assert!(matches!(e, AttachFailure::Refused(Some(MpRefusal::MpRefusalBadProof))), "{e:?}");
                peer
            },
            served,
        )
        .await;
        assert!(none);
        assert!(rx.try_recv().is_err());
        assert_eq!(handle.path_count(), 1);
    }

    #[tokio::test]
    async fn a_replayed_hello_is_refused() {
        let _serial = serial();
        let (reg, _g, rx, params) = session(4);
        let mut rx = standin(rx);
        // First, an honest attach, with its hello kept.
        let (served, mut peer) = pair().await;
        let hello_msg = std::cell::RefCell::new(None);
        let (_n, _p) = run_attach(
            &reg,
            9_005,
            async {
                peer.send(&wire::attach_init(&params.session_id, params.version)).await.unwrap();
                let ch = peer.next().await.unwrap().unwrap();
                let ch = Message::parse_from_bytes(&ch).unwrap();
                let ch = wire::multipath(&ch).unwrap().attach_challenge();
                let challenge = <[u8; 32]>::try_from(&ch.challenge[..]).unwrap();
                let hello = crate::session::auth::make_hello(
                    &params.key, challenge, params.session_id, &params.client_id, PathKind::Tcp, params.version,
                );
                let m = wire::attach_hello(&hello);
                peer.send(&m).await.unwrap();
                let ack = Message::parse_from_bytes(&peer.next().await.unwrap().unwrap()).unwrap();
                assert!(wire::multipath(&ack).unwrap().attach_ack().accepted);
                *hello_msg.borrow_mut() = Some(m);
                peer
            },
            served,
        )
        .await;
        assert!(rx.recv().await.is_some());
        // Then the same hello on a new connection, which has a challenge of its own.
        let (served, mut peer2) = pair().await;
        let replay = hello_msg.borrow().clone().unwrap();
        let (none, _p) = run_attach(
            &reg,
            9_006,
            async {
                peer2.send(&wire::attach_init(&params.session_id, params.version)).await.unwrap();
                let _ch = peer2.next().await.unwrap().unwrap();
                peer2.send(&replay).await.unwrap();
                let ack = Message::parse_from_bytes(&peer2.next().await.unwrap().unwrap()).unwrap();
                let ack = wire::multipath(&ack).unwrap().attach_ack().clone();
                assert!(!ack.accepted);
                assert_eq!(ack.reason.enum_value(), Ok(MpRefusal::MpRefusalBadProof));
                peer2
            },
            served,
        )
        .await;
        assert!(none);
        assert!(rx.try_recv().is_err(), "the replay joined nothing");
    }

    #[tokio::test]
    async fn the_path_limit_is_enforced() {
        let _serial = serial();
        let (reg, _g, rx, params) = session(2); // the login path and one more
        let mut rx = standin(rx);
        let mut keep = Vec::new();
        for (n, ok) in [(9_007, true), (9_008, false)] {
            let (served, mut peer) = pair().await;
            let (_none, peer) = run_attach(
                &reg,
                n,
                async {
                    let r = attach_client(&mut peer, &params, PathKind::Udp, STEP_TIMEOUT).await;
                    match (ok, r) {
                        (true, Ok(id)) => assert_eq!(id, PathId(2)),
                        (false, Err(AttachFailure::Refused(Some(MpRefusal::MpRefusalLimit)))) => {}
                        (_, r) => panic!("unexpected {r:?}"),
                    }
                    peer
                },
                served,
            )
            .await;
            keep.push(peer);
        }
        assert!(rx.recv().await.is_some());
        sleep(Duration::from_millis(50)).await;
        assert!(rx.try_recv().is_err(), "only one extra path fits");
    }

    #[tokio::test]
    async fn a_session_that_ended_takes_no_attach() {
        let _serial = serial();
        let (reg, g, _rx, params) = session(4);
        drop(g); // the connection ended
        let (served, mut peer) = pair().await;
        let (none, _p) = run_attach(
            &reg,
            9_009,
            async {
                let e = attach_client(&mut peer, &params, PathKind::Tcp, STEP_TIMEOUT).await.unwrap_err();
                assert!(matches!(e, AttachFailure::Refused(Some(MpRefusal::MpRefusalUnknownSession))));
                peer
            },
            served,
        )
        .await;
        assert!(none);
    }

    #[tokio::test]
    async fn an_attach_that_goes_quiet_is_bounded_and_leaves_nothing_behind() {
        use crate::session::attach::serve;
        let _serial = serial();
        let (reg, _g, _rx, params) = session(4);
        let handle = reg.lookup(&params.session_id).unwrap();
        let (mut served, mut peer) = pair().await;
        // The peer sends init and then nothing: the hello never comes.
        peer.send(&wire::attach_init(&params.session_id, params.version)).await.unwrap();
        let first = served.next().await.unwrap().unwrap();
        let init = wire::multipath(&Message::parse_from_bytes(&first).unwrap()).unwrap().attach_init().clone();
        let t = std::time::Instant::now();
        let r = serve(&mut served, &init, &reg, Duration::from_millis(150)).await;
        assert!(r.is_err(), "no hello in time");
        assert!(t.elapsed() < Duration::from_secs(5));
        assert_eq!(handle.outstanding_challenges(), 0, "the challenge was not left behind");
        assert_eq!(handle.path_count(), 1, "nothing was reserved");
    }

    #[tokio::test]
    async fn the_registry_has_a_cap_on_sessions() {
        let reg = Registry::with_cap(2);
        let mut keep = Vec::new();
        for _ in 0..2 {
            let client = ClientBind::start(1, 1).unwrap();
            let bind = wire::multipath(&client.message()).unwrap().bind().clone();
            let bound = server_accept(1, 1, false, &bind).unwrap();
            keep.push(reg.register(bound, "me".into(), 1, 4, PathKind::Tcp, AttachLimits::default()).unwrap());
        }
        let client = ClientBind::start(1, 1).unwrap();
        let bind = wire::multipath(&client.message()).unwrap().bind().clone();
        let bound = server_accept(1, 1, false, &bind).unwrap();
        let full = reg.register(bound, "me".into(), 1, 4, PathKind::Tcp, AttachLimits::default());
        assert_eq!(full.err(), Some(crate::session::registry::RegisterError::Full));
        keep.pop(); // one session ends: room again
        let bound = server_accept(1, 1, false, &bind).unwrap();
        assert!(reg.register(bound, "me".into(), 1, 4, PathKind::Tcp, AttachLimits::default()).is_ok());
    }

    #[tokio::test]
    async fn a_closed_session_gets_no_path_even_from_a_handle_taken_before() {
        let _serial = serial();
        let (reg, g, _rx, params) = session(4);
        let handle = reg.lookup(&params.session_id).unwrap();
        let (served, _peer) = pair().await;
        let id = handle.reserve(PathKind::Tcp).unwrap();
        drop(g); // the session closes between the reservation and the hand-over
        assert!(handle.deliver(id, PathKind::Tcp, served, None).is_err());
        assert_eq!(handle.reserve(PathKind::Tcp), Err(crate::session::auth::AttachError::SessionMismatch));
        assert_eq!(handle.path_count(), 1, "the failed hand-over freed its place");
    }

    // ---- the real accept path, from the controller's side ----

    use base::message_proto::{message, login_response};
    use hbb_common::sodiumoxide::crypto::sign;

    /// The real server accept path (`create_tcp_connection`: identity handshake, then the
    /// connection) on one end of a loopback pair; the other end is the controller's stream.
    async fn accepted(secure: bool) -> (Stream, hbb_common::tokio::task::JoinHandle<()>) {
        let (served, peer) = pair().await;
        let server = super::new_for_test();
        let addr: std::net::SocketAddr = "127.0.0.1:50999".parse().unwrap();
        let task = hbb_common::tokio::spawn(async move {
            let _ = super::create_tcp_connection(server, served, addr, secure, Default::default()).await;
        });
        (peer, task)
    }

    /// A controller's login for a peer id that is not this one: answered at once by the
    /// connection's login handling with "Offline", which is how the test sees it arrived.
    fn login_for_nobody() -> Message {
        let mut lr = LoginRequest::new();
        lr.username = "999999999".into();
        lr.my_id = "controller".into();
        let mut m = Message::new();
        m.set_login_request(lr);
        m
    }

    async fn first_message(peer: &mut Stream) -> Message {
        message_within(peer, 5000).await
    }

    /// The Hash is sent as soon as the connection opens: it must not wait on anything the
    /// controller sends (a controller sends its login only after it).
    async fn the_hash(peer: &mut Stream) {
        assert!(
            matches!(message_within(peer, 700).await.union, Some(message::Union::Hash(_))),
            "the Hash comes first, at once"
        );
    }

    async fn message_within(peer: &mut Stream, ms: u64) -> Message {
        let b = hbb_common::timeout(ms, peer.next())
            .await
            .expect("the controlled side speaks first, in time")
            .expect("not closed")
            .expect("readable");
        Message::parse_from_bytes(&b).unwrap()
    }

    /// The login's answer, past the probes the connection sends on its own.
    async fn login_answer(peer: &mut Stream) -> String {
        for _ in 0..10 {
            match first_message(peer).await.union {
                Some(message::Union::LoginResponse(lr)) => {
                    return match lr.union {
                        Some(login_response::Union::Error(e)) => e,
                        other => panic!("{other:?}"),
                    }
                }
                Some(message::Union::TestDelay(_)) => continue,
                other => panic!("{other:?}"),
            }
        }
        panic!("no answer to the login");
    }

    // The case the field test found: the controlled side's connection speaks first (its Hash),
    // and the controller sends its login only after it. Nothing on the accept path may wait for
    // the controller's first message.
    #[tokio::test]
    async fn an_unsecured_controller_gets_the_hash_first_and_its_login_arrives() {
        let _serial = serial();
        let (mut peer, task) = accepted(false).await;
        the_hash(&mut peer).await;
        peer.send(&login_for_nobody()).await.unwrap();
        assert_eq!(login_answer(&mut peer).await, crate::client::LOGIN_MSG_OFFLINE);
        drop(peer);
        let _ = hbb_common::timeout(5000, task).await;
    }

    #[tokio::test]
    async fn a_secured_controller_gets_the_hash_first_and_its_login_arrives() {
        let _serial = serial();
        // A root that vouches for this machine's key, as the rendezvous server does.
        let (root_pk, root_sk) = sign::gen_keypair();
        let (_, my_pk) = hbb_common::config::Config::get_key_pair();
        let signed = sign::sign(
            &hbb_common::rendezvous_proto::IdPk {
                id: hbb_common::config::Config::get_id(),
                pk: hbb_common::bytes::Bytes::from(my_pk),
                ..Default::default()
            }
            .write_to_bytes()
            .unwrap(),
            &root_sk,
        );
        let (mut peer, task) = accepted(true).await;
        let pk = crate::client::Client::secure_connection(
            &hbb_common::config::Config::get_id(),
            signed,
            &crate::common::encode64(root_pk.0),
            &mut peer,
        )
        .await
        .expect("the handshake");
        assert!(pk.is_some() && peer.is_secured(), "the stream is keyed");
        the_hash(&mut peer).await;
        peer.send(&login_for_nobody()).await.unwrap();
        assert_eq!(login_answer(&mut peer).await, crate::client::LOGIN_MSG_OFFLINE);
        drop(peer);
        let _ = hbb_common::timeout(5000, task).await;
    }

    // A further path says it is one instead of logging in; the connection that took it hands the
    // stream to the session, whatever the controlled side said first.
    #[tokio::test]
    async fn an_attach_through_the_real_accept_path_reaches_the_session() {
        let _serial = serial();
        let (_reg, rx, params) = {
            // The global registry, as the real connection uses.
            let client = ClientBind::start(1, 1).unwrap();
            let bind = wire::multipath(&client.message()).unwrap().bind().clone();
            let bound = server_accept(1, 1, false, &bind).unwrap();
            let (g, rx) = crate::session::registry::global()
                .register(bound, "me".into(), 7, 4, PathKind::Tcp, AttachLimits::default())
                .unwrap();
            (g, rx, client.attach_params("me".into()))
        };
        let mut rx = standin(rx);
        let (mut peer, task) = accepted(false).await;
        // The Hash is in front of the attach reply; the client passes it over.
        let id = attach_client(&mut peer, &params, PathKind::Tcp, STEP_TIMEOUT).await.unwrap();
        assert_eq!(id, PathId(2));
        let got = rx.recv().await.expect("handed to the session");
        assert_eq!((got.id, got.kind), (PathId(2), PathKind::Tcp));
        drop(peer);
        let _ = hbb_common::timeout(5000, task).await;
    }

    // Anything that is not an attach request is a login connection, however it starts.
    #[tokio::test]
    async fn only_an_attach_init_before_login_is_an_attach() {
        let _serial = serial();
        let (mut peer, task) = accepted(false).await;
        the_hash(&mut peer).await;
        // A bind (a multipath message, but not an attach) before login does not hand anything over.
        let bind = wire::bind(&SessionId::random(), &crate::session::auth::SessionSecret::random(), 1);
        peer.send(&bind).await.unwrap();
        peer.send(&login_for_nobody()).await.unwrap();
        assert_eq!(login_answer(&mut peer).await, crate::client::LOGIN_MSG_OFFLINE);
        drop(peer);
        let _ = hbb_common::timeout(5000, task).await;
    }

    // ---- a late leg, secured as the controlled side expects, attached and switched to ----

    use crate::session::{
        attach::LegIo,
        mux::{MuxEvent, Role, SessionMux},
    };
    use hbb_common::{bytes::Bytes, tokio::time::timeout};

    /// The controller's secure handshake on a leg, as the leg code does it, against the real
    /// server's `identity_handshake`.
    async fn secure_as_controller(leg: &mut Stream) {
        let (root_pk, root_sk) = sign::gen_keypair();
        let (_, my_pk) = hbb_common::config::Config::get_key_pair();
        let signed = sign::sign(
            &hbb_common::rendezvous_proto::IdPk {
                id: hbb_common::config::Config::get_id(),
                pk: hbb_common::bytes::Bytes::from(my_pk),
                ..Default::default()
            }
            .write_to_bytes()
            .unwrap(),
            &root_sk,
        );
        let pk = crate::client::Client::secure_connection(
            &hbb_common::config::Config::get_id(),
            signed,
            &crate::common::encode64(root_pk.0),
            leg,
        )
        .await
        .expect("handshake");
        assert!(pk.is_some() && leg.is_secured(), "the leg is keyed");
    }

    async fn read_n(m: &mut SessionMux, n: usize) -> Vec<String> {
        let mut v = Vec::new();
        while v.len() < n {
            let b = timeout(Duration::from_secs(5), m.next()).await.expect("in time").unwrap().unwrap();
            v.push(String::from_utf8(b.to_vec()).unwrap());
        }
        v
    }

    /// A session whose first path is a relay-like keyed pair, then a late leg (`late`, the
    /// controller's end, already handed to the real accept path by `serve_late`) that is secured,
    /// attached through the real accept path and `Connection`, and switched to. What this covers:
    /// the leg's handshake, attach_init through attach_challenge to the ack on a keyed stream, the
    /// hand-over, both muxes taking the path, and the marker switch of both directions with data
    /// flowing across it. What it does not: the controlled side's login (the session is
    /// registered directly) and the race.
    async fn late_leg_switch(mut late: LegIo, kind: PathKind, serve_late: hbb_common::tokio::task::JoinHandle<()>) {
        use hbb_common::sodiumoxide::crypto::secretbox;
        // The session and its login path.
        let client = ClientBind::start(1, 1).unwrap();
        let bind = wire::multipath(&client.message()).unwrap().bind().clone();
        let bound = server_accept(1, 1, false, &bind).unwrap();
        let (_g, rx) = crate::session::registry::global()
            .register(bound, "me".into(), 7, 4, PathKind::Relay, AttachLimits::default())
            .unwrap();
        let mut rx = standin(rx);
        let params = client.attach_params("me".into());
        let (mut s_main, mut c_main) = pair().await;
        let key = secretbox::gen_key();
        s_main.set_key(key.clone());
        c_main.set_key(key);
        let (ec, mut ecr) = mpsc::unbounded_channel();
        let (es, mut esr) = mpsc::unbounded_channel();
        let mut c = SessionMux::new(Role::Client, PathKind::Relay, c_main, ec);
        let mut sv = SessionMux::new(Role::Server, PathKind::Relay, s_main, es);

        secure_as_controller(&mut late.stream).await;
        let id = attach_client(&mut late, &params, kind, STEP_TIMEOUT).await.expect("attach");
        assert_eq!(id, PathId(2));
        let joined = timeout(Duration::from_secs(5), rx.recv()).await.unwrap().expect("handed over");
        assert_eq!((joined.id, joined.kind), (PathId(2), kind));
        sv.add_path(joined.id, joined.kind, joined.stream, Some(Box::new(joined.slot)));
        c.add_path(id, kind, late, None);

        // Data across the switch, both ways, once and in order.
        for i in 0..40 {
            c.send_bytes(Bytes::from(format!("c{i}"))).await.unwrap();
            sv.send_bytes(Bytes::from(format!("s{i}"))).await.unwrap();
            hbb_common::tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let got_s = read_n(&mut sv, 40).await;
        let got_c = read_n(&mut c, 40).await;
        assert_eq!(got_s, (0..40).map(|i| format!("c{i}")).collect::<Vec<_>>());
        assert_eq!(got_c, (0..40).map(|i| format!("s{i}")).collect::<Vec<_>>());
        for (who, r) in [("client", &mut ecr), ("server", &mut esr)] {
            let mut out = false;
            let mut inn = false;
            while let Ok(Some(e)) = timeout(Duration::from_millis(500), r.recv()).await {
                out |= matches!(e, MuxEvent::OutSwitched { .. });
                inn |= matches!(e, MuxEvent::InSwitched { .. });
                if out && inn {
                    break;
                }
            }
            assert!(out && inn, "{who} switched both directions (out {out}, in {inn})");
        }
        drop((c, sv));
        serve_late.abort();
    }

    #[tokio::test]
    async fn a_late_tcp_leg_is_secured_attached_and_switched_to() {
        let _serial = serial();
        let (leg, task) = accepted(true).await;
        late_leg_switch(LegIo::new(leg, None), PathKind::Tcp, task).await;
    }

    #[tokio::test]
    async fn a_late_kcp_leg_is_secured_attached_and_switched_to() {
        use hbb_common::tokio::net::UdpSocket;
        let _serial = serial();
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        a.connect(b.local_addr().unwrap()).await.unwrap();
        b.connect(a.local_addr().unwrap()).await.unwrap();
        let (acc, con) = hbb_common::tokio::join!(
            crate::kcp_stream::KcpStream::accept(Arc::new(b), Duration::from_secs(5), None),
            crate::kcp_stream::KcpStream::connect(Arc::new(a), Duration::from_secs(5))
        );
        let ((kcp_s, served), (kcp_c, leg)) = (
            acc.map(|(k, s)| (k, s)).expect("accept"),
            con.map(|(k, s)| (k, s)).expect("connect"),
        );
        let server = super::new_for_test();
        let addr: std::net::SocketAddr = "127.0.0.1:50998".parse().unwrap();
        let task = hbb_common::tokio::spawn(async move {
            let _keep = kcp_s;
            let _ = super::create_tcp_connection(server, served, addr, true, Default::default()).await;
        });
        late_leg_switch(LegIo::new(leg, Some(kcp_c)), PathKind::Udp, task).await;
    }

    // ---- a stream handed over as a path is not closed by the connection that took it ----

    use crate::session::registry::Closer;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A `Closer` that counts how many times the transport was told to end (a WebRTC peer
    /// connection is what it stands for in production).
    fn counting_closer() -> (Closer, Arc<AtomicUsize>) {
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        (
            Closer::new(move || {
                Box::pin(async move {
                    n2.fetch_add(1, Ordering::SeqCst);
                })
            }),
            n,
        )
    }

    async fn accepted_with_closer(
        closer: &Closer,
    ) -> (Stream, hbb_common::tokio::task::JoinHandle<()>) {
        let (served, peer) = pair().await;
        let server = super::new_for_test();
        let addr: std::net::SocketAddr = "127.0.0.1:50997".parse().unwrap();
        let mut meta = super::ConnectionMeta::default();
        meta.closer = Some(closer.clone());
        let task = hbb_common::tokio::spawn(async move {
            let _ = super::create_tcp_connection(server, served, addr, false, meta).await;
        });
        (peer, task)
    }

    #[tokio::test]
    async fn a_handed_over_stream_keeps_its_transport_until_the_path_ends() {
        let _serial = serial();
        let client = ClientBind::start(1, 1).unwrap();
        let bind = wire::multipath(&client.message()).unwrap().bind().clone();
        let bound = server_accept(1, 1, false, &bind).unwrap();
        let (_g, rx) = crate::session::registry::global()
            .register(bound, "me".into(), 7, 4, PathKind::Tcp, AttachLimits::default())
            .unwrap();
        let mut rx = standin(rx);
        let params = client.attach_params("me".into());
        let (closer, closed) = counting_closer();
        let (mut peer, task) = accepted_with_closer(&closer).await;
        attach_client(&mut peer, &params, PathKind::Tcp, STEP_TIMEOUT).await.unwrap();
        let path = rx.recv().await.expect("handed over");
        // The connection that took the stream has finished with it and returned, as the
        // mediator's wrapper sees it: this is where the transport used to be closed.
        timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        closer.run().await;
        assert_eq!(closed.load(Ordering::SeqCst), 0, "the handed-over transport was left alone");
        // The path is alive: the peer still reaches it.
        peer.send(&login()).await.unwrap();
        let mut stream = path.stream;
        assert!(stream.next().await.is_some());
        // Ending the path ends the transport, once.
        hbb_common::tokio::task::yield_now().await;
        drop(path.slot);
        for _ in 0..50 {
            if closed.load(Ordering::SeqCst) == 1 {
                break;
            }
            hbb_common::tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(closed.load(Ordering::SeqCst), 1, "the path's end closes its transport");
    }

    #[tokio::test]
    async fn a_refused_attach_leaves_the_transport_to_its_accepter() {
        let _serial = serial();
        let client = ClientBind::start(1, 1).unwrap();
        let mut params = client.attach_params("me".into());
        params.session_id = SessionId::random(); // no such session
        let (closer, closed) = counting_closer();
        let (mut peer, task) = accepted_with_closer(&closer).await;
        let e = attach_client(&mut peer, &params, PathKind::Tcp, STEP_TIMEOUT).await.unwrap_err();
        assert!(matches!(e, AttachFailure::Refused(_)));
        timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        assert_eq!(closed.load(Ordering::SeqCst), 0, "not run by the connection");
        closer.run().await; // what the accepter does when the connection returns
        closer.run().await;
        assert_eq!(closed.load(Ordering::SeqCst), 1, "run once, by the accepter");
    }

    #[tokio::test]
    async fn a_login_connection_leaves_the_closer_to_its_accepter_too() {
        let _serial = serial();
        let (closer, closed) = counting_closer();
        let (mut peer, task) = accepted_with_closer(&closer).await;
        the_hash(&mut peer).await;
        drop(peer);
        timeout(Duration::from_secs(10), task).await.unwrap().unwrap();
        assert_eq!(closed.load(Ordering::SeqCst), 0);
        closer.run().await;
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }
}
