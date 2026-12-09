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
    /// The hash of the figures the last snapshot carried (see `protocol::snapshot_hashes`).
    figures: Option<u64>,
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
            figures: None,
            retry_at: None,
            failures: 0,
        }
    }

    fn reset_target(&mut self) {
        self.hash = None;
        self.figures = None;
        self.last_snapshot = None;
        self.retry_at = None;
        self.failures = 0;
        self.last_attempt = None;
    }
}

fn snapshot(
    entry: &Value,
    reg: &Value,
    last: &Value,
    sys: Option<Value>,
    ingress: &Ingress,
) -> Value {
    let mut roles = Vec::new();
    if APP.load(Ordering::Acquire) && !hbb_common::config::is_incoming_only() {
        roles.push("controller");
    }
    let host = host_running();
    if host {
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
    let quality: Vec<Value> = lock(&ingress.out_quality)
        .values()
        .take(MAX_OUT_QUALITY)
        .cloned()
        .collect();
    if !quality.is_empty() {
        value["out"]["quality"] = Value::Array(quality);
    }
    let inbound = {
        let inbound = lock(&ingress.inbound);
        (host || !inbound.is_empty()).then(|| inbound.snapshot())
    };
    if let Some(inbound) = inbound {
        value["in"] = inbound;
    }
    if let Some(sys) = sys {
        value["sys"] = sys;
    }
    fit_snapshot(&mut value);
    value
}

const MAX_SNAPSHOT_BYTES: usize = 4096;
const MAX_OUT_QUALITY: usize = 4;

fn oversized(value: &Value) -> bool {
    serde_json::to_vec(value).map_or(true, |bytes| bytes.len() > MAX_SNAPSHOT_BYTES)
}

/// Over the limit, the listed sessions go first, last ones first, so that what says why a device
/// cannot connect (`reg`, `out.last`) survives whole; only then are long strings cut.
fn fit_snapshot(value: &mut Value) {
    for pointer in ["/in/sessions", "/out/quality"] {
        while oversized(value) {
            match value.pointer_mut(pointer).and_then(Value::as_array_mut) {
                Some(list) if !list.is_empty() => {
                    list.pop();
                }
                _ => break,
            }
        }
    }
    if oversized(value) {
        trim_snapshot(value);
    }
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
    let mut sys = sys::Sampler::new();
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
                // Read here, never while held: a device in the background is left alone.
                sys.refresh(
                    now,
                    &api_base,
                    ingress.net_changed.swap(false, Ordering::AcqRel),
                );
                let snapshot = snapshot(&entry, &reg, &out_last, sys.value(), ingress);
                let (hash, figures) = protocol::snapshot_hashes(&snapshot);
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
                    let (events, dropped) = {
                        let buffer = ingress.events();
                        (buffer.batch_after(source.ack), buffer.dropped())
                    };
                    let (full, interval) = protocol::plan(
                        source.hash != Some(hash),
                        source.figures != Some(figures),
                        source.last_snapshot.map(|at| now.duration_since(at)),
                        !events.is_empty(),
                    );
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
                                source.figures = Some(figures);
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
        let ingress = Ingress::new(protocol::EventBuffer::default(), 0);
        let message = "界".repeat(300);
        let peer = "1".repeat(100);
        let entry = json!({"name": message, "verified": false});
        let reg = json!({
            "state": "stopped", "host_port": message,
            "error": {"code": "other", "msg": message}
        });
        let last = json!({"peer": peer, "error": {"code": "other", "msg": message}});
        let value = snapshot(&entry, &reg, &last, None, &ingress);
        assert!(serde_json::to_vec(&value).unwrap().len() <= 4096);
        assert_eq!(value["reg"]["state"], "stopped");
        assert_eq!(value["out"]["last"]["peer"], peer);
    }

    #[test]
    fn an_oversized_snapshot_sheds_listed_sessions_before_cutting_strings() {
        let ingress = Ingress::new(protocol::EventBuffer::default(), 0);
        let peer = "1".repeat(100);
        {
            let mut inbound = lock(&ingress.inbound);
            for conn_id in 1..=20 {
                inbound.start(conn_id, &peer, "remote", "tcp", Some(true), 0);
            }
        }
        {
            let mut quality = lock(&ingress.out_quality);
            for key in 1..=6 {
                quality.insert(
                    key,
                    json!({"peer": peer, "codec": "H264", "transport": "relay", "direct": false}),
                );
            }
        }
        let message = "x".repeat(1000);
        let entry = json!({"name": message, "verified": true});
        let reg = json!({"state": "registered", "host_port": message});
        let last = json!({"peer": peer});
        let value = snapshot(&entry, &reg, &last, None, &ingress);
        assert!(serde_json::to_vec(&value).unwrap().len() <= 4096);
        // Sessions were shed from the end, and strings were left whole.
        assert_eq!(value["entry"]["name"], message);
        assert_eq!(value["in"]["active"], 20);
        let sessions = value["in"]["sessions"].as_array().unwrap();
        assert!(sessions.len() < inbound::MAX_LISTED);
        assert_eq!(sessions[0]["conn_id"], 1);
        assert_eq!(
            value["out"]["quality"].as_array().unwrap().len(),
            MAX_OUT_QUALITY
        );

        // With more to shed than the lists hold, the lists go first, then strings are cut.
        let message = "x".repeat(1500);
        let entry = json!({"name": message, "verified": true});
        let reg = json!({"state": "registered", "host_port": message, "error": {"code": "other", "msg": message}});
        let value = snapshot(&entry, &reg, &last, None, &ingress);
        assert!(serde_json::to_vec(&value).unwrap().len() <= 4096);
        assert_eq!(value["in"]["sessions"], json!([]));
        assert_eq!(value["out"]["quality"], json!([]));
        assert_ne!(value["entry"]["name"], message);
        assert_eq!(value["out"]["last"]["peer"], peer);
    }
}
