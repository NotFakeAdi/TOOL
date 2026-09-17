//! Launch intelligence: a producer. Watches each new pool for its first
//! slots and emits a `LaunchDetected` signal for launches whose early flow
//! meets the configured bar. It never trades.
//!
//! The judgement is facts, not an opaque score: distinct early buyers, buy
//! and sell volume, and whether the creator sold. The signal strength is the
//! buy share of early volume, so consumers can see what it means.

use std::collections::{BTreeMap, BTreeSet};

use tool_types::{MarketEvent, MarketPayload, Mode, Pubkey, Slot, StrategyId};

use crate::{MarketView, Signal, SignalKind, Strategy, StrategyKind, StrategyOutput, StrategySpec};

/// Launch intelligence configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchConfig {
    /// Strategy id.
    pub id: StrategyId,
    /// Mode.
    pub mode: Mode,
    /// Slots observed after creation before judging.
    pub observe_slots: u64,
    /// Distinct buyers needed.
    pub min_buyers: u32,
    /// Buy volume needed, quote units.
    pub min_buy_volume: u64,
    /// Refuse launches whose creator sold during observation.
    pub reject_creator_sells: bool,
    /// Launches tracked at once; the oldest is judged early beyond this.
    pub max_tracked: usize,
}

/// What was observed of one launch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchObservation {
    /// Pool.
    pub pool: Pubkey,
    /// Creator, when the protocol names one.
    pub creator: Option<Pubkey>,
    /// Creation slot.
    pub created: Slot,
    /// Distinct buyers.
    pub buyers: BTreeSet<Pubkey>,
    /// Buy volume.
    pub buy_volume: u128,
    /// Sell volume.
    pub sell_volume: u128,
    /// Creator sold.
    pub creator_sold: bool,
}

/// The launch tracker.
pub struct LaunchIntel {
    config: LaunchConfig,
    tracked: BTreeMap<Pubkey, LaunchObservation>,
    pool_to_mint: BTreeMap<Pubkey, Pubkey>,
    judged: Vec<(Pubkey, bool)>,
}

impl LaunchIntel {
    /// A tracker.
    #[must_use]
    pub const fn new(config: LaunchConfig) -> Self {
        Self {
            config,
            tracked: BTreeMap::new(),
            pool_to_mint: BTreeMap::new(),
            judged: Vec::new(),
        }
    }

    /// Observation for a mint still being tracked.
    #[must_use]
    pub fn observation(&self, mint: &Pubkey) -> Option<&LaunchObservation> {
        self.tracked.get(mint)
    }

    /// Mints judged so far and whether each passed, in order.
    #[must_use]
    pub fn judged(&self) -> &[(Pubkey, bool)] {
        &self.judged
    }

    fn judge(&mut self, mint: Pubkey, out: &mut StrategyOutput) {
        let Some(o) = self.tracked.remove(&mint) else {
            return;
        };
        self.pool_to_mint.remove(&o.pool);
        let c = &self.config;
        let passed = u32::try_from(o.buyers.len()).unwrap_or(u32::MAX) >= c.min_buyers
            && o.buy_volume >= u128::from(c.min_buy_volume)
            && !(c.reject_creator_sells && o.creator_sold);
        self.judged.push((mint, passed));
        if passed {
            let total = (o.buy_volume + o.sell_volume).max(1);
            out.signals.push(Signal {
                kind: SignalKind::LaunchDetected,
                source: c.id.clone(),
                subject: mint,
                slot: Slot(o.created.0 + c.observe_slots),
                strength_bps: u16::try_from(o.buy_volume * 10_000 / total).unwrap_or(10_000),
            });
        }
    }
}

impl Strategy for LaunchIntel {
    fn spec(&self) -> StrategySpec {
        StrategySpec {
            id: self.config.id.clone(),
            kind: StrategyKind::LaunchIntelligence,
            mode: self.config.mode,
            min_certainty: tool_types::Certainty::Processed,
            needs_account_updates: false,
            wallets: Vec::new(),
        }
    }

    fn on_event(&mut self, event: &MarketEvent, _view: &dyn MarketView) -> StrategyOutput {
        let mut out = StrategyOutput::default();
        if self.config.mode == Mode::Off {
            return out;
        }
        match &event.payload {
            MarketPayload::PoolCreated {
                pool,
                base_mint,
                creator,
                ..
            } => {
                if self.tracked.contains_key(base_mint) {
                    return out;
                }
                if self.tracked.len() >= self.config.max_tracked
                    && let Some(oldest) = self
                        .tracked
                        .iter()
                        .min_by_key(|(_, o)| o.created)
                        .map(|(m, _)| *m)
                {
                    self.judge(oldest, &mut out);
                }
                self.pool_to_mint.insert(*pool, *base_mint);
                self.tracked.insert(
                    *base_mint,
                    LaunchObservation {
                        pool: *pool,
                        creator: *creator,
                        created: event.provenance.slot,
                        ..LaunchObservation::default()
                    },
                );
            }
            MarketPayload::Swap {
                pool,
                trader,
                quote_in,
                base_is_input,
                ..
            } => {
                let Some(mint) = self.pool_to_mint.get(pool).copied() else {
                    return out;
                };
                let horizon = self.config.observe_slots;
                let Some(o) = self.tracked.get_mut(&mint) else {
                    return out;
                };
                if event.provenance.slot.0 > o.created.0 + horizon {
                    return out;
                }
                if *base_is_input {
                    o.sell_volume += u128::from(quote_in.raw());
                    if o.creator == Some(*trader) {
                        o.creator_sold = true;
                    }
                } else {
                    o.buy_volume += u128::from(quote_in.raw());
                    o.buyers.insert(*trader);
                }
            }
            _ => {}
        }
        out
    }

    fn diagnostics(&self) -> Vec<(String, String)> {
        let passed = self.judged.iter().filter(|(_, p)| *p).count();
        vec![
            ("tracking".to_owned(), self.tracked.len().to_string()),
            ("judged".to_owned(), self.judged.len().to_string()),
            ("passed".to_owned(), passed.to_string()),
        ]
    }

    fn on_tick(&mut self, slot: Slot, _view: &dyn MarketView) -> StrategyOutput {
        let mut out = StrategyOutput::default();
        if self.config.mode == Mode::Off {
            return out;
        }
        let due: Vec<Pubkey> = self
            .tracked
            .iter()
            .filter(|(_, o)| slot.0 > o.created.0 + self.config.observe_slots)
            .map(|(m, _)| *m)
            .collect();
        for mint in due {
            self.judge(mint, &mut out);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_view::{FakeView, launch, swap};

    const MINT: Pubkey = Pubkey::new([1; 32]);
    const CREATOR: Pubkey = Pubkey::new([40; 32]);

    fn intel() -> LaunchIntel {
        LaunchIntel::new(LaunchConfig {
            id: StrategyId("launch".into()),
            mode: Mode::Paper,
            observe_slots: 5,
            min_buyers: 2,
            min_buy_volume: 1_000,
            reject_creator_sells: true,
            max_tracked: 100,
        })
    }

    #[test]
    fn a_launch_with_broad_early_buying_is_signalled_after_observation() {
        let v = FakeView::new(100);
        let mut l = intel();
        l.on_event(&launch(MINT, Some(CREATOR), 100, 1), &v);
        l.on_event(&swap(Pubkey::new([2; 32]), MINT, true, 1, 700, 101, 2), &v);
        l.on_event(&swap(Pubkey::new([3; 32]), MINT, true, 1, 700, 102, 3), &v);
        l.on_event(&swap(Pubkey::new([2; 32]), MINT, false, 1, 600, 103, 4), &v);
        assert!(
            l.on_tick(Slot(105), &v).signals.is_empty(),
            "still observing"
        );
        let out = l.on_tick(Slot(106), &v);
        assert_eq!(out.signals.len(), 1);
        assert_eq!(out.signals[0].strength_bps, 7_000);
        assert_eq!(l.judged(), &[(MINT, true)]);
    }

    #[test]
    fn a_creator_sell_or_thin_buying_fails_the_launch() {
        let v = FakeView::new(100);
        let mut l = intel();
        l.on_event(&launch(MINT, Some(CREATOR), 100, 1), &v);
        l.on_event(&swap(Pubkey::new([2; 32]), MINT, true, 1, 700, 101, 2), &v);
        l.on_event(&swap(Pubkey::new([3; 32]), MINT, true, 1, 700, 101, 3), &v);
        l.on_event(&swap(CREATOR, MINT, false, 1, 10, 102, 4), &v);
        assert!(l.on_tick(Slot(200), &v).signals.is_empty());
        let m2 = Pubkey::new([5; 32]);
        l.on_event(&launch(m2, None, 300, 5), &v);
        l.on_event(&swap(Pubkey::new([2; 32]), m2, true, 1, 5_000, 301, 6), &v);
        assert!(l.on_tick(Slot(400), &v).signals.is_empty());
        assert_eq!(l.judged(), &[(MINT, false), (m2, false)]);
    }
}
