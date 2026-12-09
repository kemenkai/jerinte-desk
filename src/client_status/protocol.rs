use reqwest::Url;
use serde_json::Value;
use std::{
    collections::{hash_map::DefaultHasher, VecDeque},
    hash::{Hash, Hasher},
    time::Duration,
};

const MAX_EVENTS: usize = 64;
const MAX_BUFFER_BYTES: usize = 32 * 1024;
const MAX_EVENT_BYTES: usize = 512;
const MAX_BATCH: usize = 16;

#[derive(Default)]
pub(super) struct EventBuffer {
    events: VecDeque<(Value, usize)>,
    bytes: usize,
    last_seq: u64,
    dropped: u64,
}

impl EventBuffer {
    pub(super) fn push(
        &mut self,
        kind: &str,
        fields: Value,
        t_ms: u64,
    ) -> Result<u64, &'static str> {
        let seq = self.last_seq.checked_add(1).ok_or("sequence exhausted")?;
        let mut fields = match fields {
            Value::Object(fields) => fields,
            _ => return Err("event fields must be an object"),
        };
        if ["seq", "t_ms", "type"]
            .iter()
            .any(|key| fields.contains_key(*key))
        {
            return Err("event fields contain reserved keys");
        }
        fields.insert("seq".into(), seq.into());
        fields.insert("t_ms".into(), t_ms.into());
        fields.insert("type".into(), kind.into());
        self.push_numbered(Value::Object(fields))?;
        Ok(seq)
    }

    pub(super) fn push_numbered(&mut self, event: Value) -> Result<(), &'static str> {
        let kind = event["type"]
            .as_str()
            .ok_or("event type must be a string")?;
        if kind.is_empty()
            || kind.len() > 32
            || !kind
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
        {
            return Err("invalid event type");
        }
        let seq = event["seq"].as_u64().ok_or("invalid event sequence")?;
        if seq <= self.last_seq {
            return Err("event sequence must increase");
        }
        if event["t_ms"].as_u64().is_none() {
            return Err("invalid event timestamp");
        }
        let size = serde_json::to_vec(&event)
            .map_err(|_| "event serialization failed")?
            .len();
        if size > MAX_EVENT_BYTES {
            return Err("event exceeds 512 bytes");
        }
        while self.events.len() >= MAX_EVENTS || self.bytes + size > MAX_BUFFER_BYTES {
            if let Some((_, size)) = self.events.pop_front() {
                self.bytes -= size;
                self.dropped = self.dropped.saturating_add(1);
            }
        }
        self.last_seq = seq;
        self.bytes += size;
        self.events.push_back((event, size));
        Ok(())
    }

    pub(super) fn batch(&self) -> Vec<Value> {
        self.batch_after(0)
    }

    pub(super) fn batch_after(&self, ack: u64) -> Vec<Value> {
        self.events
            .iter()
            .filter(|(event, _)| event["seq"].as_u64().map_or(false, |seq| seq > ack))
            .take(MAX_BATCH)
            .map(|(event, _)| event.clone())
            .collect()
    }

    pub(super) fn acknowledge(&mut self, ack: u64, sent: &[Value]) {
        let ack = match sent.iter().filter_map(|event| event["seq"].as_u64()).max() {
            Some(sent_max) => ack.min(sent_max),
            None => return,
        };
        self.discard_through(ack);
    }

    pub(super) fn discard_through(&mut self, ack: u64) {
        while self.events.front().map_or(false, |(event, _)| {
            event["seq"].as_u64().map_or(false, |seq| seq <= ack)
        }) {
            if let Some((_, size)) = self.events.pop_front() {
                self.bytes -= size;
            }
        }
    }

    pub(super) fn dropped(&self) -> u64 {
        self.dropped
    }

    pub(super) fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Response {
    Success(u64),
    Unsupported,
    /// 400: something the request carried is not taken, and it is not to go again as it was;
    /// with the time to wait should what is left out next be refused too.
    Rejected(Duration),
    Retry(Duration),
}

/// How long an API that does not take reports (404, 405, 410, 501) is left alone.
pub(super) const UNSUPPORTED_FOR: Duration = Duration::from_secs(60 * 60);

/// What a request leaves out after the API refused one as malformed (400): a request with
/// events gives them up and the next carries the snapshot alone; one without gives up its
/// snapshot and the next is a light one. A request that goes through brings it back to nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Leave {
    #[default]
    Nothing,
    Events,
    Everything,
}

impl Leave {
    /// What the next request leaves out after one with events, or without, was refused; and
    /// whether to wait first. Giving up the events alone goes on at the usual pace.
    pub(super) fn after_rejected(had_events: bool) -> (Self, bool) {
        if had_events {
            (Leave::Events, false)
        } else {
            (Leave::Everything, true)
        }
    }

    /// Whether the next request carries the snapshot and how long after the last attempt it may
    /// go, given what `plan` says for it.
    pub(super) fn plan(self, planned: (bool, Duration)) -> (bool, Duration) {
        match self {
            Leave::Nothing => planned,
            Leave::Events => (true, Duration::from_secs(5)),
            Leave::Everything => (false, planned.1),
        }
    }

    pub(super) fn carries_events(self) -> bool {
        self == Leave::Nothing
    }
}

pub(super) fn classify_response(
    status: u16,
    retry_after: Option<&str>,
    body: &[u8],
    failures: usize,
) -> Response {
    if status == 200 {
        if let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(body) {
            if body.get("ok").and_then(Value::as_bool) == Some(true) {
                if let Some(ack) = body.get("ack").and_then(Value::as_u64) {
                    return Response::Success(ack);
                }
            }
        }
    }
    if matches!(status, 404 | 405 | 410 | 501) {
        return Response::Unsupported;
    }
    // A 2xx that is not the answer the protocol gives (a proxy's page, say) goes on as a failure.
    let backoff = 30_u64 << failures.min(2);
    if status == 400 {
        return Response::Rejected(Duration::from_secs(backoff));
    }
    let retry_after = if status == 429 {
        retry_after.and_then(|value| {
            let value = value.trim();
            if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
                value.parse::<u64>().ok()
            } else {
                None
            }
        })
    } else {
        None
    };
    Response::Retry(Duration::from_secs(retry_after.unwrap_or(backoff)))
}

pub(super) fn status_url(base: &str) -> Option<String> {
    let mut url = Url::parse(base).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .push("api")
        .push("status");
    Some(url.into())
}

pub(super) fn should_report(is_public: bool, no_register_device: bool) -> bool {
    !is_public && !no_register_device
}

pub(super) fn snapshot_hash(snapshot: &Value) -> u64 {
    fn canonical(value: &Value, root: bool) -> Value {
        match value {
            Value::Object(fields) => {
                let mut fields: Vec<_> = fields
                    .iter()
                    .filter(|(key, _)| !root || key.as_str() != "now_ms")
                    .collect();
                fields.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
                Value::Object(
                    fields
                        .into_iter()
                        .map(|(key, value)| (key.clone(), canonical(value, false)))
                        .collect(),
                )
            }
            Value::Array(values) => {
                Value::Array(values.iter().map(|value| canonical(value, false)).collect())
            }
            _ => value.clone(),
        }
    }
    let mut hasher = DefaultHasher::new();
    canonical(snapshot, true).to_string().hash(&mut hasher);
    hasher.finish()
}

/// The snapshot's hash split in two: what it says about the device's state, and the figures that
/// move with every measurement (`sys`, and `out.quality`'s numbers). Which entries `out.quality`
/// has, and their codec and path, are state.
pub(super) fn snapshot_hashes(snapshot: &Value) -> (u64, u64) {
    let mut state = snapshot.clone();
    let mut figures = serde_json::Map::new();
    if let Some(sys) = state
        .as_object_mut()
        .and_then(|fields| fields.remove("sys"))
    {
        figures.insert("sys".into(), sys);
    }
    if let Some(entries) = state
        .pointer_mut("/out/quality")
        .and_then(Value::as_array_mut)
    {
        let numbers = entries
            .iter_mut()
            .map(|entry| {
                let mut numbers = serde_json::Map::new();
                if let Some(entry) = entry.as_object_mut() {
                    for key in super::quality::VOLATILE {
                        if let Some(value) = entry.remove(key) {
                            numbers.insert(key.into(), value);
                        }
                    }
                }
                Value::Object(numbers)
            })
            .collect();
        figures.insert("quality".into(), Value::Array(numbers));
    }
    (
        snapshot_hash(&state),
        snapshot_hash(&Value::Object(figures)),
    )
}

/// A snapshot at least this often, changed or not.
pub(super) const SNAPSHOT_EVERY: Duration = Duration::from_secs(600);

/// Whether the next report carries the snapshot, and how long after the last attempt it may go.
/// A change of state, events, or a snapshot due bring it forward to 5 s; figures that only moved
/// wait for the routine 30 s report and ride on it.
pub(super) fn plan(
    state_changed: bool,
    figures_changed: bool,
    snapshot_age: Option<Duration>,
    has_events: bool,
) -> (bool, Duration) {
    let due = snapshot_age.map_or(true, |age| age >= SNAPSHOT_EVERY);
    let urgent = state_changed || due;
    let interval = if urgent || has_events { 5 } else { 30 };
    (urgent || figures_changed, Duration::from_secs(interval))
}

pub(super) fn sanitize_error(text: &str) -> String {
    let mut sanitized = String::with_capacity(text.len());
    let mut remaining = text;
    while let Some(marker) = remaining.find("://") {
        let start = remaining[..marker]
            .char_indices()
            .rev()
            .find(|(_, character)| {
                !character.is_ascii_alphanumeric() && !matches!(character, '+' | '-' | '.')
            })
            .map_or(0, |(index, character)| index + character.len_utf8());
        sanitized.push_str(&remaining[..start]);
        let rest = &remaining[marker + 3..];
        let end = rest
            .find(|character: char| {
                character.is_whitespace()
                    || matches!(character, '\'' | '"' | '<' | '>' | '(' | ')' | '{' | '}')
            })
            .unwrap_or(rest.len());
        let token = &rest[..end];
        let trimmed =
            token.trim_end_matches(|character| matches!(character, '.' | ',' | ';' | '!' | ':'));
        let authority = trimmed
            .split(['/', '?', '#', '\\'])
            .next()
            .unwrap_or_default();
        let host = authority.rsplit('@').next().unwrap_or_default();
        if host.is_empty() {
            sanitized.push_str("<url>");
        } else {
            sanitized.push_str(host);
        }
        sanitized.push_str(&token[trimmed.len()..]);
        remaining = &rest[end..];
    }
    sanitized.push_str(remaining);
    let sanitized: String = sanitized
        .split_inclusive(|character: char| {
            character.is_whitespace()
                || matches!(character, '\'' | '"' | '<' | '>' | '(' | ')' | '{' | '}')
        })
        .map(|segment| {
            let token = segment.trim_end_matches(|character: char| {
                character.is_whitespace()
                    || matches!(
                        character,
                        '\'' | '"' | '<' | '>' | '(' | ')' | '{' | '}' | '.' | ',' | ';' | '!'
                    )
            });
            let rest = token.strip_prefix("//").unwrap_or(token);
            let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or_default();
            let host = authority.rsplit('@').next().unwrap_or_default();
            let qualified = host.contains('.')
                || host.starts_with('[')
                || host.rsplit_once(':').map_or(false, |(_, port)| {
                    !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())
                });
            if authority.contains('@')
                || (authority.len() < rest.len() && (qualified || token.starts_with("//")))
            {
                let host = if Url::parse(&format!("http://{authority}"))
                    .ok()
                    .map_or(false, |url| url.host_str().is_some())
                {
                    host
                } else {
                    "<url>"
                };
                format!("{host}{}", &segment[token.len()..])
            } else {
                segment.to_owned()
            }
        })
        .collect();
    let characters: Vec<_> = sanitized.chars().collect();
    if characters.len() <= 300 {
        return sanitized;
    }
    characters[..149]
        .iter()
        .chain(std::iter::once(&'…'))
        .chain(characters[characters.len() - 150..].iter())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn buffer_bounds_batches_and_sequences() {
        let mut buffer = EventBuffer::default();
        for index in 1..=70 {
            assert_eq!(buffer.push("boot", json!({}), 0), Ok(index));
        }
        assert_eq!(buffer.dropped(), 6);
        let batch = buffer.batch();
        assert_eq!(batch.len(), 16);
        assert_eq!(batch[0]["seq"], 7);
        assert_eq!(batch[15]["seq"], 22);
        let mut retained = 0;
        let mut bytes = 0;
        while !buffer.is_empty() {
            let batch = buffer.batch();
            retained += batch.len();
            bytes += batch
                .iter()
                .map(|event| serde_json::to_vec(event).unwrap().len())
                .sum::<usize>();
            buffer.acknowledge(u64::MAX, &batch);
        }
        assert_eq!(retained, 64);
        assert!(bytes <= 32 * 1024);
        assert_eq!(buffer.push("boot", json!({}), 0), Ok(71));
    }

    #[test]
    fn event_validation_and_numbered_ingress() {
        let mut buffer = EventBuffer::default();
        for kind in ["", "BOOT", "event1", "bad-kind", "é", &"a".repeat(33)] {
            assert!(buffer.push(kind, json!({}), 0).is_err());
        }
        assert!(buffer.push("boot", Value::Null, 0).is_err());
        assert!(buffer.push("boot", json!({"seq": 8}), 0).is_err());
        assert!(buffer
            .push("boot", json!({"msg": "x".repeat(512)}), 0)
            .is_err());
        for event in [
            json!({"seq": 0, "t_ms": 0, "type": "boot"}),
            json!({"seq": 1.0, "t_ms": 0, "type": "boot"}),
            json!({"seq": 1, "t_ms": -1, "type": "boot"}),
            json!({"seq": 1, "t_ms": 0, "type": true}),
        ] {
            assert!(buffer.push_numbered(event).is_err());
        }
        assert_eq!(buffer.push("boot", json!({}), 0), Ok(1));
        let event = json!({"seq": 8, "t_ms": 42, "type": "fg", "fg": true});
        assert!(buffer.push_numbered(event.clone()).is_ok());
        assert!(buffer.push_numbered(event.clone()).is_err());
        assert_eq!(buffer.batch()[1], event);
        assert_eq!(buffer.push("net_change", json!({}), 43), Ok(9));
        let mut event = json!({"seq": 10, "t_ms": 0, "type": "boot", "msg": ""});
        let padding = 512 - serde_json::to_vec(&event).unwrap().len();
        event["msg"] = json!("x".repeat(padding + 1));
        assert!(buffer.push_numbered(event.clone()).is_err());
        event["msg"] = json!("x".repeat(padding));
        assert!(buffer.push_numbered(event).is_ok());
        assert_eq!(
            serde_json::to_vec(buffer.batch().last().unwrap())
                .unwrap()
                .len(),
            512
        );
    }

    #[test]
    fn ack_only_removes_sent_events_and_lightweight_ack_removes_none() {
        let mut buffer = EventBuffer::default();
        buffer.push("boot", json!({}), 0).unwrap();
        buffer.push("fg", json!({}), 1).unwrap();
        let sent = buffer.batch();
        buffer.push("net_change", json!({}), 2).unwrap();
        assert_eq!(buffer.batch_after(1)[0]["seq"], 2);
        assert!(buffer.batch_after(3).is_empty());
        buffer.acknowledge(u64::MAX, &[]);
        assert_eq!(buffer.batch().len(), 3);
        buffer.acknowledge(0, &sent);
        assert_eq!(buffer.batch().len(), 3);
        buffer.acknowledge(1, &sent);
        assert_eq!(buffer.batch()[0]["seq"], 2);
        buffer.acknowledge(u64::MAX, &sent);
        assert_eq!(buffer.batch().len(), 1);
        assert_eq!(buffer.batch()[0]["seq"], 3);
        assert_eq!(buffer.dropped(), 0);
    }

    #[test]
    fn response_classification_is_strict_and_retries_are_bounded() {
        assert_eq!(
            classify_response(200, None, br#"{"ok":true,"ack":0}"#, 0),
            Response::Success(0)
        );
        assert_eq!(
            classify_response(200, None, br#"{"ok":true,"ack":18446744073709551615}"#, 0),
            Response::Success(u64::MAX)
        );
        for body in [
            br#"{"ok":true,"ack":1.0}"#.as_slice(),
            br#"{"ok":true,"ack":-1}"#,
            br#"{"ok":true,"ack":"1"}"#,
            br#"{"ok":true,"ack":true}"#,
            br#"{"ok":false,"ack":1}"#,
            br#"{"ok":true}"#,
            b"<html>unsupported</html>",
            b"",
        ] {
            assert_eq!(
                classify_response(200, None, body, 1),
                Response::Retry(Duration::from_secs(60))
            );
        }
        // Only a 200 is the answer; another 2xx is retried, never taken as "not supported".
        for status in [201, 204, 299] {
            assert_eq!(
                classify_response(status, None, br#"{"ok":true,"ack":1}"#, 0),
                Response::Retry(Duration::from_secs(30))
            );
        }
        for status in [404, 405, 410, 501] {
            assert_eq!(
                classify_response(status, None, br#"{"ok":true,"ack":1}"#, 0),
                Response::Unsupported
            );
        }
        assert_eq!(UNSUPPORTED_FOR, Duration::from_secs(3600));
        for (failures, after_secs) in [(0, 30), (1, 60), (2, 120), (usize::MAX, 120)] {
            assert_eq!(
                classify_response(400, Some("5"), b"", failures),
                Response::Rejected(Duration::from_secs(after_secs))
            );
        }
        for status in [0, 302, 403, 413, 429, 500, 503] {
            for (failures, after_secs) in [(0, 30), (1, 60), (2, 120), (usize::MAX, 120)] {
                assert_eq!(
                    classify_response(status, None, b"", failures),
                    Response::Retry(Duration::from_secs(after_secs))
                );
            }
        }
        assert_eq!(
            classify_response(429, Some(" 75 "), b"", 0),
            Response::Retry(Duration::from_secs(75))
        );
        assert_eq!(
            classify_response(500, Some("75"), b"", 0),
            Response::Retry(Duration::from_secs(30))
        );
        for header in ["", "-1", "+1", "1.0", "Wed, 21 Oct 2015 07:28:00 GMT"] {
            assert_eq!(
                classify_response(429, Some(header), b"", 1),
                Response::Retry(Duration::from_secs(60))
            );
        }
    }

    #[test]
    fn status_url_preserves_prefix_and_escapes() {
        for (base, expected) in [
            ("https://example.com", "https://example.com/api/status"),
            (
                "https://user:pass@example.com/prefix",
                "https://example.com/prefix/api/status",
            ),
            (
                "https://example.com/prefix",
                "https://example.com/prefix/api/status",
            ),
            (
                "https://example.com/prefix/",
                "https://example.com/prefix/api/status",
            ),
            (
                "https://example.com/a%2Fb/?q=private#secret",
                "https://example.com/a%2Fb/api/status",
            ),
        ] {
            assert_eq!(status_url(base).unwrap().as_str(), expected);
        }
        for base in ["", "example.com", "file:///tmp/status", "ftp://example.com"] {
            assert!(status_url(base).is_none());
        }
    }

    #[test]
    fn snapshot_hash_ignores_send_time_and_object_order_but_preserves_state() {
        let first: Value = serde_json::from_str(r#"{"now_ms":1,"out":{"active":0,"last":{"t_ms":9}},"client":{"roles":["host","controller"],"ver":"1"}}"#).unwrap();
        let mut second: Value = serde_json::from_str(r#"{"client":{"ver":"1","roles":["host","controller"]},"out":{"last":{"t_ms":9},"active":0},"now_ms":999}"#).unwrap();
        assert_eq!(snapshot_hash(&first), snapshot_hash(&second));
        second["out"]["last"]["t_ms"] = json!(10);
        assert_ne!(snapshot_hash(&first), snapshot_hash(&second));
    }

    #[test]
    fn figures_are_hashed_apart_from_state() {
        let base = json!({
            "client": {"ver": "1"},
            "out": {"active": 1, "quality": [{
                "peer": "123456789", "codec": "H264", "transport": "relay", "direct": false,
                "rtt_ms": 30, "fps": 30, "kbps": 2500, "target_kbps": 4000, "lowered": false
            }]},
            "sys": {"cpu_pct": 10, "mem_pct": 50, "mem_total_mb": 8192, "net": "wired"}
        });
        let (state, figures) = snapshot_hashes(&base);
        for (pointer, value) in [
            ("/sys/cpu_pct", json!(15)),
            ("/sys/net", json!("wifi")),
            ("/out/quality/0/rtt_ms", json!(40)),
            ("/out/quality/0/lowered", json!(true)),
        ] {
            let mut moved = base.clone();
            *moved.pointer_mut(pointer).unwrap() = value;
            let (moved_state, moved_figures) = snapshot_hashes(&moved);
            assert_eq!(moved_state, state, "{pointer}");
            assert_ne!(moved_figures, figures, "{pointer}");
        }
        for (pointer, value) in [
            ("/out/quality/0/codec", json!("VP9")),
            ("/out/quality/0/direct", json!(true)),
            ("/out/quality/0/transport", json!("udp_punch")),
            ("/out/active", json!(2)),
        ] {
            let mut moved = base.clone();
            *moved.pointer_mut(pointer).unwrap() = value;
            assert_ne!(snapshot_hashes(&moved).0, state, "{pointer}");
        }
        // An entry that goes is a change of state.
        let mut fewer = base.clone();
        fewer["out"]["quality"] = json!([]);
        assert_ne!(snapshot_hashes(&fewer).0, state);
    }

    #[test]
    fn only_a_change_of_state_brings_a_report_forward() {
        let fresh = Some(Duration::from_secs(60));
        let secs = Duration::from_secs;
        // State changed: within 5 s, with the snapshot.
        assert_eq!(plan(true, false, fresh, false), (true, secs(5)));
        assert_eq!(plan(true, true, fresh, false), (true, secs(5)));
        // Figures only: the routine 30 s report, carrying the snapshot.
        assert_eq!(plan(false, true, fresh, false), (true, secs(30)));
        // Nothing: a light report every 30 s.
        assert_eq!(plan(false, false, fresh, false), (false, secs(30)));
        // Events go within 5 s; moved figures ride along.
        assert_eq!(plan(false, false, fresh, true), (false, secs(5)));
        assert_eq!(plan(false, true, fresh, true), (true, secs(5)));
        // The first snapshot, and one every 10 minutes, as before.
        assert_eq!(plan(false, false, None, false), (true, secs(5)));
        assert_eq!(
            plan(false, false, Some(SNAPSHOT_EVERY), false),
            (true, secs(5))
        );
        assert_eq!(
            plan(false, false, Some(SNAPSHOT_EVERY - secs(1)), false),
            (false, secs(30))
        );
    }

    #[test]
    fn a_refused_request_gives_up_its_events_then_its_snapshot() {
        let secs = Duration::from_secs;
        let routine = (false, secs(30));
        // Events refused: given up, and the snapshot alone goes next, at the usual pace.
        let (leave, wait) = Leave::after_rejected(true);
        assert_eq!((leave, wait), (Leave::Events, false));
        assert!(!leave.carries_events());
        assert_eq!(leave.plan(routine), (true, secs(5)));
        // The snapshot alone refused too: a light report next, after a wait.
        let (leave, wait) = Leave::after_rejected(false);
        assert_eq!((leave, wait), (Leave::Everything, true));
        assert!(!leave.carries_events());
        assert_eq!(leave.plan((true, secs(5))), (false, secs(5)));
        assert_eq!(leave.plan(routine), routine);
        // Nothing left out: as planned.
        assert!(Leave::Nothing.carries_events());
        assert_eq!(Leave::Nothing.plan((true, secs(5))), (true, secs(5)));
    }

    #[test]
    fn error_sanitization_removes_private_url_parts_before_unicode_truncation() {
        let text = "request (https://user:password@example.com:8443/private/path?token=secret#fragment) failed; wss://example.com/other: closed";
        assert_eq!(
            sanitize_error(text),
            "request (example.com:8443) failed; example.com: closed"
        );
        assert_eq!(
            sanitize_error("dial tcp://user:pass@[2001:db8::1]:8443/path?key=secret"),
            "dial [2001:db8::1]:8443"
        );
        assert_eq!(
            sanitize_error("普通错误: connection refused"),
            "普通错误: connection refused"
        );
        assert_eq!(
            sanitize_error("错误https://user:pass@example.com/path"),
            "错误example.com"
        );
        assert_eq!(
            sanitize_error("failed (user:pass@example.com:8443/private?key=secret#fragment); //example.com/other; example.com:443/path"),
            "failed (example.com:8443); example.com; example.com:443"
        );
        let text = format!("head{}tail", "界".repeat(400));
        let sanitized = sanitize_error(&text);
        assert_eq!(sanitized.chars().count(), 300);
        assert!(sanitized.starts_with("head"));
        assert!(sanitized.ends_with("tail"));
        assert!(sanitized.contains('…'));
    }

    #[test]
    fn public_or_disabled_registration_never_reports() {
        assert!(should_report(false, false));
        assert!(!should_report(true, false));
        assert!(!should_report(false, true));
        assert!(!should_report(true, true));
    }
}
