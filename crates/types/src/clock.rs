//! Injected time and randomness.
//!
//! Strategies must be deterministic under replay, so they never read the
//! system clock or a global RNG. Both come in through these traits, and the
//! test doubles live in `tool-testkit`.

use crate::ids::Slot;

/// Slot-driven time. Wall-clock milliseconds are available for metrics and
/// logs only — never for expiry, ordering or retry decisions.
pub trait Clock: Send + Sync {
    /// The current chain slot as this process understands it.
    fn slot(&self) -> Slot;

    /// Milliseconds since the Unix epoch, for metrics and human-facing logs.
    fn now_millis(&self) -> u64;
}

/// Deterministic randomness source.
pub trait Rng: Send {
    /// Next pseudo-random value.
    fn next_u64(&mut self) -> u64;
}
