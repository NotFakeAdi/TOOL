//! Market scanning. **Reserved: interfaces only** (ADR-025).
//!
//! Deferred because event-driven strategies need no periodic sweep. Built when
//! momentum or arbitrage need a candidate universe rather than a trigger.

use tool_errors::NotSupported;
use tool_types::{Amount, Pubkey, Slot};

/// What to look for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanCriteria {
    /// Minimum liquidity.
    pub min_liquidity: Option<Amount>,
    /// Maximum age in slots.
    pub max_age_slots: Option<u64>,
}

/// Something the scan found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanHit {
    /// The pool.
    pub pool: Pubkey,
    /// Its base mint.
    pub base_mint: Pubkey,
    /// Slot the data came from.
    pub slot: Slot,
}

/// Sweeps the market.
pub trait MarketScanner {
    /// Run a scan.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn scan(&self, criteria: &ScanCriteria) -> Result<Vec<ScanHit>, NotSupported>;
}

/// The reserved implementation. Refuses.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReservedScanner;

impl MarketScanner for ReservedScanner {
    fn scan(&self, _criteria: &ScanCriteria) -> Result<Vec<ScanHit>, NotSupported> {
        Err(NotSupported::new(
            "scanner::scan",
            "reserved; event-driven triggers cover Phase 0-6, so no sweep exists yet",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scan_refuses_rather_than_returning_no_hits() {
        let criteria = ScanCriteria {
            min_liquidity: None,
            max_age_slots: None,
        };
        // "No hits" and "not implemented" must not look the same to a caller.
        assert!(ReservedScanner.scan(&criteria).is_err());
    }
}
