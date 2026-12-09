//! The sessions this device serves: one entry per logged-in connection, keyed by the connection's
//! id, so that two sessions of one peer (a desktop and a file transfer, say) stay apart.

use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Listed in the snapshot at most; `active` still counts them all.
pub(super) const MAX_LISTED: usize = 8;

struct Session {
    peer: String,
    kind: &'static str,
    transport: &'static str,
    direct: Option<bool>,
    t_ms: u64,
}

#[derive(Default)]
pub(super) struct Inbound {
    sessions: BTreeMap<i32, Session>,
}

impl Inbound {
    /// Returns the `in_start` event's fields; `None` for a connection already counted.
    pub(super) fn start(
        &mut self,
        conn_id: i32,
        peer: &str,
        kind: &'static str,
        transport: &'static str,
        direct: Option<bool>,
        t_ms: u64,
    ) -> Option<Value> {
        if self.sessions.contains_key(&conn_id) {
            return None;
        }
        self.sessions.insert(
            conn_id,
            Session {
                peer: peer.to_owned(),
                kind,
                transport,
                direct,
                t_ms,
            },
        );
        Some(json!({
            "conn_id": conn_id, "peer": peer, "kind": kind,
            "transport": transport, "direct": direct
        }))
    }

    /// Returns the `in_switch` event's fields when the session now runs on another kind of path.
    pub(super) fn switch(
        &mut self,
        conn_id: i32,
        transport: &'static str,
        direct: Option<bool>,
    ) -> Option<Value> {
        let session = self.sessions.get_mut(&conn_id)?;
        if (session.transport, session.direct) == (transport, direct) {
            return None;
        }
        session.transport = transport;
        session.direct = direct;
        Some(json!({
            "conn_id": conn_id, "peer": session.peer,
            "transport": transport, "direct": direct
        }))
    }

    /// Returns the `in_end` event's fields, once per session.
    pub(super) fn end(&mut self, conn_id: i32, reason: &str, now_ms: u64) -> Option<Value> {
        let session = self.sessions.remove(&conn_id)?;
        Some(json!({
            "conn_id": conn_id, "peer": session.peer, "kind": session.kind,
            "duration_ms": now_ms.saturating_sub(session.t_ms), "reason": reason
        }))
    }

    pub(super) fn snapshot(&self) -> Value {
        let sessions: Vec<Value> = self
            .sessions
            .iter()
            .take(MAX_LISTED)
            .map(|(conn_id, session)| {
                json!({
                    "conn_id": conn_id, "peer": session.peer, "kind": session.kind,
                    "transport": session.transport, "direct": session.direct,
                    "t_ms": session.t_ms
                })
            })
            .collect();
        json!({"active": self.sessions.len(), "sessions": sessions})
    }

    pub(super) fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_are_keyed_by_connection_and_end_once() {
        let mut inbound = Inbound::default();
        assert!(inbound
            .start(7, "123456789", "remote", "tcp", Some(true), 100)
            .is_some());
        // The same peer's file transfer is a session of its own.
        assert!(inbound
            .start(8, "123456789", "file_transfer", "relay", Some(false), 200)
            .is_some());
        assert!(inbound
            .start(7, "123456789", "remote", "tcp", Some(true), 300)
            .is_none());
        let end = inbound.end(7, "Reset by the peer", 1_100).unwrap();
        assert_eq!(end["duration_ms"], 1_000);
        assert_eq!(end["kind"], "remote");
        assert!(inbound.end(7, "End", 1_200).is_none());
        let snapshot = inbound.snapshot();
        assert_eq!(snapshot["active"], 1);
        assert_eq!(snapshot["sessions"][0]["conn_id"], 8);
        assert_eq!(snapshot["sessions"][0]["kind"], "file_transfer");
        assert!(inbound.end(8, "End", 1_200).is_some());
        assert!(inbound.is_empty());
    }

    #[test]
    fn a_switch_is_told_only_when_the_path_changes() {
        let mut inbound = Inbound::default();
        assert!(inbound.switch(1, "relay", Some(false)).is_none());
        inbound.start(1, "123456789", "remote", "relay", Some(false), 0);
        assert!(inbound.switch(1, "relay", Some(false)).is_none());
        let switch = inbound.switch(1, "udp_punch", Some(true)).unwrap();
        assert_eq!(switch["transport"], "udp_punch");
        assert_eq!(switch["peer"], "123456789");
        assert!(inbound.switch(1, "udp_punch", Some(true)).is_none());
        assert_eq!(inbound.snapshot()["sessions"][0]["direct"], true);
    }

    #[test]
    fn the_snapshot_lists_eight_and_counts_all() {
        let mut inbound = Inbound::default();
        for conn_id in (1..=11).rev() {
            inbound.start(conn_id, "123456789", "remote", "tcp", None, 0);
        }
        let snapshot = inbound.snapshot();
        assert_eq!(snapshot["active"], 11);
        let sessions = snapshot["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), MAX_LISTED);
        assert_eq!(sessions[0]["conn_id"], 1);
        assert_eq!(sessions[7]["conn_id"], 8);
        assert_eq!(sessions[0]["direct"], Value::Null);
    }
}
