//! Momentum: an executor that trades producer signals. Signal production
//! (flow, launch intelligence) is separate; this strategy only decides
//! whether and how much to buy on a signal, and when to exit.

use std::collections::{BTreeMap, VecDeque};

use tool_types::{
    IntentId, Lamports, MarketEvent, Mode, Pubkey, Side, Slot, StrategyId, Tristate, WalletId,
};

use crate::common::{
    Cooldown, ExecutionCaps, ExitBook, ExitPolicy, ProportionalSizing, SLOTS_PER_DAY, SizingPolicy,
    Trigger, WindowBudget, swap_intent, wallet_for,
};
use crate::{MarketView, Signal, SignalKind, Strategy, StrategyKind, StrategyOutput, StrategySpec};

/// Momentum configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MomentumConfig {
    /// Strategy id.
    pub id: StrategyId,
    /// Mode.
    pub mode: Mode,
    /// Wallets.
    pub wallets: Vec<WalletId>,
    /// Signal kinds acted on.
    pub kinds: Vec<SignalKind>,
    /// Weakest signal acted on.
    pub min_strength_bps: u16,
    /// Quote mints traded.
    pub quote_mints: Vec<Pubkey>,
    /// Spend at full strength; scaled down proportionally.
    pub max_spend: u64,
    /// Daily spend.
    pub daily_spend: u64,
    /// Minimum pool liquidity.
    pub min_liquidity: u64,
    /// Largest Token-2022 transfer fee accepted.
    pub max_transfer_fee_bps: u16,
    /// Largest signal age acted on, slots.
    pub max_signal_age_slots: u64,
    /// Largest ingest lag tolerated.
    pub max_stream_lag_slots: u64,
    /// Slots between entries in one mint.
    pub cooldown_slots: u64,
    /// Guard slippage.
    pub slippage_bps: u16,
    /// Fee cap per trade.
    pub fee_cap: Lamports,
    /// Tip cap per trade.
    pub tip_cap: Lamports,
    /// Exit rules.
    pub exit: ExitPolicy,
}

/// Why a signal was not traded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MomentumSkip {
    /// Kind not traded or too weak.
    Weak,
    /// Too old.
    Stale(u64),
    /// Ingest lag too high or unknown.
    StreamLag(Option<u64>),
    /// No tradable, safe pool with an accepted quote mint and liquidity.
    NoPool,
    /// Already holding or entering this mint.
    Involved,
    /// Cooldown.
    Cooldown,
    /// Daily spend exhausted.
    DailySpend,
    /// No quote.
    NoQuote,
    /// No wallet.
    NoWallet,
}

/// The momentum trader.
pub struct MomentumTrader {
    config: MomentumConfig,
    cooldowns: BTreeMap<Pubkey, Cooldown>,
    budget: WindowBudget<()>,
    book: ExitBook,
    skips: VecDeque<(Pubkey, MomentumSkip)>,
}

impl MomentumTrader {
    /// A trader.
    #[must_use]
    pub fn new(config: MomentumConfig) -> Self {
        Self {
            budget: WindowBudget::new(SLOTS_PER_DAY, config.daily_spend),
            cooldowns: BTreeMap::new(),
            book: ExitBook::default(),
            skips: VecDeque::new(),
            config,
        }
    }

    /// Recent skips.
    pub fn skips(&self) -> impl Iterator<Item = &(Pubkey, MomentumSkip)> {
        self.skips.iter()
    }

    const fn caps(&self) -> ExecutionCaps {
        ExecutionCaps {
            fee_cap: self.config.fee_cap,
            tip_cap: self.config.tip_cap,
            slippage_bps: self.config.slippage_bps,
        }
    }

    fn enter(
        &mut self,
        signal: &Signal,
        view: &dyn MarketView,
    ) -> Result<tool_types::SwapIntent, MomentumSkip> {
        let c = &self.config;
        if !c.kinds.contains(&signal.kind) || signal.strength_bps < c.min_strength_bps {
            return Err(MomentumSkip::Weak);
        }
        let now = view.slot();
        let age = now.0.saturating_sub(signal.slot.0);
        if age > c.max_signal_age_slots {
            return Err(MomentumSkip::Stale(age));
        }
        match view.stream_lag_slots() {
            Some(l) if l <= c.max_stream_lag_slots => {}
            other => return Err(MomentumSkip::StreamLag(other)),
        }
        let mint = signal.subject;
        if self.book.involved(&mint) {
            return Err(MomentumSkip::Involved);
        }
        let pool = view
            .pools_for_mint(&mint)
            .into_iter()
            .filter(|p| {
                p.tradable
                    && p.sellable == Tristate::Yes
                    && c.quote_mints.contains(&p.quote_mint)
                    && p.quote_reserve >= c.min_liquidity
                    && p.transfer_fee_bps
                        .is_some_and(|b| b <= c.max_transfer_fee_bps)
            })
            .max_by_key(|p| (p.quote_reserve, p.pool))
            .ok_or(MomentumSkip::NoPool)?;
        let size = ProportionalSizing.size(signal.strength_bps, c.max_spend);
        if self.budget.remaining(&(), now) < size || size == 0 {
            return Err(MomentumSkip::DailySpend);
        }
        let wallet = wallet_for(&mint, &c.wallets).ok_or(MomentumSkip::NoWallet)?;
        let quote = view
            .quote(&pool.pool, Side::Buy, size, c.slippage_bps)
            .ok_or(MomentumSkip::NoQuote)?;
        let cooldown_slots = c.cooldown_slots;
        if !self
            .cooldowns
            .entry(mint)
            .or_insert_with(|| Cooldown::new(cooldown_slots))
            .allow(now)
        {
            return Err(MomentumSkip::Cooldown);
        }
        let mut key = Vec::with_capacity(41);
        key.extend_from_slice(mint.as_bytes());
        key.extend_from_slice(&signal.slot.0.to_le_bytes());
        key.push(u8::from(signal.kind == SignalKind::WhaleFlow));
        let intent = swap_intent(
            &self.config.id,
            wallet,
            mint,
            &quote,
            (pool.base_decimals, pool.quote_decimals),
            self.caps(),
            Trigger {
                key: &key,
                slot: signal.slot,
            },
        );
        self.budget.record((), now, quote.amount_in);
        Ok(intent)
    }
}

impl Strategy for MomentumTrader {
    fn spec(&self) -> StrategySpec {
        StrategySpec {
            id: self.config.id.clone(),
            kind: StrategyKind::Momentum,
            mode: self.config.mode,
            min_certainty: tool_types::Certainty::Processed,
            needs_account_updates: true,
            wallets: self.config.wallets.clone(),
        }
    }

    fn on_event(&mut self, _event: &MarketEvent, _view: &dyn MarketView) -> StrategyOutput {
        StrategyOutput::default()
    }

    fn on_signal(&mut self, signal: &Signal, view: &dyn MarketView) -> StrategyOutput {
        let mut out = StrategyOutput::default();
        if self.config.mode == Mode::Off {
            return out;
        }
        match self.enter(signal, view) {
            Ok(intent) => {
                self.book.opened(&intent);
                out.intents.push(intent);
            }
            Err(reason) => {
                if self.skips.len() == 256 {
                    self.skips.pop_front();
                }
                self.skips.push_back((signal.subject, reason));
            }
        }
        out
    }

    fn on_tick(&mut self, _slot: Slot, view: &dyn MarketView) -> StrategyOutput {
        let mut out = StrategyOutput::default();
        if self.config.mode == Mode::Off {
            return out;
        }
        let caps = self.caps();
        out.intents = self.book.exits(
            &self.config.id,
            &self.config.wallets,
            &self.config.exit,
            caps,
            view,
        );
        out
    }

    fn on_fill(&mut self, fill: &tool_types::Fill) {
        self.book.filled(&fill.intent_id);
    }

    fn diagnostics(&self) -> Vec<(String, String)> {
        crate::count_by_name(self.skips.iter().map(|(_, s)| s))
    }

    fn on_rejected(&mut self, intent_id: &IntentId, _reason: &str) {
        self.book.rejected(intent_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::ExitRule;
    use crate::test_view::{FakeView, pool_facts};

    const WSOL: Pubkey = Pubkey::new([6; 32]);
    const MINT: Pubkey = Pubkey::new([1; 32]);

    fn trader() -> MomentumTrader {
        MomentumTrader::new(MomentumConfig {
            id: StrategyId("momentum".into()),
            mode: Mode::Paper,
            wallets: vec![WalletId(3)],
            kinds: vec![SignalKind::Momentum],
            min_strength_bps: 6_000,
            quote_mints: vec![WSOL],
            max_spend: 200_000_000,
            daily_spend: 1_000_000_000,
            min_liquidity: 1,
            max_transfer_fee_bps: 0,
            max_signal_age_slots: 2,
            max_stream_lag_slots: 2,
            cooldown_slots: 100,
            slippage_bps: 300,
            fee_cap: Lamports::new(20_000),
            tip_cap: Lamports::ZERO,
            exit: ExitPolicy::new(vec![ExitRule::TimeStop { slots: 50 }]),
        })
    }

    fn signal(kind: SignalKind, strength: u16, slot: u64) -> Signal {
        Signal {
            kind,
            source: StrategyId("flow".into()),
            subject: MINT,
            slot: Slot(slot),
            strength_bps: strength,
        }
    }

    #[test]
    fn strong_fresh_signals_buy_sized_by_strength_once() {
        let v = FakeView::new(100).with_pool(pool_facts(MINT, WSOL));
        let mut t = trader();
        let out = t.on_signal(&signal(SignalKind::Momentum, 7_500, 100), &v);
        assert_eq!(out.intents[0].size.raw(), 150_000_000);
        assert!(out.validate(&t.spec()).is_ok());
        assert!(
            t.on_signal(&signal(SignalKind::Momentum, 9_000, 100), &v)
                .intents
                .is_empty()
        );
        assert_eq!(t.skips().last().unwrap().1, MomentumSkip::Involved);
    }

    #[test]
    fn weak_stale_or_unpoolable_signals_are_skipped() {
        let v = FakeView::new(100).with_pool(pool_facts(MINT, WSOL));
        let mut t = trader();
        t.on_signal(&signal(SignalKind::Momentum, 5_000, 100), &v);
        t.on_signal(&signal(SignalKind::WhaleFlow, 9_000, 100), &v);
        t.on_signal(&signal(SignalKind::Momentum, 9_000, 97), &v);
        t.on_signal(
            &signal(SignalKind::Momentum, 9_000, 100),
            &FakeView::new(100),
        );
        let reasons: Vec<_> = t.skips().map(|(_, r)| r.clone()).collect();
        assert_eq!(
            reasons,
            vec![
                MomentumSkip::Weak,
                MomentumSkip::Weak,
                MomentumSkip::Stale(3),
                MomentumSkip::NoPool
            ]
        );
    }
}
