//! What a strategy is allowed to produce: an intent. Never a transaction,
//! never a signature, never a submission.

use crate::amount::{Amount, Lamports};
use crate::ids::{IntentId, Pubkey, Slot, StrategyId, WalletId};

/// Trade direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    /// Acquire the base token.
    Buy,
    /// Dispose of the base token.
    Sell,
}

/// The on-chain protection carried by the swap instruction itself.
///
/// This is what makes an unsimulated trade safe: the program rejects the swap
/// rather than filling it at a price we did not accept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guard {
    /// Minimum output we will accept.
    MinOut(Amount),
    /// Maximum input we will spend.
    MaxIn(Amount),
}

/// What actually happened on chain, derived from confirmed balance deltas.
///
/// Never derived from a quote: the ledger is built from what the chain did
/// (ADR-015).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fill {
    /// The intent this fill settles.
    pub intent_id: IntentId,
    /// Slot it landed in.
    pub slot: Slot,
    /// Base token delta.
    pub base_delta: Amount,
    /// Quote token delta.
    pub quote_delta: Amount,
}

/// A strategy's request to trade.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwapIntent {
    /// Deterministic identity; duplicates collapse onto the same id.
    pub intent_id: IntentId,
    /// Strategy that produced it.
    pub strategy: StrategyId,
    /// Wallet that should execute it.
    pub wallet: WalletId,
    /// Token being traded.
    pub base_mint: Pubkey,
    /// Pool the strategy chose; the engine re-resolves and re-quotes it.
    pub pool: Pubkey,
    /// Direction.
    pub side: Side,
    /// Size: quote units spent for a buy, base units sold for a sell
    /// (always exact-in).
    pub size: Amount,
    /// On-chain protection.
    pub guard: Guard,
    /// Slippage tolerance used to derive the guard.
    pub max_slippage_bps: u16,
    /// Slot the triggering event belonged to.
    pub trigger_slot: Slot,
    /// Most this trade may pay in base + priority fees. Risk caps it again.
    pub fee_cap: Lamports,
    /// Most this trade may pay in tips. Risk caps it again.
    pub tip_cap: Lamports,
    /// Set when this intent is one leg of an all-or-nothing group.
    pub group: Option<LegOf>,
}

/// Membership of an atomic group: every leg executes in one transaction or
/// one bundle, or none does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LegOf {
    /// Group identity, shared by every leg.
    pub group: IntentId,
    /// Position of this leg in execution order.
    pub index: u8,
    /// Number of legs.
    pub count: u8,
}
