//! What crosses process boundaries: operator commands, engine status, and
//! the bus subjects and envelopes that carry them.
//!
//! Serde types only. Nothing here can hold a key, sign, or reach a cluster,
//! which is why the API service depends on this crate and not on the engine.

pub mod bus;
pub mod control;
pub mod status;
