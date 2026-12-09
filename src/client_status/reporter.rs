use super::*;
use hbb_common::config::Config;
use serde_json::json;
use std::{io::Read, time::Duration};

struct Source {
    name: &'static str,
    ack: u64,
    last_attempt: Option<Instant>,
    last_snapshot: Option<Instant>,
    hash: Option<u64>,
    retry_at: Option<Instant>,
    failures: usize,
}

impl Source {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            ack: 0,
            last_attempt: None,
            last_snapshot: None,
            hash: None,
            retry_at: None,
            failures: 0,
        }
    }

    fn reset_target(&mut self) {
        self.hash = None;
        self.last_snapshot = None;
        self.retry_at = None;
        self.failures = 0;
        self.last_attempt = None;
    }
}

fn snapshot(entry: &Value, reg: &Value, last: &Value, ingress: &Ingress) -> Value {
    let mut roles = Vec::new();
    if APP.load(Ordering::Acquire) && !hbb_common::config::is_incoming_only() {
        roles.push("controller");
    }
    if host_running() {
        roles.push("host");
    }
    let fg = if cfg!(target_os = "android") {
        json!(FOREGROUND.load(Ordering::Acquire))
    } else {
        Value::Null
    };
    let reg = registration_snapshot(reg, hbb_common::config::get_online_state());
    let mut value = json!({
        "client": {"ver": crate::VERSION, "platform": platform(), "edition": edition(), "roles": roles, "fg": fg},
        "entry": entry, "reg": reg,
        "out": {"active": ingress.out_active.load(Ordering::Acquire), "last": last}
    });
    if serde_json::to_vec(&value).map_or(true, |bytes| bytes.len() > 4096) {
        trim_snapshot(&mut value);
    }
    value
}

fn registration_snapshot(reg: &Value, online: i64) -> Value {
    let mut reg = reg.clone();
    if reg["state"] == "several" {
        reg["online"] = json!(online > 0);
    } else if reg["state"] == "registered" && reg["via"] == "udp" && online <= 0 {
        reg["state"] = json!("connecting");
    }
    reg
}

fn trim_snapshot(value: &mut Value) {
    match value {
        Value::String(text) => {
            if text.chars().count() > 80 {
                let head: String = text.chars().take(39).collect();
                let tail: String = text
                    .chars()
                    .rev()
                    .take(38)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                *text = format!("{head}...{tail}");
            }
        }
        Value::Object(fields) => {
            for (key, value) in fields {
                if key != "peer" {
                    trim_snapshot(value);
                }
            }
        }
        Value::Array(values) => values.iter_mut().for_each(trim_snapshot),
        _ => {}
    }
}

/// The customer build only takes connections; any other custom build is the staff one.
fn edition() -> &'static str {
    if hbb_common::config::is_incoming_only() {
        "customer"
    } else if crate::common::is_custom_client() {
        "staff"
    } else {
        "other"
    }
}

fn platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_os = "ios") {
        "ios"
    } else {
        "linux"
    }
}

fn host_running() -> bool {
    #[cfg(target_os = "android")]
    {
        crate::server_entries::controller::service_mode()
    }
    #[cfg(not(target_os = "android"))]
    {
        HOST.load(Ordering::Acquire)
            && !hbb_common::config::option2bool("stop-service", &Config::get_option("stop-service"))
    }
}

fn enabled(name: &str) -> bool {
    match name {
        "app" => APP.load(Ordering::Acquire),
        // A process with a window reports as `app`, the service it may run in-process as its
        // `host` role: two sources from one process would send the same events twice.
        "service" => SERVICE.load(Ordering::Acquire) && !APP.load(Ordering::Acquire),
        _ => false,
    }
}

pub(super) fn run() {
    if SENDER.set(std::thread::current()).is_err() {
        return;
    }
    let Some(ingress) = INGRESS.get() else {
        return;
    };
    let boot = format!("{:016x}", hbb_common::rand::random::<u64>());
    let mut sources = [Source::new("app"), Source::new("service")];
    let mut request = 0u64;
    let mut entry = json!({});
    let mut reg = json!({"state": "na"});
    let mut out_last = Value::Null;
    let mut api_base = String::new();
    let mut identity = (String::new(), String::new());
    let mut unsupported_until = None;
    let mut foreground = FOREGROUND.load(Ordering::Acquire);
    let mut held: Option<&'static str> = None;
    loop {
        let now = Instant::now();
        while let Some(value) = ingress.entry.pop() {
            entry = value;
        }
        while let Some(value) = ingress.reg.pop() {
            reg = value;
        }
        while let Some(value) = ingress.out_last.pop() {
            out_last = value;
        }
        let current_fg = FOREGROUND.load(Ordering::Acquire);
        let resumed = RESUMED.swap(false, Ordering::AcqRel);
        if cfg!(target_os = "android") && (foreground != current_fg || resumed) {
            foreground = current_fg;
            event("fg", json!({"fg": foreground}));
        }
        let confirmed = sources
            .iter()
            .filter(|source| enabled(source.name))
            .map(|source| source.ack)
            .min()
            .unwrap_or(0);
        ingress.events().discard_through(confirmed);
        let base = crate::common::get_api_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
        );
        let id = Config::get_id_or(String::new());
        let uuid = crate::encode64(hbb_common::get_uuid());
        if api_base != base || identity != (id.clone(), uuid.clone()) {
            api_base = base;
            identity = (id.clone(), uuid.clone());
            unsupported_until = None;
            for source in &mut sources {
                source.reset_target();
            }
        }
        let hold = if !protocol::should_report(
            crate::is_public(&api_base),
            Config::no_register_device(),
        ) {
            Some("no API of our own, or the device does not register")
        } else if cfg!(target_os = "android") && !current_fg && !host_running() {
            Some("a controller in the background")
        } else if !(1..=100).contains(&id.chars().count())
            || !(1..=255).contains(&uuid.chars().count())
        {
            Some("no ID yet")
        } else if unsupported_until.map_or(false, |until| now < until) {
            Some("the API does not take them")
        } else {
            None
        };
        // Once per change, so that a device that never shows can say why.
        if hold != held {
            match hold {
                Some(why) => hbb_common::log::info!("[STATUS] reports held: {why}"),
                None => hbb_common::log::info!("[STATUS] reports go out"),
            }
            held = hold;
        }
        if hold.is_none() {
            if let Some(url) = protocol::status_url(&api_base) {
                let snapshot = snapshot(&entry, &reg, &out_last, ingress);
                let hash = protocol::snapshot_hash(&snapshot);
                for source in &mut sources {
                    if !enabled(source.name) {
                        continue;
                    }
                    if source.name == "app"
                        && !cfg!(any(target_os = "android", target_os = "ios"))
                        && !IDENTITY_READY.load(Ordering::Acquire)
                        && ingress.start.elapsed() < Duration::from_secs(15)
                    {
                        continue;
                    }
                    if !resumed && source.retry_at.map_or(false, |at| now < at) {
                        continue;
                    }
                    let full = source.hash != Some(hash)
                        || source.last_snapshot.map_or(true, |at| {
                            now.duration_since(at) >= Duration::from_secs(600)
                        });
                    let (events, dropped) = {
                        let buffer = ingress.events();
                        (buffer.batch_after(source.ack), buffer.dropped())
                    };
                    let changed = full || !events.is_empty();
                    let interval = Duration::from_secs(if changed { 5 } else { 30 });
                    if !resumed
                        && source
                            .last_attempt
                            .map_or(false, |at| now.duration_since(at) < interval)
                    {
                        continue;
                    }
                    request += 1;
                    let mut body = json!({
                        "v": 1, "id": id, "uuid": uuid, "source": source.name,
                        "boot": boot, "req": request, "now_ms": now_ms(),
                        "dropped": dropped + ingress.dropped.load(Ordering::Relaxed)
                    });
                    if full {
                        body["snapshot"] = snapshot.clone();
                    }
                    if !events.is_empty() {
                        body["events"] = json!(events);
                    }
                    let bytes = match serde_json::to_vec(&body) {
                        Ok(bytes) if bytes.len() <= 16384 => bytes,
                        _ => continue,
                    };
                    source.last_attempt = Some(Instant::now());
                    let outcome = send(&url, bytes, source.failures);
                    let finished = Instant::now();
                    match outcome {
                        protocol::Response::Success(ack) => {
                            if source.failures > 0 {
                                hbb_common::log::info!(
                                    "[STATUS] {} reports go through again",
                                    source.name
                                );
                            }
                            if let Some(sent_max) =
                                events.last().and_then(|event| event["seq"].as_u64())
                            {
                                source.ack = source.ack.max(ack.min(sent_max));
                            }
                            source.retry_at = None;
                            source.failures = 0;
                            if full {
                                source.hash = Some(hash);
                                source.last_snapshot = Some(finished);
                            }
                        }
                        protocol::Response::Unsupported => {
                            unsupported_until = Some(finished + Duration::from_secs(24 * 60 * 60));
                            break;
                        }
                        protocol::Response::Retry(delay) => {
                            if source.failures == 0 {
                                hbb_common::log::info!(
                                    "[STATUS] {} report failed, retrying in {}s",
                                    source.name,
                                    delay.as_secs()
                                );
                            }
                            source.failures = source.failures.saturating_add(1);
                            source.retry_at = finished
                                .checked_add(delay)
                                .or_else(|| finished.checked_add(Duration::from_secs(120)));
                        }
                    }
                }
            }
        }
        std::thread::park_timeout(Duration::from_secs(1));
    }
}

fn send(url: &str, body: Vec<u8>, failures: usize) -> protocol::Response {
    let response = (|| -> hbb_common::ResultType<_> {
        let client = crate::hbbs_http::create_status_http_client(url)?;
        let response = client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()?;
        let status = response.status().as_u16();
        let retry = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let mut bytes = Vec::new();
        if (200..300).contains(&status) {
            response.take(16385).read_to_end(&mut bytes)?;
        }
        Ok((status, retry, bytes))
    })();
    // Only the first of a run of failures says why: the loop logs that one alone.
    match response {
        Ok((status, retry, bytes)) => {
            if failures == 0 && !(200..300).contains(&status) {
                hbb_common::log::info!("[STATUS] the API answered {status}");
            }
            protocol::classify_response(status, retry.as_deref(), &bytes, failures)
        }
        Err(err) => {
            if failures == 0 {
                hbb_common::log::info!(
                    "[STATUS] the API is unreachable: {}",
                    protocol::sanitize_error(&err.to_string())
                );
            }
            protocol::classify_response(0, None, &[], failures)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_projects_udp_loss_and_several_online_without_losing_stopped() {
        let registered = json!({"state": "registered", "via": "udp"});
        for online in [0, -1] {
            assert_eq!(
                registration_snapshot(&registered, online)["state"],
                "connecting"
            );
        }
        assert_eq!(registration_snapshot(&registered, 1)["state"], "registered");
        assert_eq!(
            registration_snapshot(&json!({"state": "several"}), 1)["online"],
            true
        );
        assert_eq!(
            registration_snapshot(&json!({"state": "several"}), -1)["online"],
            false
        );
        assert_eq!(
            registration_snapshot(&json!({"state": "stopped"}), -1)["state"],
            "stopped"
        );
    }

    #[test]
    fn snapshots_bound_unicode_and_keep_stopped_state_and_peer_identity() {
        let ingress = Ingress {
            start: Instant::now(),
            events: Mutex::new(protocol::EventBuffer::default()),
            entry: ArrayQueue::new(1),
            reg: ArrayQueue::new(1),
            out_last: ArrayQueue::new(1),
            out_active: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        };
        let message = "界".repeat(300);
        let peer = "1".repeat(100);
        let entry = json!({"name": message, "verified": false});
        let reg = json!({
            "state": "stopped", "host_port": message,
            "error": {"code": "other", "msg": message}
        });
        let last = json!({"peer": peer, "error": {"code": "other", "msg": message}});
        let value = snapshot(&entry, &reg, &last, &ingress);
        assert!(serde_json::to_vec(&value).unwrap().len() <= 4096);
        assert_eq!(value["reg"]["state"], "stopped");
        assert_eq!(value["out"]["last"]["peer"], peer);
    }
}
