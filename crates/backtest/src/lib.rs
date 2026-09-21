//! Backtest, paper and shadow evaluation.
//!
//! The engine replays recorded history through its own paper path (the same
//! decisions, risk checks, builder, fees, tips and journal as live) and hands
//! every intent's outcome to the [`Evaluator`] here, which keeps per-strategy
//! books with the **same ledger crate** the live engine settles with.
//!
//! # The honesty constraint
//!
//! A backtest cannot model queue position, competition, or whether our
//! transaction would have landed. It models *decisions* and *costs*. The
//! shadow check adds one measurable question per fill: would the trade still
//! have passed its own on-chain guard after a given latency, re-quoted
//! against the pool as it then was? Every report carries its fidelity and its
//! caveats with the numbers, and a strategy without enough evidence is
//! reported as insufficient — never as a go.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use tool_ledger::{MarkPrice, PositionBook};
use tool_types::{IntentId, Pubkey, Side, Slot, WalletId};

/// One paper-filled leg, with the costs its transaction would have paid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaperFill {
    /// Emitting strategy.
    pub strategy: String,
    /// The intent.
    pub intent: IntentId,
    /// Wallet.
    pub wallet: WalletId,
    /// Base mint.
    pub mint: Pubkey,
    /// Pool traded.
    pub pool: Pubkey,
    /// Direction.
    pub side: Side,
    /// Decision slot.
    pub slot: Slot,
    /// Base units received (buy, positive) or given (sell, negative).
    pub units: i128,
    /// Trade value in lamports: negative when paid, positive when received.
    pub lamports: i128,
    /// What was put in: lamports on a buy, base units on a sell.
    pub amount_in: u64,
    /// The on-chain minimum-out guard, when the intent carries one.
    pub min_out: Option<u64>,
    /// Transaction fee attributed to this leg.
    pub fee: u64,
    /// Tip attributed to this leg.
    pub tip: u64,
    /// Rent deposited for new token accounts, attributed to this leg.
    pub rent: u64,
}

/// What became of one intent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Paper-filled.
    Filled(PaperFill),
    /// Refused somewhere between risk and execution.
    Rejected {
        /// Emitting strategy.
        strategy: String,
        /// The intent.
        intent: IntentId,
        /// Slot.
        slot: Slot,
        /// Why, as reported by the stage that refused.
        reason: String,
    },
}

/// A fill due for its shadow re-quote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShadowQuery {
    /// Handle for [`Evaluator::resolve_shadow`].
    pub id: usize,
    /// Pool to re-quote.
    pub pool: Pubkey,
    /// Direction.
    pub side: Side,
    /// Same input as the fill.
    pub amount_in: u64,
    /// The guard the fill carried.
    pub min_out: u64,
}

/// A shadow check's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShadowResult {
    /// The re-quote still meets the guard.
    Achievable,
    /// The guard would have rejected the trade.
    Missed {
        /// What the re-quote gave.
        requoted_out: u64,
    },
    /// The re-quote could not be computed.
    Unknown(String),
}

/// A strategy's go/no-go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Net of every cost, positive, with enough achievable fills.
    Go,
    /// Does not proceed.
    NoGo(String),
    /// Not enough evidence to decide either way.
    Insufficient(String),
}

impl Verdict {
    fn text(&self) -> String {
        match self {
            Self::Go => "GO".into(),
            Self::NoGo(r) => format!("NO-GO: {r}"),
            Self::Insufficient(r) => format!("INSUFFICIENT: {r}"),
        }
    }
}

/// Thresholds a strategy must meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Criteria {
    /// Fewer fills than this is insufficient evidence.
    pub min_fills: u64,
    /// Minimum share of shadow-checked fills that must be achievable, in
    /// basis points.
    pub min_achievable_bps: u32,
}

impl Default for Criteria {
    fn default() -> Self {
        Self {
            min_fills: 20,
            min_achievable_bps: 8_000,
        }
    }
}

/// What a report is allowed to claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fidelity {
    /// Decisions only: what the strategy would have chosen.
    DecisionsOnly,
    /// Decisions plus fee, tip, rent and slippage costs.
    DecisionsAndCosts,
}

/// One strategy's results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StrategyReport {
    /// Strategy id.
    pub strategy: String,
    /// Intents that reached an outcome.
    pub decisions: u64,
    /// Paper fills (would-be fills).
    pub fills: u64,
    /// Rejections by rule.
    pub rejections: BTreeMap<String, u64>,
    /// Realized PnL, lamports, before costs.
    pub realized: i128,
    /// Transaction fees.
    pub fees: u128,
    /// Tips.
    pub tips: u128,
    /// Rent deposited for token accounts, net.
    pub rent: i128,
    /// `realized − fees − tips`.
    pub net_realized: i128,
    /// Positions still open at the end.
    pub open_positions: usize,
    /// Their liquidation value, when every one could be quoted.
    pub open_value: Option<i128>,
    /// Their remaining cost basis.
    pub open_cost: u128,
    /// `net_realized − rent + (open value − open cost)`: every cost counted,
    /// open positions at what selling them would have fetched. `None` when an
    /// open position could not be valued.
    pub net_conservative: Option<i128>,
    /// Fills whose shadow check ran.
    pub shadow_checked: u64,
    /// Of those, achievable.
    pub shadow_achievable: u64,
    /// Of those, missed.
    pub shadow_missed: u64,
    /// Fills whose re-quote failed or whose window ran past the recording.
    pub shadow_unknown: u64,
    /// The decision.
    pub verdict: Verdict,
}

/// A whole run's report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BacktestReport {
    /// First slot replayed.
    pub from_slot: Option<Slot>,
    /// Last slot replayed.
    pub to_slot: Option<Slot>,
    /// Events replayed.
    pub events: u64,
    /// Shadow latency, slots.
    pub latency_slots: u64,
    /// Per strategy, sorted by id.
    pub strategies: Vec<StrategyReport>,
    /// What the numbers may claim.
    pub fidelity: Fidelity,
    /// Stated limits, carried with the numbers.
    pub caveats: Vec<&'static str>,
}

/// The caveats every report carries.
pub const CAVEATS: [&str; 5] = [
    "landing, queue position and competition are not modelled",
    "fills are quotes against recorded pool state; our own price impact on later events is not replayed",
    "shadow checks re-quote the same input after the latency against recorded state only",
    "rent deposits are counted as costs; reclaiming them needs the token account closed",
    "open positions are valued at a sell quote of the whole position at the end of the recording",
];

impl BacktestReport {
    /// A plain-text report, the form the written go/no-go takes.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        let span = match (self.from_slot, self.to_slot) {
            (Some(a), Some(b)) => format!("slots {}..={}", a.0, b.0),
            _ => "no slots".into(),
        };
        let _ = writeln!(
            out,
            "Backtest: {span}, {} events, shadow latency {} slots, fidelity {:?}",
            self.events, self.latency_slots, self.fidelity
        );
        for s in &self.strategies {
            let _ = writeln!(out, "\n[{}] {}", s.strategy, s.verdict.text());
            let _ = writeln!(
                out,
                "  decisions {} | fills {} | rejections {:?}",
                s.decisions, s.fills, s.rejections
            );
            let _ = writeln!(
                out,
                "  realized {} | fees {} | tips {} | rent {} | net realized {}",
                s.realized, s.fees, s.tips, s.rent, s.net_realized
            );
            let open = s
                .open_value
                .map_or_else(|| "unvalued".into(), |v| v.to_string());
            let net = s
                .net_conservative
                .map_or_else(|| "unknown".into(), |v| v.to_string());
            let _ = writeln!(
                out,
                "  open {} (cost {}, value {open}) | net after all costs {net}",
                s.open_positions, s.open_cost
            );
            let _ = writeln!(
                out,
                "  shadow: {} checked, {} achievable, {} missed, {} unknown",
                s.shadow_checked, s.shadow_achievable, s.shadow_missed, s.shadow_unknown
            );
        }
        let _ = writeln!(out, "\nCaveats:");
        for c in &self.caveats {
            let _ = writeln!(out, "  - {c}");
        }
        out
    }
}

#[derive(Default)]
struct Acc {
    decisions: u64,
    fills: u64,
    rejections: BTreeMap<String, u64>,
    book: PositionBook,
    pools: BTreeMap<Pubkey, Pubkey>,
    shadow_achievable: u64,
    shadow_missed: u64,
    shadow_unknown: u64,
}

struct PendingShadow {
    strategy: String,
    due: Slot,
    query: ShadowQuery,
    done: bool,
}

/// An open position for end-of-run valuation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenPosition {
    /// Wallet.
    pub wallet: WalletId,
    /// Mint.
    pub mint: Pubkey,
    /// Pool it was bought in.
    pub pool: Pubkey,
    /// Units held.
    pub units: u128,
}

/// Accumulates outcomes into per-strategy books.
pub struct Evaluator {
    latency_slots: u64,
    per: BTreeMap<String, Acc>,
    shadow: Vec<PendingShadow>,
}

/// The rule a rejection reason names: its leading identifier
/// (`"PerTxCap { .. }"` → `"PerTxCap"`, `"wallet refused: busy"` → `"wallet"`).
#[must_use]
pub fn rule_of(reason: &str) -> String {
    let rule: String = reason
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if rule.is_empty() {
        "unspecified".into()
    } else {
        rule
    }
}

impl Evaluator {
    /// A new evaluator with a shadow latency.
    #[must_use]
    pub fn new(latency_slots: u64) -> Self {
        Self {
            latency_slots,
            per: BTreeMap::new(),
            shadow: Vec::new(),
        }
    }

    /// Record one outcome.
    pub fn record(&mut self, outcome: &Outcome) {
        match outcome {
            Outcome::Filled(f) => {
                let acc = self.per.entry(f.strategy.clone()).or_default();
                acc.decisions += 1;
                acc.fills += 1;
                acc.book.costs(f.fee, f.tip, 0, i128::from(f.rent));
                acc.book
                    .apply_trade(f.wallet, f.mint, f.side, f.units, f.lamports, f.slot);
                acc.pools.insert(f.mint, f.pool);
                match f.min_out {
                    Some(min_out) => {
                        let id = self.shadow.len();
                        self.shadow.push(PendingShadow {
                            strategy: f.strategy.clone(),
                            due: Slot(f.slot.0 + self.latency_slots),
                            query: ShadowQuery {
                                id,
                                pool: f.pool,
                                side: f.side,
                                amount_in: f.amount_in,
                                min_out,
                            },
                            done: false,
                        });
                    }
                    None => acc.shadow_unknown += 1,
                }
            }
            Outcome::Rejected {
                strategy, reason, ..
            } => {
                let acc = self.per.entry(strategy.clone()).or_default();
                acc.decisions += 1;
                *acc.rejections.entry(rule_of(reason)).or_default() += 1;
            }
        }
    }

    /// Shadow checks due at `slot`.
    #[must_use]
    pub fn due(&self, slot: Slot) -> Vec<ShadowQuery> {
        self.shadow
            .iter()
            .filter(|p| !p.done && p.due <= slot)
            .map(|p| p.query)
            .collect()
    }

    /// Record a shadow check's result.
    pub fn resolve_shadow(&mut self, id: usize, result: &ShadowResult) {
        let Some(p) = self.shadow.get_mut(id) else {
            return;
        };
        if p.done {
            return;
        }
        p.done = true;
        let acc = self.per.entry(p.strategy.clone()).or_default();
        match result {
            ShadowResult::Achievable => acc.shadow_achievable += 1,
            ShadowResult::Missed { .. } => acc.shadow_missed += 1,
            ShadowResult::Unknown(_) => acc.shadow_unknown += 1,
        }
    }

    /// Positions still open, per strategy, for valuation.
    #[must_use]
    pub fn open_positions(&self) -> Vec<(String, OpenPosition)> {
        let mut out = Vec::new();
        for (strategy, acc) in &self.per {
            for (wallet, mint) in acc.book.open() {
                let Some(pool) = acc.pools.get(mint) else {
                    continue;
                };
                out.push((
                    strategy.clone(),
                    OpenPosition {
                        wallet: *wallet,
                        mint: *mint,
                        pool: *pool,
                        units: acc.book.held(*wallet, mint),
                    },
                ));
            }
        }
        out
    }

    /// The report. `marks` values open positions per (strategy, mint): the
    /// lamports a sale of the whole position would fetch.
    #[must_use]
    pub fn report(
        mut self,
        span: (Option<Slot>, Option<Slot>),
        events: u64,
        marks: &BTreeMap<(String, Pubkey), MarkPrice>,
        criteria: Criteria,
    ) -> BacktestReport {
        // Checks whose window ran past the recording are unknown, not missed.
        for i in 0..self.shadow.len() {
            if !self.shadow[i].done {
                self.resolve_shadow(i, &ShadowResult::Unknown("window past recording".into()));
            }
        }
        let strategies = self
            .per
            .into_iter()
            .map(|(strategy, acc)| {
                let own: BTreeMap<Pubkey, MarkPrice> = marks
                    .iter()
                    .filter(|((s, _), _)| *s == strategy)
                    .map(|((_, m), p)| (*m, *p))
                    .collect();
                let r = acc.book.report(&own);
                let open_positions = r.positions.len() + r.unpriced.len();
                let open_cost = r.positions.iter().map(|p| p.cost).sum::<u128>()
                    + r.unpriced.iter().map(|p| p.cost).sum::<u128>();
                let open_value = r.unpriced.is_empty().then(|| {
                    r.positions
                        .iter()
                        .map(|p| i128::try_from(p.value).unwrap_or(i128::MAX))
                        .sum::<i128>()
                });
                let net_conservative = open_value.map(|v| {
                    r.net_realized - r.rent_deposited + v
                        - i128::try_from(open_cost).unwrap_or(i128::MAX)
                });
                let checked = acc.shadow_achievable + acc.shadow_missed;
                let verdict = verdict(
                    acc.fills,
                    checked,
                    acc.shadow_achievable,
                    net_conservative,
                    criteria,
                );
                StrategyReport {
                    strategy,
                    decisions: acc.decisions,
                    fills: acc.fills,
                    rejections: acc.rejections,
                    realized: r.realized,
                    fees: r.fees,
                    tips: r.tips,
                    rent: r.rent_deposited,
                    net_realized: r.net_realized,
                    open_positions,
                    open_value,
                    open_cost,
                    net_conservative,
                    shadow_checked: checked,
                    shadow_achievable: acc.shadow_achievable,
                    shadow_missed: acc.shadow_missed,
                    shadow_unknown: acc.shadow_unknown,
                    verdict,
                }
            })
            .collect();
        BacktestReport {
            from_slot: span.0,
            to_slot: span.1,
            events,
            latency_slots: self.latency_slots,
            strategies,
            fidelity: Fidelity::DecisionsAndCosts,
            caveats: CAVEATS.to_vec(),
        }
    }
}

fn verdict(
    fills: u64,
    checked: u64,
    achievable: u64,
    net: Option<i128>,
    criteria: Criteria,
) -> Verdict {
    if fills < criteria.min_fills {
        return Verdict::Insufficient(format!(
            "{fills} fills, fewer than the {} required",
            criteria.min_fills
        ));
    }
    let Some(net) = net else {
        return Verdict::Insufficient("an open position could not be valued".into());
    };
    if net <= 0 {
        return Verdict::NoGo(format!("net of all costs {net} lamports"));
    }
    if checked == 0 {
        return Verdict::Insufficient("no fill could be shadow-checked".into());
    }
    let bps = achievable * 10_000 / checked;
    if bps < u64::from(criteria.min_achievable_bps) {
        return Verdict::NoGo(format!(
            "only {bps} bps of fills achievable after latency (need {})",
            criteria.min_achievable_bps
        ));
    }
    Verdict::Go
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINT: Pubkey = Pubkey::new([5; 32]);
    const POOL: Pubkey = Pubkey::new([6; 32]);

    fn fill(strategy: &str, n: u8, side: Side, units: i128, lamports: i128) -> Outcome {
        Outcome::Filled(PaperFill {
            strategy: strategy.into(),
            intent: IntentId::from_bytes([n; 32]),
            wallet: WalletId(1),
            mint: MINT,
            pool: POOL,
            side,
            slot: Slot(u64::from(n)),
            units,
            lamports,
            amount_in: lamports.unsigned_abs().try_into().unwrap(),
            min_out: Some(units.unsigned_abs().try_into().unwrap()),
            fee: 5_000,
            tip: 1_000,
            rent: if side == Side::Buy { 2_039_280 } else { 0 },
        })
    }

    fn rejected(strategy: &str, reason: &str) -> Outcome {
        Outcome::Rejected {
            strategy: strategy.into(),
            intent: IntentId::from_bytes([9; 32]),
            slot: Slot(1),
            reason: reason.into(),
        }
    }

    #[test]
    fn costs_rejections_and_pnl_are_per_strategy_through_the_ledger() {
        let mut e = Evaluator::new(2);
        e.record(&fill("a", 1, Side::Buy, 1_000, -10_000_000));
        e.record(&fill("a", 2, Side::Sell, -1_000, 12_000_000));
        e.record(&rejected("a", "PerTxCap { requested: 5 }"));
        e.record(&rejected("a", "PerTxCap { requested: 6 }"));
        e.record(&rejected("b", "wallet refused: queue full"));
        let r = e.report(
            (Some(Slot(1)), Some(Slot(9))),
            10,
            &BTreeMap::new(),
            Criteria::default(),
        );
        let a = &r.strategies[0];
        assert_eq!(a.strategy, "a");
        assert_eq!((a.decisions, a.fills), (4, 2));
        assert_eq!(a.rejections.get("PerTxCap"), Some(&2));
        assert_eq!(a.realized, 2_000_000);
        assert_eq!((a.fees, a.tips), (10_000, 2_000));
        assert_eq!(a.net_realized, 2_000_000 - 12_000);
        assert_eq!(a.rent, 2_039_280);
        assert_eq!(
            a.net_conservative,
            Some(2_000_000 - 12_000 - 2_039_280),
            "rent counted: a winning trade that did not cover its account is a loss"
        );
        assert!(
            matches!(a.verdict, Verdict::Insufficient(_)),
            "2 fills < 20"
        );
        assert_eq!(r.strategies[1].rejections.get("wallet"), Some(&1));
        assert_eq!(r.fidelity, Fidelity::DecisionsAndCosts);
        assert_eq!(r.caveats.len(), CAVEATS.len());
        assert!(r.render().contains("[a] INSUFFICIENT"));
    }

    #[test]
    fn shadow_checks_come_due_after_the_latency_and_unfinished_ones_are_unknown() {
        let mut e = Evaluator::new(3);
        e.record(&fill("s", 10, Side::Buy, 100, -1_000));
        e.record(&fill("s", 20, Side::Buy, 100, -1_000));
        assert!(e.due(Slot(12)).is_empty());
        let due = e.due(Slot(13));
        assert_eq!(due.len(), 1);
        assert_eq!((due[0].pool, due[0].min_out), (POOL, 100));
        e.resolve_shadow(due[0].id, &ShadowResult::Missed { requoted_out: 90 });
        e.resolve_shadow(due[0].id, &ShadowResult::Achievable); // already resolved: ignored
        let r = e.report((None, None), 0, &BTreeMap::new(), Criteria::default());
        let s = &r.strategies[0];
        assert_eq!(
            (s.shadow_checked, s.shadow_missed, s.shadow_unknown),
            (1, 1, 1)
        );
        assert_eq!(s.open_positions, 1);
        assert_eq!(s.open_value, None, "unpriced, not zero");
        assert_eq!(s.net_conservative, None);
    }

    #[test]
    fn verdicts_need_evidence_profit_and_achievability() {
        let c = Criteria {
            min_fills: 2,
            min_achievable_bps: 8_000,
        };
        assert!(matches!(
            verdict(1, 1, 1, Some(10), c),
            Verdict::Insufficient(_)
        ));
        assert!(matches!(
            verdict(5, 5, 5, None, c),
            Verdict::Insufficient(_)
        ));
        assert!(matches!(verdict(5, 5, 5, Some(0), c), Verdict::NoGo(_)));
        assert!(matches!(
            verdict(5, 0, 0, Some(10), c),
            Verdict::Insufficient(_)
        ));
        assert!(matches!(verdict(5, 5, 3, Some(10), c), Verdict::NoGo(_)));
        assert_eq!(verdict(5, 5, 4, Some(10), c), Verdict::Go);
    }

    #[test]
    fn open_positions_are_valued_at_their_liquidation_quote() {
        let mut e = Evaluator::new(1);
        e.record(&fill("m", 1, Side::Buy, 1_000, -10_000_000));
        let open = e.open_positions();
        assert_eq!(open.len(), 1);
        assert_eq!((open[0].1.units, open[0].1.pool), (1_000, POOL));
        let marks = BTreeMap::from([(
            ("m".to_string(), MINT),
            MarkPrice {
                lamports: 9_000_000,
                per_units: 1_000,
                slot: Slot(5),
            },
        )]);
        let r = e.report((None, None), 0, &marks, Criteria::default());
        let m = &r.strategies[0];
        assert_eq!(m.open_value, Some(9_000_000));
        assert_eq!(
            m.net_conservative,
            Some(-5_000 - 1_000 - 2_039_280 - 1_000_000)
        );
    }

    #[test]
    fn rules_are_named_by_their_leading_identifier() {
        assert_eq!(rule_of("DailyLossStop { day: 3 }"), "DailyLossStop");
        assert_eq!(rule_of("build: too large"), "build");
        assert_eq!(rule_of("  "), "unspecified");
    }
}
