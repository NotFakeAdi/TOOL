//! Data ingestion: the source boundary and the normalized event model.
//!
//! Two properties matter here, both of them forward-looking:
//!
//! 1. **Certainty is part of the model** ([`tool_types::Certainty`]), so a
//!    pre-consensus source like ShredStream can be added later without
//!    changing strategies (ADR-022). Nothing emits
//!    [`Certainty::Unconfirmed`] yet.
//! 2. **Sources declare capabilities**, and a source that cannot meet a
//!    strategy's requirements is a *startup* error, not a surprise later.
//!
//! # Phase 0 scope
//!
//! [`DataSource::next`] is synchronous because the only implementation is
//! [`replay::ReplaySource`]. Phase 1 turns it async for the streaming
//! sources; that change does not reach strategies, which never see this trait.

pub mod replay;

use std::collections::HashMap;

use thiserror::Error;
use tool_types::{Certainty, EventKey, MarketEvent, Pubkey, Slot, SourceId};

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

/// Check a source against requirements. Called at startup, before any strategy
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

/// Anything a source can deliver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IngestEvent {
    /// A normalized market event.
    Market(MarketEvent),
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
}

/// Ingest failures.
#[derive(Debug, Error)]
pub enum IngestError {
    /// A fixture or stream payload could not be decoded.
    #[error("could not decode event: {0}")]
    Decode(String),
    /// The source is finished (replay only).
    #[error("source exhausted")]
    Exhausted,
}

/// A source of events.
pub trait DataSource {
    /// Which source this is.
    fn id(&self) -> SourceId;

    /// What it can do.
    fn capabilities(&self) -> SourceCapabilities;

    /// Next event, or `None` when the source is finished.
    ///
    /// # Errors
    /// [`IngestError`] if an event cannot be decoded.
    fn next(&mut self) -> Result<Option<IngestEvent>, IngestError>;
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
}

impl EventTracker {
    /// Empty tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Offer an event.
    pub fn admit(&mut self, event: &MarketEvent) -> Admission {
        let certainty = event.certainty();
        match self.seen.get(&event.key).copied() {
            None => {
                self.seen.insert(event.key, certainty);
                Admission::New
            }
            Some(previous) if certainty > previous => {
                self.seen.insert(event.key, certainty);
                Admission::Upgraded { from: previous }
            }
            Some(_) => Admission::Duplicate,
        }
    }

    /// How many distinct events have been seen.
    #[must_use]
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// Whether nothing has been seen.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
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
    pub fn allows(&self, event: &MarketEvent) -> bool {
        event.certainty().at_least(self.floor)
    }
}

/// Enforces per-account monotonicity by `(slot, write_version)`.
///
/// An update that is older than what we hold is discarded. Without this, a
/// late delivery after a reconnect would overwrite newer state.
#[derive(Debug, Default)]
pub struct AccountVersionGuard {
    latest: HashMap<Pubkey, (Slot, u64)>,
}

impl AccountVersionGuard {
    /// Empty guard.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether this update is newer than what is held; records it if so.
    pub fn accept(&mut self, account: Pubkey, slot: Slot, write_version: u64) -> bool {
        let incoming = (slot, write_version);
        match self.latest.get(&account) {
            Some(held) if *held >= incoming => false,
            _ => {
                self.latest.insert(account, incoming);
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_types::{EventKind, EventProvenance, MarketPayload, ProtocolId, Signature};

    fn event(certainty: Certainty, index: u16) -> MarketEvent {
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
        // This is the ShredStream case: it can only ever deliver Unconfirmed,
        // so a strategy needing Confirmed must not be wired to it.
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
        let first = event(Certainty::Processed, 0);
        assert_eq!(tracker.admit(&first), Admission::New);
        assert_eq!(tracker.admit(&first), Admission::Duplicate);
        assert_eq!(tracker.len(), 1);
    }

    #[test]
    fn rising_certainty_upgrades_the_same_event() {
        let mut tracker = EventTracker::new();
        assert_eq!(
            tracker.admit(&event(Certainty::Processed, 0)),
            Admission::New
        );
        assert_eq!(
            tracker.admit(&event(Certainty::Confirmed, 0)),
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
        tracker.admit(&event(Certainty::Confirmed, 0));
        assert_eq!(
            tracker.admit(&event(Certainty::Processed, 0)),
            Admission::Duplicate
        );
    }

    #[test]
    fn distinct_indexes_are_distinct_events() {
        let mut tracker = EventTracker::new();
        assert_eq!(
            tracker.admit(&event(Certainty::Processed, 0)),
            Admission::New
        );
        assert_eq!(
            tracker.admit(&event(Certainty::Processed, 1)),
            Admission::New
        );
        assert_eq!(tracker.len(), 2);
    }

    #[test]
    fn the_gate_blocks_events_below_the_floor() {
        let gate = CertaintyGate::new(Certainty::Confirmed);
        assert!(!gate.allows(&event(Certainty::Unconfirmed, 0)));
        assert!(!gate.allows(&event(Certainty::Processed, 0)));
        assert!(gate.allows(&event(Certainty::Confirmed, 0)));
        assert!(gate.allows(&event(Certainty::Finalized, 0)));
    }

    #[test]
    fn account_updates_apply_only_when_newer() {
        let mut guard = AccountVersionGuard::new();
        let account = Pubkey::new([3; 32]);
        assert!(guard.accept(account, Slot(10), 5));
        assert!(
            !guard.accept(account, Slot(10), 5),
            "the same version is not newer"
        );
        assert!(
            !guard.accept(account, Slot(10), 4),
            "a lower write version is stale"
        );
        assert!(
            !guard.accept(account, Slot(9), 99),
            "an older slot is stale even with a higher version"
        );
        assert!(guard.accept(account, Slot(10), 6));
        assert!(guard.accept(account, Slot(11), 0));
    }

    #[test]
    fn accounts_are_tracked_independently() {
        let mut guard = AccountVersionGuard::new();
        assert!(guard.accept(Pubkey::new([1; 32]), Slot(10), 5));
        assert!(guard.accept(Pubkey::new([2; 32]), Slot(1), 0));
    }
}
