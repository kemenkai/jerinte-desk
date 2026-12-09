use crate::client_status;
use hbb_common::anyhow::{anyhow, Error};
use serde_json::{json, Value};
use std::{
    fmt,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

static ACTIVE: Mutex<AtomicUsize> = Mutex::new(AtomicUsize::new(0));
/// Keys the video sessions' entries in the report's `out.quality`: two sessions with one peer
/// (two windows) stay apart.
static NEXT_WATCH: AtomicU64 = AtomicU64::new(1);
/// The figures of a session go to the report no more often than this; a change of codec or path
/// goes at once.
const QUALITY_EVERY: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct Failure {
    stage: &'static str,
    cause: Error,
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.cause, formatter)
    }
}

impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

pub(super) fn at(stage: &'static str, cause: Error) -> Error {
    Error::new(Failure { stage, cause })
}

pub(super) fn at_message(stage: &'static str, message: impl Into<String>) -> Error {
    at(stage, anyhow!(message.into()))
}

pub(super) fn copy_error(error: &Error) -> Error {
    let message = error.to_string();
    match error.downcast_ref::<Failure>() {
        Some(failure) => at_message(failure.stage, format!("{:#}", failure.cause)).context(message),
        None => anyhow!(message),
    }
}

fn error_code(stage: &str, message: &str) -> &'static str {
    match stage {
        "server" => "no_server",
        "punch" => match message {
            "ID does not exist" => "id_not_exist",
            "Remote desktop is offline" => "offline",
            _ => "other",
        },
        "relay" => "relay_failed",
        "paths" => "all_paths_failed",
        "session" => "session_failed",
        "login" => "login_rejected",
        "closed" => "closed",
        _ => "other",
    }
}

/// What a login error the peer sent says, for `out_login_error`: `None` for the prompts (a
/// password or a code is asked for, or the peer waits for a click), which are no refusal.
fn login_error_code(message: &str) -> Option<&'static str> {
    use crate::client::{
        LOGIN_MSG_2FA_WRONG, LOGIN_MSG_NO_PASSWORD_ACCESS, LOGIN_MSG_PASSWORD_EMPTY,
        LOGIN_MSG_PASSWORD_WRONG, REQUIRE_2FA,
    };
    match message {
        LOGIN_MSG_PASSWORD_EMPTY | REQUIRE_2FA | LOGIN_MSG_NO_PASSWORD_ACCESS => None,
        LOGIN_MSG_PASSWORD_WRONG => Some("password"),
        LOGIN_MSG_2FA_WRONG => Some("2fa"),
        _ => Some("other"),
    }
}

fn transport_name(stream_type: &str) -> &'static str {
    match stream_type {
        "UDP" | "IPv6" => "udp_punch",
        "TCP" => "tcp",
        "KCP" => "kcp",
        "WebRTC" | "WebRTC/IPv6" => "webrtc",
        "Relay" | "WebSocket" => "relay",
        _ => "other",
    }
}

fn failure(stage: &str, message: &str) -> Value {
    if stage == "rendezvous" || stage == "closed" {
        let error = client_status::error_from_message(message);
        if stage == "closed" && error["code"] == "other" {
            client_status::error("closed", message)
        } else {
            error
        }
    } else {
        client_status::error(error_code(stage, message), message)
    }
}

pub(super) fn classify(error: &Error) -> (&'static str, Value) {
    match error.downcast_ref::<Failure>() {
        Some(cause) => (
            cause.stage,
            failure(cause.stage, &format!("{:#}", cause.cause)),
        ),
        None => ("paths", failure("paths", &format!("{error:#}"))),
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
enum State {
    #[default]
    Connecting,
    NeedPassword,
    Connected,
    Finished,
}

impl State {
    fn need_password(&mut self) -> bool {
        if *self != Self::Connecting {
            return false;
        }
        *self = Self::NeedPassword;
        true
    }

    /// A refused login the user is asked to try again after: still before the session, so the
    /// attempt goes on as one waiting for a password.
    fn login_refused(&mut self) -> bool {
        if !matches!(self, Self::Connecting | Self::NeedPassword) {
            return false;
        }
        *self = Self::NeedPassword;
        true
    }

    fn connected(&mut self) -> bool {
        if !matches!(self, Self::Connecting | Self::NeedPassword) {
            return false;
        }
        *self = Self::Connected;
        true
    }

    fn finish(&mut self) -> Option<bool> {
        if *self == Self::Finished {
            return None;
        }
        let active = *self == Self::Connected;
        *self = Self::Finished;
        Some(active)
    }
}

/// A connected session's quality, as the report shows it.
struct Watch {
    key: u64,
    since: Instant,
    codec: Option<String>,
    transport: &'static str,
    direct: bool,
    /// The relay, when the video arrives through one.
    relay: Option<String>,
    /// `None` until the first measuring window is over (and for a session with no video).
    quality: Option<client_status::Quality>,
    published: Option<Instant>,
}

impl Watch {
    fn fields(&self, peer: &str) -> Option<Value> {
        let mut fields = self.quality?.fields();
        fields["peer"] = json!(peer);
        fields["codec"] = json!(self.codec);
        fields["transport"] = json!(self.transport);
        fields["direct"] = json!(self.direct);
        if let Some(relay) = &self.relay {
            fields["relay"] = json!(relay);
        }
        Some(fields)
    }

    fn publish(&mut self, peer: &str) {
        if let Some(fields) = self.fields(peer) {
            client_status::set_out_quality(self.key, Some(fields));
            self.published = Some(Instant::now());
        }
    }
}

pub(super) struct Attempt {
    peer: String,
    started: Instant,
    state: State,
    transport: &'static str,
    direct: bool,
    connect_ms: u64,
    /// The relay the connection dialed, whether or not it won.
    relay_dialed: Option<String>,
    watch: Option<Watch>,
}

impl Attempt {
    pub(super) fn new(peer: String) -> Self {
        client_status::event("conn_start", json!({"peer": peer}));
        Self {
            peer,
            started: Instant::now(),
            state: State::default(),
            transport: "other",
            direct: false,
            connect_ms: 0,
            relay_dialed: None,
            watch: None,
        }
    }

    /// The connection is up, on `stream_type`; `relay` is the relay it dialed, as it dialed it.
    pub(super) fn transport(&mut self, stream_type: &str, direct: bool, relay: Option<String>) {
        self.transport = transport_name(stream_type);
        self.direct = direct;
        self.connect_ms = self.started.elapsed().as_millis() as u64;
        self.relay_dialed = relay
            .filter(|relay| !relay.is_empty())
            .map(|relay| client_status::relay_address(&relay));
    }

    /// The relay of a connection on `transport`: only a relayed one names it.
    fn relay(&self, transport: &str) -> Option<String> {
        (transport == "relay")
            .then(|| self.relay_dialed.clone())
            .flatten()
    }

    fn last(&self, stage: &str, result: &str, error: Value) {
        let mut last = json!({
            "peer": self.peer, "stage": stage, "result": result, "error": error,
            "transport": self.transport, "direct": self.direct,
            "connect_ms": self.connect_ms
        });
        if let Some(relay) = self.relay(self.transport) {
            last["relay"] = json!(relay);
        }
        client_status::set_out_last(last);
    }

    pub(super) fn need_password(&mut self) {
        if self.state.need_password() {
            client_status::event(
                "conn_need_password",
                json!({
                    "peer": self.peer, "transport": self.transport, "connect_ms": self.connect_ms
                }),
            );
            self.last("login", "need_password", Value::Null);
        }
    }

    /// The peer turned the login down with `message` (its words, never a password); `retry` is
    /// whether the user is asked again. A prompt for a password or a code is not a refusal.
    pub(super) fn login_error(&mut self, message: &str, retry: bool) {
        let Some(code) = login_error_code(message) else {
            if retry {
                self.need_password();
            }
            return;
        };
        client_status::out_login_error(&self.peer, code);
        if retry && self.state.login_refused() {
            self.last(
                "login",
                "failed",
                client_status::error("login_rejected", message),
            );
        }
    }

    pub(super) fn connected(&mut self) {
        if self.state.connected() {
            change_active(true);
            self.watch = Some(Watch {
                key: NEXT_WATCH.fetch_add(1, Ordering::Relaxed),
                since: Instant::now(),
                codec: None,
                transport: self.transport,
                direct: self.direct,
                relay: self.relay(self.transport),
                quality: None,
                published: None,
            });
            client_status::event(
                "conn_ok",
                json!({
                    "peer": self.peer, "transport": self.transport,
                    "direct": self.direct, "connect_ms": self.connect_ms
                }),
            );
            self.last("login", "ok", Value::Null);
        }
    }

    /// A video session's last measuring window. The figures go to the report at most every 30
    /// seconds; the first, and a change of codec, at once.
    pub(super) fn quality(&mut self, codec: Option<String>, quality: client_status::Quality) {
        let Some(watch) = self.watch.as_mut() else {
            return;
        };
        let now = Instant::now();
        let due = watch.quality.is_none()
            || watch.codec != codec
            || watch.published.map_or(true, |at| {
                now.saturating_duration_since(at) >= QUALITY_EVERY
            });
        watch.codec = codec;
        watch.quality = Some(quality);
        if due {
            watch.publish(&self.peer);
        }
    }

    /// The video now arrives on another path (`stream_type` as the connection names it). The
    /// connect-time path in `out.last` stays as it was.
    pub(super) fn switched(&mut self, stream_type: &str, direct: bool) {
        let Some(watch) = self.watch.as_mut() else {
            return;
        };
        let transport = transport_name(stream_type);
        if (watch.transport, watch.direct) != (transport, direct) {
            watch.transport = transport;
            watch.direct = direct;
            watch.relay = (transport == "relay")
                .then(|| self.relay_dialed.clone())
                .flatten();
            watch.publish(&self.peer);
        }
    }

    /// The session is over: its entry leaves the report, and a session that measured anything
    /// leaves a summary.
    fn end_watch(&mut self) {
        let Some(watch) = self.watch.take() else {
            return;
        };
        if let Some(mut fields) = watch.fields(&self.peer) {
            fields["duration_ms"] = json!(watch.since.elapsed().as_millis() as u64);
            client_status::event("conn_quality", fields);
        }
        client_status::set_out_quality(watch.key, None);
    }

    pub(super) fn connect_failed(&mut self, error: &Error) {
        let (stage, error) = classify(error);
        self.finish_failed(stage, error);
    }

    pub(super) fn disconnected(&mut self, message: &str) {
        let stage = if self.state == State::Connected {
            "closed"
        } else {
            "session"
        };
        self.failed(stage, message);
    }

    pub(super) fn failed(&mut self, stage: &str, message: &str) {
        self.finish_failed(stage, failure(stage, message));
    }

    fn finish_failed(&mut self, stage: &str, error: Value) {
        if let Some(active) = self.state.finish() {
            if active {
                change_active(false);
                self.end_watch();
                client_status::event("conn_end", json!({"peer": self.peer, "error": error}));
            } else {
                self.connect_ms = self.started.elapsed().as_millis() as u64;
                client_status::event(
                    "conn_failed",
                    json!({
                        "peer": self.peer, "stage": stage, "error": error
                    }),
                );
                self.last(stage, "failed", error);
            }
        }
    }

    pub(super) fn end(&mut self) {
        if let Some(active) = self.state.finish() {
            if active {
                change_active(false);
                self.end_watch();
            }
            client_status::event("conn_end", json!({"peer": self.peer, "error": null}));
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.end();
    }
}

fn change_active(connected: bool) {
    let active = ACTIVE.lock().unwrap_or_else(|error| error.into_inner());
    let count = if connected {
        active.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        active.fetch_sub(1, Ordering::Relaxed) - 1
    };
    client_status::set_out_active(count);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_errors_and_transport_follow_the_protocol() {
        for (stage, message, code) in [
            ("server", "No server available", "no_server"),
            ("punch", "ID does not exist", "id_not_exist"),
            ("punch", "Remote desktop is offline", "offline"),
            ("punch", "Key mismatch", "other"),
            ("relay", "Timeout", "relay_failed"),
            ("paths", "No path", "all_paths_failed"),
            ("session", "Unsecured", "session_failed"),
            ("login", "Rejected", "login_rejected"),
            ("closed", "Reset by the peer", "closed"),
        ] {
            assert_eq!(failure(stage, message)["code"], code);
        }
        for (message, code) in [
            ("DNS lookup failed", "dns_failed"),
            ("failed to lookup address information: nodename nor servname provided, or not known", "dns_failed"),
            ("Name or service not known", "dns_failed"),
            ("No such host is known", "dns_failed"),
            ("Temporary failure in name resolution", "dns_failed"),
            ("Connection refused", "connect_refused"),
            ("TCP connection race timed out", "connect_timeout"),
            ("TLS certificate failed", "tls_failed"),
            ("WebSocket handshake failed", "ws_failed"),
            // Before "websocket", so a websocket that could not resolve or timed out says why.
            ("WebSocket error: failed to lookup address information", "dns_failed"),
            ("Failed to look up host for example.com", "dns_failed"),
            ("WebSocket error: deadline has elapsed", "connect_timeout"),
        ] {
            assert_eq!(failure("rendezvous", message)["code"], code);
            // The registration reports through the same words.
            assert_eq!(client_status::error_from_message(message)["code"], code);
        }
        assert_eq!(transport_name("UDP"), "udp_punch");
        assert_eq!(transport_name("TCP"), "tcp");
        assert_eq!(transport_name("Relay"), "relay");
        assert_eq!(transport_name("WebRTC/IPv6"), "webrtc");
        assert_eq!(transport_name("KCP"), "kcp");
        assert_eq!(transport_name("unrecognized"), "other");
        let error = at_message("punch", "ID does not exist").context("ID does not exist");
        assert_eq!(classify(&error).0, "punch");
        assert_eq!(classify(&error).1["code"], "id_not_exist");
        assert_eq!(error.to_string(), "ID does not exist");
        let error = at(
            "rendezvous",
            anyhow!("DNS lookup failed").context("Failed to connect"),
        );
        let copy = copy_error(&error);
        assert_eq!(copy.to_string(), error.to_string());
        assert_eq!(classify(&copy).1["code"], "dns_failed");
    }

    #[test]
    fn password_then_success_counts_one_connection_and_one_end() {
        let mut state = State::default();
        assert!(state.need_password());
        assert!(!state.need_password());
        assert!(state.connected());
        assert!(!state.connected());
        assert!(!state.need_password());
        assert_eq!(state.finish(), Some(true));
        assert_eq!(state.finish(), None);
        assert!(!state.connected());
    }

    #[test]
    fn quality_goes_out_first_on_change_and_then_at_most_every_half_minute() {
        let sample = client_status::Quality {
            rtt_ms: Some(30),
            fps: 30,
            kbps: 2_000,
            target_kbps: 4_000,
            lowered: false,
        };
        let mut attempt = Attempt::new("123456789".to_owned());
        // Not connected: nothing is watched.
        attempt.quality(Some("H264".to_owned()), sample);
        assert!(attempt.watch.is_none());
        attempt.transport(
            "Relay",
            false,
            Some("wss://relay.example.com/ws/relay".to_owned()),
        );
        attempt.connected();
        let published = |attempt: &Attempt| attempt.watch.as_ref().unwrap().published;
        assert_eq!(published(&attempt), None);
        attempt.quality(Some("H264".to_owned()), sample);
        assert!(published(&attempt).is_some());
        // Marked as published in the future, so that any later time is too soon.
        let later = Instant::now() + Duration::from_secs(3600);
        attempt.watch.as_mut().unwrap().published = Some(later);
        // The figures moved, but too soon after the last.
        attempt.quality(
            Some("H264".to_owned()),
            client_status::Quality { fps: 10, ..sample },
        );
        assert_eq!(published(&attempt), Some(later));
        // The codec changed: at once.
        attempt.quality(Some("VP9".to_owned()), sample);
        assert_ne!(published(&attempt), Some(later));
        attempt.watch.as_mut().unwrap().published = Some(later);
        // So does a change of path.
        attempt.switched("UDP", true);
        assert_ne!(published(&attempt), Some(later));
        let watch = attempt.watch.as_ref().unwrap();
        assert_eq!((watch.transport, watch.direct), ("udp_punch", true));
        assert_eq!(watch.fields("123456789").unwrap()["codec"], "VP9");
        // Off the relay, the entry names none.
        assert!(watch.fields("123456789").unwrap().get("relay").is_none());
        attempt.end();
        assert!(attempt.watch.is_none());
    }

    #[test]
    fn only_a_relayed_connection_names_its_relay() {
        let mut attempt = Attempt::new("123456789".to_owned());
        attempt.transport("Relay", false, Some("relay.example.com:21117".to_owned()));
        assert_eq!(
            attempt.relay("relay").as_deref(),
            Some("relay.example.com:21117")
        );
        attempt.connected();
        let watch = attempt.watch.as_ref().unwrap();
        assert_eq!(watch.relay.as_deref(), Some("relay.example.com:21117"));
        // A relay was dialed but another path won.
        let mut attempt = Attempt::new("123456789".to_owned());
        attempt.transport("UDP", true, Some("relay.example.com:21117".to_owned()));
        assert_eq!(attempt.relay(attempt.transport), None);
        attempt.connected();
        assert_eq!(attempt.watch.as_ref().unwrap().relay, None);
        // The video moves to the relay later: now it names it.
        attempt.switched("Relay", false);
        assert_eq!(
            attempt.watch.as_ref().unwrap().relay.as_deref(),
            Some("relay.example.com:21117")
        );
    }

    #[test]
    fn every_refused_login_is_told_and_prompts_are_not_refusals() {
        use crate::client::{
            LOGIN_MSG_2FA_WRONG, LOGIN_MSG_NO_PASSWORD_ACCESS, LOGIN_MSG_OFFLINE,
            LOGIN_MSG_PASSWORD_EMPTY, LOGIN_MSG_PASSWORD_WRONG, REQUIRE_2FA,
        };
        for prompt in [
            LOGIN_MSG_PASSWORD_EMPTY,
            REQUIRE_2FA,
            LOGIN_MSG_NO_PASSWORD_ACCESS,
        ] {
            assert_eq!(login_error_code(prompt), None, "{prompt}");
        }
        assert_eq!(login_error_code(LOGIN_MSG_PASSWORD_WRONG), Some("password"));
        assert_eq!(login_error_code(LOGIN_MSG_2FA_WRONG), Some("2fa"));
        assert_eq!(login_error_code(LOGIN_MSG_OFFLINE), Some("other"));
        // Asked for a password, refused twice, then let in: one connection.
        let mut state = State::default();
        assert!(state.need_password());
        assert!(state.login_refused());
        assert!(state.login_refused());
        assert!(state.connected());
        assert!(!state.login_refused());
        assert_eq!(state.finish(), Some(true));
        assert!(!state.login_refused());
    }

    #[test]
    fn failure_or_cancellation_ends_each_attempt_once_without_counting_it() {
        for prompt in [false, true] {
            let mut state = State::default();
            if prompt {
                assert!(state.need_password());
            }
            assert_eq!(state.finish(), Some(false));
            assert_eq!(state.finish(), None);
            assert!(!state.need_password());
            assert!(!state.connected());
        }
    }
}
