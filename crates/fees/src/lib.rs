//! Fee policy: how much to spend on priority, decided in **lamports**.
//!
//! This crate never mentions compute units or micro-lamports. It states a
//! budget in lamports and asks a [`TransactionFormat`] to encode it, so a
//! future message format changes only the format layer (ADR-027).

use tool_txfmt::{FeeEncoding, FeeError, TransactionFormat};
use tool_types::Lamports;

/// How badly this transaction needs to land.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Urgency {
    /// Routine; pay what the network is paying.
    #[default]
    Normal,
    /// Competitive; pay above the observed level.
    Elevated,
    /// Time-critical; pay near the cap.
    Critical,
}

/// The request: what the pipeline wants, in format-independent terms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeeIntent {
    /// How badly it needs to land.
    pub urgency: Urgency,
    /// Hard cap on base + priority fee, in lamports. Comes from risk.
    pub max_total_fee: Lamports,
    /// Compute units measured by simulation, when a simulation ran. A hint
    /// for the format layer, not a fee unit.
    pub measured_cu: Option<u32>,
    /// Signatures the message will carry.
    pub signatures: u32,
}

/// Observed network conditions, in lamports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Congestion {
    /// A recent typical priority fee for comparable transactions.
    pub typical_priority_fee: Lamports,
}

/// Everything a policy may consult.
pub struct FeeCtx<'a> {
    /// The format that will encode the decision.
    pub format: &'a dyn TransactionFormat,
    /// Current conditions.
    pub congestion: Congestion,
}

/// The decision: amounts in lamports, plus an encoding only the format reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeePlan {
    /// What we expect to pay in total.
    pub expected_fee: Lamports,
    /// The bound the signer re-checks against the built message.
    pub max_fee: Lamports,
    /// Format-specific encoding of the priority spend.
    pub encoding: FeeEncoding,
}

/// Decides fee spend.
pub trait FeePolicy: Send + Sync {
    /// Produce a plan.
    ///
    /// # Errors
    /// [`FeeError`] when no plan fits the cap, or the format refuses.
    fn plan(&self, intent: &FeeIntent, ctx: &FeeCtx<'_>) -> Result<FeePlan, FeeError>;
}

/// `default-v1`: pay a multiple of observed conditions, never above the cap.
#[derive(Clone, Copy, Debug)]
pub struct TieredFeePolicy {
    /// Multiplier in basis points for [`Urgency::Normal`].
    pub normal_bps: u32,
    /// Multiplier in basis points for [`Urgency::Elevated`].
    pub elevated_bps: u32,
    /// Multiplier in basis points for [`Urgency::Critical`].
    pub critical_bps: u32,
    /// Floor applied when observed conditions are zero or unknown.
    pub floor: Lamports,
}

impl Default for TieredFeePolicy {
    fn default() -> Self {
        Self {
            normal_bps: 10_000,   // 1.0x
            elevated_bps: 20_000, // 2.0x
            critical_bps: 40_000, // 4.0x
            floor: Lamports::new(1_000),
        }
    }
}

impl TieredFeePolicy {
    fn multiplier_bps(&self, urgency: Urgency) -> u32 {
        match urgency {
            Urgency::Normal => self.normal_bps,
            Urgency::Elevated => self.elevated_bps,
            Urgency::Critical => self.critical_bps,
        }
    }
}

impl FeePolicy for TieredFeePolicy {
    fn plan(&self, intent: &FeeIntent, ctx: &FeeCtx<'_>) -> Result<FeePlan, FeeError> {
        let base = ctx.format.base_fee(intent.signatures);
        let cap = intent.max_total_fee;
        if base.get() > cap.get() {
            return Err(FeeError::CapBelowBaseFee {
                cap: cap.get(),
                base: base.get(),
            });
        }

        // Room left for priority after the unavoidable base fee.
        let headroom = cap.get().saturating_sub(base.get());

        let observed = ctx
            .congestion
            .typical_priority_fee
            .get()
            .max(self.floor.get());
        let scaled =
            u128::from(observed) * u128::from(self.multiplier_bps(intent.urgency)) / 10_000;
        let target = u64::try_from(scaled).unwrap_or(u64::MAX).min(headroom);

        let encoding = ctx
            .format
            .encode_fee(Lamports::new(target), intent.measured_cu)?;
        let expected = ctx.format.fee_of_encoding(&encoding, intent.signatures)?;

        // The encoder must never exceed the cap. If it does, that is a bug in
        // the format, and it fails closed rather than being clamped silently.
        if expected.get() > cap.get() {
            return Err(FeeError::Overflow);
        }

        Ok(FeePlan {
            expected_fee: expected,
            max_fee: cap,
            encoding,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_txfmt::V0Format;

    fn ctx(typical: u64) -> FeeCtx<'static> {
        FeeCtx {
            format: &V0Format,
            congestion: Congestion {
                typical_priority_fee: Lamports::new(typical),
            },
        }
    }

    fn intent(urgency: Urgency, cap: u64) -> FeeIntent {
        FeeIntent {
            urgency,
            max_total_fee: Lamports::new(cap),
            measured_cu: Some(100_000),
            signatures: 1,
        }
    }

    #[test]
    fn higher_urgency_pays_more() {
        let policy = TieredFeePolicy::default();
        let normal = policy
            .plan(&intent(Urgency::Normal, 1_000_000), &ctx(10_000))
            .unwrap();
        let elevated = policy
            .plan(&intent(Urgency::Elevated, 1_000_000), &ctx(10_000))
            .unwrap();
        let critical = policy
            .plan(&intent(Urgency::Critical, 1_000_000), &ctx(10_000))
            .unwrap();
        assert!(normal.expected_fee.get() < elevated.expected_fee.get());
        assert!(elevated.expected_fee.get() < critical.expected_fee.get());
    }

    #[test]
    fn the_cap_is_never_exceeded_even_at_critical_urgency() {
        let policy = TieredFeePolicy::default();
        let cap = 20_000;
        let plan = policy
            .plan(&intent(Urgency::Critical, cap), &ctx(1_000_000))
            .unwrap();
        assert!(
            plan.expected_fee.get() <= cap,
            "{} exceeded cap {cap}",
            plan.expected_fee.get()
        );
        assert_eq!(plan.max_fee.get(), cap);
    }

    #[test]
    fn a_cap_below_the_base_fee_is_refused_rather_than_shaved() {
        let policy = TieredFeePolicy::default();
        let err = policy
            .plan(&intent(Urgency::Normal, 4_999), &ctx(0))
            .expect_err("must refuse");
        assert_eq!(
            err,
            FeeError::CapBelowBaseFee {
                cap: 4_999,
                base: 5_000
            }
        );
    }

    #[test]
    fn a_cap_equal_to_the_base_fee_yields_zero_priority_spend() {
        let policy = TieredFeePolicy::default();
        let plan = policy
            .plan(&intent(Urgency::Critical, 5_000), &ctx(1_000))
            .unwrap();
        assert_eq!(
            plan.expected_fee.get(),
            5_000,
            "no room for priority, so none is spent"
        );
    }

    #[test]
    fn the_policy_names_no_compute_units_and_works_through_the_format_only() {
        // Evidence for ADR-027: the same policy produces a plan for any format
        // that implements the trait. See tool-txfmt-fixture for the future
        // message-level-fee format running through this identical policy.
        let policy = TieredFeePolicy::default();
        let plan = policy
            .plan(&intent(Urgency::Normal, 1_000_000), &ctx(5_000))
            .unwrap();
        assert!(plan.expected_fee.get() >= 5_000);
    }
}
