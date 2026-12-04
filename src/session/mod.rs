//! Fork: multipath sessions, phase 0. One login session that can run over several transport paths.
//!
//! Mostly pure state and wire helpers. Phase 1 wires it into `server.rs` / `client.rs` step by
//! step: `mux::SessionIo` is already what both connection loops talk through.
//!
//! - `auth`: session secret, attach proof, challenge/nonce/rate-limit verifier
//! - `path`: path ids, kinds, states
//! - `state`: the session's path table and per-direction switch state machine
//! - `order`: bounded queue and the ordering buffer that holds new-path messages until the
//!   switch marker arrives
//! - `actor`: the task behind a `SessionMux`: ordering point, switch protocol, path table
//! - `attach`: requests of further paths (a stub until the attach task)
//! - `legs`: connection legs that keep running after the race (client)
//! - `bind`: the bind handshake decisions of both sides
//! - `registry`: the controlled side's table of bound sessions (what an attach looks up)
//! - `mux`: the runtime interface (`SessionIo`) the connection code talks through
//! - `negotiate`: capability negotiation
//! - `quality`: path probes and the choice of the path to send on (protocol v2)
//! - `wire`: builders for the protobuf messages

#![allow(dead_code)] // not wired into the connection code until phase 1

pub mod actor;
pub mod attach;
pub mod auth;
pub mod bind;
pub mod legs;
pub mod mux;
#[cfg(test)]
mod mux_tests;
pub mod negotiate;
pub mod order;
pub mod path;
pub mod quality;
pub mod registry;
pub mod retry;
pub mod state;
pub mod wire;
