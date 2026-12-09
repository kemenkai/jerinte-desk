mod coalesce;
mod inbound;
mod perm;
mod protocol;
mod quality;
mod reporter;
mod sys;

pub(crate) use quality::Quality;

use crossbeam_queue::ArrayQueue;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Mutex, MutexGuard, OnceLock,
    },
    thread::Thread,
    time::Instant,
};

static APP: AtomicBool = AtomicBool::new(false);
static SERVICE: AtomicBool = AtomicBool::new(false);
static HOST: AtomicBool = AtomicBool::new(false);
static FOREGROUND: AtomicBool = AtomicBool::new(false);
static IDENTITY_READY: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
static RESUMED: AtomicBool = AtomicBool::new(false);
/// Something the snapshot is made of may have changed: set by every hook, taken by the reporter,
/// which builds the snapshot again only then (or when its routine is due).
static DIRTY: AtomicBool = AtomicBool::new(true);
static INGRESS: OnceLock<Ingress> = OnceLock::new();
static SENDER: OnceLock<Thread> = OnceLock::new();

struct Ingress {
    start: Instant,
    events: Mutex<protocol::EventBuffer>,
    entry: ArrayQueue<Value>,
    reg: ArrayQueue<Value>,
    out_last: ArrayQueue<Value>,
    out_active: AtomicU64,
    /// The video sessions this side controls, by a key of the session's own.
    out_quality: Mutex<BTreeMap<u64, Value>>,
    inbound: Mutex<inbound::Inbound>,
    /// The events merged per peer and reason (`in_reject`, `out_login_error`, `in_failed`).
    merged: Mutex<coalesce::Coalescer>,
    /// The way out changed: the network type is looked at again on the next round.
    net_changed: AtomicBool,
    dropped: AtomicU64,
}

/// The ingress locks are held only to copy or move what they guard, never across I/O, so
/// waiting for one is brief; and none is taken while another is held.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Ingress {
    fn new(events: protocol::EventBuffer, dropped: u64) -> Self {
        Self {
            start: Instant::now(),
            events: Mutex::new(events),
            entry: ArrayQueue::new(1),
            reg: ArrayQueue::new(1),
            out_last: ArrayQueue::new(1),
            out_active: AtomicU64::new(0),
            out_quality: Default::default(),
            inbound: Default::default(),
            merged: Default::default(),
            net_changed: AtomicBool::new(false),
            dropped: AtomicU64::new(dropped),
        }
    }

    fn events(&self) -> MutexGuard<'_, protocol::EventBuffer> {
        lock(&self.events)
    }
}

pub(crate) fn ensure_started(source: &'static str) {
    match source {
        "app" => APP.store(true, Ordering::Release),
        "service" => SERVICE.store(true, Ordering::Release),
        _ => return,
    }
    INGRESS.get_or_init(|| {
        let mut events = protocol::EventBuffer::default();
        let mut roles = Vec::new();
        if APP.load(Ordering::Acquire) && !hbb_common::config::is_incoming_only() {
            roles.push("controller");
        }
        if HOST.load(Ordering::Acquire) {
            roles.push("host");
        }
        let dropped = u64::from(
            events
                .push("boot", json!({"roles": roles, "ver": crate::VERSION}), 0)
                .is_err(),
        );
        Ingress::new(events, dropped)
    });
    if STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        if let Err(err) = std::thread::Builder::new()
            .name("client-status".into())
            .spawn(reporter::run)
        {
            STARTED.store(false, Ordering::Release);
            hbb_common::log::warn!("Failed to start client status reporter: {err}");
        }
    }
    notify();
}

fn notify() {
    DIRTY.store(true, Ordering::Release);
    if let Some(sender) = SENDER.get() {
        sender.unpark();
    }
}

pub(crate) fn mark_identity_ready() {
    IDENTITY_READY.store(true, Ordering::Release);
    notify();
}

pub(crate) fn set_host_running(running: bool) {
    HOST.store(running, Ordering::Release);
    notify();
}

// Only Android tells the foreground.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn set_foreground(foreground: bool) {
    if FOREGROUND.swap(foreground, Ordering::AcqRel) != foreground {
        RESUMED.store(foreground, Ordering::Release);
        notify();
    }
}

pub(crate) fn now_ms() -> u64 {
    INGRESS
        .get()
        .map_or(0, |ingress| ingress.start.elapsed().as_millis() as u64)
}

pub(crate) fn error(code: &str, message: &str) -> Value {
    let code = match code {
        "dns_failed" | "connect_refused" | "connect_timeout" | "tls_failed" | "ws_failed"
        | "no_server" | "id_not_exist" | "offline" | "relay_failed" | "all_paths_failed"
        | "login_rejected" | "session_failed" | "closed" => code,
        _ => "other",
    };
    json!({"code": code, "msg": protocol::sanitize_error(message)})
}

pub(crate) fn error_from_message(message: &str) -> Value {
    let lower = message.to_ascii_lowercase();
    // The OS resolvers' own wordings name neither "dns" nor "resolve".
    let code = if [
        "dns",
        "resolve",
        "failed to lookup address",
        "failed to look up host",
        "name or service not known",
        "nodename nor servname",
        "no such host is known",
        "temporary failure in name resolution",
    ]
    .iter()
    .any(|word| lower.contains(word))
    {
        "dns_failed"
    } else if lower.contains("refused") {
        "connect_refused"
    } else if lower.contains("timeout")
        || lower.contains("timed out")
        // tokio's `timeout`, as `hbb_common::timeout` reports it.
        || lower.contains("deadline has elapsed")
    {
        "connect_timeout"
    } else if lower.contains("tls") || lower.contains("certificate") {
        "tls_failed"
    } else if lower.contains("websocket") || lower.contains("handshake") {
        "ws_failed"
    } else {
        "other"
    };
    error(code, message)
}

fn cleaned_error(value: &Value) -> Value {
    error(
        value.get("code").and_then(Value::as_str).unwrap_or("other"),
        value.get("msg").and_then(Value::as_str).unwrap_or(""),
    )
}

fn trim_fields(value: &mut Value, limit: usize) {
    match value {
        Value::String(text) if text.chars().count() > limit => {
            let head: String = text.chars().take(limit / 2).collect();
            let tail: String = text
                .chars()
                .rev()
                .take(limit / 2)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            *text = format!("{head}…{tail}");
        }
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|value| trim_fields(value, limit)),
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| trim_fields(value, limit)),
        _ => {}
    }
}

/// The fields each event type carries; `None` for a type the protocol does not know. None of
/// them may be `type`, `seq` or `t_ms`, which every event has for itself.
fn event_fields(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "boot" => &["roles", "ver"],
        "fg" => &["fg"],
        "net_change" | "entry_none" | "uuid_mismatch" | "not_deployed" => &[],
        "entry_picked" => &["name", "verified"],
        "reg_ok" => &["via", "host_port"],
        "reg_failed" => &["via", "host_port", "error"],
        "reg_dropped" => &["error"],
        "conn_start" => &["peer"],
        "conn_ok" => &["peer", "transport", "direct", "connect_ms"],
        "conn_need_password" => &["peer", "transport", "connect_ms"],
        "conn_failed" => &["peer", "stage", "error"],
        "conn_end" => &["peer", "error"],
        "in_start" => &["conn_id", "peer", "kind", "transport", "direct"],
        "in_switch" => &["conn_id", "peer", "transport", "direct"],
        "in_end" => &["conn_id", "peer", "kind", "duration_ms", "reason"],
        "in_reject" => &["peer", "reason", "count"],
        "out_login_error" => &["peer", "code", "count"],
        "in_failed" => &["stage", "error", "count"],
        "conn_quality" => &[
            "peer",
            "codec",
            "transport",
            "direct",
            "rtt_ms",
            "fps",
            "kbps",
            "target_kbps",
            "lowered",
            "duration_ms",
        ],
        _ => return None,
    })
}

pub(crate) fn event(kind: &str, fields: Value) {
    let Some(ingress) = INGRESS.get() else {
        return;
    };
    let Some(allowed) = event_fields(kind) else {
        return;
    };
    if kind == "net_change" {
        ingress.net_changed.store(true, Ordering::Release);
    }
    let mut value = json!({"type": kind, "t_ms": now_ms()});
    for key in allowed {
        if let Some(field) = fields.get(*key) {
            value[*key] = if *key == "error" && !field.is_null() {
                cleaned_error(field)
            } else if let Some(text) = field.as_str() {
                Value::String(protocol::sanitize_error(text))
            } else {
                field.clone()
            };
        }
    }
    // Reserve the largest sequence number before accepting an event into the ingress queue.
    value["seq"] = json!(u64::MAX);
    for limit in [80, 40, 20] {
        if serde_json::to_vec(&value).map_or(false, |bytes| bytes.len() <= 512) {
            break;
        }
        if let Some(message) = value
            .get_mut("error")
            .and_then(|error| error.get_mut("msg"))
        {
            trim_fields(message, limit);
        }
    }
    if serde_json::to_vec(&value).map_or(true, |bytes| bytes.len() > 512) {
        ingress.dropped.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let timestamp = value["t_ms"].as_u64().unwrap_or(0);
    if let Some(fields) = value.as_object_mut() {
        for key in ["seq", "t_ms", "type"] {
            fields.remove(key);
        }
    }
    if ingress.events().push(kind, value, timestamp).is_err() {
        ingress.dropped.fetch_add(1, Ordering::Relaxed);
    }
    notify();
}

pub(crate) fn set_entry(name: &str, verified: bool) {
    if let Some(ingress) = INGRESS.get() {
        let _ = ingress.entry.force_push(json!({
            "name": protocol::sanitize_error(name), "verified": verified
        }));
        notify();
    }
}

pub(crate) fn set_reg(state: &str, via: &str, host_port: &str, failure: Option<Value>) {
    if let Some(ingress) = INGRESS.get() {
        let state = match state {
            "registered" | "connecting" | "waiting" | "picking" | "stopped" | "several" => state,
            _ => "na",
        };
        let via = match via {
            "udp" | "tcp" | "ws" | "wss" => via,
            _ => "",
        };
        let _ = ingress.reg.force_push(json!({
            "state": state, "via": via,
            "host_port": protocol::sanitize_error(host_port),
            "error": failure.as_ref().map(cleaned_error)
        }));
        notify();
    }
}

pub(crate) fn set_out_active(active: usize) {
    if let Some(ingress) = INGRESS.get() {
        ingress.out_active.store(active as u64, Ordering::Release);
        notify();
    }
}

pub(crate) fn set_out_last(last: Value) {
    if let Some(ingress) = INGRESS.get() {
        let mut clean = json!({"t_ms": now_ms()});
        for key in [
            "peer",
            "stage",
            "result",
            "transport",
            "direct",
            "connect_ms",
            "t_ms",
        ] {
            if let Some(value) = last.get(key) {
                clean[key] = if let Some(text) = value.as_str() {
                    Value::String(protocol::sanitize_error(text))
                } else if value.is_boolean() || value.is_u64() {
                    value.clone()
                } else {
                    Value::Null
                };
            }
        }
        if let Some(failure) = last.get("error").filter(|failure| !failure.is_null()) {
            clean["error"] = cleaned_error(failure);
        }
        // Only a relayed connection names its relay.
        if let Some(relay) = last.get("relay").and_then(Value::as_str) {
            clean["relay"] = json!(relay_address(relay));
        }
        if serde_json::to_vec(&clean).map_or(false, |bytes| bytes.len() <= 2048) {
            let _ = ingress.out_last.force_push(clean);
            notify();
        }
    }
}

/// A relay as the report names it: `host:port`, whatever form it was dialed in (of a WebSocket
/// URL only its host and port are kept), bounded as a host name and port are.
pub(crate) fn relay_address(dialed: &str) -> String {
    let address = match reqwest::Url::parse(dialed) {
        Ok(url) if dialed.contains("://") => match (url.host_str(), url.port_or_known_default()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_owned(),
            _ => String::new(),
        },
        _ => dialed.to_owned(),
    };
    protocol::sanitize_error(&address)
        .chars()
        .take(MAX_RELAY_CHARS)
        .collect()
}

const MAX_RELAY_CHARS: usize = 128;

/// A peer's ID as the snapshot keeps it: the snapshot's trimming spares `peer`, so it is bounded
/// here, as the protocol bounds a device ID.
fn peer_id(peer: &str) -> String {
    protocol::sanitize_error(peer).chars().take(100).collect()
}

/// A connection to this device logged in; `direct` is `None` where it is not known without
/// waiting (WebRTC, which may run over TURN).
pub(crate) fn in_start(
    conn_id: i32,
    peer: &str,
    kind: &'static str,
    transport: &'static str,
    direct: Option<bool>,
) {
    let Some(ingress) = INGRESS.get() else {
        return;
    };
    let started =
        lock(&ingress.inbound).start(conn_id, &peer_id(peer), kind, transport, direct, now_ms());
    if let Some(fields) = started {
        event("in_start", fields);
    }
}

/// A logged-in connection now sends on another kind of path; told only when it differs.
pub(crate) fn in_switch(conn_id: i32, transport: &'static str, direct: Option<bool>) {
    let Some(ingress) = INGRESS.get() else {
        return;
    };
    let switched = lock(&ingress.inbound).switch(conn_id, transport, direct);
    if let Some(fields) = switched {
        event("in_switch", fields);
    }
}

/// A logged-in connection is over; a second call for it does nothing.
pub(crate) fn in_end(conn_id: i32, reason: &str) {
    let Some(ingress) = INGRESS.get() else {
        return;
    };
    // Short, so that the event stays within its 512 bytes even in three-byte characters.
    let reason: String = protocol::sanitize_error(reason).chars().take(80).collect();
    let ended = lock(&ingress.inbound).end(conn_id, &reason, now_ms());
    if let Some(fields) = ended {
        event("in_end", fields);
    }
}

/// The quality of a video session this side controls (`peer`, `codec`, `transport`, `direct` and
/// the `Quality` fields), or `None` once it is over.
pub(crate) fn set_out_quality(key: u64, entry: Option<Value>) {
    let Some(ingress) = INGRESS.get() else {
        return;
    };
    let Some(entry) = entry else {
        if lock(&ingress.out_quality).remove(&key).is_some() {
            notify();
        }
        return;
    };
    let mut clean = json!({});
    for field in ["peer", "codec", "transport"] {
        clean[field] = match entry.get(field).and_then(Value::as_str) {
            Some(text) if field == "peer" => json!(peer_id(text)),
            Some(text) => json!(protocol::sanitize_error(text)
                .chars()
                .take(32)
                .collect::<String>()),
            None => Value::Null,
        };
    }
    for field in ["direct"].iter().chain(quality::VOLATILE.iter()) {
        clean[*field] = match entry.get(*field) {
            Some(value) if value.is_boolean() || value.is_u64() => value.clone(),
            _ => Value::Null,
        };
    }
    // Only a relayed session names its relay.
    if let Some(relay) = entry.get("relay").and_then(Value::as_str) {
        clean["relay"] = json!(relay_address(relay));
    }
    lock(&ingress.out_quality).insert(key, clean);
    notify();
}

/// Why this device turned an incoming connection away, or did not let it in: one of the reasons
/// the protocol names, anything else being `other`.
fn reject_reason(reason: &str) -> &'static str {
    match reason {
        "password" => "password",
        "blocked" => "blocked",
        "too_many" => "too_many",
        "no_permission" => "no_permission",
        "denied" => "denied",
        "closed_before_login" => "closed_before_login",
        _ => "other",
    }
}

/// Takes one occurrence of an event that is merged per key (see `coalesce`).
fn merged_event(kind: &'static str, peer: &str, on: &'static str, fields: Value) {
    let Some(ingress) = INGRESS.get() else {
        return;
    };
    let now = now_ms();
    let fields = lock(&ingress.merged).record(kind, peer, on, fields, now);
    if let Some(fields) = fields {
        event(kind, fields);
    }
}

/// An incoming connection was turned away, or ended before it logged in; `peer` is empty when
/// it did not say who it is.
pub(crate) fn in_reject(peer: &str, reason: &str) {
    let peer = peer_id(peer);
    let reason = reject_reason(reason);
    merged_event(
        "in_reject",
        &peer,
        reason,
        json!({"peer": peer, "reason": reason}),
    );
}

/// The peer this side logs in to turned the login down; `code` is `password`, `2fa` or `other`.
pub(crate) fn out_login_error(peer: &str, code: &str) {
    let peer = peer_id(peer);
    let code = match code {
        "password" => "password",
        "2fa" => "2fa",
        _ => "other",
    };
    merged_event(
        "out_login_error",
        &peer,
        code,
        json!({"peer": peer, "code": code}),
    );
}

/// Answering a peer that asked to connect failed: at the `punch` stage (the answer to a punch
/// request) or at the `relay` one (joining the relay it asked for).
pub(crate) fn in_failed(stage: &str, message: &str) {
    let stage = if stage == "relay" { "relay" } else { "punch" };
    let mut failure = error_from_message(message);
    if stage == "relay" && failure["code"] == "other" {
        failure = error("relay_failed", message);
    }
    merged_event(
        "in_failed",
        "",
        stage,
        json!({"stage": stage, "error": failure}),
    );
}

/// The merged events whose minute is over go out; the reporter calls this every round.
fn flush_merged(ingress: &Ingress) {
    let due = lock(&ingress.merged).due(now_ms());
    for (kind, fields) in due {
        event(kind, fields);
    }
}

/// Whether the app reaches the service it would hand incoming connections to (desktop only).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
/// The service as the app sees it: 0 not known, 1 down, 2 up. Kept outside `Ingress` so a state
/// told before the reports start is not lost.
pub(super) static SERVICE_UP: AtomicU8 = AtomicU8::new(0);

pub(crate) fn set_service_up(up: bool) {
    let value = if up { 2 } else { 1 };
    if SERVICE_UP.swap(value, Ordering::AcqRel) != value {
        notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_event_field_takes_a_reserved_name() {
        for kind in [
            "boot",
            "fg",
            "net_change",
            "entry_picked",
            "entry_none",
            "reg_ok",
            "reg_failed",
            "reg_dropped",
            "uuid_mismatch",
            "not_deployed",
            "conn_start",
            "conn_ok",
            "conn_need_password",
            "conn_failed",
            "conn_end",
            "in_start",
            "in_switch",
            "in_end",
            "conn_quality",
            "in_reject",
            "out_login_error",
            "in_failed",
        ] {
            let fields = event_fields(kind).unwrap_or_else(|| panic!("{kind} unknown"));
            for reserved in ["type", "seq", "t_ms"] {
                assert!(!fields.contains(&reserved), "{kind} carries {reserved}");
            }
        }
        assert!(event_fields("made_up").is_none());
    }

    #[test]
    fn merged_events_carry_their_count() {
        for kind in ["in_reject", "out_login_error", "in_failed"] {
            assert!(event_fields(kind).unwrap().contains(&"count"), "{kind}");
        }
        assert_eq!(reject_reason("password"), "password");
        assert_eq!(reject_reason("closed_before_login"), "closed_before_login");
        assert_eq!(reject_reason("Wrong Password"), "other");
    }

    #[test]
    fn a_relay_is_named_by_host_and_port_only() {
        for (dialed, named) in [
            ("relay.example.com:21117", "relay.example.com:21117"),
            ("wss://relay.example.com/ws/relay", "relay.example.com:443"),
            (
                "ws://relay.example.com:21119/ws/relay?key=secret",
                "relay.example.com:21119",
            ),
            (
                "wss://user:pass@relay.example.com:8443/ws/relay",
                "relay.example.com:8443",
            ),
            ("[2001:db8::1]:21117", "[2001:db8::1]:21117"),
            ("ws://[2001:db8::1]:21119", "[2001:db8::1]:21119"),
        ] {
            assert_eq!(relay_address(dialed), named, "{dialed}");
        }
        assert_eq!(
            relay_address(&"a".repeat(400)).chars().count(),
            MAX_RELAY_CHARS
        );
    }
}
