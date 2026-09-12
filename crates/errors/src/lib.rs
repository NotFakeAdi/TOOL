//! The shared error taxonomy.
//!
//! Two things matter here:
//!
//! 1. [`NotSupported`] is how a reserved interface refuses. A reserved path
//!    must fail loudly; it must never return a plausible-looking value.
//! 2. [`Severity`] and [`Retryable`] let the pipeline decide what to do with a
//!    failure without matching on every concrete error type.

use thiserror::Error;

/// Returned by an interface that exists but is deliberately not implemented.
///
/// Reserved modules and reserved transaction formats return this rather than a
/// default value, so calling one early is a visible failure.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("not supported: {what} ({reason})")]
pub struct NotSupported {
    /// The operation that was attempted.
    pub what: &'static str,
    /// Why it is not available, and where it is planned.
    pub reason: &'static str,
}

impl NotSupported {
    /// Construct a refusal.
    #[must_use]
    pub const fn new(what: &'static str, reason: &'static str) -> Self {
        Self { what, reason }
    }
}

/// How bad a failure is, for alerting and for the kill switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    /// Expected in normal operation; counted, not alerted.
    Routine,
    /// Unexpected but contained; alert.
    Degraded,
    /// Trading must stop for this scope.
    Critical,
}

/// Whether an operation may be attempted again, and under what rule.
///
/// Deliberately not a boolean: "retry the identical signed bytes" and "make a
/// fresh decision" are different actions with different safety properties
/// (`docs/05-tx-lifecycle.md` §4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryAdvice {
    /// Never retry automatically.
    Never,
    /// Re-send the identical payload; safe because identity is unchanged.
    ResendIdentical,
    /// Only a new decision may follow, once the prior attempt is provably dead.
    NewDecisionAfterExpiry,
}

/// Implemented by error types the pipeline needs to classify.
pub trait Retryable {
    /// What may be done about this error.
    fn retry_advice(&self) -> RetryAdvice;

    /// How loudly to report it.
    fn severity(&self) -> Severity;
}

impl Retryable for NotSupported {
    fn retry_advice(&self) -> RetryAdvice {
        RetryAdvice::Never
    }

    fn severity(&self) -> Severity {
        Severity::Critical
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_supported_is_never_retryable_and_is_critical() {
        let err = NotSupported::new("MessageLevelFee", "reserved until the format ships");
        assert_eq!(err.retry_advice(), RetryAdvice::Never);
        assert_eq!(err.severity(), Severity::Critical);
    }

    #[test]
    fn not_supported_message_names_what_and_why() {
        let text = NotSupported::new("arb::detect", "Phase 6").to_string();
        assert!(
            text.contains("arb::detect"),
            "message must name the operation: {text}"
        );
        assert!(
            text.contains("Phase 6"),
            "message must give the reason: {text}"
        );
    }

    #[test]
    fn severity_orders_routine_below_critical() {
        assert!(Severity::Routine < Severity::Degraded);
        assert!(Severity::Degraded < Severity::Critical);
    }
}
