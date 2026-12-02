//! Symmetric <-> cone UDP hole punching with port prediction.
//!
//! The controller's leg is `leg` (driven by `client.rs`), the target's is `target` (driven by
//! `rendezvous_mediator.rs`); the rest are their building blocks. Some of those have parts the
//! two do not use, hence the blanket `dead_code` allowance.
#![allow(dead_code)]

pub mod classify;
#[cfg(test)]
mod e2e_tests;
#[cfg(test)]
mod fixture;
pub mod leg;
pub mod packet;
pub mod plan;
pub mod s_side;
pub mod stun;
pub mod t_side;
pub mod target;
pub mod wire;
