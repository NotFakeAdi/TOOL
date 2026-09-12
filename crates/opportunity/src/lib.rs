//! Cross-strategy opportunity ranking. **Reserved: interfaces only** (ADR-025).
//!
//! Deferred because with one live strategy there is nothing to rank. Built
//! when a second executor goes live: this is what stops two strategies
//! competing for the same wallet, mint or pool in the same slot.

use tool_errors::NotSupported;
use tool_types::{Pubkey, Slot, StrategyId, WalletId};

/// Something a strategy would like to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// Who proposed it.
    pub strategy: StrategyId,
    /// The wallet it would use.
    pub wallet: WalletId,
    /// What it concerns.
    pub subject: Pubkey,
    /// When.
    pub slot: Slot,
    /// The strategy's own confidence, in basis points.
    pub conviction_bps: u16,
}

/// A ranked candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ranked {
    /// The candidate.
    pub candidate: Candidate,
    /// Position, 0 being best.
    pub rank: u32,
    /// Why it ranked where it did.
    pub rationale: &'static str,
}

/// Ranks and deduplicates competing candidates.
pub trait OpportunityRanker {
    /// Rank a set.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn rank(&self, candidates: &[Candidate]) -> Result<Vec<Ranked>, NotSupported>;
}

/// The reserved implementation. Refuses.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReservedRanker;

impl OpportunityRanker for ReservedRanker {
    fn rank(&self, _candidates: &[Candidate]) -> Result<Vec<Ranked>, NotSupported> {
        Err(NotSupported::new(
            "opportunity::rank",
            "reserved; needed when a second executor goes live",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranking_refuses_rather_than_silently_passing_candidates_through() {
        // Returning the input unranked would let two strategies race for the
        // same wallet while appearing to have been arbitrated.
        assert!(ReservedRanker.rank(&[]).is_err());
    }
}
