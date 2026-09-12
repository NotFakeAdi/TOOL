//! Token intelligence. **Reserved: interfaces only** (ADR-025).
//!
//! Deferred because the sniper's immediate need is the safety verdict, which
//! belongs to the adapters. Built when launch intelligence needs scoring
//! beyond safe/unsafe.

use tool_errors::NotSupported;
use tool_types::{Amount, Pubkey};

/// How much of an assessment is actually known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confidence {
    /// Nothing is known. Treated as unsafe, never as zero risk.
    Unknown,
    /// Some inputs were available.
    Partial,
    /// Every input was available.
    Full,
}

/// Whether a token can be sold at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sellable {
    /// Believed sellable.
    Yes,
    /// Known unsellable.
    No,
    /// Not established. Behaves as `No`.
    Unknown,
}

/// What is known about a mint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenAssessment {
    /// The mint.
    pub mint: Pubkey,
    /// Sellability.
    pub sellable: Sellable,
    /// Share held by the top holders, in basis points.
    pub holder_concentration_bps: Option<u16>,
    /// Liquidity, where measurable.
    pub liquidity: Option<Amount>,
    /// How complete this assessment is.
    pub confidence: Confidence,
}

/// Assesses mints.
pub trait TokenIntel {
    /// Assess a mint.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn assess(&self, mint: &Pubkey) -> Result<TokenAssessment, NotSupported>;
}

/// The reserved implementation. Refuses.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReservedTokenIntel;

impl TokenIntel for ReservedTokenIntel {
    fn assess(&self, _mint: &Pubkey) -> Result<TokenAssessment, NotSupported> {
        Err(NotSupported::new(
            "token_intel::assess",
            "reserved; adapters own the safety verdict until launch intelligence needs scoring",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assessment_refuses_rather_than_returning_an_empty_verdict() {
        let err = ReservedTokenIntel
            .assess(&Pubkey::default())
            .expect_err("must refuse");
        assert!(err.to_string().contains("token_intel::assess"), "got {err}");
    }

    #[test]
    fn unknown_sellability_is_distinct_from_no() {
        // The distinction matters: unknown must be *treated* as no without
        // being *recorded* as a known negative.
        assert_ne!(Sellable::Unknown, Sellable::No);
    }
}
