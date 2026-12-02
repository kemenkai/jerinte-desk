//! A minimal RFC 5389 Binding client over a caller-owned UDP socket, and the STUN server list.
//!
//! The caller owns the socket on purpose: the mapped port of a flow is only meaningful for the
//! socket that made it, and the punch asks the very socket it punches with.

use base::config::keys;
use hbb_common::{config::Config, rand::RngCore, tokio, tokio::net::UdpSocket};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

const COOKIE: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const ATTR_MAPPED: u16 = 0x0001;
const ATTR_XOR_MAPPED: u16 = 0x0020;
const HEADER_LEN: usize = 20;
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(1);

/// Per-attempt wait and extra attempts used by the NAT test.
pub const TRY_TIMEOUT: Duration = Duration::from_millis(400);
pub const RETRIES: u32 = 1;
/// Servers asked per sample run.
pub const MAX_ANSWERS: usize = 5;

/// Servers reachable from the office network (answers verified in the field), in query order.
pub const DEFAULT_STUN_SERVERS: [&str; 6] = [
    "stun.chat.bilibili.com:3478",
    "stun.hitv.com:3478",
    "stun.cdnbye.com:3478",
    "stun.l.google.com:19302",
    "stun.cloudflare.com:3478",
    "stun.sipgate.net:3478",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StunAnswer {
    pub server: String,
    pub mapped: SocketAddr,
}

/// `host:port` entries of a comma-separated list; the port defaults to 3478.
fn parse_hostports(list: &str) -> Vec<String> {
    list.split(',')
        .map(|s| s.trim().trim_start_matches("//"))
        .filter(|s| !s.is_empty())
        .map(|s| {
            let has_port = if s.starts_with('[') {
                s.contains("]:")
            } else {
                s.matches(':').count() == 1
            };
            if has_port {
                s.to_owned()
            } else {
                format!("{s}:3478")
            }
        })
        .collect()
}

/// The `stun:` entries of an `ice-servers` value (`stuns:` and `turn:` are not plain UDP STUN).
pub fn ice_stun_entries(ice_servers: &str) -> Vec<String> {
    let stun: Vec<&str> = ice_servers
        .split(',')
        .filter_map(|u| u.trim().strip_prefix("stun:"))
        .collect();
    parse_hostports(&stun.join(","))
}

/// The list to query: `stun-servers` if set, else the defaults; then the ICE `stun:` entries;
/// duplicates dropped, first occurrence wins.
pub fn merge_servers(stun_servers_opt: &str, ice_servers: &str) -> Vec<String> {
    let mut list = parse_hostports(stun_servers_opt);
    if list.is_empty() {
        list = DEFAULT_STUN_SERVERS.iter().map(|s| s.to_string()).collect();
    }
    list.extend(ice_stun_entries(ice_servers));
    let mut seen = std::collections::HashSet::new();
    list.retain(|s| seen.insert(s.to_ascii_lowercase()));
    list
}

/// The configured list, read from the options.
pub fn stun_servers() -> Vec<String> {
    merge_servers(
        &Config::get_option(keys::OPTION_STUN_SERVERS),
        &Config::get_option(keys::OPTION_ICE_SERVERS),
    )
}

fn build_request(tid: &[u8; 12]) -> [u8; HEADER_LEN] {
    let mut b = [0u8; HEADER_LEN];
    b[..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    // message length 0
    b[4..8].copy_from_slice(&COOKIE.to_be_bytes());
    b[8..].copy_from_slice(tid);
    b
}

fn decode_addr(v: &[u8], xor: bool, tid: &[u8; 12]) -> Option<SocketAddr> {
    if v.len() < 4 {
        return None;
    }
    let cookie = COOKIE.to_be_bytes();
    let mut port = u16::from_be_bytes([v[2], v[3]]);
    if xor {
        port ^= (COOKIE >> 16) as u16;
    }
    match v[1] {
        1 if v.len() >= 8 => {
            let mut o: [u8; 4] = v[4..8].try_into().ok()?;
            if xor {
                o.iter_mut().zip(cookie).for_each(|(a, k)| *a ^= k);
            }
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(o)), port))
        }
        2 if v.len() >= 20 => {
            let mut o: [u8; 16] = v[4..20].try_into().ok()?;
            if xor {
                let key: Vec<u8> = cookie.iter().chain(tid.iter()).copied().collect();
                o.iter_mut().zip(key).for_each(|(a, k)| *a ^= k);
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(o)), port))
        }
        _ => None,
    }
}

/// The mapped address of a Binding success response to `tid`; XOR-MAPPED-ADDRESS is preferred.
fn parse_response(buf: &[u8], tid: &[u8; 12]) -> Option<SocketAddr> {
    if buf.len() < HEADER_LEN || buf[..2] != BINDING_SUCCESS.to_be_bytes() || buf[8..20] != tid[..] {
        return None;
    }
    let body_len = usize::from(u16::from_be_bytes([buf[2], buf[3]]));
    let body = buf.get(HEADER_LEN..HEADER_LEN + body_len)?;
    let (mut xor, mut plain) = (None, None);
    let mut rest = body;
    while rest.len() >= 4 {
        let ty = u16::from_be_bytes([rest[0], rest[1]]);
        let len = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
        let value = rest.get(4..4 + len)?;
        match ty {
            ATTR_XOR_MAPPED => xor = xor.or(decode_addr(value, true, tid)),
            ATTR_MAPPED => plain = plain.or(decode_addr(value, false, tid)),
            _ => {}
        }
        rest = rest.get(4 + len.div_ceil(4) * 4..).unwrap_or(&[]);
    }
    xor.or(plain)
}

/// One Binding request to `server`, re-sent on the same flow (same transaction id) up to
/// `retries` more times, `per_try` apart. Datagrams from elsewhere or with another transaction
/// id are ignored.
pub async fn binding_request(
    sock: &UdpSocket,
    server: SocketAddr,
    per_try: Duration,
    retries: u32,
) -> io::Result<SocketAddr> {
    let mut tid = [0u8; 12];
    hbb_common::rand::thread_rng().fill_bytes(&mut tid);
    let req = build_request(&tid);
    let mut buf = [0u8; 1500];
    for _ in 0..=retries {
        sock.send_to(&req, server).await?;
        let deadline = tokio::time::Instant::now() + per_try;
        while let Ok(r) = tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await {
            let (n, from) = r?;
            if from == server {
                if let Some(addr) = parse_response(&buf[..n], &tid) {
                    return Ok(addr);
                }
            }
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

async fn resolve(server: &str, want_v4: bool) -> Option<SocketAddr> {
    let mut it = tokio::time::timeout(RESOLVE_TIMEOUT, tokio::net::lookup_host(server))
        .await
        .ok()?
        .ok()?;
    it.find(|a| a.is_ipv4() == want_v4)
}

/// Ask `servers` in order, one after the other (so the NAT's port counter advances by one per
/// answer), until `max_answers` have answered. Unresolvable or silent servers are skipped.
pub async fn sample(
    sock: &UdpSocket,
    servers: &[String],
    max_answers: usize,
    per_try: Duration,
    retries: u32,
) -> Vec<StunAnswer> {
    let want_v4 = sock.local_addr().map(|a| a.is_ipv4()).unwrap_or(true);
    let mut out = Vec::new();
    for s in servers {
        if out.len() >= max_answers {
            break;
        }
        let Some(addr) = resolve(s, want_v4).await else {
            continue;
        };
        match binding_request(sock, addr, per_try, retries).await {
            Ok(mapped) => out.push(StunAnswer { server: s.clone(), mapped }),
            Err(e) => hbb_common::log::trace!("stun {s}: {e}"),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    fn response(req: &[u8], mapped: SocketAddr, xor: bool, tid_override: Option<[u8; 12]>) -> Vec<u8> {
        let tid: [u8; 12] = tid_override.unwrap_or_else(|| req[8..20].try_into().unwrap());
        let SocketAddr::V4(v4) = mapped else { panic!("v4 only") };
        let (ty, mut port, mut ip) = (
            if xor { ATTR_XOR_MAPPED } else { ATTR_MAPPED },
            v4.port(),
            v4.ip().octets(),
        );
        if xor {
            port ^= (COOKIE >> 16) as u16;
            ip.iter_mut().zip(COOKIE.to_be_bytes()).for_each(|(a, k)| *a ^= k);
        }
        let mut v = vec![0, 1];
        v.extend(port.to_be_bytes());
        v.extend(ip);
        let mut m = BINDING_SUCCESS.to_be_bytes().to_vec();
        m.extend(((4 + v.len()) as u16).to_be_bytes());
        m.extend(COOKIE.to_be_bytes());
        m.extend(tid);
        m.extend(ty.to_be_bytes());
        m.extend((v.len() as u16).to_be_bytes());
        m.extend(v);
        m
    }

    #[derive(Clone, Copy)]
    enum Mode {
        Xor,
        Plain,
        /// answer a wrong transaction id first, then the right one
        WrongTidFirst,
        /// swallow the first request
        DropFirst,
        Silent,
    }

    /// A fake STUN server on loopback; it reports `report` as the mapped address.
    async fn fake(mode: Mode, report: SocketAddr) -> (SocketAddr, Arc<AtomicUsize>) {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        let seen = Arc::new(AtomicUsize::new(0));
        let n = seen.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            loop {
                let Ok((len, from)) = sock.recv_from(&mut buf).await else { return };
                // Loopback ports are shared with parallel tests (the sym_punch engines spray
                // 16-byte packets at neighbouring ports): only a STUN header counts.
                if len < 20 {
                    continue;
                }
                let k = n.fetch_add(1, Ordering::SeqCst);
                let req = &buf[..len];
                match mode {
                    Mode::Silent => {}
                    Mode::DropFirst if k == 0 => {}
                    Mode::WrongTidFirst => {
                        let _ = sock.send_to(&response(req, report, true, Some([9; 12])), from).await;
                        let _ = sock.send_to(&response(req, report, true, None), from).await;
                    }
                    Mode::Plain => {
                        let _ = sock.send_to(&response(req, report, false, None), from).await;
                    }
                    _ => {
                        let _ = sock.send_to(&response(req, report, true, None), from).await;
                    }
                }
            }
        });
        (addr, seen)
    }

    fn mapped(port: u16) -> SocketAddr {
        SocketAddr::new("203.0.113.7".parse().unwrap(), port)
    }

    const T: Duration = Duration::from_millis(150);

    #[tokio::test]
    async fn xor_and_plain_mapped_address() {
        let c = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for mode in [Mode::Xor, Mode::Plain] {
            let (srv, _) = fake(mode, mapped(40001)).await;
            assert_eq!(binding_request(&c, srv, T, 0).await.unwrap(), mapped(40001));
        }
    }

    #[tokio::test]
    async fn wrong_transaction_id_is_ignored() {
        let c = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (srv, _) = fake(Mode::WrongTidFirst, mapped(40002)).await;
        assert_eq!(binding_request(&c, srv, T, 0).await.unwrap(), mapped(40002));
    }

    #[tokio::test]
    async fn reply_from_another_source_is_ignored() {
        let c = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (srv, _) = fake(Mode::Silent, mapped(1)).await;
        let spoof = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let caddr = c.local_addr().unwrap();
        let forged = response(&build_request(&[0; 12]), mapped(1), true, Some([0; 12]));
        spoof.send_to(&forged, caddr).await.unwrap();
        assert!(binding_request(&c, srv, T, 0).await.is_err());
    }

    #[tokio::test]
    async fn timeout_and_retry_on_the_same_flow() {
        let c = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (silent, seen) = fake(Mode::Silent, mapped(1)).await;
        let e = binding_request(&c, silent, T, 2).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert_eq!(seen.load(Ordering::SeqCst), 3);

        let (flaky, seen) = fake(Mode::DropFirst, mapped(40003)).await;
        assert_eq!(binding_request(&c, flaky, T, 1).await.unwrap(), mapped(40003));
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        assert!(binding_request(&c, silent, T, 0).await.is_err());
    }

    #[tokio::test]
    async fn sample_queries_in_order_and_skips_dead_servers() {
        let c = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (a, _) = fake(Mode::Xor, mapped(5001)).await;
        let (dead, _) = fake(Mode::Silent, mapped(0)).await;
        let (b, _) = fake(Mode::Xor, mapped(5002)).await;
        let (d, _) = fake(Mode::Xor, mapped(5003)).await;
        let list = vec![a.to_string(), dead.to_string(), "nonexistent.invalid:3478".into(), b.to_string(), d.to_string()];
        let got = sample(&c, &list, 2, T, 0).await;
        assert_eq!(
            got,
            vec![
                StunAnswer { server: a.to_string(), mapped: mapped(5001) },
                StunAnswer { server: b.to_string(), mapped: mapped(5002) },
            ]
        );
    }

    #[test]
    fn parses_xor_ipv6() {
        let tid = [7u8; 12];
        let ip: Ipv6Addr = "2001:db8::1234".parse().unwrap();
        let key: Vec<u8> = COOKIE.to_be_bytes().iter().chain(tid.iter()).copied().collect();
        let mut v = vec![0, 2];
        v.extend((9000u16 ^ (COOKIE >> 16) as u16).to_be_bytes());
        v.extend(ip.octets().iter().zip(key).map(|(a, k)| a ^ k));
        let mut m = BINDING_SUCCESS.to_be_bytes().to_vec();
        m.extend(((4 + v.len()) as u16).to_be_bytes());
        m.extend(COOKIE.to_be_bytes());
        m.extend(tid);
        m.extend(ATTR_XOR_MAPPED.to_be_bytes());
        m.extend((v.len() as u16).to_be_bytes());
        m.extend(v);
        assert_eq!(parse_response(&m, &tid), Some(SocketAddr::new(IpAddr::V6(ip), 9000)));
    }

    #[test]
    fn rejects_malformed_responses() {
        let tid = [1u8; 12];
        let ok = response(&build_request(&tid), mapped(1234), true, None);
        assert!(parse_response(&ok, &tid).is_some());
        assert!(parse_response(&ok[..ok.len() - 1], &tid).is_none());
        assert!(parse_response(&ok[..10], &tid).is_none());
        assert!(parse_response(&ok, &[2u8; 12]).is_none());
        let mut err = ok.clone();
        err[1] = 0x11; // Binding error response
        assert!(parse_response(&err, &tid).is_none());
    }

    #[test]
    fn server_list_defaults_and_merges() {
        let defaults: Vec<String> = DEFAULT_STUN_SERVERS.iter().map(|s| s.to_string()).collect();
        assert_eq!(merge_servers("", ""), defaults);
        // TURN and stuns: are not plain UDP STUN
        assert_eq!(merge_servers("", "turn:t.example:3478,stuns:s.example:5349"), defaults);
        let m = merge_servers("", "stun:a.example, stun:b.example:19302, stun:stun.hitv.com:3478");
        assert_eq!(m.len(), defaults.len() + 2);
        assert_eq!(&m[defaults.len()..], ["a.example:3478", "b.example:19302"]);
        // a configured list replaces the defaults; the ICE entries still join
        assert_eq!(
            merge_servers("x.example:1, y.example", "stun:z.example"),
            ["x.example:1", "y.example:3478", "z.example:3478"]
        );
        assert_eq!(parse_hostports("[2001:db8::1]:3478,[2001:db8::2]"), ["[2001:db8::1]:3478", "[2001:db8::2]:3478"]);
    }
}
