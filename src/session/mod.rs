//! Fork: multipath sessions, phase 0. One login session that can run over several transport paths.
//!
//! Everything here is pure state and wire helpers: nothing touches a socket or the live
//! connection yet (phase 1 wires it into `server.rs` / `client.rs`).
//!
//! - `auth`: session secret, attach proof, challenge/nonce/rate-limit verifier
//! - `path`: path ids, kinds, states
//! - `state`: the session's path table and per-direction switch state machine
//! - `order`: bounded queue and the ordering buffer that holds new-path messages until the
//!   switch marker arrives
//! - `negotiate`: capability negotiation
//! - `wire`: builders for the protobuf messages

#![allow(dead_code)] // not wired into the connection code until phase 1

pub mod auth;
pub mod negotiate;
pub mod order;
pub mod path;
pub mod state;
pub mod wire;
