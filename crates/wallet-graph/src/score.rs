//! Deterministic wallet scores with plain-English components.
//!
//! A score is a pure function of a wallet's observed report and the weights:
//! the same inputs always give the same score, integer arithmetic throughout,
//! and every point belongs to a named component rendered as a sentence. No
//! component rewards what cannot be verified — a wallet with no closed round
//! trip has no realized record and is never a leader.

use tool_types::{Pubkey, Slot, WalletClass};

use crate::{WalletGraph, WalletReport};

/// How much each component may contribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScoreWeights {
    /// Points per closed round trip (evidence), up to `evidence_cap`.
    pub per_closed: i64,
    /// Cap on evidence points.
    pub evidence_cap: i64,
    /// Points per whole SOL of realized PnL, clamped to ±`pnl_cap`.
    pub per_sol: i64,
    /// Cap on realized-PnL points either way.
    pub pnl_cap: i64,
    /// Points per percentage point of return on closed cost, ±`roi_cap`.
    pub roi_cap: i64,
    /// Points per percentage point of win rate above (or below) 50%.
    pub win_rate_scale: i64,
    /// Traded within this many slots: fresh.
    pub fresh_slots: u64,
    /// Points for a fresh record; the same taken away from a stale one.
    pub recency: i64,
    /// Taken away for membership of an inferred cluster.
    pub cluster_penalty: i64,
    /// Taken away from arbitrageurs: same-slot round trips cannot be copied.
    pub arbitrageur_penalty: i64,
    /// Closed round trips at which the skill components (PnL, return, win
    /// rate) count in full; below it they count pro rata, so a lucky wallet
    /// with two trades cannot outrank a consistent one with twenty.
    pub confidence_closed: u32,
}

impl Default for ScoreWeights {
    fn default() -> Self {
        Self {
            per_closed: 2,
            evidence_cap: 100,
            per_sol: 20,
            pnl_cap: 200,
            roi_cap: 100,
            win_rate_scale: 2,
            fresh_slots: 216_000,
            recency: 20,
            cluster_penalty: 50,
            arbitrageur_penalty: 1_000,
            confidence_closed: 20,
        }
    }
}

/// One scored component.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Component {
    /// Component name.
    pub name: &'static str,
    /// Points contributed (negative for penalties).
    pub points: i64,
    /// The component in plain English.
    pub explanation: String,
}

/// A wallet's score.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalletScore {
    /// The wallet.
    pub wallet: Pubkey,
    /// Sum of the components.
    pub total: i64,
    /// Components, in fixed order.
    pub components: Vec<Component>,
}

impl WalletScore {
    /// Every component as a sentence, then the total.
    #[must_use]
    pub fn explain(&self) -> String {
        let mut lines: Vec<String> = self
            .components
            .iter()
            .map(|c| format!("{} ({:+})", c.explanation, c.points))
            .collect();
        lines.push(format!("Total score {}.", self.total));
        lines.join("\n")
    }
}

fn sol(lamports: i128) -> String {
    let sign = if lamports < 0 { "-" } else { "+" };
    let abs = lamports.unsigned_abs();
    format!(
        "{sign}{}.{:03} SOL",
        abs / 1_000_000_000,
        (abs % 1_000_000_000) / 1_000_000
    )
}

/// Score one wallet's report as of `now`.
#[must_use]
pub fn score(report: &WalletReport, now: Slot, weights: &ScoreWeights) -> WalletScore {
    let f = &report.facts;
    let mut components = Vec::with_capacity(7);

    let evidence = (i64::from(f.closed) * weights.per_closed).min(weights.evidence_cap);
    components.push(Component {
        name: "evidence",
        points: evidence,
        explanation: format!(
            "{} closed round trips observed out of {} trades",
            f.closed, f.trades
        ),
    });

    // Skill components count pro rata to the evidence behind them.
    let full = i64::from(weights.confidence_closed.max(1));
    let have = i64::from(f.closed).min(full);
    let weighted = |points: i64| points * have / full;
    let note = if have < full {
        format!(", weighted {have}/{full} for thin evidence")
    } else {
        String::new()
    };

    let realized = f.realized_pnl_lamports.unwrap_or(0);
    let pnl = weighted(
        i64::try_from(realized / 1_000_000_000)
            .unwrap_or(i64::MAX)
            .saturating_mul(weights.per_sol)
            .clamp(-weights.pnl_cap, weights.pnl_cap),
    );
    components.push(Component {
        name: "realized_pnl",
        points: pnl,
        explanation: match f.realized_pnl_lamports {
            Some(r) => format!("Realized {} on closed round trips{note}", sol(r)),
            None => "No realized record: nothing closed yet".into(),
        },
    });

    let roi_points = weighted(report.roi_bps.map_or(0, |bps| {
        (bps / 100).clamp(-weights.roi_cap, weights.roi_cap)
    }));
    components.push(Component {
        name: "return",
        points: roi_points,
        explanation: report.roi_bps.map_or_else(
            || "Return on cost unknown: nothing closed".into(),
            |bps| {
                format!(
                    "Return on closed cost {:+}.{:02}%{note}",
                    bps / 100,
                    (bps % 100).abs()
                )
            },
        ),
    });

    let win_points = weighted(report.win_rate_bps.map_or(0, |bps| {
        (i64::from(bps) - 5_000) / 100 * weights.win_rate_scale
    }));
    components.push(Component {
        name: "win_rate",
        points: win_points,
        explanation: report.win_rate_bps.map_or_else(
            || "Win rate unknown: nothing closed".into(),
            |bps| {
                format!(
                    "Won {} of {} round trips ({}%){note}",
                    f.wins,
                    f.closed,
                    bps / 100
                )
            },
        ),
    });

    let (recency, recency_text) = match f.last_trade_slot {
        Some(last) if now.0.saturating_sub(last.0) <= weights.fresh_slots => (
            weights.recency,
            format!("Traded {} slots ago: recent", now.0.saturating_sub(last.0)),
        ),
        Some(last) => (
            -weights.recency,
            format!(
                "Last traded {} slots ago: stale",
                now.0.saturating_sub(last.0)
            ),
        ),
        None => (0, "No trade observed".into()),
    };
    components.push(Component {
        name: "recency",
        points: recency,
        explanation: recency_text,
    });

    let (cluster, cluster_text) = report.cluster.map_or_else(
        || (0, "Not part of any inferred cluster".to_string()),
        |c| {
            (
                -weights.cluster_penalty,
                format!(
                    "Part of inferred cluster {} (funding or repeated co-trading): possibly one actor",
                    c.0
                ),
            )
        },
    );
    components.push(Component {
        name: "cluster",
        points: cluster,
        explanation: cluster_text,
    });

    let (behaviour, behaviour_text) = match f.class {
        WalletClass::Arbitrageur => (
            -weights.arbitrageur_penalty,
            "Behaves as an arbitrageur (same-slot round trips): not copyable".to_string(),
        ),
        class => (0, format!("Behaviour class: {class:?}")),
    };
    components.push(Component {
        name: "behaviour",
        points: behaviour,
        explanation: behaviour_text,
    });

    WalletScore {
        wallet: f.wallet,
        total: components.iter().map(|c| c.points).sum(),
        components,
    }
}

/// The best `n` wallets with at least `min_closed` closed round trips and a
/// positive score, best first; ties broken by address, so the list is
/// reproducible.
#[must_use]
pub fn leaders(
    graph: &WalletGraph,
    now: Slot,
    weights: &ScoreWeights,
    min_closed: u32,
    n: usize,
) -> Vec<WalletScore> {
    let mut scored: Vec<WalletScore> = graph
        .wallets()
        .filter_map(|w| graph.report(w))
        .filter(|r| r.facts.closed >= min_closed && r.facts.closed > 0)
        .map(|r| score(&r, now, weights))
        .filter(|s| s.total > 0)
        .collect();
    scored.sort_by(|a, b| b.total.cmp(&a.total).then(a.wallet.cmp(&b.wallet)));
    scored.truncate(n);
    scored
}

#[cfg(test)]
mod tests {
    use tool_types::{ProtocolId, Side};

    use super::*;
    use crate::{GraphConfig, TradeObservation};

    const SOL: u64 = 1_000_000_000;

    fn cfg() -> GraphConfig {
        GraphConfig {
            funding_link_lamports: 1_000 * SOL,
            co_trade_link: 1_000,
            snipe_window_slots: 0,
            scalp_hold_slots: 1,
            hold_slots: 1_000_000,
            min_closed_to_classify: 2,
        }
    }

    fn trade(
        wallet: u8,
        mint: u8,
        side: Side,
        base: u64,
        lamports: u64,
        slot: u64,
    ) -> TradeObservation {
        TradeObservation {
            wallet: Pubkey::new([wallet; 32]),
            mint: Pubkey::new([mint; 32]),
            pool: Pubkey::new([mint.wrapping_add(100); 32]),
            protocol: ProtocolId::PumpFun,
            side,
            base,
            lamports,
            slot: Slot(slot),
            market_cap: None,
            launched: None,
        }
    }

    /// Known-outcome wallets: a steady winner, a lucky one-hit wallet, a
    /// loser, a same-slot bot, and a wallet with nothing closed.
    fn known() -> Vec<TradeObservation> {
        let mut t = Vec::new();
        for i in 0..20u64 {
            let s = 1_000 + i * 100;
            // steady: 15 wins of 0.5 SOL, 5 losses of 0.2 SOL
            let out = if i % 4 == 3 {
                SOL - SOL / 5
            } else {
                SOL + SOL / 2
            };
            t.push(trade(1, 1, Side::Buy, 1_000, SOL, s));
            t.push(trade(1, 1, Side::Sell, 1_000, out, s + 50));
            // loser: 5 wins of 0.1 SOL, 15 losses of 0.3 SOL
            let out = if i % 4 == 0 {
                SOL + SOL / 10
            } else {
                SOL - SOL * 3 / 10
            };
            t.push(trade(3, 3, Side::Buy, 1_000, SOL, s));
            t.push(trade(3, 3, Side::Sell, 1_000, out, s + 50));
            // bot: buys and sells in the same slot, always a little up
            t.push(trade(4, 4, Side::Buy, 1_000, SOL, s));
            t.push(trade(4, 4, Side::Sell, 1_000, SOL + SOL / 10, s));
        }
        // lucky: one 10 SOL win, one 1 SOL loss
        t.push(trade(2, 2, Side::Buy, 1_000, SOL, 1_000));
        t.push(trade(2, 2, Side::Sell, 1_000, 11 * SOL, 1_100));
        t.push(trade(2, 5, Side::Buy, 1_000, 2 * SOL, 1_200));
        t.push(trade(2, 5, Side::Sell, 1_000, SOL, 1_300));
        // fresh: bought, never sold
        t.push(trade(6, 6, Side::Buy, 1_000, SOL, 1_000));
        t
    }

    fn graph(trades: &[TradeObservation]) -> WalletGraph {
        let mut g = WalletGraph::new(cfg());
        for t in trades {
            g.trade(t);
        }
        g
    }

    #[test]
    fn known_outcome_wallets_score_in_the_expected_order() {
        let g = graph(&known());
        let ranked = leaders(&g, Slot(4_000), &ScoreWeights::default(), 2, 10);
        let order: Vec<u8> = ranked.iter().map(|s| s.wallet.as_bytes()[0]).collect();
        assert_eq!(
            order,
            vec![1, 2],
            "steady before lucky; the loser scores below zero, the bot is not copyable, the fresh wallet has no record: {:#?}",
            ranked
        );
        let bot = score(
            &g.report(&Pubkey::new([4; 32])).unwrap(),
            Slot(4_000),
            &ScoreWeights::default(),
        );
        assert!(bot.total < 0);
        assert!(bot.explain().contains("arbitrageur"));
        let loser = score(
            &g.report(&Pubkey::new([3; 32])).unwrap(),
            Slot(4_000),
            &ScoreWeights::default(),
        );
        assert!(loser.total <= 0, "{}", loser.explain());
    }

    #[test]
    fn scores_are_reproducible_from_the_stored_observations() {
        let trades = known();
        let a = leaders(
            &graph(&trades),
            Slot(4_000),
            &ScoreWeights::default(),
            2,
            10,
        );
        let b = leaders(
            &graph(&trades),
            Slot(4_000),
            &ScoreWeights::default(),
            2,
            10,
        );
        assert_eq!(a, b, "same inputs, same scores, same order");
    }

    #[test]
    fn every_component_is_explained_in_plain_english() {
        let g = graph(&known());
        let s = score(
            &g.report(&Pubkey::new([1; 32])).unwrap(),
            Slot(4_000),
            &ScoreWeights::default(),
        );
        assert_eq!(s.components.len(), 7);
        let text = s.explain();
        for needle in [
            "20 closed round trips observed out of 40 trades",
            "Realized +6.500 SOL on closed round trips",
            "Return on closed cost +32.50%",
            "Won 15 of 20 round trips (75%)",
            "recent",
            "Not part of any inferred cluster",
            "Total score",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
        assert_eq!(s.total, s.components.iter().map(|c| c.points).sum::<i64>());
    }
}
