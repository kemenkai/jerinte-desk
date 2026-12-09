use crate::client_status;
use hbb_common::anyhow::{anyhow, Error};
use serde_json::{json, Value};
use std::{
    fmt,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Instant,
};

static ACTIVE: Mutex<AtomicUsize> = Mutex::new(AtomicUsize::new(0));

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

pub(super) struct Attempt {
    peer: String,
    started: Instant,
    state: State,
    transport: &'static str,
    direct: bool,
    connect_ms: u64,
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
        }
    }

    pub(super) fn transport(&mut self, stream_type: &str, direct: bool) {
        self.transport = transport_name(stream_type);
        self.direct = direct;
        self.connect_ms = self.started.elapsed().as_millis() as u64;
    }

    fn last(&self, stage: &str, result: &str, error: Value) {
        client_status::set_out_last(json!({
            "peer": self.peer, "stage": stage, "result": result, "error": error,
            "transport": self.transport, "direct": self.direct,
            "connect_ms": self.connect_ms
        }));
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

    pub(super) fn connected(&mut self) {
        if self.state.connected() {
            change_active(true);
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
