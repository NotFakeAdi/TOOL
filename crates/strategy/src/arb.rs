//! Arbitrage interfaces. **Reserved: no implementation exists in Phase 0.**
//!
//! The six stages and their order are the point (ADR-024):
//!
//! ```text
//! detect → routes → exact gross → total cost → atomicity → net-profit gate
//! ```
//!
//! Arbitrage fails on cost accounting and atomicity far more often than on
//! detection, so gross profit and total execution cost are separate stages,
//! and [`NetProfitGate`] is the only path to an intent.
//!
//! Every reserved implementation here returns [`NotSupported`]. Nothing
//! returns a plausible number: a premature call fails loudly.

use tool_errors::NotSupported;
use tool_types::{Amount, Lamports, Pubkey, Slot};

/// A suspected price divergence, before any routing work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawOpportunity {
    /// The token the divergence concerns.
    pub base_mint: Pubkey,
    /// Pools that appear to disagree.
    pub pools: Vec<Pubkey>,
    /// Slot the observation came from.
    pub slot: Slot,
}

/// One leg of a route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leg {
    /// Pool to trade against.
    pub pool: Pubkey,
    /// Input mint.
    pub input_mint: Pubkey,
    /// Output mint.
    pub output_mint: Pubkey,
}

/// A concrete executable cycle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    /// Legs in execution order.
    pub legs: Vec<Leg>,
    /// Size of the first leg's input.
    pub input: Amount,
}

/// Exact gross profit, computed with integer adapter maths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrossProfit {
    /// Output of the final leg.
    pub output: Amount,
    /// Output minus input, in the input asset.
    pub gross: Amount,
}

/// Everything that leaves the wallet to execute a route.
///
/// Kept itemised rather than as one number, because the items are what get
/// forgotten: a route can look profitable until rent and transfer fees are
/// counted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CostEstimate {
    /// Base fee.
    pub base_fee: Lamports,
    /// Priority fee.
    pub priority_fee: Lamports,
    /// Tip.
    pub tip: Lamports,
    /// Rent deposited for token accounts. Recoverable, but it leaves now.
    pub ata_rent: Lamports,
    /// Token-2022 transfer fees, per mint.
    pub token_transfer_fees: Vec<(Pubkey, Amount)>,
    /// Buffer for adverse movement between quote and execution.
    pub slippage_buffer: Amount,
}

/// Whether a route can execute all-or-nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AtomicityVerdict {
    /// Fits in a single transaction.
    SingleTransaction {
        /// Estimated serialized size.
        size_bytes: usize,
    },
    /// Needs a bundle to be atomic.
    RequiresBundle {
        /// How many transactions.
        transactions: usize,
    },
    /// Cannot be made atomic. Such a route must not execute: a half-executed
    /// cycle is an unhedged position nobody chose.
    NotAtomic {
        /// Why.
        reason: &'static str,
    },
}

/// The gate's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateDecision {
    /// Net profit clears the minimum; an intent may be built.
    Proceed {
        /// Net profit after every cost.
        net: Amount,
    },
    /// Not worth it.
    Reject {
        /// Why.
        reason: &'static str,
    },
}

/// Minimum acceptable net profit, denominated in the input asset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArbConfig {
    /// Nothing executes below this.
    pub min_net_profit: Amount,
}

/// Stage 1: spot a divergence. Cheap, runs on many events.
pub trait OpportunityDetector {
    /// Detect candidates.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn detect(&self, slot: Slot) -> Result<Vec<RawOpportunity>, NotSupported>;
}

/// Stage 2: turn a divergence into executable routes.
pub trait RouteGenerator {
    /// Generate routes.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn routes(&self, opportunity: &RawOpportunity) -> Result<Vec<Route>, NotSupported>;
}

/// Stage 3: exact gross profit. Integer maths, no estimation.
pub trait ProfitCalculator {
    /// Compute gross profit.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn gross(&self, route: &Route) -> Result<GrossProfit, NotSupported>;
}

/// Stage 4: total execution cost.
pub trait ExecutionCostModel {
    /// Estimate every cost.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn cost(&self, route: &Route) -> Result<CostEstimate, NotSupported>;
}

/// Stage 5: can it execute atomically?
pub trait AtomicityValidator {
    /// Judge atomicity.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn validate(&self, route: &Route) -> Result<AtomicityVerdict, NotSupported>;
}

/// Stage 6: the gate. The only path from analysis to an intent.
pub trait NetProfitGate {
    /// Decide.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn evaluate(
        &self,
        gross: &GrossProfit,
        cost: &CostEstimate,
        atomicity: &AtomicityVerdict,
        config: &ArbConfig,
    ) -> Result<GateDecision, NotSupported>;
}

/// The six stages, wired in the mandated order.
///
/// Holding them in one value is what stops the order drifting: there is no way
/// to call the gate without having produced a gross figure, a cost estimate
/// and an atomicity verdict first.
pub struct ArbPipeline<D, R, P, C, A, G> {
    /// Stage 1.
    pub detector: D,
    /// Stage 2.
    pub router: R,
    /// Stage 3.
    pub profit: P,
    /// Stage 4.
    pub costs: C,
    /// Stage 5.
    pub atomicity: A,
    /// Stage 6, the only path to an intent.
    pub gate: G,
}

impl<D, R, P, C, A, G> ArbPipeline<D, R, P, C, A, G>
where
    D: OpportunityDetector,
    R: RouteGenerator,
    P: ProfitCalculator,
    C: ExecutionCostModel,
    A: AtomicityValidator,
    G: NetProfitGate,
{
    /// Run every stage, in order.
    ///
    /// # Errors
    /// [`NotSupported`] from the first reserved stage reached — which, in
    /// Phase 0, is stage one.
    pub fn evaluate(
        &self,
        slot: Slot,
        config: &ArbConfig,
    ) -> Result<Vec<GateDecision>, NotSupported> {
        let mut decisions = Vec::new();
        for opportunity in self.detector.detect(slot)? {
            for route in self.router.routes(&opportunity)? {
                let gross = self.profit.gross(&route)?;
                let cost = self.costs.cost(&route)?;
                let verdict = self.atomicity.validate(&route)?;
                // A route that cannot be atomic never reaches the gate: a
                // half-executed cycle is an unhedged position nobody chose.
                if let AtomicityVerdict::NotAtomic { reason } = verdict {
                    decisions.push(GateDecision::Reject { reason });
                    continue;
                }
                decisions.push(self.gate.evaluate(&gross, &cost, &verdict, config)?);
            }
        }
        Ok(decisions)
    }
}

impl ArbPipeline<ReservedArb, ReservedArb, ReservedArb, ReservedArb, ReservedArb, ReservedArb> {
    /// The reserved pipeline: every stage refuses.
    #[must_use]
    pub const fn reserved() -> Self {
        Self {
            detector: ReservedArb,
            router: ReservedArb,
            profit: ReservedArb,
            costs: ReservedArb,
            atomicity: ReservedArb,
            gate: ReservedArb,
        }
    }
}

/// The reserved implementation of all six stages.
///
/// Exists so the interfaces are exercised and provably inert. Every method
/// refuses.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReservedArb;

const RESERVED: &str =
    "arbitrage is interface-only until Phase 6; the pipeline and ledger must be proven first";

impl OpportunityDetector for ReservedArb {
    fn detect(&self, _slot: Slot) -> Result<Vec<RawOpportunity>, NotSupported> {
        Err(NotSupported::new(
            "arb::OpportunityDetector::detect",
            RESERVED,
        ))
    }
}

impl RouteGenerator for ReservedArb {
    fn routes(&self, _opportunity: &RawOpportunity) -> Result<Vec<Route>, NotSupported> {
        Err(NotSupported::new("arb::RouteGenerator::routes", RESERVED))
    }
}

impl ProfitCalculator for ReservedArb {
    fn gross(&self, _route: &Route) -> Result<GrossProfit, NotSupported> {
        Err(NotSupported::new("arb::ProfitCalculator::gross", RESERVED))
    }
}

impl ExecutionCostModel for ReservedArb {
    fn cost(&self, _route: &Route) -> Result<CostEstimate, NotSupported> {
        Err(NotSupported::new("arb::ExecutionCostModel::cost", RESERVED))
    }
}

impl AtomicityValidator for ReservedArb {
    fn validate(&self, _route: &Route) -> Result<AtomicityVerdict, NotSupported> {
        Err(NotSupported::new(
            "arb::AtomicityValidator::validate",
            RESERVED,
        ))
    }
}

impl NetProfitGate for ReservedArb {
    fn evaluate(
        &self,
        _gross: &GrossProfit,
        _cost: &CostEstimate,
        _atomicity: &AtomicityVerdict,
        _config: &ArbConfig,
    ) -> Result<GateDecision, NotSupported> {
        Err(NotSupported::new("arb::NetProfitGate::evaluate", RESERVED))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ArbConfig {
        ArbConfig {
            min_net_profit: Amount::new(10_000, 9),
        }
    }

    fn route() -> Route {
        Route {
            legs: vec![Leg {
                pool: Pubkey::default(),
                input_mint: Pubkey::default(),
                output_mint: Pubkey::default(),
            }],
            input: Amount::new(1_000, 9),
        }
    }

    #[test]
    fn every_stage_refuses_rather_than_returning_a_number() {
        let arb = ReservedArb;
        assert!(arb.detect(Slot(1)).is_err());
        assert!(
            arb.routes(&RawOpportunity {
                base_mint: Pubkey::default(),
                pools: vec![],
                slot: Slot(1)
            })
            .is_err()
        );
        assert!(arb.gross(&route()).is_err());
        assert!(arb.cost(&route()).is_err());
        assert!(arb.validate(&route()).is_err());
        assert!(
            arb.evaluate(
                &GrossProfit {
                    output: Amount::new(0, 9),
                    gross: Amount::new(0, 9)
                },
                &CostEstimate {
                    base_fee: Lamports::ZERO,
                    priority_fee: Lamports::ZERO,
                    tip: Lamports::ZERO,
                    ata_rent: Lamports::ZERO,
                    token_transfer_fees: vec![],
                    slippage_buffer: Amount::new(0, 9),
                },
                &AtomicityVerdict::SingleTransaction { size_bytes: 500 },
                &config()
            )
            .is_err()
        );
    }

    #[test]
    fn the_refusal_names_the_stage_and_the_phase() {
        let err = ReservedArb.detect(Slot(1)).expect_err("must refuse");
        let text = err.to_string();
        assert!(
            text.contains("arb::OpportunityDetector::detect"),
            "got {text}"
        );
        assert!(
            text.contains("Phase 6"),
            "the refusal should say when it lands: {text}"
        );
    }

    #[test]
    fn the_pipeline_stops_at_the_first_reserved_stage() {
        let err = ArbPipeline::reserved()
            .evaluate(Slot(1), &config())
            .expect_err("the pipeline must not pretend to work");
        assert!(
            err.to_string().contains("detect"),
            "detection is stage one, so it must fail first: {err}"
        );
    }

    #[test]
    fn a_non_atomic_route_is_rejected_before_the_gate_is_consulted() {
        // Proves the ordering rule: atomicity gates access to the profit gate.
        struct OneRoute;
        impl OpportunityDetector for OneRoute {
            fn detect(&self, slot: Slot) -> Result<Vec<RawOpportunity>, NotSupported> {
                Ok(vec![RawOpportunity {
                    base_mint: Pubkey::default(),
                    pools: vec![],
                    slot,
                }])
            }
        }
        impl RouteGenerator for OneRoute {
            fn routes(&self, _opportunity: &RawOpportunity) -> Result<Vec<Route>, NotSupported> {
                Ok(vec![route()])
            }
        }
        impl ProfitCalculator for OneRoute {
            fn gross(&self, _route: &Route) -> Result<GrossProfit, NotSupported> {
                Ok(GrossProfit {
                    output: Amount::new(2_000, 9),
                    gross: Amount::new(1_000, 9),
                })
            }
        }
        impl ExecutionCostModel for OneRoute {
            fn cost(&self, _route: &Route) -> Result<CostEstimate, NotSupported> {
                Ok(CostEstimate {
                    base_fee: Lamports::new(5_000),
                    priority_fee: Lamports::ZERO,
                    tip: Lamports::ZERO,
                    ata_rent: Lamports::ZERO,
                    token_transfer_fees: vec![],
                    slippage_buffer: Amount::new(0, 9),
                })
            }
        }
        impl AtomicityValidator for OneRoute {
            fn validate(&self, _route: &Route) -> Result<AtomicityVerdict, NotSupported> {
                Ok(AtomicityVerdict::NotAtomic {
                    reason: "legs span two blocks",
                })
            }
        }
        impl NetProfitGate for OneRoute {
            fn evaluate(
                &self,
                _gross: &GrossProfit,
                _cost: &CostEstimate,
                _atomicity: &AtomicityVerdict,
                _config: &ArbConfig,
            ) -> Result<GateDecision, NotSupported> {
                panic!("the gate must not be reached for a non-atomic route");
            }
        }

        let pipeline = ArbPipeline {
            detector: OneRoute,
            router: OneRoute,
            profit: OneRoute,
            costs: OneRoute,
            atomicity: OneRoute,
            gate: OneRoute,
        };
        let decisions = pipeline
            .evaluate(Slot(1), &config())
            .expect("the fixture stages succeed");
        assert_eq!(
            decisions,
            vec![GateDecision::Reject {
                reason: "legs span two blocks"
            }]
        );
    }
}
