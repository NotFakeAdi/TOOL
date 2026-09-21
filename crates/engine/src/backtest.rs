//! Backtest and shadow evaluation: recorded sessions replayed through the
//! engine's own paper path.
//!
//! Nothing here re-implements a strategy, a risk check or a cost: the engine
//! makes every decision exactly as it would live (paper mode stops before the
//! blockhash and the signer), and the evaluator in `tool-backtest` books each
//! outcome per strategy with the ledger crate. The shadow check re-quotes
//! every fill's input against the recorded pool state `latency_slots` later
//! and asks whether the fill's own on-chain guard would still have passed.

use std::collections::BTreeMap;

use tool_backtest::{BacktestReport, Criteria, Evaluator, ShadowResult};
use tool_ingest::IngestEvent;
use tool_journal::Syncer;
use tool_ledger::MarkPrice;
use tool_types::{Pubkey, Side, Slot};

use crate::engine::Engine;
use crate::run;

/// How a replay is evaluated.
#[derive(Clone, Copy, Debug)]
pub struct ReplayConfig {
    /// Slots between a decision and its shadow re-quote: the time to land.
    pub latency_slots: u64,
    /// Go/no-go thresholds.
    pub criteria: Criteria,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            latency_slots: 2,
            criteria: Criteria::default(),
        }
    }
}

/// Replay `events` through `engine` — assembled with its strategies in paper
/// mode and no cluster — and evaluate every outcome.
pub fn replay<S: Syncer>(
    engine: &mut Engine<S>,
    events: impl IntoIterator<Item = IngestEvent>,
    config: ReplayConfig,
) -> BacktestReport {
    let mut eval = Evaluator::new(config.latency_slots);
    let (mut first, mut last, mut count) = (None, None, 0u64);
    for event in events {
        count += 1;
        let Some(slot) = run::apply(engine, event) else {
            continue;
        };
        engine.tick(slot, None);
        for outcome in engine.drain_outcomes() {
            eval.record(&outcome);
        }
        shadow(engine, &mut eval, slot);
        first.get_or_insert(slot);
        last = Some(slot);
    }
    for outcome in engine.drain_outcomes() {
        eval.record(&outcome);
    }
    // Open positions at what selling all of each would fetch at the end.
    let mut marks = BTreeMap::new();
    for (strategy, open) in eval.open_positions() {
        let Ok(units) = u64::try_from(open.units) else {
            continue;
        };
        if let Ok(out) = requote(engine, &open.pool, Side::Sell, units) {
            marks.insert(
                (strategy, open.mint),
                MarkPrice {
                    lamports: u128::from(out),
                    per_units: open.units,
                    slot: last.unwrap_or(Slot(0)),
                },
            );
        }
    }
    eval.report((first, last), count, &marks, config.criteria)
}

fn requote<S: Syncer>(
    engine: &Engine<S>,
    pool: &Pubkey,
    side: Side,
    amount_in: u64,
) -> Result<u64, String> {
    let (snapshot, _) = engine.state.resolve(pool).map_err(|e| format!("{e:?}"))?;
    let (_, facts) =
        tool_market::quote_facts(&snapshot, side, amount_in, 0).map_err(|e| format!("{e:?}"))?;
    Ok(facts.amount_out)
}

fn shadow<S: Syncer>(engine: &Engine<S>, eval: &mut Evaluator, slot: Slot) {
    for q in eval.due(slot) {
        let result = match requote(engine, &q.pool, q.side, q.amount_in) {
            Ok(out) if out >= q.min_out => ShadowResult::Achievable,
            Ok(out) => ShadowResult::Missed { requoted_out: out },
            Err(e) => ShadowResult::Unknown(e),
        };
        eval.resolve_shadow(q.id, &result);
    }
}
