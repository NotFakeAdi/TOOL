//! The engine: one process holding the whole hot path.
//!
//! ```text
//! ingest → market state → strategies → opportunity/risk → wallet actor
//!   → build → journal → paper | simulate | sign → submit → confirm
//!   → ledger from chain truth → risk release → reconciliation
//! ```
//!
//! No network or database round trip sits between stages; the cluster is
//! touched only to fetch a blockhash, simulate, submit and confirm.

pub mod assemble;
pub mod backfill;
pub mod backtest;
pub mod book;
pub mod builder;
pub mod engine;
pub mod gate;
pub mod preflight;
pub mod rpc_cluster;
pub mod run;
pub mod wallets;

pub use tool_protocol::{bus, control, status};

pub use engine::{Cluster, Engine, EngineConfig, EngineParts, StrategySlot, Work};
