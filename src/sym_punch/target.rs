//! The target's (T role, a cone NAT) half of a symmetric punch: the spray socket and its mapping,
//! the answer, the hints that come back by the server, the T engine, and the KCP accept on the
//! socket that was hit. The answer is sent by a callback and the hints are fed by `HINT_ROUTES`,
//! so this runs against a stand-in for the server.

use super::{
    classify::NatClass,
    s_side::{default_stun_query, hint_window, StunQuery},
    stun,
    t_side::{self, Hint, Outcome, Params},
    wire::{self, SymAnswer, SymHole},
};
use hbb_common::{
    anyhow::{anyhow, bail},
    log,
    tokio::{net::UdpSocket, sync::mpsc},
    ResultType,
};
use std::{
    collections::HashMap,
    future::Future,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

/// Hints a session's channel holds; the engine takes `t_side::MAX_HINTS` of them and drops more.
const HINT_QUEUE: usize = 8;

/// The sessions waiting for hints, by tid. Bounded by the answer slots, which a session holds
/// for as long as it is in here.
pub static HINT_ROUTES: HintRoutes = HintRoutes(Mutex::new(None));

pub struct HintRoutes(Mutex<Option<HashMap<u64, (mpsc::Sender<Hint>, u16)>>>);

/// Takes a session's route away when dropped.
pub struct RouteGuard(u64);

impl Drop for RouteGuard {
    fn drop(&mut self) {
        if let Some(routes) = HINT_ROUTES.0.lock().unwrap().as_mut() {
            routes.remove(&self.0);
        }
    }
}

impl HintRoutes {
    /// Start taking hints for `tid`; `window` is the request's, which the rounds' windows derive
    /// from as S's do.
    pub fn register(&self, tid: u64, window: u8) -> (mpsc::Receiver<Hint>, RouteGuard) {
        let (tx, rx) = mpsc::channel(HINT_QUEUE);
        self.0
            .lock()
            .unwrap()
            .get_or_insert_with(Default::default)
            .insert(tid, (tx, u16::from(window)));
        (rx, RouteGuard(tid))
    }

    /// Hand a `sym` hint (an `IceCandidate`'s text) to its session. False for anything that is
    /// not a well-formed hint of a session waiting for one.
    pub fn route(&self, candidate: &str) -> bool {
        let Some(hint) = wire::Hint::parse(candidate) else {
            return false;
        };
        let routes = self.0.lock().unwrap();
        let Some((tx, window)) = routes
            .as_ref()
            .and_then(|r| r.get(&u64::from_be_bytes(hint.tid)))
        else {
            return false;
        };
        tx.try_send(Hint {
            port: hint.port,
            round: hint.round,
            window: hint_window(*window, hint.round, false),
        })
        .is_ok()
    }
}

/// Whether `ip` is one to spray at on a server's word: a public IPv4 one.
pub fn sprayable(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        // 100.64.0.0/10: carrier-grade NAT space
        || (o[0] == 100 && (o[1] & 0xc0) == 0x40)
        // 192.0.0.0/24 and 240.0.0.0/4
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || o[0] >= 240)
}

/// The socket a hit was made on and the controller's address as it saw it.
pub struct Served {
    pub socket: Arc<UdpSocket>,
    pub peer: SocketAddr,
    pub outcome: Outcome,
}

/// Everything but the request: the answer's carrier and the hooks a test replaces.
pub struct TargetEnv {
    /// STUN servers; empty for the configured ones.
    pub servers: Vec<String>,
    /// STUN hook; `None` for the real one.
    pub stun: Option<StunQuery>,
    /// How long the session may take, from the start of the engine.
    pub session: Duration,
}

impl Default for TargetEnv {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            stun: None,
            session: t_side::SESSION_DEADLINE,
        }
    }
}

/// Bind the spray socket, learn its mapping (we are a cone: one answer says it), register for
/// the hints, send the answer with `answer`, and run the engine on `controller` (the IP the
/// server vouched for). `Ok` only on a hit.
pub async fn serve<F, Fut>(
    hole: &SymHole,
    controller: IpAddr,
    env: TargetEnv,
    answer: F,
) -> ResultType<Served>
where
    F: FnOnce(SymAnswer) -> Fut,
    Fut: Future<Output = ResultType<()>>,
{
    let peer_class = wire::class_from_wire(hole.class)
        .filter(|c| matches!(c, NatClass::EasyInc | NatClass::EasyDec))
        .ok_or_else(|| anyhow!("the controller is not an easy symmetric NAT"))?;
    let socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
    let servers = if env.servers.is_empty() {
        stun::stun_servers()
    } else {
        env.servers
    };
    let stun_query = env.stun.unwrap_or_else(default_stun_query);
    let mapped = stun_query(Arc::clone(&socket), servers).await?;
    let SocketAddr::V4(mapped) = mapped else {
        bail!("the spray socket's mapping is not an IPv4 one");
    };
    let answer_field = SymAnswer::new(NatClass::Cone, *mapped.ip(), mapped.port())
        .ok_or_else(|| anyhow!("no usable mapping"))?;
    let tid = u64::from_be_bytes(hole.tid);
    // The route first: the controller's first hint may be on its way before the answer is out.
    let (hints, _route) = HINT_ROUTES.register(tid, hole.window);
    answer(answer_field).await?;
    let mut params = Params::new(controller, tid, peer_class);
    params.deadline = env.session;
    let outcome = t_side::run(&socket, &params, hints).await?;
    match outcome.hit {
        Some(peer) => {
            log::info!(
                "sym punch: hit by {peer} after {} hint(s), {} spray packets",
                outcome.hints_accepted,
                outcome.spray_sent
            );
            Ok(Served {
                socket,
                peer,
                outcome,
            })
        }
        None => bail!(
            "sym punch: no hit, {} hint(s), {} spray packets",
            outcome.hints_accepted,
            outcome.spray_sent
        ),
    }
}

/// The KCP session over a hit socket, as the classic UDP target does it: connect to the peer, the
/// punch handshake as the listener, then accept.
pub async fn accept_kcp(
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    timeout: Duration,
) -> ResultType<(crate::kcp_stream::KcpStream, hbb_common::Stream)> {
    socket.connect(peer).await?;
    let init_packet = crate::punch_udp(Arc::clone(&socket), true).await?;
    crate::kcp_stream::KcpStream::accept(socket, timeout, init_packet).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_ipv4_is_sprayed_at() {
        for ip in [
            [10, 0, 0, 1],
            [172, 16, 0, 1],
            [192, 168, 1, 1],
            [127, 0, 0, 1],
            [169, 254, 1, 1],
            [0, 0, 0, 0],
            [255, 255, 255, 255],
            [224, 0, 0, 1],
            [100, 64, 0, 1],
            [100, 127, 255, 254],
            [198, 51, 100, 1],
            [192, 0, 0, 1],
            [240, 0, 0, 1],
        ] {
            assert!(!sprayable(Ipv4Addr::from(ip)), "{ip:?}");
        }
        for ip in [
            [8, 8, 8, 8],
            [100, 63, 0, 1],
            [100, 128, 0, 1],
            [1, 1, 1, 1],
            [223, 255, 0, 1],
        ] {
            assert!(sprayable(Ipv4Addr::from(ip)), "{ip:?}");
        }
    }

    #[tokio::test]
    async fn hints_reach_their_session_only() {
        let routes = &HINT_ROUTES;
        let tid = 0x7a11_0000_0000_0001u64;
        let cand = |tid: u64, round: u8, port: u16| {
            wire::Hint {
                tid: tid.to_be_bytes(),
                round,
                port,
            }
            .to_candidate()
        };
        assert!(!routes.route(&cand(tid, 1, 5000)), "no session yet");
        let (mut rx, guard) = routes.register(tid, 16);
        assert!(routes.route(&cand(tid, 1, 5000)));
        assert!(routes.route(&cand(tid, 2, 5100)));
        assert!(!routes.route(&cand(tid + 1, 1, 5000)), "another session's");
        assert!(!routes.route("sym1 nonsense"), "not a hint");
        assert_eq!(
            rx.recv().await,
            Some(Hint {
                port: 5000,
                round: 1,
                window: 16
            })
        );
        // the window follows the request's, doubled per round as S's is
        assert_eq!(
            rx.recv().await,
            Some(Hint {
                port: 5100,
                round: 2,
                window: 32
            })
        );
        drop(guard);
        assert!(
            !routes.route(&cand(tid, 3, 5200)),
            "route is gone with its guard"
        );
    }

    #[tokio::test]
    async fn hint_queue_is_bounded() {
        let tid = 0x7a11_0000_0000_0002u64;
        let (_rx, _guard) = HINT_ROUTES.register(tid, 16);
        let sent = (0..20)
            .filter(|i| {
                HINT_ROUTES.route(
                    &wire::Hint {
                        tid: tid.to_be_bytes(),
                        round: 1 + (i % 4) as u8,
                        port: 6000 + *i as u16,
                    }
                    .to_candidate(),
                )
            })
            .count();
        assert_eq!(sent, HINT_QUEUE);
    }
}
