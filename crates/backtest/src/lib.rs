//! Replay-driven backtesting. **Reserved: interfaces only** (ADR-025).
//!
//! Deferred because the replay infrastructure it needs lands in Phase 1.
//!
//! # The honesty constraint, stated before any code exists
//!
//! A backtest cannot model queue position, competition, or whether our
//! transaction would have landed. It models *decisions* and *costs*. Any
//! report must say which of the two it is, or it will be read as a promise.

use tool_errors::NotSupported;
use tool_types::Slot;

/// What a backtest was asked to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BacktestConfig {
    /// First slot of the window.
    pub from_slot: Slot,
    /// Last slot of the window.
    pub to_slot: Slot,
}

/// What a backtest can and cannot claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fidelity {
    /// Decisions only: what the strategy would have chosen.
    DecisionsOnly,
    /// Decisions plus fee, tip and slippage costs.
    DecisionsAndCosts,
}

/// The outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BacktestReport {
    /// Intents the strategy would have emitted.
    pub intents: u64,
    /// Rejections, by reason.
    pub rejections: Vec<(&'static str, u64)>,
    /// What this report is allowed to claim.
    pub fidelity: Fidelity,
    /// Stated limits of the run, carried with the numbers.
    pub caveats: Vec<&'static str>,
}

/// Runs strategies over recorded history.
pub trait Backtester {
    /// Run one.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn run(&self, config: &BacktestConfig) -> Result<BacktestReport, NotSupported>;
}

/// The reserved implementation. Refuses.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReservedBacktester;

impl Backtester for ReservedBacktester {
    fn run(&self, _config: &BacktestConfig) -> Result<BacktestReport, NotSupported> {
        Err(NotSupported::new(
            "backtest::run",
            "reserved; needs the Phase 1 replay recorder and deterministic strategies",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backtest_refuses_rather_than_reporting_zeroes() {
        let config = BacktestConfig {
            from_slot: Slot(0),
            to_slot: Slot(100),
        };
        // A report of zero intents would be indistinguishable from a strategy
        // that never fired, which is the most misleading possible output.
        assert!(ReservedBacktester.run(&config).is_err());
    }

    #[test]
    fn fidelity_is_part_of_the_report_type_not_an_afterthought() {
        assert_ne!(Fidelity::DecisionsOnly, Fidelity::DecisionsAndCosts);
    }
}
