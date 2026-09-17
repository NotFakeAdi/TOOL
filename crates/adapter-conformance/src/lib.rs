//! Execution conformance for the protocol adapters.
//!
//! This crate has no contents: it exists to hold the LiteSVM tests in
//! `tests/`, which run adapter-built instructions against programs dumped
//! from mainnet. Keeping them here means the agave runtime and the Solana
//! SDK crates stay out of every shipping crate's dependency graph — nothing
//! depends on this crate, and it has no library API.
