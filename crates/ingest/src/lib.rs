//! Data ingestion: the source boundary and the normalized event model.
//!
//! Three properties matter here:
//!
//! 1. **Certainty is part of the model** ([`tool_types::Certainty`]), so a
//!    pre-consensus source like ShredStream can be added later without
//!    changing strategies (ADR-022). Nothing emits
//!    [`Certainty::Unconfirmed`] yet.
//! 2. **Sources declare capabilities**, and a source that cannot meet a
//!    consumer's requirements is a *startup* error, not a surprise later.
//! 3. **Normalized events are source-independent.** A consumer cannot tell
//!    whether an event came from Yellowstone, from RPC websockets, or from a
//!    recording. The conformance suite in `tests/` is what holds that true.
//!
//! # What ingest does and does not decode
//!
//! Ingest normalizes *envelopes*: accounts, transactions, slots, block meta.
//! It does **not** decode swaps or pools — that is adapter work (Phase 2), and
//! protocol knowledge is not permitted here. [`IngestEvent::Market`] exists
//! for recordings that carry already-decoded events, which is what strategy
//! tests replay.

pub mod chain;
pub mod fanout;
pub mod record;
pub mod replay;
pub mod yellowstone;

use std::collections::HashMap;
use std::sync::Arc;

use thiserror::Error;
use tool_types::{Certainty, EventKey, MarketEvent, Pubkey, Signature, Slot, SourceId};

pub use fanout::{Fanout, Lane, Receivers};
pub use record::{RecordError, Recorder, Recording};
pub use replay::ReplaySource;
pub use yellowstone::{YellowstoneConfig, YellowstoneSource};

/// Ordering guarantees a source provides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ordering {
    /// Best effort only; events may arrive in any order.
    BestEffort,
    /// Events arrive in slot order.
    SlotOrdered,
    /// Account updates carry a write version, so per-account ordering is
    /// decidable even when delivery is out of order.
    PerAccountVersioned,
}

/// What a source can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceCapabilities {
    /// Highest certainty this source can deliver.
    pub max_certainty: Certainty,
    /// Lowest certainty this source may deliver.
    pub min_certainty: Certainty,
    /// Whether it delivers account state.
    pub account_updates: bool,
    /// Whether it delivers block meta (blockhash, block height).
    pub block_meta: bool,
    /// Whether it delivers failed transactions.
    pub failed_transactions: bool,
    /// Whether it can replay from a past slot after a reconnect.
    pub replay_from_slot: bool,
    /// Ordering guarantee.
    pub ordering: Ordering,
}

/// What a consumer needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Requirements {
    /// Reject events below this certainty.
    pub min_certainty: Certainty,
    /// Needs account state.
    pub needs_account_updates: bool,
    /// Needs block meta.
    pub needs_block_meta: bool,
    /// Needs to see failed transactions.
    pub needs_failed_transactions: bool,
    /// Minimum ordering guarantee.
    pub needs_ordering: Ordering,
}

impl Default for Requirements {
    fn default() -> Self {
        Self {
            min_certainty: Certainty::Processed,
            needs_account_updates: false,
            needs_block_meta: false,
            needs_failed_transactions: false,
            needs_ordering: Ordering::SlotOrdered,
        }
    }
}

/// Why a source cannot serve a consumer.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum CapabilityError {
    /// The source cannot reach the required certainty.
    #[error("source tops out at {available:?} certainty but {required:?} is required")]
    CertaintyTooLow {
        /// What the source can do.
        available: Certainty,
        /// What was needed.
        required: Certainty,
    },
    /// Account state was required and is not provided.
    #[error("source does not provide account updates")]
    MissingAccountUpdates,
    /// Block meta was required and is not provided.
    #[error("source does not provide block meta")]
    MissingBlockMeta,
    /// Failed transactions were required and are not provided.
    #[error("source does not provide failed transactions")]
    MissingFailedTransactions,
    /// Ordering is weaker than required.
    #[error("source ordering {available:?} is weaker than required {required:?}")]
    InsufficientOrdering {
        /// What the source guarantees.
        available: Ordering,
        /// What was needed.
        required: Ordering,
    },
}

/// Check a source against requirements. Called at startup, before any consumer
/// runs, so an impossible wiring cannot start.
///
/// # Errors
/// The first [`CapabilityError`] found.
pub fn negotiate(
    requirements: &Requirements,
    capabilities: &SourceCapabilities,
) -> Result<(), CapabilityError> {
    if capabilities.max_certainty < requirements.min_certainty {
        return Err(CapabilityError::CertaintyTooLow {
            available: capabilities.max_certainty,
            required: requirements.min_certainty,
        });
    }
    if requirements.needs_account_updates && !capabilities.account_updates {
        return Err(CapabilityError::MissingAccountUpdates);
    }
    if requirements.needs_block_meta && !capabilities.block_meta {
        return Err(CapabilityError::MissingBlockMeta);
    }
    if requirements.needs_failed_transactions && !capabilities.failed_transactions {
        return Err(CapabilityError::MissingFailedTransactions);
    }
    if capabilities.ordering < requirements.needs_ordering {
        return Err(CapabilityError::InsufficientOrdering {
            available: capabilities.ordering,
            required: requirements.needs_ordering,
        });
    }
    Ok(())
}

/// An account as delivered by a source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountUpdate {
    /// Account address.
    pub pubkey: Pubkey,
    /// Owning program.
    pub owner: Pubkey,
    /// Lamport balance.
    pub lamports: u64,
    /// Account data.
    pub data: Arc<[u8]>,
    /// Slot of this version.
    pub slot: Slot,
    /// Write version, which orders updates within a slot.
    pub write_version: u64,
    /// Whether the account is executable.
    pub executable: bool,
    /// How certain this delivery is.
    pub certainty: Certainty,
}

/// A transaction envelope.
///
/// **Phase 1 scope**: enough to identify, filter and order a transaction.
/// Instruction-level detail arrives in Phase 2 with the adapters and the real
/// Solana message types; inventing an instruction model now would mean
/// throwing it away then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactionView {
    /// Its signature.
    pub signature: Signature,
    /// Slot it landed in.
    pub slot: Slot,
    /// Position within the block, where the source provides it.
    pub index: u64,
    /// Whether it is a vote transaction.
    pub is_vote: bool,
    /// Whether it failed on chain. Own-wallet streams must include failures,
    /// because a landed failure still costs fees.
    pub failed: bool,
    /// Accounts referenced, including lookup-table resolutions where the
    /// source resolves them.
    pub account_keys: Vec<Pubkey>,
    /// How many top-level instructions it carried.
    pub instruction_count: usize,
    /// How certain this delivery is.
    pub certainty: Certainty,
    /// The full normalized transaction, when the source delivers one.
    /// Thin sources leave it `None`; adapters need it to decode anything.
    pub transaction: Option<Arc<tool_chain_tx::ChainTransaction>>,
}

/// Anything a source can deliver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IngestEvent {
    /// An account changed.
    Account(AccountUpdate),
    /// A transaction landed.
    Transaction(TransactionView),
    /// Slot progression.
    Slot {
        /// The slot.
        slot: Slot,
    },
    /// Block metadata. Block height is what decides transaction expiry.
    BlockMeta {
        /// The slot.
        slot: Slot,
        /// Block height, used for expiry decisions.
        block_height: u64,
        /// The blockhash.
        blockhash: [u8; 32],
    },
    /// An already-decoded market event, from a recording or a test fixture.
    Market(MarketEvent),
}

impl IngestEvent {
    /// The slot this event belongs to.
    #[must_use]
    pub const fn slot(&self) -> Slot {
        match self {
            Self::Account(update) => update.slot,
            Self::Transaction(view) => view.slot,
            Self::Slot { slot } | Self::BlockMeta { slot, .. } => *slot,
            Self::Market(event) => event.provenance.slot,
        }
    }

    /// How certain this event is. Structural events (slot, block meta) are
    /// delivered at the stream's commitment and reported as `Confirmed`.
    #[must_use]
    pub const fn certainty(&self) -> Certainty {
        match self {
            Self::Account(update) => update.certainty,
            Self::Transaction(view) => view.certainty,
            Self::Slot { .. } | Self::BlockMeta { .. } => Certainty::Confirmed,
            Self::Market(event) => event.provenance.certainty,
        }
    }
}

/// Ingest failures.
#[derive(Debug, Error)]
pub enum IngestError {
    /// A fixture or stream payload could not be decoded.
    #[error("could not decode event: {0}")]
    Decode(String),
    /// The transport failed. The source may be reconnected.
    #[error("transport failed: {0}")]
    Transport(String),
    /// Connecting or subscribing failed.
    #[error("connection failed: {0}")]
    Connect(String),
    /// The source is finished (replay only).
    #[error("source exhausted")]
    Exhausted,
}

/// A source of events.
///
/// `next` is `async` so streaming sources fit; the only synchronous
/// implementation (replay) simply returns ready futures. The trait is not
/// dyn-compatible, which is deliberate for Phase 1: consumers are generic over
/// it, and nothing needs a trait object yet.
pub trait DataSource: Send {
    /// Which source this is.
    fn id(&self) -> SourceId;

    /// What it can do.
    fn capabilities(&self) -> SourceCapabilities;

    /// Next event, or `None` when the source is finished.
    fn next(
        &mut self,
    ) -> impl std::future::Future<Output = Result<Option<IngestEvent>, IngestError>> + Send;
}

/// Outcome of offering an event to the tracker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Not seen before.
    New,
    /// Seen before at lower certainty; this delivery raises it.
    Upgraded {
        /// The certainty it previously had.
        from: Certainty,
    },
    /// Seen before at this certainty or higher; ignore it.
    Duplicate,
}

/// Deduplicates events and upgrades their certainty.
///
/// This is what makes reconnect-with-replay harmless: a redelivered event has
/// a key we have already seen, so it never fires a second trigger.
#[derive(Debug, Default)]
pub struct EventTracker {
    seen: HashMap<EventKey, Certainty>,
    signatures: HashMap<Signature, Certainty>,
}

impl EventTracker {
    /// Empty tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Offer a decoded market event.
    pub fn admit(&mut self, event: &MarketEvent) -> Admission {
        Self::offer(&mut self.seen, event.key, event.certainty())
    }

    /// Offer a transaction envelope, keyed by signature.
    pub fn admit_transaction(&mut self, view: &TransactionView) -> Admission {
        Self::offer(&mut self.signatures, view.signature, view.certainty)
    }

    fn offer<K: std::hash::Hash + Eq + Copy>(
        seen: &mut HashMap<K, Certainty>,
        key: K,
        certainty: Certainty,
    ) -> Admission {
        match seen.get(&key).copied() {
            None => {
                seen.insert(key, certainty);
                Admission::New
            }
            Some(previous) if certainty > previous => {
                seen.insert(key, certainty);
                Admission::Upgraded { from: previous }
            }
            Some(_) => Admission::Duplicate,
        }
    }

    /// How many distinct market events have been seen.
    #[must_use]
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// How many distinct transactions have been seen.
    #[must_use]
    pub fn transaction_count(&self) -> usize {
        self.signatures.len()
    }

    /// Whether nothing has been seen.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty() && self.signatures.is_empty()
    }
}

/// Drops events below a certainty floor.
#[derive(Clone, Copy, Debug)]
pub struct CertaintyGate {
    floor: Certainty,
}

impl CertaintyGate {
    /// Gate at `floor`.
    #[must_use]
    pub const fn new(floor: Certainty) -> Self {
        Self { floor }
    }

    /// Whether this event may be delivered.
    #[must_use]
    pub fn allows(&self, event: &IngestEvent) -> bool {
        event.certainty().at_least(self.floor)
    }

    /// Whether this decoded market event may be delivered.
    #[must_use]
    pub fn allows_market(&self, event: &MarketEvent) -> bool {
        event.certainty().at_least(self.floor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_types::{EventKind, EventProvenance, MarketPayload, ProtocolId};

    fn market(certainty: Certainty, index: u16) -> MarketEvent {
        MarketEvent {
            key: EventKey {
                kind: EventKind::Swap,
                signature: Signature::default(),
                index,
            },
            provenance: EventProvenance {
                source_id: SourceId::Fixture,
                certainty,
                slot: Slot(10),
                write_version: None,
                recv_millis: 0,
            },
            payload: MarketPayload::Migration {
                from: ProtocolId::PumpFun,
                to: ProtocolId::PumpSwap,
                base_mint: Pubkey::default(),
                pool: None,
            },
        }
    }

    fn transaction(certainty: Certainty, signature_byte: u8) -> TransactionView {
        TransactionView {
            signature: Signature::new([signature_byte; 64]),
            slot: Slot(10),
            index: 0,
            is_vote: false,
            failed: false,
            account_keys: vec![Pubkey::default()],
            instruction_count: 1,
            certainty,
            transaction: None,
        }
    }

    fn capabilities() -> SourceCapabilities {
        SourceCapabilities {
            max_certainty: Certainty::Finalized,
            min_certainty: Certainty::Processed,
            account_updates: true,
            block_meta: true,
            failed_transactions: true,
            replay_from_slot: true,
            ordering: Ordering::PerAccountVersioned,
        }
    }

    #[test]
    fn a_capable_source_is_accepted() {
        assert!(negotiate(&Requirements::default(), &capabilities()).is_ok());
    }

    #[test]
    fn a_source_that_cannot_reach_the_required_certainty_is_a_startup_error() {
        // The ShredStream case: it can only ever deliver Unconfirmed, so a
        // consumer needing Confirmed must not be wired to it.
        let shredstream_like = SourceCapabilities {
            max_certainty: Certainty::Unconfirmed,
            min_certainty: Certainty::Unconfirmed,
            account_updates: false,
            block_meta: false,
            failed_transactions: false,
            replay_from_slot: false,
            ordering: Ordering::BestEffort,
        };
        let required = Requirements {
            min_certainty: Certainty::Confirmed,
            ..Requirements::default()
        };
        assert_eq!(
            negotiate(&required, &shredstream_like),
            Err(CapabilityError::CertaintyTooLow {
                available: Certainty::Unconfirmed,
                required: Certainty::Confirmed
            })
        );
    }

    #[test]
    fn missing_capabilities_are_reported_specifically() {
        let mut caps = capabilities();
        caps.account_updates = false;
        let need_accounts = Requirements {
            needs_account_updates: true,
            ..Requirements::default()
        };
        assert_eq!(
            negotiate(&need_accounts, &caps),
            Err(CapabilityError::MissingAccountUpdates)
        );

        let mut caps = capabilities();
        caps.block_meta = false;
        let need_meta = Requirements {
            needs_block_meta: true,
            ..Requirements::default()
        };
        assert_eq!(
            negotiate(&need_meta, &caps),
            Err(CapabilityError::MissingBlockMeta)
        );

        let mut caps = capabilities();
        caps.failed_transactions = false;
        let need_failed = Requirements {
            needs_failed_transactions: true,
            ..Requirements::default()
        };
        assert_eq!(
            negotiate(&need_failed, &caps),
            Err(CapabilityError::MissingFailedTransactions)
        );
    }

    #[test]
    fn weaker_ordering_than_required_is_rejected() {
        let mut caps = capabilities();
        caps.ordering = Ordering::BestEffort;
        let required = Requirements {
            needs_ordering: Ordering::PerAccountVersioned,
            ..Requirements::default()
        };
        assert_eq!(
            negotiate(&required, &caps),
            Err(CapabilityError::InsufficientOrdering {
                available: Ordering::BestEffort,
                required: Ordering::PerAccountVersioned
            })
        );
    }

    #[test]
    fn a_repeated_event_is_a_duplicate_not_a_second_trigger() {
        let mut tracker = EventTracker::new();
        let first = market(Certainty::Processed, 0);
        assert_eq!(tracker.admit(&first), Admission::New);
        assert_eq!(tracker.admit(&first), Admission::Duplicate);
        assert_eq!(tracker.len(), 1);
    }

    #[test]
    fn rising_certainty_upgrades_the_same_event() {
        let mut tracker = EventTracker::new();
        assert_eq!(
            tracker.admit(&market(Certainty::Processed, 0)),
            Admission::New
        );
        assert_eq!(
            tracker.admit(&market(Certainty::Confirmed, 0)),
            Admission::Upgraded {
                from: Certainty::Processed
            }
        );
        assert_eq!(
            tracker.len(),
            1,
            "an upgrade is the same event, not a new one"
        );
    }

    #[test]
    fn falling_certainty_is_ignored() {
        let mut tracker = EventTracker::new();
        tracker.admit(&market(Certainty::Confirmed, 0));
        assert_eq!(
            tracker.admit(&market(Certainty::Processed, 0)),
            Admission::Duplicate
        );
    }

    #[test]
    fn transactions_are_deduplicated_by_signature() {
        let mut tracker = EventTracker::new();
        assert_eq!(
            tracker.admit_transaction(&transaction(Certainty::Processed, 1)),
            Admission::New
        );
        assert_eq!(
            tracker.admit_transaction(&transaction(Certainty::Processed, 1)),
            Admission::Duplicate
        );
        assert_eq!(
            tracker.admit_transaction(&transaction(Certainty::Confirmed, 1)),
            Admission::Upgraded {
                from: Certainty::Processed
            }
        );
        assert_eq!(
            tracker.admit_transaction(&transaction(Certainty::Processed, 2)),
            Admission::New
        );
        assert_eq!(tracker.transaction_count(), 2);
    }

    #[test]
    fn distinct_indexes_are_distinct_events() {
        let mut tracker = EventTracker::new();
        assert_eq!(
            tracker.admit(&market(Certainty::Processed, 0)),
            Admission::New
        );
        assert_eq!(
            tracker.admit(&market(Certainty::Processed, 1)),
            Admission::New
        );
        assert_eq!(tracker.len(), 2);
    }

    #[test]
    fn the_gate_blocks_events_below_the_floor() {
        let gate = CertaintyGate::new(Certainty::Confirmed);
        assert!(!gate.allows_market(&market(Certainty::Unconfirmed, 0)));
        assert!(!gate.allows_market(&market(Certainty::Processed, 0)));
        assert!(gate.allows_market(&market(Certainty::Confirmed, 0)));
        assert!(gate.allows_market(&market(Certainty::Finalized, 0)));
    }

    #[test]
    fn the_gate_applies_to_envelopes_too() {
        let gate = CertaintyGate::new(Certainty::Confirmed);
        assert!(!gate.allows(&IngestEvent::Transaction(transaction(
            Certainty::Processed,
            1
        ))));
        assert!(gate.allows(&IngestEvent::Transaction(transaction(
            Certainty::Finalized,
            1
        ))));
    }

    #[test]
    fn structural_events_are_never_gated_out_at_confirmed() {
        // Slot and block-meta events drive expiry and must not be filtered by
        // a consumer's certainty floor.
        let gate = CertaintyGate::new(Certainty::Confirmed);
        assert!(gate.allows(&IngestEvent::Slot { slot: Slot(1) }));
        assert!(gate.allows(&IngestEvent::BlockMeta {
            slot: Slot(1),
            block_height: 1,
            blockhash: [0; 32]
        }));
    }

    #[test]
    fn every_event_reports_its_slot() {
        assert_eq!(IngestEvent::Slot { slot: Slot(7) }.slot(), Slot(7));
        assert_eq!(
            IngestEvent::Transaction(transaction(Certainty::Processed, 1)).slot(),
            Slot(10)
        );
        assert_eq!(
            IngestEvent::Market(market(Certainty::Processed, 0)).slot(),
            Slot(10)
        );
    }
}
