//! Symmetric <-> cone UDP hole punching with port prediction.
//!
//! The controller's leg is `leg` (driven by `client.rs`), the target's is `target` (driven by
//! `rendezvous_mediator.rs`); the rest are their building blocks. Some of those have parts the
//! two do not use, hence the blanket `dead_code` allowance.
//!
//! With the option on and no NAT result cached, the first registration waits up to 3 s for STUN
//! (deliberate, so it declares its capability at once); with the option off there is no wait.
#![allow(dead_code)]

pub mod classify;
#[cfg(test)]
mod e2e_tests;
#[cfg(test)]
mod fixture;
pub mod leg;
pub mod packet;
pub mod plan;
pub mod registered;
pub mod s_side;
pub mod stun;
pub mod t_side;
pub mod target;
pub mod wire;
