//! How sure we are that an event describes something that really happened.
//!
//! This exists before ShredStream does, on purpose: adding a pre-consensus
//! source later must not change strategies or the event model
//! (`docs/decisions.md` ADR-022).

/// Confidence ladder. Ordering is meaningful: `Unconfirmed < Finalized`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Certainty {
    /// Derived from shreds before consensus. **May never land.**
    ///
    /// Nothing emits this yet; reserved for `ShredStreamSource`.
    Unconfirmed,
    /// Seen by a node, may still be on a minority fork.
    #[default]
    Processed,
    /// Confirmed by a supermajority vote.
    Confirmed,
    /// Finalized; rollback is not a practical concern.
    Finalized,
}

impl Certainty {
    /// True when this is at least as certain as `floor`.
    #[must_use]
    pub fn at_least(self, floor: Self) -> bool {
        self >= floor
    }
}

#[cfg(test)]
mod tests {
    use super::Certainty;

    #[test]
    fn ordering_runs_from_unconfirmed_to_finalized() {
        assert!(Certainty::Unconfirmed < Certainty::Processed);
        assert!(Certainty::Processed < Certainty::Confirmed);
        assert!(Certainty::Confirmed < Certainty::Finalized);
    }

    #[test]
    fn at_least_is_inclusive() {
        assert!(Certainty::Confirmed.at_least(Certainty::Confirmed));
        assert!(Certainty::Finalized.at_least(Certainty::Processed));
        assert!(!Certainty::Unconfirmed.at_least(Certainty::Processed));
    }
}
