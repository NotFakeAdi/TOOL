//! Execution analytics. **Reserved: interfaces only** (ADR-025).
//!
//! This is the module that answers whether tipping more is worth it, which is
//! the question every tip policy setting implies. The data it needs is already
//! recorded from Phase 3 onwards (policy id, tip, fee, latency, outcome per
//! attempt), so building it later costs no history.

use tool_errors::NotSupported;
use tool_types::Lamports;

/// Which attempts to analyse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyQuery {
    /// Execution policy id, e.g. `default-v1`.
    pub policy_id: Option<String>,
    /// Restrict to one strategy.
    pub strategy: Option<String>,
}

/// How often attempts landed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LandRateReport {
    /// Attempts considered.
    pub attempts: u64,
    /// Attempts that landed.
    pub landed: u64,
    /// Median tip among them.
    pub median_tip: Lamports,
}

/// What each outcome cost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CostReport {
    /// Total fees paid.
    pub fees: Lamports,
    /// Total tips paid.
    pub tips: Lamports,
    /// Fees paid on transactions that landed and then failed.
    pub wasted_on_failures: Lamports,
}

/// Queries execution history.
pub trait ExecutionAnalytics {
    /// Land rate by policy.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn land_rate(&self, query: &PolicyQuery) -> Result<LandRateReport, NotSupported>;

    /// Cost attribution.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn cost_attribution(&self, query: &PolicyQuery) -> Result<CostReport, NotSupported>;
}

/// The reserved implementation. Refuses.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReservedAnalytics;

const WHY: &str = "reserved; needs live attempts before any number means anything";

impl ExecutionAnalytics for ReservedAnalytics {
    fn land_rate(&self, _query: &PolicyQuery) -> Result<LandRateReport, NotSupported> {
        Err(NotSupported::new("exec_analytics::land_rate", WHY))
    }

    fn cost_attribution(&self, _query: &PolicyQuery) -> Result<CostReport, NotSupported> {
        Err(NotSupported::new("exec_analytics::cost_attribution", WHY))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query() -> PolicyQuery {
        PolicyQuery {
            policy_id: Some("default-v1".to_owned()),
            strategy: None,
        }
    }

    #[test]
    fn analytics_refuse_rather_than_reporting_a_zero_land_rate() {
        // A zero land rate is a finding, not an absence of data.
        assert!(ReservedAnalytics.land_rate(&query()).is_err());
        assert!(ReservedAnalytics.cost_attribution(&query()).is_err());
    }
}
