//! Events that can come in bursts (a peer guessing passwords, a peer that keeps asking for a
//! relay that fails) are merged: per key, the first `IMMEDIATE` of a minute go at once with
//! `count` 1, and the ones after them go as one event at the minute's end, with their `count`.
//! Under a steady stream that is one event a minute per key. A few mistyped passwords thus go
//! out before a process that ends soon after (the desktop service restarts after a session)
//! could lose them.

use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) const WINDOW_MS: u64 = 60_000;
/// Occurrences per key and minute that go at once, before merging starts.
pub(super) const IMMEDIATE: u64 = 3;
/// Keys of a peer tracked at once; past that, a new peer is merged under no peer, so that peers
/// made up on the spot cannot grow this without bound (the keys of no peer are a handful: one per
/// type and reason).
const MAX_KEYS: usize = 32;

/// The event type, the peer (empty for none) and what is merged on (the reason, code or stage).
type Key = (&'static str, String, &'static str);

struct Window {
    opened_ms: u64,
    /// The fields of the last event merged, `count` aside.
    fields: Value,
    /// Merged since the window opened, not counting the ones that went at once.
    count: u64,
    /// Gone at once in this window.
    sent: u64,
}

#[derive(Default)]
pub(super) struct Coalescer {
    windows: BTreeMap<Key, Window>,
}

impl Coalescer {
    /// Takes one occurrence; returns the event's fields when it is to go now.
    pub(super) fn record(
        &mut self,
        kind: &'static str,
        peer: &str,
        on: &'static str,
        fields: Value,
        now_ms: u64,
    ) -> Option<Value> {
        let mut key = (kind, peer.to_owned(), on);
        let mut fields = fields;
        if !self.windows.contains_key(&key) && self.windows.len() >= MAX_KEYS {
            key.1 = String::new();
            // Many peers at once share one bucket, which names none of them.
            if let Some(map) = fields.as_object_mut() {
                map.remove("peer");
            }
        }
        match self.windows.get_mut(&key) {
            Some(window) if now_ms.saturating_sub(window.opened_ms) < WINDOW_MS => {
                if window.sent < IMMEDIATE {
                    window.sent += 1;
                    return Some(with_count(fields, 1));
                }
                window.count += 1;
                window.fields = fields;
                None
            }
            Some(window) => {
                // A window past its end that `due` has not taken yet: what it holds goes first,
                // and a burst still going on gets nothing at once in the new minute.
                let held = window.count;
                window.opened_ms = now_ms;
                window.count = 0;
                window.sent = if held > 0 { IMMEDIATE } else { 1 };
                window.fields = fields.clone();
                Some(with_count(fields, held + 1))
            }
            None => {
                self.windows.insert(
                    key,
                    Window {
                        opened_ms: now_ms,
                        fields: fields.clone(),
                        count: 0,
                        sent: 1,
                    },
                );
                Some(with_count(fields, 1))
            }
        }
    }

    /// The merged events whose minute is over, as (type, fields). A window that merged anything
    /// starts another minute, so that a burst still going on stays at one event a minute.
    pub(super) fn due(&mut self, now_ms: u64) -> Vec<(&'static str, Value)> {
        let mut out = Vec::new();
        self.windows.retain(|(kind, _, _), window| {
            if now_ms.saturating_sub(window.opened_ms) < WINDOW_MS {
                return true;
            }
            if window.count == 0 {
                return false;
            }
            out.push((*kind, with_count(window.fields.clone(), window.count)));
            window.opened_ms = now_ms;
            window.count = 0;
            // Still a burst: its next minute merges from the first.
            window.sent = IMMEDIATE;
            true
        });
        out
    }
}

fn with_count(mut fields: Value, count: u64) -> Value {
    if !fields.is_object() {
        fields = json!({});
    }
    fields["count"] = json!(count);
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reject(peer: &str, reason: &str) -> Value {
        json!({"peer": peer, "reason": reason})
    }

    #[test]
    fn a_burst_goes_as_the_first_few_and_then_one_a_minute() {
        let mut merged = Coalescer::default();
        // The first `IMMEDIATE` of a minute go at once, one by one.
        for t in 0..IMMEDIATE {
            let sent = merged
                .record(
                    "in_reject",
                    "1",
                    "password",
                    reject("1", "password"),
                    t * 1_000,
                )
                .unwrap();
            assert_eq!(sent["count"], 1);
        }
        for t in IMMEDIATE..=9 {
            assert!(merged
                .record(
                    "in_reject",
                    "1",
                    "password",
                    reject("1", "password"),
                    t * 1_000
                )
                .is_none());
        }
        // Another reason, or another peer, is a key of its own.
        assert!(merged
            .record("in_reject", "1", "blocked", reject("1", "blocked"), 1_000)
            .is_some());
        assert!(merged
            .record("in_reject", "2", "password", reject("2", "password"), 1_000)
            .is_some());
        assert!(merged.due(WINDOW_MS - 1).is_empty());
        let due = merged.due(WINDOW_MS);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, "in_reject");
        assert_eq!(
            due[0].1,
            json!({"peer": "1", "reason": "password", "count": 10 - IMMEDIATE})
        );
        // The burst goes on: merged into the next minute, not sent one by one.
        assert!(merged
            .record(
                "in_reject",
                "1",
                "password",
                reject("1", "password"),
                WINDOW_MS + 1
            )
            .is_none());
        assert_eq!(merged.due(2 * WINDOW_MS)[0].1["count"], 1);
        // Quiet for a minute: the window closes, and the next one goes at once again.
        assert!(merged.due(3 * WINDOW_MS).is_empty());
        assert!(merged.windows.is_empty());
        assert_eq!(
            merged
                .record(
                    "in_reject",
                    "1",
                    "password",
                    reject("1", "password"),
                    3 * WINDOW_MS
                )
                .unwrap()["count"],
            1
        );
    }

    #[test]
    fn a_window_past_its_end_hands_over_what_it_held() {
        let mut merged = Coalescer::default();
        let fields = json!({"stage": "relay"});
        merged.record("in_failed", "", "relay", fields.clone(), 0);
        merged.record("in_failed", "", "relay", fields.clone(), 10);
        merged.record("in_failed", "", "relay", fields.clone(), 20);
        // Past the ones that go at once, two are held.
        assert!(merged
            .record("in_failed", "", "relay", fields.clone(), 30)
            .is_none());
        assert!(merged
            .record("in_failed", "", "relay", fields.clone(), 40)
            .is_none());
        // `due` did not run in time: the two held are counted with this one.
        let sent = merged
            .record("in_failed", "", "relay", fields, WINDOW_MS + 5)
            .unwrap();
        assert_eq!(sent, json!({"stage": "relay", "count": 3}));
        assert!(merged.due(2 * WINDOW_MS + 5).is_empty());
    }

    #[test]
    fn made_up_peers_cannot_grow_the_windows_without_bound() {
        let mut merged = Coalescer::default();
        for peer in 0..MAX_KEYS {
            let peer = peer.to_string();
            assert!(merged
                .record("in_reject", &peer, "password", reject(&peer, "password"), 0)
                .is_some());
        }
        // Over the bound: merged under no peer, the first few of them still going at once.
        for peer in ["u", "v", "x"] {
            let sent = merged
                .record(
                    "out_login_error",
                    peer,
                    "password",
                    json!({"peer": peer, "code": "password"}),
                    0,
                )
                .unwrap();
            assert!(sent.get("peer").is_none());
            assert_eq!(sent["count"], 1);
        }
        for peer in ["y", "z"] {
            assert!(merged
                .record(
                    "out_login_error",
                    peer,
                    "password",
                    json!({"peer": peer, "code": "password"}),
                    1
                )
                .is_none());
        }
        assert_eq!(merged.windows.len(), MAX_KEYS + 1);
        let due = merged.due(WINDOW_MS);
        assert_eq!(
            due,
            vec![("out_login_error", json!({"code": "password", "count": 2}))]
        );
        // The peers that merged nothing are let go.
        assert_eq!(merged.windows.len(), 1);
    }
}
