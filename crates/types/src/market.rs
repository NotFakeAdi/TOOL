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
    /// Base mint is owned by the Token-2022 program.
    pub base_token_2022: bool,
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
    /// Protocol fees (LP, protocol, creator, other) the quote pays, in
    /// `fee_mint` base units. Already reflected in the amounts.
    pub protocol_fees: u64,
    /// Mint the protocol fees are denominated in.
    pub fee_mint: Pubkey,
    /// Token-2022 transfer fees withheld on input and output. Already
    /// reflected in the amounts.
    pub input_transfer_fee: u64,
    /// See `input_transfer_fee`.
    pub output_transfer_fee: u64,
    /// Slot of the pool state.
    pub pool_slot: Slot,
}

/// A position the ledger holds, from chain truth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PositionFacts {
    /// Base units held.
    pub units: u128,
    /// Remaining cost basis, lamports.
    pub cost_lamports: u128,
    /// Slot the oldest open lot was acquired.
    pub opened_slot: Slot,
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
    /// Base units held by the ten largest observed holders other than the
    /// token's own pools; `None` before any balance was observed.
    pub top_holders_units: Option<u64>,
    /// Base units the creator was last observed holding; `None` when the
    /// creator or every balance is unknown.
    pub creator_units: Option<u64>,
}

/// How a wallet behaves, inferred from observed trades.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WalletClass {
    /// Buys in the first slots of launches.
    Sniper,
    /// Enters and exits within a few slots.
    Scalper,
    /// Holds for long periods.
    Holder,
    /// Trades both sides of the same pool in one slot.
    Arbitrageur,
    /// Too few trades to say.
    Undetermined,
}

/// What the wallet graph knows about an external wallet, from observed
/// trades only. Counts cover the observation window, not the wallet's life.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalletFacts {
    /// The wallet.
    pub wallet: Pubkey,
    /// Trades observed.
    pub trades: u32,
    /// Round trips closed (sells matched against observed buys).
    pub closed: u32,
    /// Closed round trips with a gain.
    pub wins: u32,
    /// Realized PnL in lamports over closed round trips of SOL-quoted
    /// trades; `None` before any closed round trip.
    pub realized_pnl_lamports: Option<i128>,
    /// Lamports spent on the observed buys that closed.
    pub closed_cost_lamports: u128,
    /// Mean hold, slots, over closed round trips.
    pub mean_hold_slots: Option<u64>,
    /// Slot of the latest trade.
    pub last_trade_slot: Option<Slot>,
    /// Behaviour, inferred.
    pub class: WalletClass,
}
