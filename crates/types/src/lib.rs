//! Core domain types shared by every crate in the workspace.
//!
//! Rules this crate is held to:
//! - No floating point. Money is integers in base units (enforced by `xtask`).
//! - No dependency on any other workspace crate.
//! - Nothing here performs I/O or reads a clock directly.

pub mod amount;
pub mod certainty;
pub mod clock;
pub mod event;
pub mod ids;
pub mod intent;
pub mod market;
pub mod mode;
pub mod programs;
pub mod tx;

pub use amount::{Amount, AmountError, Lamports};
pub use certainty::Certainty;
pub use clock::{Clock, Rng};
pub use event::{
    EventKey, EventKind, EventProvenance, MarketEvent, MarketPayload, ProtocolId, SourceId,
};
pub use ids::{IntentId, Pubkey, Signature, Slot, StrategyId, WalletId};
pub use intent::{Fill, Guard, LegOf, Side, SwapIntent};
pub use market::{
    PoolFacts, PositionFacts, QuoteFacts, SwapAmount, TokenFacts, Tristate, WalletClass,
    WalletFacts,
};
pub use mode::Mode;
