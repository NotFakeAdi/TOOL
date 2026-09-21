//! Execution policy: bundling, tipping, routing and rebroadcast.
//!
//! Everything here is a trait plus a shipping default, so tactics are
//! configuration rather than architecture (ADR-021). Policies choose tactics;
//! they cannot break the invariants in [`invariants`], and they cannot raise a
//! risk cap or sign anything.

pub mod bundle;
pub mod invariants;
pub mod lifecycle;
pub mod records;
pub mod route;

use thiserror::Error;
use tool_txfmt::MessageDraft;
use tool_types::{IntentId, Lamports, Pubkey};

pub use invariants::{InvariantViolation, MAX_TX_SIZE_BYTES, MAX_TXS_PER_BUNDLE, MIN_TIP_LAMPORTS};

/// Where a submission may be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RouteId {
    /// A Jito block engine region.
    JitoBundle,
    /// Ordinary RPC `sendTransaction`.
    Rpc,
}

/// An attempt waiting to be grouped and submitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingAttempt {
    /// The intent this attempt belongs to.
    pub intent_id: IntentId,
    /// The message as built.
    pub message: MessageDraft,
    /// True when the strategy requires all-or-nothing execution.
    pub atomic_required: bool,
    /// Serialized size of the transaction, in bytes.
    pub size_bytes: usize,
}

/// A group of attempts to submit together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundlePlan {
    /// Members, in submission order.
    pub members: Vec<PendingAttempt>,
    /// Whether atomicity is required of this group.
    pub atomic: bool,
    /// Write conflicts between members that the planner decided are intended.
    pub intended_conflicts: Vec<Pubkey>,
}

/// Where the tip instruction goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TipPlacement {
    /// Do not tip.
    None,
    /// Inside a trading transaction, which is the `default-v1` behaviour: a
    /// standalone tip transaction can land alone if a block is uncled and pay
    /// for nothing.
    InTradeTx {
        /// Index of the member carrying the tip.
        tx_index: usize,
    },
    /// A dedicated tip transaction, for bundles spanning several payers.
    SeparateTx {
        /// Position within the bundle.
        last: bool,
    },
}

/// How the tip amount is derived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TipSource {
    /// A constant.
    Fixed(Lamports),
    /// A percentile of the observed tip floor.
    FloorPercentile {
        /// Percentile in 0..=100.
        percentile: u8,
    },
    /// A share of expected profit, with a floor.
    EdgeFraction {
        /// Share in basis points.
        bps: u16,
        /// Never tip less than this.
        floor: Lamports,
    },
}

/// The tip decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TipDecision {
    /// Amount to tip.
    pub amount: Lamports,
    /// Where the instruction goes.
    pub placement: TipPlacement,
    /// Tip account, chosen at random per submission from the published set.
    pub account: Option<Pubkey>,
}

impl TipDecision {
    /// A decision not to tip.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            amount: Lamports::ZERO,
            placement: TipPlacement::None,
            account: None,
        }
    }
}

/// Caps a tip policy must respect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TipLimits {
    /// Maximum tip per transaction, from risk configuration.
    pub max_tip: Lamports,
}

/// Observed tip conditions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TipConditions {
    /// Tip floor at the configured percentile, in lamports.
    pub floor: Lamports,
    /// Expected profit, where the strategy can estimate it.
    pub expected_profit: Option<Lamports>,
}

/// What to do about an attempt that has not resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebroadcastAction {
    /// Send the identical signed bytes again. Always safe.
    ResendIdentical,
    /// Do nothing this round.
    Wait,
    /// Stop: the attempt can no longer land.
    Stop,
}

/// Planning failures.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum PlanError {
    /// The candidate set cannot be grouped without breaking an invariant.
    #[error("cannot plan bundle: {0}")]
    Invariant(#[from] InvariantViolation),
}

/// Groups attempts into bundles.
pub trait BundlePlanner: Send + Sync {
    /// Group candidates.
    ///
    /// # Errors
    /// [`PlanError`] if no valid grouping exists.
    fn plan(&self, candidates: Vec<PendingAttempt>) -> Result<Vec<BundlePlan>, PlanError>;
}

/// Decides the tip.
pub trait TipPolicy: Send + Sync {
    /// Decide a tip for a planned bundle.
    ///
    /// # Errors
    /// [`InvariantViolation`] if the decision would break a hard rule.
    fn decide(
        &self,
        plan: &BundlePlan,
        conditions: &TipConditions,
        limits: &TipLimits,
    ) -> Result<TipDecision, InvariantViolation>;
}

/// Decides routes and rebroadcast cadence.
pub trait SubmissionPolicy: Send + Sync {
    /// Routes for a plan. Identical signed bytes go to every route.
    fn routes_for(&self, plan: &BundlePlan) -> Vec<RouteId>;

    /// Whether to resend, wait, or stop.
    ///
    /// `blocks_until_expiry` is derived from block height, never wall clock.
    fn rebroadcast(&self, blocks_until_expiry: i64) -> RebroadcastAction;

    /// A second route for the identical signed bytes on a resend, or `None`.
    /// Called with the attempt's route, its member count and how many of its
    /// submissions failed. Identical bytes carry one signature, so at most
    /// one copy can land whichever route delivers it.
    fn rebroadcast_fallback(
        &self,
        _route: RouteId,
        _members: usize,
        _send_errors: u32,
    ) -> Option<RouteId> {
        None
    }
}

/// `default-v1`: one attempt per bundle.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultV1Planner;

impl BundlePlanner for DefaultV1Planner {
    fn plan(&self, candidates: Vec<PendingAttempt>) -> Result<Vec<BundlePlan>, PlanError> {
        let mut plans = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            let plan = BundlePlan {
                atomic: candidate.atomic_required,
                members: vec![candidate],
                intended_conflicts: Vec::new(),
            };
            invariants::check_plan(&plan)?;
            plans.push(plan);
        }
        Ok(plans)
    }
}

/// `default-v1`: tip a percentile of the floor, inside the trading
/// transaction, capped by risk.
#[derive(Clone, Copy, Debug)]
pub struct DefaultV1TipPolicy {
    /// How the amount is derived.
    pub source: TipSource,
    /// Tip account to use; chosen per submission in production.
    pub account: Option<Pubkey>,
}

impl Default for DefaultV1TipPolicy {
    fn default() -> Self {
        Self {
            source: TipSource::FloorPercentile { percentile: 50 },
            account: Some(Pubkey::default()),
        }
    }
}

impl TipPolicy for DefaultV1TipPolicy {
    fn decide(
        &self,
        plan: &BundlePlan,
        conditions: &TipConditions,
        limits: &TipLimits,
    ) -> Result<TipDecision, InvariantViolation> {
        // Only bundles are tipped; a plain RPC send pays priority fees instead.
        if !plan.atomic {
            return Ok(TipDecision::none());
        }

        let raw = match self.source {
            TipSource::Fixed(amount) => amount.get(),
            TipSource::FloorPercentile { .. } => conditions.floor.get(),
            TipSource::EdgeFraction { bps, floor } => {
                let profit = conditions.expected_profit.unwrap_or(Lamports::ZERO).get();
                let share = u128::from(profit) * u128::from(bps) / 10_000;
                u64::try_from(share).unwrap_or(u64::MAX).max(floor.get())
            }
        };

        // Below the network minimum, tipping is pointless; above the cap it is
        // forbidden. Both fail closed rather than being silently adjusted.
        let amount = raw.max(MIN_TIP_LAMPORTS);
        if amount > limits.max_tip.get() {
            return Err(InvariantViolation::TipAboveCap {
                tip: amount,
                cap: limits.max_tip.get(),
            });
        }

        let decision = TipDecision {
            amount: Lamports::new(amount),
            placement: TipPlacement::InTradeTx { tx_index: 0 },
            account: self.account,
        };
        invariants::check_tip(plan, &decision, limits)?;
        Ok(decision)
    }
}

/// `default-v1`: bundles go to Jito, everything else to RPC.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultV1Submission;

impl SubmissionPolicy for DefaultV1Submission {
    fn routes_for(&self, plan: &BundlePlan) -> Vec<RouteId> {
        if plan.atomic {
            vec![RouteId::JitoBundle]
        } else {
            vec![RouteId::Rpc]
        }
    }

    fn rebroadcast(&self, blocks_until_expiry: i64) -> RebroadcastAction {
        // Past expiry the attempt cannot land, so stop tracking it for resend.
        // Before that, resending identical bytes is the supported retry and is
        // safe because the signature is unchanged.
        if blocks_until_expiry <= 0 {
            RebroadcastAction::Stop
        } else if blocks_until_expiry <= 2 {
            // Too close to expiry to be worth the request.
            RebroadcastAction::Wait
        } else {
            RebroadcastAction::ResendIdentical
        }
    }
}

/// `fallback-v1`: `default-v1`, plus RPC as a second route for a
/// **single-transaction** bundle once the block engine has failed
/// [`FALLBACK_AFTER_ERRORS`] submissions. A one-transaction bundle has no
/// atomicity to lose, and its tip transfer is inside the transaction, so it
/// is paid whichever route lands it; what is given up is the block engine's
/// privacy, which is why this is an explicit policy choice and not the
/// default. Multi-transaction bundles never fall back: RPC cannot keep them
/// atomic. Submissions refused by the block-engine client's local pacing
/// (one per second per region) count as failures too, so a saturated send
/// budget also falls back.
#[derive(Clone, Copy, Debug, Default)]
pub struct FallbackV1Submission;

/// Failed block-engine submissions before RPC is also used.
pub const FALLBACK_AFTER_ERRORS: u32 = 2;

impl SubmissionPolicy for FallbackV1Submission {
    fn routes_for(&self, plan: &BundlePlan) -> Vec<RouteId> {
        DefaultV1Submission.routes_for(plan)
    }

    fn rebroadcast(&self, blocks_until_expiry: i64) -> RebroadcastAction {
        DefaultV1Submission.rebroadcast(blocks_until_expiry)
    }

    fn rebroadcast_fallback(
        &self,
        route: RouteId,
        members: usize,
        send_errors: u32,
    ) -> Option<RouteId> {
        (route == RouteId::JitoBundle && members == 1 && send_errors >= FALLBACK_AFTER_ERRORS)
            .then_some(RouteId::Rpc)
    }
}

/// A submission policy by its configured name.
#[must_use]
pub fn submission_policy(name: &str) -> Option<Box<dyn SubmissionPolicy + Send>> {
    match name {
        "default-v1" => Some(Box::new(DefaultV1Submission)),
        "fallback-v1" => Some(Box::new(FallbackV1Submission)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_types::StrategyId;

    fn attempt(atomic: bool, size: usize) -> PendingAttempt {
        PendingAttempt {
            intent_id: IntentId::derive(&StrategyId("s".to_owned()), b"t", 0, 0),
            message: MessageDraft::new(Pubkey::new([200; 32]), [0; 32]),
            atomic_required: atomic,
            size_bytes: size,
        }
    }

    #[test]
    fn the_default_planner_makes_one_bundle_per_attempt() {
        let plans = DefaultV1Planner
            .plan(vec![attempt(true, 500), attempt(true, 500)])
            .unwrap();
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].members.len(), 1);
    }

    #[test]
    fn an_oversized_transaction_is_refused_at_planning_time() {
        let err = DefaultV1Planner
            .plan(vec![attempt(true, 2_000)])
            .expect_err("must refuse");
        assert!(matches!(
            err,
            PlanError::Invariant(InvariantViolation::TransactionTooLarge { .. })
        ));
    }

    #[test]
    fn tips_are_only_applied_to_atomic_bundles() {
        let plan = BundlePlan {
            members: vec![attempt(false, 500)],
            atomic: false,
            intended_conflicts: vec![],
        };
        let decision = DefaultV1TipPolicy::default()
            .decide(
                &plan,
                &TipConditions::default(),
                &TipLimits {
                    max_tip: Lamports::new(100_000),
                },
            )
            .unwrap();
        assert_eq!(decision, TipDecision::none());
    }

    #[test]
    fn a_tip_is_raised_to_the_network_minimum() {
        let plan = BundlePlan {
            members: vec![attempt(true, 500)],
            atomic: true,
            intended_conflicts: vec![],
        };
        let decision = DefaultV1TipPolicy::default()
            .decide(
                &plan,
                &TipConditions {
                    floor: Lamports::new(10),
                    expected_profit: None,
                },
                &TipLimits {
                    max_tip: Lamports::new(100_000),
                },
            )
            .unwrap();
        assert_eq!(decision.amount.get(), MIN_TIP_LAMPORTS);
    }

    #[test]
    fn a_tip_above_the_cap_fails_closed_instead_of_being_clamped() {
        let plan = BundlePlan {
            members: vec![attempt(true, 500)],
            atomic: true,
            intended_conflicts: vec![],
        };
        let err = DefaultV1TipPolicy {
            source: TipSource::Fixed(Lamports::new(50_000)),
            account: Some(Pubkey::default()),
        }
        .decide(
            &plan,
            &TipConditions::default(),
            &TipLimits {
                max_tip: Lamports::new(2_000),
            },
        )
        .expect_err("a tip above the cap must be refused");
        assert_eq!(
            err,
            InvariantViolation::TipAboveCap {
                tip: 50_000,
                cap: 2_000
            }
        );
    }

    #[test]
    fn the_default_tip_goes_inside_the_trading_transaction() {
        let plan = BundlePlan {
            members: vec![attempt(true, 500)],
            atomic: true,
            intended_conflicts: vec![],
        };
        let decision = DefaultV1TipPolicy::default()
            .decide(
                &plan,
                &TipConditions {
                    floor: Lamports::new(5_000),
                    expected_profit: None,
                },
                &TipLimits {
                    max_tip: Lamports::new(100_000),
                },
            )
            .unwrap();
        assert_eq!(decision.placement, TipPlacement::InTradeTx { tx_index: 0 });
    }

    #[test]
    fn routes_follow_atomicity() {
        let atomic = BundlePlan {
            members: vec![attempt(true, 1)],
            atomic: true,
            intended_conflicts: vec![],
        };
        let plain = BundlePlan {
            members: vec![attempt(false, 1)],
            atomic: false,
            intended_conflicts: vec![],
        };
        assert_eq!(
            DefaultV1Submission.routes_for(&atomic),
            vec![RouteId::JitoBundle]
        );
        assert_eq!(DefaultV1Submission.routes_for(&plain), vec![RouteId::Rpc]);
    }

    #[test]
    fn rebroadcast_stops_at_expiry_and_never_suggests_re_signing() {
        assert_eq!(
            DefaultV1Submission.rebroadcast(50),
            RebroadcastAction::ResendIdentical
        );
        assert_eq!(DefaultV1Submission.rebroadcast(1), RebroadcastAction::Wait);
        assert_eq!(DefaultV1Submission.rebroadcast(0), RebroadcastAction::Stop);
        assert_eq!(DefaultV1Submission.rebroadcast(-5), RebroadcastAction::Stop);
    }
}
