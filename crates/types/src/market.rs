//! Facts about pools and tokens that strategies may read.
//!
//! Everything a strategy filters on arrives through these structures, built
//! by the engine from chain state and adapters. A value that is not known is
//! `None` (or [`Tristate::Unknown`]), never zero: "no holders known" and
//! "zero holders" are different claims.

use crate::event::ProtocolId;
use crate::ids::{Pubkey, Slot};
use crate::intent::Side;

/// Yes, no, or unknown — and unknown behaves as no.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tristate {
    /// Known to hold.
    Yes,
    /// Known not to hold.
    No,
    /// Cannot be determined; callers must treat as `No`.
    Unknown,
}

/// Exactly what the trader fixes; the other side floats within the guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapAmount {
    /// Spend exactly this much input.
    ExactIn(u64),
    /// Receive exactly this much output.
    ExactOut(u64),
}

/// A pool's state as the engine last resolved it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolFacts {
    /// Protocol.
    pub protocol: ProtocolId,
    /// Pool or curve account.
    pub pool: Pubkey,
    /// Base mint.
    pub base_mint: Pubkey,
    /// Quote mint.
    pub quote_mint: Pubkey,
    /// Base units the pool can pay out (real reserves for curves).
    pub base_reserve: u64,
    /// Quote units in the pool (real reserves for curves).
    pub quote_reserve: u64,
    /// Base decimals.
    pub base_decimals: u8,
    /// Quote decimals.
    pub quote_decimals: u8,
    /// Base supply, from the mint.
    pub base_supply: u64,
    /// Fully diluted value in quote base units at the pool's marginal price;
    /// `None` when the price is undefined (an empty side).
    pub market_cap_quote: Option<u128>,
    /// Whether the pool accepts swaps now (curve not complete, swaps enabled).
    pub tradable: bool,
    /// Whether the base token can be sold, per its mint.
    pub sellable: Tristate,
    /// Base mint still has a mint authority.
    pub mint_authority: bool,
    /// Base mint still has a freeze authority.
    pub freeze_authority: bool,
    /// Token-2022 transfer fee on the base mint, bps now in force; `Some(0)`
    /// when the mint has none.
    pub transfer_fee_bps: Option<u16>,
    /// Slot of the newest account the facts were built from.
    pub slot: Slot,
}

/// An executable quote, computed by the engine with the protocol adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteFacts {
    /// Pool.
    pub pool: Pubkey,
    /// Direction.
    pub side: Side,
    /// Everything leaving the trader, base units of the input mint.
    pub amount_in: u64,
    /// Everything reaching the trader, net of every fee.
    pub amount_out: u64,
    /// The guard limit derived at the requested slippage (min out for
    /// exact-in, max in for exact-out).
    pub guard_limit: u64,
    /// Slot of the pool state.
    pub pool_slot: Slot,
}

/// What intelligence knows about a token. Unknown stays `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TokenFacts {
    /// The mint.
    pub mint: Pubkey,
    /// Creator, when a launch was observed.
    pub creator: Option<Pubkey>,
    /// Slot the launch was observed.
    pub launched_slot: Option<Slot>,
    /// Distinct wallets observed holding a non-zero balance.
    pub observed_holders: Option<u32>,
    /// Launches previously observed from the same creator.
    pub creator_prior_launches: Option<u32>,
    /// Of those, launches that migrated off the bonding curve.
    pub creator_prior_migrations: Option<u32>,
    /// Buys observed.
    pub buys: Option<u32>,
    /// Sells observed.
    pub sells: Option<u32>,
}
