use super::*;
use hbb_common::config::Config;
use serde_json::json;
use std::{io::Read, time::Duration};

/// The snapshot is built again at least this often, for what changes with no hook to say so
/// (the NAT type, options read from the config).
const REBUILD_EVERY: Duration = Duration::from_secs(30);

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
    /// What the next request leaves out, after the API refused one as malformed.
    leave: protocol::Leave,
}

/// What a request carried, to take its answer by.
struct Sent {
    events: usize,
    /// The last event's `seq`, when it carried any.
    last_seq: Option<u64>,
    /// It carried the snapshot with these hashes.
    full: bool,
    hash: u64,
    figures: u64,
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
            leave: protocol::Leave::Nothing,
        }
    }

    fn reset_target(&mut self) {
        self.hash = None;
        self.figures = None;
        self.last_snapshot = None;
        self.retry_at = None;
        self.failures = 0;
        self.last_attempt = None;
        self.leave = protocol::Leave::Nothing;
    }

    fn snapshot_taken(&mut self, sent: &Sent, at: Instant) {
        self.hash = Some(sent.hash);
        self.figures = Some(sent.figures);
        self.last_snapshot = Some(at);
    }

    fn back_off(&mut self, delay: Duration, at: Instant) {
        self.failures = self.failures.saturating_add(1);
        self.retry_at = at
            .checked_add(delay)
            .or_else(|| at.checked_add(Duration::from_secs(120)));
    }

    /// Takes the answer, given at `at`, to a request that carried `sent`. Returns until when the
    /// API is left alone when it does not take reports; the events given up for a 400 are counted
    /// in `dropped`.
    fn answered(
        &mut self,
        outcome: protocol::Response,
        sent: &Sent,
        at: Instant,
        dropped: &AtomicU64,
    ) -> Option<Instant> {
        match outcome {
            protocol::Response::Success(ack) => {
                if self.failures > 0 || self.leave != protocol::Leave::Nothing {
                    hbb_common::log::info!("[STATUS] {} reports go through again", self.name);
                }
                if let Some(sent_max) = sent.last_seq {
                    self.ack = self.ack.max(ack.min(sent_max));
                }
                self.retry_at = None;
                self.failures = 0;
                self.leave = protocol::Leave::Nothing;
                if sent.full {
                    self.snapshot_taken(sent, at);
                }
            }
            protocol::Response::Unsupported => {
                return Some(at + protocol::UNSUPPORTED_FOR);
            }
            protocol::Response::Rejected(delay) => {
                if self.leave == protocol::Leave::Nothing {
                    hbb_common::log::info!(
                        "[STATUS] {} report refused as malformed: what it carried is given up",
                        self.name
                    );
                }
                let (leave, wait) = protocol::Leave::after_rejected(sent.last_seq.is_some());
                if let Some(sent_max) = sent.last_seq {
                    self.ack = self.ack.max(sent_max);
                    dropped.fetch_add(sent.events as u64, Ordering::Relaxed);
                } else if sent.full {
                    // Not sent again until it changes, or the routine snapshot is due.
                    self.snapshot_taken(sent, at);
                }
                self.leave = leave;
                if wait {
                    self.back_off(delay, at);
                }
            }
            protocol::Response::Retry(delay) => {
                if self.failures == 0 {
                    hbb_common::log::info!(
                        "[STATUS] {} report failed, retrying in {}s",
                        self.name,
                        delay.as_secs()
                    );
                }
                self.back_off(delay, at);
            }
        }
        None
    }
}

/// The snapshot as last built, with its hashes.
struct Built {
    value: Value,
    hash: u64,
    figures: u64,
    at: Instant,
}

/// What the snapshot shows that changes with no hook to say so, read every round: a change
/// builds the snapshot again at once. Whether the device is online, and whether this process
/// serves connections.
fn probe() -> (bool, bool) {
    (hbb_common::config::get_online_state() > 0, host_running())
}

fn nat_name(nat_type: i32) -> &'static str {
    match nat_type {
        1 => "asymmetric",
        2 => "symmetric",
        _ => "unknown",
    }
}

fn snapshot(
    entry: &Value,
    reg: &Value,
    last: &Value,
    sys: Option<Value>,
    perm: Option<Value>,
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
    let mut reg = registration_snapshot(reg, hbb_common::config::get_online_state());
    reg["nat"] = json!(nat_name(Config::get_nat_type()));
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
    if let Some(perm) = perm {
        value["perm"] = perm;
    }
    // The app's view of the service it hands incoming connections to (desktop only).
    if APP.load(Ordering::Acquire) && !cfg!(any(target_os = "android", target_os = "ios")) {
        value["svc_up"] = match super::SERVICE_UP.load(Ordering::Acquire) {
            2 => json!(true),
            1 => json!(false),
            _ => Value::Null,
        };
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
    let mut built: Option<Built> = None;
    let mut probed = None;
    let mut client = crate::hbbs_http::StatusHttpClient::default();
    loop {
        let now = Instant::now();
        // Merged events go to the buffer even while reports are held, as any other event.
        flush_merged(ingress);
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
                let probe = probe();
                // Read here, never while held: a device in the background is left alone.
                let sampled = sys.refresh(
                    now,
                    &api_base,
                    ingress.net_changed.swap(false, Ordering::AcqRel),
                    probe.1,
                );
                // Taken first, so that a hook running meanwhile marks the next round.
                let dirty = DIRTY.swap(false, Ordering::AcqRel)
                    | sampled
                    | (probed != Some(probe))
                    | built
                        .as_ref()
                        .map_or(true, |built| now.duration_since(built.at) >= REBUILD_EVERY);
                probed = Some(probe);
                if dirty {
                    let value = snapshot(&entry, &reg, &out_last, sys.value(), sys.perm(), ingress);
                    let (hash, figures) = protocol::snapshot_hashes(&value);
                    built = Some(Built {
                        value,
                        hash,
                        figures,
                        at: now,
                    });
                }
                // Built in this round at the latest.
                let Some(Built {
                    value: snapshot,
                    hash,
                    figures,
                    ..
                }) = built.as_ref()
                else {
                    std::thread::park_timeout(Duration::from_secs(1));
                    continue;
                };
                let (hash, figures) = (*hash, *figures);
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
                        let events = if source.leave.carries_events() {
                            buffer.batch_after(source.ack)
                        } else {
                            Vec::new()
                        };
                        (events, buffer.dropped())
                    };
                    let (full, interval) = source.leave.plan(protocol::plan(
                        source.hash != Some(hash),
                        source.figures != Some(figures),
                        source.last_snapshot.map(|at| now.duration_since(at)),
                        !events.is_empty(),
                    ));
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
                    let outcome = send(&mut client, &url, bytes, source.failures);
                    let sent = Sent {
                        events: events.len(),
                        last_seq: events.last().and_then(|event| event["seq"].as_u64()),
                        full,
                        hash,
                        figures,
                    };
                    if let Some(until) =
                        source.answered(outcome, &sent, Instant::now(), &ingress.dropped)
                    {
                        unsupported_until = Some(until);
                        break;
                    }
                }
            }
        }
        std::thread::park_timeout(Duration::from_secs(1));
    }
}

fn send(
    client: &mut crate::hbbs_http::StatusHttpClient,
    url: &str,
    body: Vec<u8>,
    failures: usize,
) -> protocol::Response {
    let response = (|| -> hbb_common::ResultType<_> {
        let client = client.get(url)?;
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
            // A connection kept from before may be what failed: the next request starts afresh.
            client.reset();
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
        let value = snapshot(&entry, &reg, &last, None, None, &ingress);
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
        let value = snapshot(&entry, &reg, &last, None, None, &ingress);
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
        let value = snapshot(&entry, &reg, &last, None, None, &ingress);
        assert!(serde_json::to_vec(&value).unwrap().len() <= 4096);
        assert_eq!(value["in"]["sessions"], json!([]));
        assert_eq!(value["out"]["quality"], json!([]));
        assert_ne!(value["entry"]["name"], message);
        assert_eq!(value["out"]["last"]["peer"], peer);
    }

    #[test]
    fn a_snapshot_at_its_largest_fits_without_cutting_what_matters() {
        let ingress = Ingress::new(protocol::EventBuffer::default(), 0);
        super::SERVICE_UP.store(1, Ordering::Release);
        let peer = "9".repeat(100);
        let relay = format!("{}:21117", "r".repeat(MAX_RELAY_CHARS));
        let relay = relay_address(&relay);
        {
            let mut inbound = lock(&ingress.inbound);
            for conn_id in 1..=inbound::MAX_LISTED as i32 {
                inbound.start(
                    i32::MAX - conn_id,
                    &peer,
                    "file_transfer",
                    "udp_punch",
                    Some(false),
                    u64::MAX,
                );
            }
        }
        {
            let mut quality = lock(&ingress.out_quality);
            for key in 1..=MAX_OUT_QUALITY as u64 {
                quality.insert(
                    key,
                    json!({
                        "peer": peer, "codec": "x".repeat(32), "transport": "relay",
                        "direct": false, "rtt_ms": u32::MAX, "fps": u32::MAX,
                        "kbps": u32::MAX, "target_kbps": u32::MAX, "lowered": true,
                        "relay": relay
                    }),
                );
            }
        }
        let message = "界".repeat(300);
        let entry = json!({"name": message, "verified": false});
        let reg = json!({
            "state": "connecting", "via": "wss", "host_port": "h".repeat(300),
            "error": {"code": "connect_timeout", "msg": message}
        });
        let last = json!({
            "peer": peer, "stage": "rendezvous", "result": "failed",
            "error": {"code": "connect_timeout", "msg": message}, "transport": "relay",
            "direct": false, "connect_ms": u64::MAX, "t_ms": u64::MAX, "relay": relay
        });
        let sys = json!({
            "cpu_pct": 100, "mem_pct": 100, "mem_total_mb": u64::MAX, "net": "cellular"
        });
        let perm = json!({
            "screen": false, "input": false, "display": "wayland", "locked": false,
            "installed": false, "battery_opt": false
        });
        let value = snapshot(&entry, &reg, &last, Some(sys), Some(perm.clone()), &ingress);
        assert!(serde_json::to_vec(&value).unwrap().len() <= 4096);
        // What says why a device cannot be reached or controlled is all there.
        assert_eq!(value["perm"], perm);
        // Only an app process names the service; tests do not start one.
        if APP.load(Ordering::Acquire) {
            assert_eq!(value["svc_up"], false);
        }
        assert!(value["reg"]["nat"].is_string());
        assert_eq!(value["out"]["last"]["peer"], peer);
        assert_eq!(value["out"]["last"]["relay"], relay);
        assert_eq!(value["in"]["active"], inbound::MAX_LISTED);
        assert_eq!(value["sys"]["net"], "cellular");
        assert!(depth(&value) <= 4);
    }

    fn depth(value: &Value) -> usize {
        match value {
            Value::Object(fields) => 1 + fields.values().map(depth).max().unwrap_or(0),
            Value::Array(values) => 1 + values.iter().map(depth).max().unwrap_or(0),
            _ => 0,
        }
    }

    #[test]
    fn nat_types_are_named() {
        assert_eq!(nat_name(0), "unknown");
        assert_eq!(nat_name(1), "asymmetric");
        assert_eq!(nat_name(2), "symmetric");
        assert_eq!(nat_name(-1), "unknown");
    }

    fn sent(events: usize, full: bool) -> Sent {
        Sent {
            events,
            last_seq: (events > 0).then_some(10 + events as u64),
            full,
            hash: 7,
            figures: 8,
        }
    }

    #[test]
    fn an_answer_that_is_not_the_protocol_s_is_retried_and_a_missing_api_rests_an_hour() {
        let dropped = AtomicU64::new(0);
        let at = Instant::now();
        let mut source = Source::new("app");
        let outcome = protocol::classify_response(200, None, b"<html>ok</html>", 0);
        assert_eq!(source.answered(outcome, &sent(2, true), at, &dropped), None);
        assert_eq!(source.retry_at, Some(at + Duration::from_secs(30)));
        assert_eq!(source.failures, 1);
        // Nothing was taken: the events and the snapshot go again.
        assert_eq!(source.ack, 0);
        assert_eq!(source.hash, None);
        let outcome = protocol::classify_response(404, None, b"", 1);
        assert_eq!(
            source.answered(outcome, &sent(0, false), at, &dropped),
            Some(at + Duration::from_secs(3600))
        );
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_malformed_request_is_never_sent_again_as_it_was() {
        let dropped = AtomicU64::new(0);
        let at = Instant::now();
        let mut source = Source::new("service");
        let rejected = || protocol::classify_response(400, None, b"", 0);
        // With events: they are given up (and counted), the snapshot alone goes next, at once.
        assert_eq!(
            source.answered(rejected(), &sent(3, true), at, &dropped),
            None
        );
        assert_eq!(dropped.load(Ordering::Relaxed), 3);
        assert_eq!(source.ack, 13);
        assert_eq!(source.leave, protocol::Leave::Events);
        assert_eq!(source.retry_at, None);
        assert_eq!(source.hash, None);
        // The snapshot alone refused: given up until it changes, a light report next, later.
        assert_eq!(
            source.answered(rejected(), &sent(0, true), at, &dropped),
            None
        );
        assert_eq!(source.leave, protocol::Leave::Everything);
        assert_eq!(source.hash, Some(7));
        assert_eq!(source.retry_at, Some(at + Duration::from_secs(30)));
        // A light report refused: it waits longer each time.
        let outcome = protocol::classify_response(400, None, b"", source.failures);
        assert_eq!(
            source.answered(outcome, &sent(0, false), at, &dropped),
            None
        );
        assert_eq!(source.leave, protocol::Leave::Everything);
        assert_eq!(source.retry_at, Some(at + Duration::from_secs(60)));
        assert_eq!(dropped.load(Ordering::Relaxed), 3);
        // Through again: events and snapshots as usual.
        let outcome = protocol::classify_response(200, None, br#"{"ok":true,"ack":13}"#, 2);
        assert_eq!(
            source.answered(outcome, &sent(0, false), at, &dropped),
            None
        );
        assert_eq!(source.leave, protocol::Leave::Nothing);
        assert_eq!((source.failures, source.retry_at), (0, None));
    }
}
