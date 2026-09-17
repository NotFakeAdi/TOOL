//! What the engine reports: serializable, and free of key material by
//! construction (nothing here can hold a signer, key or secret).

use serde::{Deserialize, Serialize};

use crate::control::AuditEntry;

/// A log line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    /// Slot.
    pub slot: u64,
    /// Level.
    pub level: String,
    /// Message.
    pub message: String,
}

/// A strategy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrategyView {
    /// Id.
    pub id: String,
    /// Family.
    pub kind: String,
    /// Configured mode (ceiling).
    pub configured: String,
    /// Effective mode.
    pub effective: String,
    /// Wallets.
    pub wallets: Vec<u32>,
}

/// A wallet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalletView {
    /// Id.
    pub id: u32,
    /// Label.
    pub label: String,
    /// Public address.
    pub address: String,
    /// Health.
    pub health: String,
    /// In-flight attempt.
    pub inflight: Option<String>,
    /// Queue depth.
    pub queued: usize,
    /// Live SOL per the ledger; `None` until opened from chain.
    pub live_sol: Option<i128>,
    /// Paper SOL.
    pub paper_sol: Option<i128>,
    /// Reserved exposure, lamports.
    pub exposure: u64,
}

/// An attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptView {
    /// Intent id.
    pub intent: String,
    /// Attempt number.
    pub attempt: u32,
    /// Strategy.
    pub strategy: String,
    /// Wallet.
    pub wallet: u32,
    /// Legs.
    pub legs: usize,
    /// Mode.
    pub mode: String,
    /// Outcome.
    pub outcome: String,
    /// Fee (paper: estimated; live: from chain).
    pub fee: u64,
    /// Tip.
    pub tip: u64,
    /// Slot.
    pub slot: u64,
    /// Signature (live).
    pub signature: Option<String>,
}

/// Decode counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodeView {
    /// Transactions offered.
    pub transactions: u64,
    /// Decode failures.
    pub failures: u64,
    /// Events produced.
    pub events: u64,
}

/// A PnL report. Lamports as strings (i128); unpriced positions are listed,
/// never valued.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PnlView {
    /// Realized trade PnL.
    pub realized: String,
    /// Fees.
    pub fees: String,
    /// Tips.
    pub tips: String,
    /// Transfer fees.
    pub transfer_fees: String,
    /// Rent deposited (refundable).
    pub rent_deposited: String,
    /// Realized minus every cost.
    pub net_realized: String,
    /// Open positions without a mark: (mint, units, cost).
    pub unpriced: Vec<(String, String, String)>,
}

/// Everything the API serves.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineStatus {
    /// Engine id.
    pub engine_id: String,
    /// Slot.
    pub slot: u64,
    /// Ingest lag, `None` when unmeasured.
    pub stream_lag_slots: Option<u64>,
    /// Cluster.
    pub cluster: String,
    /// Why live is refused, `None` when the gate is open.
    pub live_gate: Option<String>,
    /// Global kill state.
    pub kill: String,
    /// Decode counters.
    pub decode: DecodeView,
    /// Registered pools.
    pub pools: usize,
    /// Strategies.
    pub strategies: Vec<StrategyView>,
    /// Wallets.
    pub wallets: Vec<WalletView>,
    /// Recent attempts, newest first.
    pub attempts: Vec<AttemptView>,
    /// Live PnL.
    pub live_pnl: PnlView,
    /// Paper PnL (estimated costs).
    pub paper_pnl: PnlView,
    /// Limits.
    pub limits: String,
    /// Open reservations.
    pub open_reservations: u32,
    /// Total reserved exposure.
    pub total_exposure: u64,
    /// Alerts firing.
    pub alerts_firing: Vec<String>,
    /// Alert transitions, newest first.
    pub alerts_history: Vec<String>,
    /// Log, newest first.
    pub log: Vec<LogEntry>,
    /// Audit, newest first.
    pub audit: Vec<AuditEntry>,
    /// Landing statistics, when any attempt is terminal.
    pub analytics: Option<String>,
    /// Prometheus exposition.
    pub metrics: String,
}
