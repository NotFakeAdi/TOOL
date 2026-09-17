//! Flow and whale detection: a producer. Measures per-mint swap flow over a
//! slot window and emits signals; it never trades.
//!
//! Measured per window: buy and sell quote volume, trade counts, distinct
//! buyers, first-to-last execution price change, pool liquidity change and
//! observed-holder change (unknown stays unknown), and trades above the
//! whale threshold. Only SOL-quoted pools are measured, so every volume is
//! lamports.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use tool_types::{MarketEvent, MarketPayload, Mode, Pubkey, Slot, StrategyId};

use crate::common::Cooldown;
use crate::{MarketView, Signal, SignalKind, Strategy, StrategyKind, StrategyOutput, StrategySpec};

/// Flow configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowConfig {
    /// Strategy id.
    pub id: StrategyId,
    /// Mode.
    pub mode: Mode,
    /// Quote mints measured.
    pub quote_mints: Vec<Pubkey>,
    /// Window length, slots.
    pub window_slots: u64,
    /// A single trade at least this large (quote units) is a whale trade.
    pub whale_threshold: u64,
    /// Momentum needs at least this much buy volume in the window.
    pub min_buy_volume: u64,
    /// Momentum needs buys to exceed sells by this share of total, bps.
    pub min_imbalance_bps: u16,
    /// Momentum needs the price to have risen at least this much, bps.
    pub min_price_change_bps: u32,
    /// Momentum needs at least this many distinct buyers.
    pub min_buyers: u32,
    /// Slots between momentum signals for one mint.
    pub cooldown_slots: u64,
}

#[derive(Clone, Copy, Debug)]
struct Trade {
    slot: Slot,
    buy: bool,
    quote: u64,
    base: u64,
    trader: Pubkey,
}

/// Window measurements for one mint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlowMetrics {
    /// Mint.
    pub mint: Pubkey,
    /// Trades in window.
    pub trades: u32,
    /// Buy volume, quote units.
    pub buy_volume: u128,
    /// Sell volume, quote units.
    pub sell_volume: u128,
    /// Distinct buyers.
    pub buyers: u32,
    /// Distinct sellers.
    pub sellers: u32,
    /// (buy − sell) / (buy + sell), bps; negative when selling dominates.
    pub imbalance_bps: i32,
    /// Last execution price relative to first, bps change; `None` with
    /// fewer than two priced trades.
    pub price_change_bps: Option<i64>,
    /// Pool quote reserve change since the window's first observation.
    pub liquidity_change: Option<i128>,
    /// Observed holder change since the window's first observation.
    pub holder_change: Option<i64>,
    /// Whale trades in window.
    pub whale_trades: u32,
    /// Largest trade, quote units.
    pub largest_trade: u64,
}

#[derive(Clone, Debug, Default)]
struct MintWindow {
    trades: VecDeque<Trade>,
    first_liquidity: Option<(Slot, u64)>,
    first_holders: Option<(Slot, u32)>,
    pool: Pubkey,
    cooldown: Option<Cooldown>,
}

/// The flow tracker.
pub struct FlowTracker {
    config: FlowConfig,
    windows: BTreeMap<Pubkey, MintWindow>,
}

fn price_change_bps(first: &Trade, last: &Trade) -> Option<i64> {
    // price = quote/base; last/first − 1 = (q_l · b_f)/(q_f · b_l) − 1.
    let num = u128::from(last.quote) * u128::from(first.base);
    let den = u128::from(first.quote) * u128::from(last.base);
    if den == 0 {
        return None;
    }
    let ratio = i128::try_from(num * 10_000 / den).ok()?;
    i64::try_from(ratio - 10_000).ok()
}

impl FlowTracker {
    /// A tracker.
    #[must_use]
    pub const fn new(config: FlowConfig) -> Self {
        Self {
            config,
            windows: BTreeMap::new(),
        }
    }

    /// Current measurements for a mint.
    #[must_use]
    pub fn metrics(&self, mint: &Pubkey, view: &dyn MarketView) -> Option<FlowMetrics> {
        let w = self.windows.get(mint)?;
        let (mut buy, mut sell) = (0u128, 0u128);
        let (mut buyers, mut sellers) = (BTreeSet::new(), BTreeSet::new());
        let mut whales = 0;
        let mut largest = 0;
        for t in &w.trades {
            if t.buy {
                buy += u128::from(t.quote);
                buyers.insert(t.trader);
            } else {
                sell += u128::from(t.quote);
                sellers.insert(t.trader);
            }
            if t.quote >= self.config.whale_threshold {
                whales += 1;
            }
            largest = largest.max(t.quote);
        }
        let total = buy + sell;
        let imbalance_bps = if total == 0 {
            0
        } else {
            i32::try_from(
                (i128::try_from(buy).ok()? - i128::try_from(sell).ok()?) * 10_000
                    / i128::try_from(total).ok()?,
            )
            .ok()?
        };
        let priced: Vec<&Trade> = w
            .trades
            .iter()
            .filter(|t| t.base > 0 && t.quote > 0)
            .collect();
        let price_change_bps = match (priced.first(), priced.last()) {
            (Some(f), Some(l)) if priced.len() >= 2 => price_change_bps(f, l),
            _ => None,
        };
        let liquidity_change = match (w.first_liquidity, view.pool(&w.pool)) {
            (Some((_, first)), Some(now)) => {
                Some(i128::from(now.quote_reserve) - i128::from(first))
            }
            _ => None,
        };
        let holder_change = match (w.first_holders, view.token(mint).observed_holders) {
            (Some((_, first)), Some(now)) => Some(i64::from(now) - i64::from(first)),
            _ => None,
        };
        Some(FlowMetrics {
            mint: *mint,
            trades: u32::try_from(w.trades.len()).unwrap_or(u32::MAX),
            buy_volume: buy,
            sell_volume: sell,
            buyers: u32::try_from(buyers.len()).unwrap_or(u32::MAX),
            sellers: u32::try_from(sellers.len()).unwrap_or(u32::MAX),
            imbalance_bps,
            price_change_bps,
            liquidity_change,
            holder_change,
            whale_trades: whales,
            largest_trade: largest,
        })
    }

    fn evict(&mut self, now: Slot) {
        let window = self.config.window_slots;
        self.windows.retain(|_, w| {
            while w
                .trades
                .front()
                .is_some_and(|t| t.slot.0.saturating_add(window) <= now.0)
            {
                w.trades.pop_front();
            }
            !w.trades.is_empty()
        });
    }
}

impl Strategy for FlowTracker {
    fn spec(&self) -> StrategySpec {
        StrategySpec {
            id: self.config.id.clone(),
            kind: StrategyKind::WhaleFlow,
            mode: self.config.mode,
            min_certainty: tool_types::Certainty::Processed,
            needs_account_updates: false,
            wallets: Vec::new(),
        }
    }

    fn on_event(&mut self, event: &MarketEvent, view: &dyn MarketView) -> StrategyOutput {
        let mut out = StrategyOutput::default();
        if self.config.mode == Mode::Off {
            return out;
        }
        let MarketPayload::Swap {
            pool,
            trader,
            base_in,
            quote_in,
            base_is_input,
            ..
        } = &event.payload
        else {
            return out;
        };
        let Some(facts) = view.pool(pool) else {
            return out;
        };
        if !self.config.quote_mints.contains(&facts.quote_mint) {
            return out;
        }
        let slot = event.provenance.slot;
        let trade = Trade {
            slot,
            buy: !*base_is_input,
            quote: quote_in.raw(),
            base: base_in.raw(),
            trader: *trader,
        };
        let holders = view.token(&facts.base_mint).observed_holders;
        let w = self.windows.entry(facts.base_mint).or_default();
        w.pool = *pool;
        if w.trades.is_empty() {
            w.first_liquidity = Some((slot, facts.quote_reserve));
            w.first_holders = holders.map(|h| (slot, h));
        }
        w.trades.push_back(trade);
        if trade.quote >= self.config.whale_threshold {
            out.signals.push(Signal {
                kind: SignalKind::WhaleFlow,
                source: self.config.id.clone(),
                subject: facts.base_mint,
                slot,
                strength_bps: u16::try_from(
                    (u128::from(trade.quote) * 1_000
                        / u128::from(self.config.whale_threshold.max(1)))
                    .min(10_000),
                )
                .unwrap_or(10_000),
            });
        }
        self.evict(view.slot().max(slot));
        let Some(m) = self.metrics(&facts.base_mint, view) else {
            return out;
        };
        let c = &self.config;
        let momentum = m.buy_volume >= u128::from(c.min_buy_volume)
            && m.imbalance_bps >= i32::from(c.min_imbalance_bps)
            && m.buyers >= c.min_buyers
            && m.price_change_bps
                .is_some_and(|p| p >= i64::from(c.min_price_change_bps));
        if momentum {
            let cooldown_slots = c.cooldown_slots;
            let strength = u16::try_from(m.imbalance_bps.clamp(0, 10_000)).unwrap_or(0);
            let id = c.id.clone();
            if let Some(w) = self.windows.get_mut(&facts.base_mint)
                && w.cooldown
                    .get_or_insert_with(|| Cooldown::new(cooldown_slots))
                    .allow(slot)
            {
                out.signals.push(Signal {
                    kind: SignalKind::Momentum,
                    source: id,
                    subject: facts.base_mint,
                    slot,
                    strength_bps: strength,
                });
            }
        }
        out
    }

    fn diagnostics(&self) -> Vec<(String, String)> {
        vec![("mints_in_window".to_owned(), self.windows.len().to_string())]
    }

    fn on_tick(&mut self, slot: Slot, _view: &dyn MarketView) -> StrategyOutput {
        self.evict(slot);
        StrategyOutput::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_view::{FakeView, pool_facts, swap};

    const WSOL: Pubkey = Pubkey::new([6; 32]);
    const MINT: Pubkey = Pubkey::new([1; 32]);

    fn tracker() -> FlowTracker {
        FlowTracker::new(FlowConfig {
            id: StrategyId("flow".into()),
            mode: Mode::Paper,
            quote_mints: vec![WSOL],
            window_slots: 10,
            whale_threshold: 5_000_000_000,
            min_buy_volume: 1_000_000_000,
            min_imbalance_bps: 5_000,
            min_price_change_bps: 1_000,
            min_buyers: 2,
            cooldown_slots: 5,
        })
    }

    #[test]
    fn rising_one_sided_flow_from_several_buyers_is_momentum_once_per_cooldown() {
        let mut f = tracker();
        let v = FakeView::new(100).with_pool(pool_facts(MINT, WSOL));
        let a = Pubkey::new([10; 32]);
        let b = Pubkey::new([11; 32]);
        assert!(
            f.on_event(&swap(a, MINT, true, 1_000, 600_000_000, 100, 1), &v)
                .signals
                .is_empty()
        );
        let out = f.on_event(&swap(b, MINT, true, 1_000, 700_000_000, 101, 2), &v);
        assert_eq!(out.signals.len(), 1);
        assert_eq!(out.signals[0].kind, SignalKind::Momentum);
        assert_eq!(out.signals[0].strength_bps, 10_000);
        assert!(
            out.validate(&f.spec()).is_ok(),
            "producers emit signals only"
        );
        let m = f.metrics(&MINT, &v).unwrap();
        assert_eq!(
            (m.buyers, m.price_change_bps, m.holder_change),
            (2, Some(1_666), None)
        );
        assert!(
            f.on_event(&swap(b, MINT, true, 1_000, 800_000_000, 102, 3), &v)
                .signals
                .is_empty()
        );
    }

    #[test]
    fn whale_trades_signal_and_windows_expire() {
        let mut f = tracker();
        let v = FakeView::new(100).with_pool(pool_facts(MINT, WSOL));
        let out = f.on_event(
            &swap(Pubkey::new([9; 32]), MINT, false, 1, 6_000_000_000, 100, 1),
            &v,
        );
        assert_eq!(out.signals[0].kind, SignalKind::WhaleFlow);
        assert_eq!(out.signals[0].strength_bps, 1_200);
        f.on_tick(Slot(110), &v);
        assert!(f.metrics(&MINT, &v).is_none());
    }

    #[test]
    fn unresolved_pools_are_not_measured() {
        let mut f = tracker();
        let v = FakeView::new(100);
        f.on_event(
            &swap(Pubkey::new([9; 32]), MINT, true, 1, 6_000_000_000, 100, 1),
            &v,
        );
        assert!(f.metrics(&MINT, &v).is_none());
    }
}
