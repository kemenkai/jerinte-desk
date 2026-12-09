mod protocol;
mod reporter;

use crossbeam_queue::ArrayQueue;
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex, OnceLock,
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
static INGRESS: OnceLock<Ingress> = OnceLock::new();
static SENDER: OnceLock<Thread> = OnceLock::new();

struct Ingress {
    start: Instant,
    events: Mutex<protocol::EventBuffer>,
    entry: ArrayQueue<Value>,
    reg: ArrayQueue<Value>,
    out_last: ArrayQueue<Value>,
    out_active: AtomicU64,
    dropped: AtomicU64,
}

impl Ingress {
    /// Held only to copy or move events, never across I/O, so waiting for it is brief.
    fn events(&self) -> std::sync::MutexGuard<'_, protocol::EventBuffer> {
        self.events.lock().unwrap_or_else(|e| e.into_inner())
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
        Ingress {
            start: Instant::now(),
            events: Mutex::new(events),
            entry: ArrayQueue::new(1),
            reg: ArrayQueue::new(1),
            out_last: ArrayQueue::new(1),
            out_active: AtomicU64::new(0),
            dropped: AtomicU64::new(dropped),
        }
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

pub(crate) fn event(kind: &str, fields: Value) {
    let Some(ingress) = INGRESS.get() else {
        return;
    };
    let allowed: &[&str] = match kind {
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
        _ => return,
    };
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
        if serde_json::to_vec(&clean).map_or(false, |bytes| bytes.len() <= 2048) {
            let _ = ingress.out_last.force_push(clean);
            notify();
        }
    }
}
