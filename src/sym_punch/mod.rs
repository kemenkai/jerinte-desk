//! Symmetric <-> cone UDP hole punching with port prediction.
//!
//! Self-contained building blocks; nothing in the connection code uses them yet, hence the
//! blanket `dead_code` allowance until the wiring tasks land.
#![allow(dead_code)]

pub mod classify;
#[cfg(test)]
mod fixture;
pub mod packet;
pub mod plan;
pub mod s_side;
pub mod stun;
pub mod t_side;
pub mod wire;
