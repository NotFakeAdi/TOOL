//! The account cache.
//!
//! One rule decides everything here: **an update is applied only if it is
//! newer than what we hold**, ordered by `(slot, write_version)`. Yellowstone
//! carries both on every account update, and after a reconnect a late delivery
//! of older state is normal. Without this rule that late delivery would
//! overwrite newer state and every downstream quote would be wrong.
//!
//! Reads are lock-free snapshots: one writer task owns the map, readers take
//! an [`arc_swap`] pointer. A strategy therefore never blocks behind ingest.

use std::collections::HashMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use tool_types::{Pubkey, Slot};

/// One account as last seen on chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountRecord {
    /// Account address.
    pub pubkey: Pubkey,
    /// Owning program.
    pub owner: Pubkey,
    /// Lamport balance.
    pub lamports: u64,
    /// Account data.
    pub data: Arc<[u8]>,
    /// Slot this version came from.
    pub slot: Slot,
    /// Write version within the slot; orders updates inside one slot.
    pub write_version: u64,
    /// Whether the account is executable.
    pub executable: bool,
}

impl AccountRecord {
    /// The ordering key. Newer is greater.
    #[must_use]
    pub const fn version(&self) -> (Slot, u64) {
        (self.slot, self.write_version)
    }
}

/// What happened to an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// First time this account was seen.
    Inserted,
    /// Newer than what was held; replaced it.
    Updated,
    /// Older than or equal to what was held; discarded.
    ///
    /// Not an error: it is the expected result of a reconnect replay.
    Stale {
        /// Version we already hold.
        held: (Slot, u64),
        /// Version that arrived.
        incoming: (Slot, u64),
    },
}

impl ApplyOutcome {
    /// Whether the cache changed.
    #[must_use]
    pub const fn changed(self) -> bool {
        matches!(self, Self::Inserted | Self::Updated)
    }
}

/// An immutable view of the accounts, cheap to clone and safe to hold.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    accounts: HashMap<Pubkey, Arc<AccountRecord>>,
    slot: Slot,
}

impl Snapshot {
    /// Look an account up.
    #[must_use]
    pub fn get(&self, pubkey: &Pubkey) -> Option<&Arc<AccountRecord>> {
        self.accounts.get(pubkey)
    }

    /// How many accounts are cached.
    #[must_use]
    pub fn len(&self) -> usize {
        self.accounts.len()
    }

    /// Whether the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    /// Highest slot observed when this snapshot was taken.
    #[must_use]
    pub const fn slot(&self) -> Slot {
        self.slot
    }

    /// Every cached account owned by `owner`.
    pub fn by_owner<'a>(
        &'a self,
        owner: &'a Pubkey,
    ) -> impl Iterator<Item = &'a Arc<AccountRecord>> {
        self.accounts
            .values()
            .filter(move |record| record.owner == *owner)
    }
}

/// The account cache. Single writer, many lock-free readers.
#[derive(Debug)]
pub struct ChainState {
    published: ArcSwap<Snapshot>,
    working: Snapshot,
}

impl ChainState {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            published: ArcSwap::from_pointee(Snapshot::default()),
            working: Snapshot::default(),
        }
    }

    /// Apply an update, keeping only the newest version per account.
    ///
    /// `&mut self` enforces the single-writer rule at compile time.
    pub fn apply(&mut self, record: AccountRecord) -> ApplyOutcome {
        let incoming = record.version();
        let outcome = match self.working.accounts.get(&record.pubkey) {
            Some(held) if held.version() >= incoming => {
                return ApplyOutcome::Stale {
                    held: held.version(),
                    incoming,
                };
            }
            Some(_) => ApplyOutcome::Updated,
            None => ApplyOutcome::Inserted,
        };

        if record.slot > self.working.slot {
            self.working.slot = record.slot;
        }
        self.working
            .accounts
            .insert(record.pubkey, Arc::new(record));
        outcome
    }

    /// Note slot progression even when no account changed.
    pub fn observe_slot(&mut self, slot: Slot) {
        if slot > self.working.slot {
            self.working.slot = slot;
        }
    }

    /// Publish the working set so readers can see it.
    ///
    /// Called once per batch rather than per update, so readers always see a
    /// coherent set rather than a half-applied one.
    pub fn publish(&self) {
        self.published.store(Arc::new(self.working.clone()));
    }

    /// The most recently published snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.published.load_full()
    }

    /// The writer's own view, including updates not yet published.
    #[must_use]
    pub const fn working(&self) -> &Snapshot {
        &self.working
    }
}

impl Default for ChainState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn key(byte: u8) -> Pubkey {
        Pubkey::new([byte; 32])
    }

    fn record(pubkey: u8, slot: u64, write_version: u64, lamports: u64) -> AccountRecord {
        AccountRecord {
            pubkey: key(pubkey),
            owner: key(200),
            lamports,
            data: Arc::from(vec![pubkey; 4].into_boxed_slice()),
            slot: Slot(slot),
            write_version,
            executable: false,
        }
    }

    #[test]
    fn a_first_update_is_inserted() {
        let mut state = ChainState::new();
        assert_eq!(state.apply(record(1, 10, 0, 100)), ApplyOutcome::Inserted);
        assert_eq!(state.working().len(), 1);
    }

    #[test]
    fn a_newer_write_version_in_the_same_slot_wins() {
        let mut state = ChainState::new();
        state.apply(record(1, 10, 0, 100));
        assert_eq!(state.apply(record(1, 10, 1, 200)), ApplyOutcome::Updated);
        state.publish();
        assert_eq!(state.snapshot().get(&key(1)).unwrap().lamports, 200);
    }

    #[test]
    fn an_older_write_version_is_discarded() {
        let mut state = ChainState::new();
        state.apply(record(1, 10, 5, 500));
        let outcome = state.apply(record(1, 10, 4, 400));
        assert_eq!(
            outcome,
            ApplyOutcome::Stale {
                held: (Slot(10), 5),
                incoming: (Slot(10), 4)
            }
        );
        assert!(!outcome.changed());
        assert_eq!(state.working().get(&key(1)).unwrap().lamports, 500);
    }

    #[test]
    fn an_older_slot_is_discarded_even_with_a_higher_write_version() {
        // The reconnect case: a replayed update from an earlier slot arrives
        // after we already have newer state.
        let mut state = ChainState::new();
        state.apply(record(1, 20, 0, 2_000));
        let outcome = state.apply(record(1, 19, u64::MAX, 1_900));
        assert!(matches!(outcome, ApplyOutcome::Stale { .. }));
        assert_eq!(state.working().get(&key(1)).unwrap().lamports, 2_000);
    }

    #[test]
    fn an_identical_version_is_stale_not_an_update() {
        let mut state = ChainState::new();
        state.apply(record(1, 10, 3, 100));
        assert!(matches!(
            state.apply(record(1, 10, 3, 999)),
            ApplyOutcome::Stale { .. }
        ));
        assert_eq!(state.working().get(&key(1)).unwrap().lamports, 100);
    }

    #[test]
    fn accounts_are_versioned_independently() {
        let mut state = ChainState::new();
        state.apply(record(1, 50, 9, 1));
        assert_eq!(state.apply(record(2, 10, 0, 2)), ApplyOutcome::Inserted);
        assert_eq!(state.working().len(), 2);
    }

    #[test]
    fn readers_see_nothing_until_publish_and_then_see_everything() {
        let mut state = ChainState::new();
        state.apply(record(1, 10, 0, 100));
        assert!(
            state.snapshot().is_empty(),
            "an unpublished update must not be visible"
        );
        state.publish();
        assert_eq!(state.snapshot().len(), 1);
    }

    #[test]
    fn a_held_snapshot_is_unaffected_by_later_writes() {
        let mut state = ChainState::new();
        state.apply(record(1, 10, 0, 100));
        state.publish();
        let held = state.snapshot();

        state.apply(record(1, 11, 0, 999));
        state.publish();

        assert_eq!(
            held.get(&key(1)).unwrap().lamports,
            100,
            "snapshots are immutable"
        );
        assert_eq!(state.snapshot().get(&key(1)).unwrap().lamports, 999);
    }

    #[test]
    fn the_snapshot_slot_tracks_the_highest_slot_seen() {
        let mut state = ChainState::new();
        state.apply(record(1, 10, 0, 1));
        state.observe_slot(Slot(12));
        state.apply(record(2, 11, 0, 1));
        state.publish();
        assert_eq!(
            state.snapshot().slot(),
            Slot(12),
            "slot must not go backwards"
        );
    }

    #[test]
    fn accounts_can_be_listed_by_owner() {
        let mut state = ChainState::new();
        let mut other = record(3, 10, 0, 1);
        other.owner = key(201);
        state.apply(record(1, 10, 0, 1));
        state.apply(other);
        state.publish();
        let snapshot = state.snapshot();
        assert_eq!(snapshot.by_owner(&key(200)).count(), 1);
        assert_eq!(snapshot.by_owner(&key(201)).count(), 1);
    }

    proptest! {
        /// Whatever order updates arrive in, the cache converges on the highest
        /// `(slot, write_version)`. This is the property that makes
        /// out-of-order delivery safe.
        #[test]
        fn any_arrival_order_converges_on_the_newest_version(
            updates in proptest::collection::vec((0u64..5, 0u64..5, 1u64..1_000), 1..60)
        ) {
            let mut state = ChainState::new();
            let mut expected: Option<((Slot, u64), u64)> = None;

            for (slot, write_version, lamports) in updates {
                state.apply(record(7, slot, write_version, lamports));
                let version = (Slot(slot), write_version);
                match expected {
                    Some((held, _)) if held >= version => {}
                    _ => expected = Some((version, lamports)),
                }
            }

            let held = state.working().get(&key(7)).expect("the account was written");
            let (version, lamports) = expected.expect("at least one update");
            prop_assert_eq!(held.version(), version);
            prop_assert_eq!(held.lamports, lamports);
        }
    }
}
