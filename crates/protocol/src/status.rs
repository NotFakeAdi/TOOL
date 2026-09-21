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
    /// The strategy's own diagnostics.
    pub diagnostics: Vec<(String, String)>,
}

/// A normalized market event, as the feed shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedEntry {
    /// Slot.
    pub slot: u64,
    /// `pool_created`, `swap`, `migration`.
    pub kind: String,
    /// Protocol.
    pub protocol: String,
    /// Pool.
    pub pool: Option<String>,
    /// Base mint, when the event names it.
    pub mint: Option<String>,
    /// Trader or creator.
    pub actor: Option<String>,
    /// Side for swaps.
    pub side: Option<String>,
    /// Base amount (raw) for swaps.
    pub base: Option<u64>,
    /// Quote amount (raw) for swaps.
    pub quote: Option<u64>,
    /// Transaction signature.
    pub signature: String,
}

/// A pool ranked by recent activity, with facts resolved from chain state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolRow {
    /// Pool.
    pub pool: String,
    /// Protocol.
    pub protocol: String,
    /// Base mint.
    pub base_mint: String,
    /// Quote reserve, raw.
    pub quote_reserve: u64,
    /// Base reserve, raw.
    pub base_reserve: u64,
    /// Market cap in quote units; `None` when undefined.
    pub market_cap: Option<String>,
    /// Swaps in the window.
    pub swaps: u32,
    /// Quote volume in the window.
    pub volume: String,
    /// Accepts swaps.
    pub tradable: bool,
    /// `Yes`, `No`, `Unknown`.
    pub sellable: String,
    /// Token-2022 transfer fee bps; `None` unknown.
    pub transfer_fee_bps: Option<u16>,
    /// Base mint is a Token-2022 mint.
    #[serde(default)]
    pub token_2022: bool,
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
    /// Route: `none` (paper/simulate), `rpc`, `jito-bundle`.
    pub route: String,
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
    /// Limits, by name.
    pub limits: Vec<(String, String)>,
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
    /// Landing statistics per route, when any live attempt is terminal.
    pub analytics: Vec<RouteAnalytics>,
    /// Prometheus exposition.
    pub metrics: String,
    /// Recent market events, newest first.
    pub feed: Vec<FeedEntry>,
    /// Recent launches, newest first.
    pub launches: Vec<FeedEntry>,
    /// Most active pools with resolved facts.
    pub top_pools: Vec<PoolRow>,
    /// Pools with activity whose state is not held.
    pub unresolved_pools: usize,
    /// Configuration summary (no secrets, no key locations).
    pub config: Vec<(String, String)>,
}

/// Execution analytics for one route.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteAnalytics {
    /// Route.
    pub route: String,
    /// Terminal attempts.
    pub attempts: u64,
    /// Landed (ok or failed).
    pub landed: u64,
    /// Landed and succeeded.
    pub succeeded: u64,
    /// Expired.
    pub expired: u64,
    /// Landed share, bps.
    pub land_rate_bps: u16,
    /// Slots to land: p50, p95, max.
    pub slots_to_land: Option<(u64, u64, u64)>,
    /// Sends per attempt ×100.
    pub sends_per_attempt_x100: u64,
    /// Fees paid by successful attempts, lamports.
    pub fees_succeeded: String,
    /// Tips paid by successful attempts, lamports.
    pub tips_succeeded: String,
    /// Fees and tips paid by landed failures, lamports.
    pub wasted_on_failures: String,
}

/// Token intelligence for one mint. Unknown fields are `None`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenView {
    /// Mint.
    pub mint: String,
    /// Creator.
    pub creator: Option<String>,
    /// Launch slot.
    pub launched_slot: Option<u64>,
    /// Holders observed.
    pub observed_holders: Option<u32>,
    /// Creator's prior launches observed.
    pub creator_prior_launches: Option<u32>,
    /// Of those, migrated.
    pub creator_prior_migrations: Option<u32>,
    /// Buys observed.
    pub buys: Option<u32>,
    /// Sells observed.
    pub sells: Option<u32>,
    /// Top observed holders (address, amount) and their share of observed
    /// balances in bps.
    pub top_holders: Option<(Vec<(String, u64)>, u16)>,
    /// Share of supply, bps, the ten largest observed holders hold (the
    /// token's own pools excluded).
    #[serde(default)]
    pub top_holders_supply_bps: Option<u16>,
    /// Share of supply, bps, the creator was last observed holding.
    #[serde(default)]
    pub creator_supply_bps: Option<u16>,
    /// Pools trading it.
    pub pools: Vec<PoolRow>,
}

/// Wallet intelligence for one external wallet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalletIntelView {
    /// Wallet.
    pub wallet: String,
    /// Trades observed.
    pub trades: u32,
    /// Closed round trips.
    pub closed: u32,
    /// Wins.
    pub wins: u32,
    /// Realized PnL, lamports; `None` before any closed round trip.
    pub realized_pnl_lamports: Option<String>,
    /// Win rate bps.
    pub win_rate_bps: Option<u16>,
    /// ROI bps.
    pub roi_bps: Option<i64>,
    /// Mean hold, slots.
    pub mean_hold_slots: Option<u64>,
    /// Last trade slot.
    pub last_trade_slot: Option<u64>,
    /// Behaviour class (inferred).
    pub class: String,
    /// Protocols by trades.
    pub protocols: Vec<(String, u32)>,
    /// Median entry market cap.
    pub median_entry_market_cap: Option<String>,
    /// Observed funders: (from, lamports, slot).
    pub funded_by: Vec<(String, u64, u64)>,
    /// Inferred cluster id.
    pub cluster: Option<u64>,
}
