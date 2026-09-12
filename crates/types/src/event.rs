//! The normalized market event model. Every data source produces these and
//! nothing else, so a strategy cannot tell which source it is reading.

use crate::amount::Amount;
use crate::certainty::Certainty;
use crate::ids::{Pubkey, Signature, Slot};

/// Protocols the adapters may implement. Adapters own all layout knowledge;
/// this enum only names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum ProtocolId {
    /// pump.fun bonding curve.
    PumpFun,
    /// PumpSwap AMM.
    PumpSwap,
    /// Raydium constant-product AMM.
    RaydiumCpmm,
    /// Raydium AMM v4.
    RaydiumAmmV4,
}

/// The kind of a market event, used as part of [`EventKey`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum EventKind {
    /// A new pool or bonding curve appeared.
    PoolCreated,
    /// A swap executed.
    Swap,
    /// Liquidity migrated between protocols.
    Migration,
}

/// Identity of a logical event.
///
/// The same logical event can arrive more than once at rising certainty; it is
/// then an *upgrade* of this key, not a second event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventKey {
    /// What kind of event this is.
    pub kind: EventKind,
    /// The transaction that produced it.
    pub signature: Signature,
    /// Index within that transaction, for transactions producing several.
    pub index: u16,
}

/// Where an event came from and how much it can be trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventProvenance {
    /// Which data source delivered this version.
    pub source_id: SourceId,
    /// How certain the event is.
    pub certainty: Certainty,
    /// Slot the event belongs to.
    pub slot: Slot,
    /// Account write version, for account-derived events only.
    pub write_version: Option<u64>,
    /// Milliseconds since the Unix epoch when we received it. Metrics only;
    /// never used for expiry or ordering decisions.
    pub recv_millis: u64,
}

/// Identifies a data source instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum SourceId {
    /// Recorded fixtures.
    Replay,
    /// Yellowstone gRPC.
    Yellowstone,
    /// RPC websockets.
    RpcWs,
    /// Jito ShredStream. Reserved; nothing constructs this yet.
    ShredStream,
    /// A test double.
    Fixture,
}

/// A normalized market event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarketEvent {
    /// Identity of this event.
    pub key: EventKey,
    /// Source, certainty, slot.
    pub provenance: EventProvenance,
    /// What happened.
    pub payload: MarketPayload,
}

impl MarketEvent {
    /// Convenience accessor used by the certainty gate.
    #[must_use]
    pub const fn certainty(&self) -> Certainty {
        self.provenance.certainty
    }
}

/// The body of a [`MarketEvent`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MarketPayload {
    /// A pool or bonding curve was created.
    PoolCreated {
        /// Protocol that created it.
        protocol: ProtocolId,
        /// The pool account.
        pool: Pubkey,
        /// The token being launched.
        base_mint: Pubkey,
        /// The quote token (usually wrapped SOL).
        quote_mint: Pubkey,
        /// Account that created it, when the protocol exposes it.
        creator: Option<Pubkey>,
    },
    /// A swap executed against a pool.
    Swap {
        /// Protocol the swap executed on.
        protocol: ProtocolId,
        /// The pool account.
        pool: Pubkey,
        /// Wallet that swapped.
        trader: Pubkey,
        /// Base token delta, positive when the trader received base.
        base_in: Amount,
        /// Quote token delta.
        quote_in: Amount,
        /// Direction from the trader's perspective.
        base_is_input: bool,
    },
    /// Liquidity migrated from one protocol to another.
    Migration {
        /// Protocol the liquidity left.
        from: ProtocolId,
        /// Protocol the liquidity arrived at.
        to: ProtocolId,
        /// The token that migrated.
        base_mint: Pubkey,
        /// The destination pool, when known at event time.
        pool: Option<Pubkey>,
    },
}
