//! Alerting. **Reserved: interfaces only** (ADR-025).
//!
//! Deferred to Phase 9; Prometheus covers the interim. Operational alerts
//! (kill switch, reconciliation drift, decode failures) matter more than trade
//! alerts and ship first.

use tool_errors::{NotSupported, Severity};
use tool_types::Slot;

/// Something worth telling a human about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alert {
    /// Short machine-readable key, e.g. `reconciliation_drift`.
    pub key: &'static str,
    /// How bad it is.
    pub severity: Severity,
    /// One-line plain-English summary. Conclusion first.
    pub summary: String,
    /// Slot it relates to, where relevant.
    pub slot: Option<Slot>,
}

/// A system event an alert rule can inspect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemEvent {
    /// The kill switch changed state.
    KillSwitch {
        /// Whether it is now engaged.
        engaged: bool,
    },
    /// Ledger and chain disagree.
    ReconciliationDrift {
        /// Size of the disagreement, in lamports.
        lamports: u64,
    },
    /// An adapter failed to decode.
    DecodeFailure {
        /// Which adapter.
        adapter: &'static str,
    },
}

/// Turns events into alerts.
pub trait AlertRule {
    /// Evaluate an event.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn evaluate(&self, event: &SystemEvent) -> Result<Option<Alert>, NotSupported>;
}

/// Delivers alerts somewhere.
pub trait AlertSink {
    /// Send one.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn send(&self, alert: &Alert) -> Result<(), NotSupported>;
}

/// The reserved rule. Refuses.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReservedRule;

/// The reserved sink. Refuses.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReservedSink;

impl AlertRule for ReservedRule {
    fn evaluate(&self, _event: &SystemEvent) -> Result<Option<Alert>, NotSupported> {
        Err(NotSupported::new(
            "alerts::evaluate",
            "reserved until Phase 9",
        ))
    }
}

impl AlertSink for ReservedSink {
    fn send(&self, _alert: &Alert) -> Result<(), NotSupported> {
        Err(NotSupported::new(
            "alerts::send",
            "reserved until Phase 9; no channel is wired",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reserved_sink_fails_loudly_instead_of_swallowing_an_alert() {
        // Returning Ok(()) here would be the worst possible stub: alerts would
        // appear to be delivered while going nowhere.
        let alert = Alert {
            key: "reconciliation_drift",
            severity: Severity::Critical,
            summary: "ledger and chain disagree".to_owned(),
            slot: Some(Slot(1)),
        };
        assert!(ReservedSink.send(&alert).is_err());
    }

    #[test]
    fn a_reserved_rule_does_not_report_no_alert() {
        // Ok(None) would mean "nothing to report", which is a claim.
        assert!(
            ReservedRule
                .evaluate(&SystemEvent::KillSwitch { engaged: true })
                .is_err()
        );
    }
}
