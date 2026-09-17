//! Arbitrage: the six stages, in the mandated order (ADR-024).
//!
//! ```text
//! detect → routes → exact gross → total cost → atomicity → net-profit gate
//! ```
//!
//! The implementation trades a mint between two pools that share a lamport
//! quote: buy where a lamport buys more base, sell on the other pool. All
//! arithmetic is integer, over the engine's adapter quotes.
//!
//! Rules that make a gross spread a trade or not:
//! - the second leg sells the first leg's **guaranteed minimum** output, so
//!   its size is fixed before either executes (any excess is a small residual
//!   position the ledger records);
//! - net profit is computed on the second leg's **guard**, not its expected
//!   output: slippage is a cost;
//! - base fees, priority fees, tips and token-account rent are all charged;
//!   protocol and Token-2022 transfer fees are already inside the quoted
//!   amounts and are itemised for visibility, never charged twice;
//! - an unknown cost (rent the view cannot tell) rejects the route; no
//!   intent is built on incomplete costs;
//! - both legs form one atomic group: one transaction, or one bundle when
//!   one transaction is too large. A route that can be neither is rejected by
//!   execution, never sent as two independent trades.

use tool_types::{
    Amount, Guard, IntentId, Lamports, LegOf, MarketEvent, MarketPayload, Mode, Pubkey, QuoteFacts,
    Side, Slot, StrategyId, SwapIntent, Tristate, WalletId,
};

use crate::common::{Seen, wallet_for};
use crate::{MarketView, Strategy, StrategyKind, StrategyOutput, StrategySpec};

/// A suspected price divergence, before any routing work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawOpportunity {
    /// The token the divergence concerns.
    pub base_mint: Pubkey,
    /// Pool where a lamport buys more base.
    pub cheap: Pubkey,
    /// Pool where base sells for more.
    pub rich: Pubkey,
    /// Divergence at the probe size, bps.
    pub divergence_bps: u64,
    /// Slot the observation came from.
    pub slot: Slot,
}

/// One leg of a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Leg {
    /// Pool.
    pub pool: Pubkey,
    /// Direction.
    pub side: Side,
    /// The quote this leg executes at.
    pub quote: QuoteFacts,
}

/// A concrete executable cycle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    /// Base mint.
    pub base_mint: Pubkey,
    /// Legs in execution order.
    pub legs: Vec<Leg>,
    /// Lamports put in.
    pub input: u64,
    /// Base and quote decimals.
    pub decimals: (u8, u8),
}

/// Exact gross profit, computed with integer adapter maths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrossProfit {
    /// Expected output of the final leg.
    pub expected_output: u64,
    /// Guaranteed output of the final leg (its guard).
    pub guaranteed_output: u64,
    /// Expected output minus input; negative when the spread is not there.
    pub gross: i128,
}

/// Everything that leaves the wallet to execute a route, itemised.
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
    /// Protocol fees inside the quotes, per leg (informational).
    pub protocol_fees: Vec<(Pubkey, u64)>,
    /// Token-2022 transfer fees inside the quotes (informational).
    pub transfer_fees: u64,
    /// Expected minus guaranteed final output.
    pub slippage_buffer: u64,
}

impl CostEstimate {
    /// Lamports charged against profit: fees, tip, rent and slippage.
    #[must_use]
    pub fn charged(&self) -> u128 {
        u128::from(self.base_fee.get())
            + u128::from(self.priority_fee.get())
            + u128::from(self.tip.get())
            + u128::from(self.ata_rent.get())
            + u128::from(self.slippage_buffer)
    }
}

/// Whether a route can execute all-or-nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AtomicityVerdict {
    /// All legs in one transaction; execution falls back to a bundle when
    /// the compiled transaction is too large and bundles are allowed.
    SingleTransaction,
    /// Needs a bundle to be atomic.
    RequiresBundle {
        /// How many transactions.
        transactions: usize,
    },
    /// Cannot be made atomic. Such a route must not execute.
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
        /// Net profit after every cost, lamports.
        net: i128,
    },
    /// Not worth it, or not executable.
    Reject {
        /// Why.
        reason: &'static str,
    },
}

/// Why a stage could not produce a figure.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ArbError {
    /// A needed fact is unknown.
    #[error("incomplete: {0}")]
    Incomplete(&'static str),
    /// Arithmetic overflowed.
    #[error("overflow in {0}")]
    Overflow(&'static str),
}

/// Arbitrage configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArbConfig {
    /// Strategy id.
    pub id: StrategyId,
    /// Mode.
    pub mode: Mode,
    /// Wallets.
    pub wallets: Vec<WalletId>,
    /// Lamport-denominated quote mints (wrapped SOL).
    pub quote_mints: Vec<Pubkey>,
    /// Probe size for detection, lamports.
    pub probe: u64,
    /// Smallest divergence worth routing, bps.
    pub min_divergence_bps: u64,
    /// Input sizes tried, lamports.
    pub sizes: Vec<u64>,
    /// Nothing executes below this net profit, lamports.
    pub min_net_profit: u64,
    /// Guard slippage per leg.
    pub slippage_bps: u16,
    /// Base fee per signature, lamports.
    pub base_fee_per_signature: u64,
    /// Priority fee paid for the route, lamports.
    pub priority_fee: u64,
    /// Tip paid for the route, lamports.
    pub tip: u64,
    /// Whether an oversized single transaction may become a bundle.
    pub allow_bundle: bool,
}

/// Stage 1: spot a divergence.
pub trait OpportunityDetector {
    /// Detect candidates for a mint.
    fn detect(&self, mint: &Pubkey, view: &dyn MarketView) -> Vec<RawOpportunity>;
}

/// Stage 2: turn a divergence into executable routes.
pub trait RouteGenerator {
    /// Generate routes.
    fn routes(&self, opportunity: &RawOpportunity, view: &dyn MarketView) -> Vec<Route>;
}

/// Stage 3: exact gross profit.
pub trait ProfitCalculator {
    /// Compute gross profit.
    ///
    /// # Errors
    /// [`ArbError`].
    fn gross(&self, route: &Route) -> Result<GrossProfit, ArbError>;
}

/// Stage 4: total execution cost.
pub trait ExecutionCostModel {
    /// Estimate every cost.
    ///
    /// # Errors
    /// [`ArbError::Incomplete`] when any cost is unknown.
    fn cost(
        &self,
        route: &Route,
        gross: &GrossProfit,
        wallet: WalletId,
        view: &dyn MarketView,
    ) -> Result<CostEstimate, ArbError>;
}

/// Stage 5: can it execute atomically?
pub trait AtomicityValidator {
    /// Judge atomicity.
    fn validate(&self, route: &Route) -> AtomicityVerdict;
}

/// Stage 6: the gate. The only path from analysis to an intent.
pub trait NetProfitGate {
    /// Decide.
    fn evaluate(
        &self,
        route: &Route,
        gross: &GrossProfit,
        cost: &CostEstimate,
        atomicity: &AtomicityVerdict,
    ) -> GateDecision;
}

/// One route's full evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evaluation {
    /// Route.
    pub route: Route,
    /// Stage 3.
    pub gross: Option<GrossProfit>,
    /// Stage 4.
    pub cost: Option<CostEstimate>,
    /// Stage 5.
    pub atomicity: Option<AtomicityVerdict>,
    /// Stage 6, or the stage that stopped it.
    pub decision: GateDecision,
}

/// The six stages, wired in the mandated order.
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
    /// Run every stage, in order, for one mint.
    pub fn evaluate(
        &self,
        mint: &Pubkey,
        wallet: WalletId,
        view: &dyn MarketView,
    ) -> Vec<Evaluation> {
        let mut out = Vec::new();
        for opportunity in self.detector.detect(mint, view) {
            for route in self.router.routes(&opportunity, view) {
                let mut e = Evaluation {
                    route,
                    gross: None,
                    cost: None,
                    atomicity: None,
                    decision: GateDecision::Reject { reason: "" },
                };
                let gross = match self.profit.gross(&e.route) {
                    Ok(g) => g,
                    Err(_) => {
                        e.decision = GateDecision::Reject {
                            reason: "gross profit could not be computed",
                        };
                        out.push(e);
                        continue;
                    }
                };
                e.gross = Some(gross);
                let cost = match self.costs.cost(&e.route, &gross, wallet, view) {
                    Ok(c) => c,
                    Err(_) => {
                        e.decision = GateDecision::Reject {
                            reason: "costs incomplete",
                        };
                        out.push(e);
                        continue;
                    }
                };
                e.cost = Some(cost.clone());
                let verdict = self.atomicity.validate(&e.route);
                e.atomicity = Some(verdict.clone());
                // A route that cannot be atomic never reaches the gate.
                e.decision = if let AtomicityVerdict::NotAtomic { reason } = verdict {
                    GateDecision::Reject { reason }
                } else {
                    self.gate.evaluate(&e.route, &gross, &cost, &verdict)
                };
                out.push(e);
            }
        }
        out
    }
}

/// Two-pool arbitrage: every stage over engine quotes.
#[derive(Clone, Debug)]
pub struct TwoPool {
    /// Configuration.
    pub config: ArbConfig,
}

impl OpportunityDetector for TwoPool {
    fn detect(&self, mint: &Pubkey, view: &dyn MarketView) -> Vec<RawOpportunity> {
        let c = &self.config;
        let pools: Vec<_> = view
            .pools_for_mint(mint)
            .into_iter()
            .filter(|p| {
                p.tradable
                    && p.sellable == Tristate::Yes
                    && c.quote_mints.contains(&p.quote_mint)
                    && p.transfer_fee_bps.is_some()
            })
            .collect();
        let probes: Vec<(Pubkey, Pubkey, u64)> = pools
            .iter()
            .filter_map(|p| {
                view.quote(&p.pool, Side::Buy, c.probe, c.slippage_bps)
                    .map(|q| (p.pool, p.quote_mint, q.amount_out))
            })
            .collect();
        let mut out = Vec::new();
        for (i, a) in probes.iter().enumerate() {
            for b in probes.iter().skip(i + 1) {
                if a.1 != b.1 || a.2 == 0 || b.2 == 0 {
                    continue;
                }
                let (cheap, rich) = if a.2 >= b.2 { (a, b) } else { (b, a) };
                let divergence = u64::try_from(
                    (u128::from(cheap.2) * 10_000 / u128::from(rich.2)).saturating_sub(10_000),
                )
                .unwrap_or(u64::MAX);
                if divergence >= c.min_divergence_bps {
                    out.push(RawOpportunity {
                        base_mint: *mint,
                        cheap: cheap.0,
                        rich: rich.0,
                        divergence_bps: divergence,
                        slot: view.slot(),
                    });
                }
            }
        }
        out
    }
}

impl RouteGenerator for TwoPool {
    fn routes(&self, o: &RawOpportunity, view: &dyn MarketView) -> Vec<Route> {
        let c = &self.config;
        let Some(facts) = view.pool(&o.cheap) else {
            return Vec::new();
        };
        c.sizes
            .iter()
            .filter_map(|&input| {
                let buy = view.quote(&o.cheap, Side::Buy, input, c.slippage_bps)?;
                // Sell exactly what the first leg guarantees.
                let sell = view.quote(&o.rich, Side::Sell, buy.guard_limit, c.slippage_bps)?;
                Some(Route {
                    base_mint: o.base_mint,
                    legs: vec![
                        Leg {
                            pool: o.cheap,
                            side: Side::Buy,
                            quote: buy,
                        },
                        Leg {
                            pool: o.rich,
                            side: Side::Sell,
                            quote: sell,
                        },
                    ],
                    input,
                    decimals: (facts.base_decimals, facts.quote_decimals),
                })
            })
            .collect()
    }
}

impl ProfitCalculator for TwoPool {
    fn gross(&self, route: &Route) -> Result<GrossProfit, ArbError> {
        let last = route
            .legs
            .last()
            .ok_or(ArbError::Incomplete("route has no legs"))?;
        for pair in route.legs.windows(2) {
            if pair[1].quote.amount_in > pair[0].quote.guard_limit {
                return Err(ArbError::Incomplete(
                    "a leg sells more than the previous leg guarantees",
                ));
            }
        }
        Ok(GrossProfit {
            expected_output: last.quote.amount_out,
            guaranteed_output: last.quote.guard_limit,
            gross: i128::from(last.quote.amount_out) - i128::from(route.input),
        })
    }
}

impl ExecutionCostModel for TwoPool {
    fn cost(
        &self,
        route: &Route,
        gross: &GrossProfit,
        wallet: WalletId,
        view: &dyn MarketView,
    ) -> Result<CostEstimate, ArbError> {
        let c = &self.config;
        let rent = view
            .token_account_rent(wallet, &route.base_mint)
            .ok_or(ArbError::Incomplete("token account rent"))?;
        Ok(CostEstimate {
            base_fee: Lamports::new(c.base_fee_per_signature),
            priority_fee: Lamports::new(c.priority_fee),
            tip: Lamports::new(c.tip),
            ata_rent: Lamports::new(rent),
            protocol_fees: route
                .legs
                .iter()
                .map(|l| (l.pool, l.quote.protocol_fees))
                .collect(),
            transfer_fees: route
                .legs
                .iter()
                .map(|l| l.quote.input_transfer_fee + l.quote.output_transfer_fee)
                .fold(0, u64::saturating_add),
            slippage_buffer: gross
                .expected_output
                .saturating_sub(gross.guaranteed_output),
        })
    }
}

impl AtomicityValidator for TwoPool {
    fn validate(&self, route: &Route) -> AtomicityVerdict {
        if route.legs.len() > 5 {
            return AtomicityVerdict::NotAtomic {
                reason: "more legs than a bundle holds",
            };
        }
        if route.legs.len() <= 2 {
            AtomicityVerdict::SingleTransaction
        } else if self.config.allow_bundle {
            AtomicityVerdict::RequiresBundle {
                transactions: route.legs.len(),
            }
        } else {
            AtomicityVerdict::NotAtomic {
                reason: "needs a bundle and bundles are disabled",
            }
        }
    }
}

impl NetProfitGate for TwoPool {
    fn evaluate(
        &self,
        route: &Route,
        gross: &GrossProfit,
        cost: &CostEstimate,
        atomicity: &AtomicityVerdict,
    ) -> GateDecision {
        if matches!(atomicity, AtomicityVerdict::RequiresBundle { .. }) && cost.tip.is_zero() {
            return GateDecision::Reject {
                reason: "a bundle needs a tip and none is costed",
            };
        }
        let Ok(charged) = i128::try_from(cost.charged()) else {
            return GateDecision::Reject {
                reason: "cost overflow",
            };
        };
        // Net on the expected output less the slippage buffer = guaranteed.
        let net = gross.gross - charged;
        if net < i128::from(self.config.min_net_profit) {
            return GateDecision::Reject {
                reason: "net profit below minimum",
            };
        }
        let _ = route;
        GateDecision::Proceed { net }
    }
}

/// The arbitrage executor.
pub struct Arbitrage {
    pipeline: ArbPipeline<TwoPool, TwoPool, TwoPool, TwoPool, TwoPool, TwoPool>,
    seen: Seen<(Pubkey, Slot)>,
    evaluations: Vec<Evaluation>,
}

impl Arbitrage {
    /// An arbitrage executor.
    #[must_use]
    pub fn new(config: ArbConfig) -> Self {
        let stage = TwoPool { config };
        Self {
            pipeline: ArbPipeline {
                detector: stage.clone(),
                router: stage.clone(),
                profit: stage.clone(),
                costs: stage.clone(),
                atomicity: stage.clone(),
                gate: stage,
            },
            seen: Seen::new(4_096),
            evaluations: Vec::new(),
        }
    }

    /// Evaluations from the latest event, for analytics.
    #[must_use]
    pub fn evaluations(&self) -> &[Evaluation] {
        &self.evaluations
    }

    fn config(&self) -> &ArbConfig {
        &self.pipeline.gate.config
    }
}

fn leg_intent(
    config: &ArbConfig,
    wallet: WalletId,
    route: &Route,
    index: usize,
    group: IntentId,
    slot: Slot,
) -> SwapIntent {
    let leg = route.legs[index];
    let (base_dec, quote_dec) = route.decimals;
    let (in_dec, out_dec) = match leg.side {
        Side::Buy => (quote_dec, base_dec),
        Side::Sell => (base_dec, quote_dec),
    };
    let count = u8::try_from(route.legs.len()).unwrap_or(u8::MAX);
    let position = u8::try_from(index).unwrap_or(u8::MAX);
    SwapIntent {
        intent_id: IntentId::derive(&config.id, group.as_bytes(), u16::from(position), 0),
        strategy: config.id.clone(),
        wallet,
        base_mint: route.base_mint,
        pool: leg.pool,
        side: leg.side,
        size: Amount::new(leg.quote.amount_in, in_dec),
        guard: Guard::MinOut(Amount::new(leg.quote.guard_limit, out_dec)),
        max_slippage_bps: config.slippage_bps,
        trigger_slot: slot,
        // The route's costs are carried on its first leg.
        fee_cap: Lamports::new(if index == 0 {
            config.base_fee_per_signature + config.priority_fee
        } else {
            0
        }),
        tip_cap: Lamports::new(if index == 0 { config.tip } else { 0 }),
        group: Some(LegOf {
            group,
            index: position,
            count,
        }),
    }
}

impl Strategy for Arbitrage {
    fn spec(&self) -> StrategySpec {
        let c = self.config();
        StrategySpec {
            id: c.id.clone(),
            kind: StrategyKind::Arbitrage,
            mode: c.mode,
            min_certainty: tool_types::Certainty::Processed,
            needs_account_updates: true,
            wallets: c.wallets.clone(),
        }
    }

    fn diagnostics(&self) -> Vec<(String, String)> {
        let mut out = vec![(
            "last_evaluations".to_owned(),
            self.evaluations.len().to_string(),
        )];
        for (i, e) in self.evaluations.iter().enumerate().take(5) {
            out.push((
                format!("evaluation.{i}"),
                format!(
                    "input {} gross {:?} charged {:?} decision {:?}",
                    e.route.input,
                    e.gross.map(|g| g.gross),
                    e.cost.as_ref().map(CostEstimate::charged),
                    e.decision
                ),
            ));
        }
        out
    }

    fn on_event(&mut self, event: &MarketEvent, view: &dyn MarketView) -> StrategyOutput {
        let mut out = StrategyOutput::default();
        self.evaluations.clear();
        if self.config().mode == Mode::Off {
            return out;
        }
        let MarketPayload::Swap { pool, .. } = &event.payload else {
            return out;
        };
        let Some(facts) = view.pool(pool) else {
            return out;
        };
        let mint = facts.base_mint;
        let now = view.slot();
        if !self.seen.insert((mint, now)) {
            return out;
        }
        let Some(wallet) = wallet_for(&mint, &self.config().wallets) else {
            return out;
        };
        self.evaluations = self.pipeline.evaluate(&mint, wallet, view);
        let best = self
            .evaluations
            .iter()
            .filter_map(|e| match e.decision {
                GateDecision::Proceed { net } => Some((net, e)),
                GateDecision::Reject { .. } => None,
            })
            .max_by_key(|(net, e)| (*net, e.route.input));
        if let Some((_, e)) = best {
            let mut trigger = Vec::with_capacity(74);
            trigger.extend_from_slice(event.key.signature.as_bytes());
            trigger.extend_from_slice(&event.key.index.to_le_bytes());
            trigger.extend_from_slice(&e.route.input.to_le_bytes());
            let group = IntentId::derive(&self.config().id, &trigger, u16::MAX, 0);
            for index in 0..e.route.legs.len() {
                out.intents.push(leg_intent(
                    self.config(),
                    wallet,
                    &e.route,
                    index,
                    group,
                    event.provenance.slot,
                ));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_view::{FakeView, pool_facts, swap};

    const WSOL: Pubkey = Pubkey::new([6; 32]);
    const MINT: Pubkey = Pubkey::new([1; 32]);

    fn config() -> ArbConfig {
        ArbConfig {
            id: StrategyId("arb".into()),
            mode: Mode::Paper,
            wallets: vec![WalletId(4)],
            quote_mints: vec![WSOL],
            probe: 10_000_000,
            min_divergence_bps: 100,
            sizes: vec![100_000_000, 1_000_000_000],
            min_net_profit: 1_000_000,
            slippage_bps: 0,
            base_fee_per_signature: 5_000,
            priority_fee: 10_000,
            tip: 0,
            allow_bundle: false,
        }
    }

    /// Two pools for MINT: `cheap` sells base at 1 000 000 lamports, `rich`
    /// buys it back at `rich_price`.
    fn market(rich_price: u64) -> (FakeView, Pubkey, Pubkey) {
        let cheap = pool_facts(MINT, WSOL);
        let mut rich = pool_facts(MINT, WSOL);
        rich.pool = Pubkey::new([99; 32]);
        let mut v = FakeView::new(100)
            .with_pool(cheap.clone())
            .with_pool(rich.clone());
        v.buy_price.insert(rich.pool, 2_000_000);
        v.sell_price.insert(cheap.pool, 1);
        v.sell_price.insert(rich.pool, rich_price);
        (v, cheap.pool, rich.pool)
    }

    #[test]
    fn a_profitable_spread_becomes_one_atomic_group_sized_on_guarantees() {
        let (v, cheap, rich) = market(1_100_000);
        let mut a = Arbitrage::new(config());
        let out = a.on_event(&swap(Pubkey::new([2; 32]), MINT, true, 1, 1, 100, 1), &v);
        assert_eq!(out.intents.len(), 2);
        let (buy, sell) = (&out.intents[0], &out.intents[1]);
        assert_eq!(
            (buy.pool, buy.side, sell.pool, sell.side),
            (cheap, Side::Buy, rich, Side::Sell)
        );
        // 1e9 lamports buy 1 000 base; selling them yields 1.1e9: net 1e8 − 15 000.
        assert_eq!(buy.size.raw(), 1_000_000_000);
        assert_eq!(sell.size.raw(), 1_000);
        let (g0, g1) = (buy.group.unwrap(), sell.group.unwrap());
        assert_eq!(
            (g0.group, g0.index, g1.index, g0.count),
            (g1.group, 0, 1, 2)
        );
        assert!(out.validate(&a.spec()).is_ok());
        let best = a
            .evaluations()
            .iter()
            .find_map(|e| match e.decision {
                GateDecision::Proceed { net } if e.route.input == 1_000_000_000 => Some(net),
                _ => None,
            })
            .unwrap();
        assert_eq!(best, 100_000_000 - 15_000);
    }

    #[test]
    fn costs_and_slippage_are_charged_before_the_gate() {
        // 0.1% spread: gross 1e6 on 1e9, minus 15 000 in fees, below 1e6 net.
        let (v, _, _) = market(1_001_000);
        let mut a = Arbitrage::new(config());
        let out = a.on_event(&swap(Pubkey::new([2; 32]), MINT, true, 1, 1, 100, 1), &v);
        assert!(out.intents.is_empty());
        assert!(a.evaluations().iter().all(|e| e.decision
            == GateDecision::Reject {
                reason: "net profit below minimum"
            }));

        // Slippage: a guard 5% under expected wipes out a 10% spread's margin
        // at the minimum only if charged; it is.
        let mut c = config();
        c.slippage_bps = 1_000;
        let (v, _, _) = market(1_100_000);
        let mut a = Arbitrage::new(c);
        assert!(
            a.on_event(&swap(Pubkey::new([2; 32]), MINT, true, 1, 1, 100, 1), &v)
                .intents
                .is_empty()
        );
    }

    #[test]
    fn unknown_rent_rejects_rather_than_guessing() {
        let (mut v, _, _) = market(1_100_000);
        v.rent = None;
        let mut a = Arbitrage::new(config());
        assert!(
            a.on_event(&swap(Pubkey::new([2; 32]), MINT, true, 1, 1, 100, 1), &v)
                .intents
                .is_empty()
        );
        assert!(a.evaluations().iter().all(|e| e.cost.is_none()
            && e.decision
                == GateDecision::Reject {
                    reason: "costs incomplete"
                }));
    }

    #[test]
    fn a_non_atomic_route_is_rejected_before_the_gate_is_consulted() {
        struct Panics;
        impl NetProfitGate for Panics {
            fn evaluate(
                &self,
                _: &Route,
                _: &GrossProfit,
                _: &CostEstimate,
                _: &AtomicityVerdict,
            ) -> GateDecision {
                panic!("the gate must not be reached for a non-atomic route");
            }
        }
        struct Never;
        impl AtomicityValidator for Never {
            fn validate(&self, _: &Route) -> AtomicityVerdict {
                AtomicityVerdict::NotAtomic {
                    reason: "legs span two blocks",
                }
            }
        }
        let stage = TwoPool { config: config() };
        let pipeline = ArbPipeline {
            detector: stage.clone(),
            router: stage.clone(),
            profit: stage.clone(),
            costs: stage,
            atomicity: Never,
            gate: Panics,
        };
        let (v, _, _) = market(1_100_000);
        let evaluations = pipeline.evaluate(&MINT, WalletId(4), &v);
        assert!(!evaluations.is_empty());
        assert!(evaluations.iter().all(|e| e.decision
            == GateDecision::Reject {
                reason: "legs span two blocks"
            }));
    }

    #[test]
    fn no_divergence_no_routes() {
        let (v, _, _) = market(1_000_000);
        let stage = TwoPool { config: config() };
        let mut probe = v;
        probe.buy_price.clear();
        assert!(stage.detect(&MINT, &probe).is_empty());
    }
}
