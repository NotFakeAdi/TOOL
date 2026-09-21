//! Copy trading: mirror configured leaders' swaps.
//!
//! ```text
//! leader swap → duplicate check → delay model → eligibility → cluster check
//!   → token safety → sizing → quote → price-movement check → intent
//! ```
//!
//! The delay is modelled, not ignored: a copy executes at least
//! `view.slot() − leader slot` slots after the leader, and the price-movement
//! check compares the price we would get *now* with the price the leader got.
//! Leaders that trade the same mint as another leader of the same inferred
//! cluster within a window are copied once, not once per wallet.

use std::collections::{BTreeMap, VecDeque};

use tool_types::{
    EventKey, IntentId, Lamports, MarketEvent, MarketPayload, Mode, ProtocolId, Pubkey, Side, Slot,
    StrategyId, Tristate, WalletId,
};

use crate::common::{
    ExecutionCaps, SLOTS_PER_DAY, Seen, Trigger, WindowBudget, swap_intent, wallet_for,
};
use crate::{MarketView, Signal, SignalKind, Strategy, StrategyKind, StrategyOutput, StrategySpec};

/// How a copy is sized. Amounts are quote base units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopySizing {
    /// Always this much.
    Fixed(u64),
    /// This share of what the leader spent.
    ProportionalBps(u16),
}

/// One leader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaderConfig {
    /// Leader wallet.
    pub leader: Pubkey,
    /// Sizing.
    pub sizing: CopySizing,
    /// Largest single copy.
    pub max_trade: u64,
    /// Most copied from this leader per day.
    pub daily_cap: u64,
    /// Whether leader sells are mirrored.
    pub mirror_sells: bool,
}

/// Copy trading configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyConfig {
    /// Strategy id.
    pub id: StrategyId,
    /// Mode.
    pub mode: Mode,
    /// Wallets.
    pub wallets: Vec<WalletId>,
    /// Leaders.
    pub leaders: Vec<LeaderConfig>,
    /// Leaders added from wallet-following signals use this template.
    pub followed_template: Option<LeaderConfig>,
    /// Protocols copied.
    pub protocols: Vec<ProtocolId>,
    /// Quote mints copied.
    pub quote_mints: Vec<Pubkey>,
    /// Oldest leader trade still copied, slots.
    pub max_delay_slots: u64,
    /// Largest adverse move from the leader's price, bps.
    pub max_price_move_bps: u32,
    /// Largest ingest lag tolerated.
    pub max_stream_lag_slots: u64,
    /// Minimum pool quote liquidity.
    pub min_liquidity: u64,
    /// Largest Token-2022 transfer fee accepted, bps.
    pub max_transfer_fee_bps: u16,
    /// Window within which same-cluster leaders count as one.
    pub cluster_window_slots: u64,
    /// Guard slippage.
    pub slippage_bps: u16,
    /// Fee cap per trade.
    pub fee_cap: Lamports,
    /// Tip cap per trade.
    pub tip_cap: Lamports,
}

/// Why a leader trade was not copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopySkip {
    /// Already processed this leader transaction.
    Duplicate,
    /// Too late.
    Delay(u64),
    /// Ingest lag too high or unknown.
    StreamLag(Option<u64>),
    /// Protocol not copied.
    Protocol,
    /// Pool unresolved.
    Unresolved,
    /// Quote mint not copied.
    QuoteMint,
    /// Not tradable or not sellable.
    Unsafe(Tristate),
    /// Transfer fee too high or unknown.
    TransferFee(Option<u16>),
    /// Liquidity below minimum.
    Liquidity(u64),
    /// Another leader of the same cluster was just copied on this mint.
    SameCluster(u64),
    /// Leader's daily cap reached.
    DailyCap,
    /// Size came out zero.
    ZeroSize,
    /// No quote.
    NoQuote,
    /// Price moved beyond tolerance since the leader traded.
    PriceMoved(u64),
    /// Leader sold something we do not hold.
    NotHeld,
    /// Sell mirroring disabled.
    SellsNotMirrored,
    /// No wallet.
    NoWallet,
}

/// What has been observed of a leader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeaderStats {
    /// Trades observed.
    pub observed: u32,
    /// Buys observed.
    pub buys: u32,
    /// Sells observed.
    pub sells: u32,
    /// Copies emitted.
    pub copied: u32,
    /// Trades skipped.
    pub skipped: u32,
    /// Sum of copy delays, slots (for the mean).
    pub delay_sum: u64,
    /// Largest copy delay, slots.
    pub delay_max: u64,
    /// Quote spent by the leader on observed buys.
    pub quote_bought: u128,
}

const LOG: usize = 256;

/// The copy trader.
pub struct CopyTrader {
    config: CopyConfig,
    leaders: BTreeMap<Pubkey, LeaderConfig>,
    seen: Seen<EventKey>,
    budget: WindowBudget<Pubkey>,
    stats: BTreeMap<Pubkey, LeaderStats>,
    /// Base units the leader was observed to hold per pool, to size mirrored
    /// sells as a fraction.
    leader_holdings: BTreeMap<(Pubkey, Pubkey), u128>,
    /// (cluster, mint) → slot last copied.
    cluster_copies: BTreeMap<(u64, Pubkey), Slot>,
    open: BTreeMap<IntentId, Pubkey>,
    skips: VecDeque<(Pubkey, CopySkip)>,
}

impl CopyTrader {
    /// A copy trader from configuration.
    #[must_use]
    pub fn new(config: CopyConfig) -> Self {
        Self {
            leaders: config
                .leaders
                .iter()
                .map(|l| (l.leader, l.clone()))
                .collect(),
            seen: Seen::new(65_536),
            budget: WindowBudget::new(SLOTS_PER_DAY, u64::MAX),
            stats: BTreeMap::new(),
            leader_holdings: BTreeMap::new(),
            cluster_copies: BTreeMap::new(),
            open: BTreeMap::new(),
            skips: VecDeque::new(),
            config,
        }
    }

    /// Stats per leader.
    #[must_use]
    pub const fn stats(&self) -> &BTreeMap<Pubkey, LeaderStats> {
        &self.stats
    }

    /// Recent skips.
    pub fn skips(&self) -> impl Iterator<Item = &(Pubkey, CopySkip)> {
        self.skips.iter()
    }

    fn skip(&mut self, leader: Pubkey, reason: CopySkip) {
        self.stats.entry(leader).or_default().skipped += 1;
        if self.skips.len() == LOG {
            self.skips.pop_front();
        }
        self.skips.push_back((leader, reason));
    }

    const fn caps(&self) -> ExecutionCaps {
        ExecutionCaps {
            fee_cap: self.config.fee_cap,
            tip_cap: self.config.tip_cap,
            slippage_bps: self.config.slippage_bps,
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one linear pipeline; splitting it would scatter the order of checks"
    )]
    fn copy(
        &mut self,
        event: &MarketEvent,
        view: &dyn MarketView,
    ) -> Result<Option<tool_types::SwapIntent>, CopySkip> {
        let MarketPayload::Swap {
            protocol,
            pool,
            trader,
            base_in,
            quote_in,
            base_is_input,
        } = &event.payload
        else {
            return Ok(None);
        };
        let Some(leader) = self.leaders.get(trader).cloned() else {
            return Ok(None);
        };
        let side = if *base_is_input {
            Side::Sell
        } else {
            Side::Buy
        };
        {
            let stats = self.stats.entry(*trader).or_default();
            stats.observed += 1;
            match side {
                Side::Buy => {
                    stats.buys += 1;
                    stats.quote_bought += u128::from(quote_in.raw());
                }
                Side::Sell => stats.sells += 1,
            }
        }
        if !self.seen.insert(event.key) {
            return Err(CopySkip::Duplicate);
        }
        // Observation first, whether or not this trade is copied: the
        // leader's holding is what sizes a later mirrored sell.
        let holding_key = (*trader, *pool);
        let held_by_leader = self.leader_holdings.get(&holding_key).copied();
        match side {
            Side::Buy => {}
            Side::Sell => {
                if let Some(h) = held_by_leader {
                    self.leader_holdings
                        .insert(holding_key, h.saturating_sub(u128::from(base_in.raw())));
                }
            }
        }
        let now = view.slot();
        let delay = now.0.saturating_sub(event.provenance.slot.0);
        if delay > self.config.max_delay_slots {
            return Err(CopySkip::Delay(delay));
        }
        match view.stream_lag_slots() {
            Some(lag) if lag <= self.config.max_stream_lag_slots => {}
            other => return Err(CopySkip::StreamLag(other)),
        }
        if !self.config.protocols.contains(protocol) {
            return Err(CopySkip::Protocol);
        }
        let facts = view.pool(pool).ok_or(CopySkip::Unresolved)?;
        if !self.config.quote_mints.contains(&facts.quote_mint) {
            return Err(CopySkip::QuoteMint);
        }
        let mint = facts.base_mint;
        let wallet = wallet_for(&mint, &self.config.wallets).ok_or(CopySkip::NoWallet)?;
        let mut key = Vec::with_capacity(66);
        key.extend_from_slice(event.key.signature.as_bytes());
        key.extend_from_slice(&event.key.index.to_le_bytes());

        if side == Side::Sell {
            let sold = u128::from(base_in.raw());
            if !leader.mirror_sells {
                return Err(CopySkip::SellsNotMirrored);
            }
            let position = view.position(wallet, &mint).ok_or(CopySkip::NotHeld)?;
            // Sell the fraction the leader sold of what we saw it buy; all of
            // ours when its holding was not observed (bought before we
            // started watching).
            let units = match held_by_leader {
                Some(h) if h > 0 => position.units * sold.min(h) / h,
                _ => position.units,
            };
            let units = u64::try_from(units).map_err(|_| CopySkip::ZeroSize)?;
            if units == 0 {
                return Err(CopySkip::ZeroSize);
            }
            let quote = view
                .quote(pool, Side::Sell, units, self.config.slippage_bps)
                .ok_or(CopySkip::NoQuote)?;
            let intent = swap_intent(
                &self.config.id,
                wallet,
                mint,
                &quote,
                (facts.base_decimals, facts.quote_decimals),
                self.caps(),
                Trigger {
                    key: &key,
                    slot: event.provenance.slot,
                },
            );
            self.note_copy(*trader, delay);
            return Ok(Some(intent));
        }

        *self.leader_holdings.entry(holding_key).or_default() += u128::from(base_in.raw());
        if !facts.tradable || facts.sellable != Tristate::Yes {
            return Err(CopySkip::Unsafe(facts.sellable));
        }
        match facts.transfer_fee_bps {
            Some(b) if b <= self.config.max_transfer_fee_bps => {}
            other => return Err(CopySkip::TransferFee(other)),
        }
        if facts.quote_reserve < self.config.min_liquidity {
            return Err(CopySkip::Liquidity(facts.quote_reserve));
        }
        let cluster = view.wallet_cluster(trader);
        if let Some(c) = cluster
            && let Some(last) = self.cluster_copies.get(&(c, mint))
            && now.0.saturating_sub(last.0) <= self.config.cluster_window_slots
        {
            return Err(CopySkip::SameCluster(c));
        }
        let wanted = match leader.sizing {
            CopySizing::Fixed(x) => x,
            CopySizing::ProportionalBps(bps) => {
                u64::try_from(u128::from(quote_in.raw()) * u128::from(bps) / 10_000)
                    .unwrap_or(u64::MAX)
            }
        };
        let remaining = leader
            .daily_cap
            .saturating_sub(self.budget.spent(trader, now));
        if remaining == 0 {
            return Err(CopySkip::DailyCap);
        }
        let size = wanted.min(leader.max_trade).min(remaining);
        if size == 0 {
            return Err(CopySkip::ZeroSize);
        }
        let quote = view
            .quote(pool, Side::Buy, size, self.config.slippage_bps)
            .ok_or(CopySkip::NoQuote)?;
        // Price moved: ours = in/out, leader's = quote_in/base_in.
        // ours/leader − 1 = (in · base_in) / (out · quote_in) − 1.
        let num = u128::from(quote.amount_in) * u128::from(base_in.raw());
        let den = u128::from(quote.amount_out) * u128::from(quote_in.raw());
        if den == 0 {
            return Err(CopySkip::NoQuote);
        }
        let ratio_bps = num * 10_000 / den;
        let moved = u64::try_from(ratio_bps.saturating_sub(10_000)).unwrap_or(u64::MAX);
        if moved > u64::from(self.config.max_price_move_bps) {
            return Err(CopySkip::PriceMoved(moved));
        }
        let intent = swap_intent(
            &self.config.id,
            wallet,
            mint,
            &quote,
            (facts.base_decimals, facts.quote_decimals),
            self.caps(),
            Trigger {
                key: &key,
                slot: event.provenance.slot,
            },
        );
        self.budget.record(*trader, now, quote.amount_in);
        if let Some(c) = cluster {
            self.cluster_copies.insert((c, mint), now);
        }
        self.note_copy(*trader, delay);
        Ok(Some(intent))
    }

    fn note_copy(&mut self, leader: Pubkey, delay: u64) {
        let stats = self.stats.entry(leader).or_default();
        stats.copied += 1;
        stats.delay_sum += delay;
        stats.delay_max = stats.delay_max.max(delay);
    }
}

impl Strategy for CopyTrader {
    fn spec(&self) -> StrategySpec {
        StrategySpec {
            id: self.config.id.clone(),
            kind: StrategyKind::CopyTrade,
            mode: self.config.mode,
            min_certainty: tool_types::Certainty::Processed,
            needs_account_updates: true,
            wallets: self.config.wallets.clone(),
        }
    }

    fn on_event(&mut self, event: &MarketEvent, view: &dyn MarketView) -> StrategyOutput {
        let mut out = StrategyOutput::default();
        if self.config.mode == Mode::Off {
            return out;
        }
        let trader = match &event.payload {
            MarketPayload::Swap { trader, .. } => *trader,
            _ => return out,
        };
        match self.copy(event, view) {
            Ok(Some(intent)) => {
                self.open.insert(intent.intent_id, trader);
                out.intents.push(intent);
            }
            Ok(None) => {}
            Err(reason) => self.skip(trader, reason),
        }
        out
    }

    fn on_signal(&mut self, signal: &Signal, _view: &dyn MarketView) -> StrategyOutput {
        if signal.kind == SignalKind::LeaderTrade
            && let Some(template) = &self.config.followed_template
            && !self.leaders.contains_key(&signal.subject)
        {
            let mut leader = template.clone();
            leader.leader = signal.subject;
            self.leaders.insert(signal.subject, leader);
        }
        StrategyOutput::default()
    }

    fn on_rejected(&mut self, intent_id: &IntentId, _reason: &str) {
        self.open.remove(intent_id);
    }

    fn on_fill(&mut self, fill: &tool_types::Fill) {
        self.open.remove(&fill.intent_id);
    }

    fn diagnostics(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .stats
            .iter()
            .map(|(leader, s)| {
                let b = leader.as_bytes();
                (
                    format!("leader.{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3]),
                    format!(
                        "observed {} buys {} sells {} copied {} skipped {} max_delay_slots {} mean_delay_x100 {}",
                        s.observed,
                        s.buys,
                        s.sells,
                        s.copied,
                        s.skipped,
                        s.delay_max,
                        if s.copied == 0 { 0 } else { s.delay_sum * 100 / u64::from(s.copied) }
                    ),
                )
            })
            .collect();
        out.push(("leaders".to_owned(), self.leaders.len().to_string()));
        for (leader, l) in &self.leaders {
            let b = leader.as_bytes();
            out.push((
                format!(
                    "leader.{:02x}{:02x}{:02x}{:02x}.config",
                    b[0], b[1], b[2], b[3]
                ),
                format!(
                    "{leader:?} {} max_trade {} daily_cap {} mirror_sells {}",
                    match l.sizing {
                        CopySizing::Fixed(n) => format!("fixed {n}"),
                        CopySizing::ProportionalBps(bps) => format!("proportional {bps} bps"),
                    },
                    l.max_trade,
                    l.daily_cap,
                    if l.mirror_sells { "yes" } else { "no" }
                ),
            ));
        }
        out.extend(crate::count_by_name(self.skips.iter().map(|(_, s)| s)));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_view::{FakeView, pool_facts, swap};

    const WSOL: Pubkey = Pubkey::new([6; 32]);
    const LEADER: Pubkey = Pubkey::new([50; 32]);
    const MINT: Pubkey = Pubkey::new([1; 32]);

    fn config() -> CopyConfig {
        CopyConfig {
            id: StrategyId("copy".into()),
            mode: Mode::Paper,
            wallets: vec![WalletId(2)],
            leaders: vec![LeaderConfig {
                leader: LEADER,
                sizing: CopySizing::ProportionalBps(5_000),
                max_trade: 400_000_000,
                daily_cap: 500_000_000,
                mirror_sells: true,
            }],
            followed_template: None,
            protocols: vec![ProtocolId::PumpFun],
            quote_mints: vec![WSOL],
            max_delay_slots: 3,
            max_price_move_bps: 500,
            max_stream_lag_slots: 2,
            min_liquidity: 1,
            max_transfer_fee_bps: 0,
            cluster_window_slots: 50,
            slippage_bps: 300,
            fee_cap: Lamports::new(50_000),
            tip_cap: Lamports::ZERO,
        }
    }

    fn view(slot: u64) -> FakeView {
        FakeView::new(slot).with_pool(pool_facts(MINT, WSOL))
    }

    #[test]
    fn diagnostics_show_each_leaders_sizing_caps_and_mirroring() {
        let c = CopyTrader::new(config());
        let d: std::collections::BTreeMap<String, String> = c.diagnostics().into_iter().collect();
        let config = &d["leader.32323232.config"];
        for part in [
            "proportional 5000 bps",
            "max_trade 400000000",
            "daily_cap 500000000",
            "mirror_sells yes",
        ] {
            assert!(config.contains(part), "{config}");
        }
        assert_eq!(d["leaders"], "1");
    }

    #[test]
    fn a_leader_buy_is_copied_proportionally_once() {
        let mut c = CopyTrader::new(config());
        // Leader: 600 units for 600M lamports (1M per unit), our quote price.
        let e = swap(LEADER, MINT, true, 600, 600_000_000, 100, 1);
        let out = c.on_event(&e, &view(101));
        assert_eq!(out.intents.len(), 1);
        assert_eq!(out.intents[0].size.raw(), 300_000_000);
        assert!(out.validate(&c.spec()).is_ok());
        assert!(c.on_event(&e, &view(101)).intents.is_empty());
        assert_eq!(c.skips().last().unwrap().1, CopySkip::Duplicate);
        let s = c.stats()[&LEADER];
        assert_eq!((s.observed, s.copied, s.delay_max), (2, 1, 1));
    }

    #[test]
    fn non_leaders_late_trades_and_moved_prices_are_not_copied() {
        let mut c = CopyTrader::new(config());
        assert!(
            c.on_event(
                &swap(Pubkey::new([9; 32]), MINT, true, 1, 1_000_000, 100, 1),
                &view(100)
            )
            .intents
            .is_empty()
        );
        assert!(c.skips().next().is_none(), "non-leaders are not skips");
        c.on_event(
            &swap(LEADER, MINT, true, 600, 600_000_000, 100, 2),
            &view(104),
        );
        assert_eq!(c.skips().last().unwrap().1, CopySkip::Delay(4));
        // Leader paid 0.9M per unit; we would pay 1M: 11.1% worse.
        c.on_event(
            &swap(LEADER, MINT, true, 1_000, 900_000_000, 100, 3),
            &view(100),
        );
        assert_eq!(c.skips().last().unwrap().1, CopySkip::PriceMoved(1_111));
    }

    #[test]
    fn daily_cap_limits_copies_per_leader() {
        let mut c = CopyTrader::new(config());
        let v = view(100);
        let sizes: Vec<u64> = (0..3)
            .flat_map(|i| {
                c.on_event(&swap(LEADER, MINT, true, 800, 800_000_000, 100, 10 + i), &v)
                    .intents
            })
            .map(|i| i.size.raw())
            .collect();
        assert_eq!(sizes, vec![400_000_000, 100_000_000]);
        assert_eq!(c.skips().last().unwrap().1, CopySkip::DailyCap);
    }

    #[test]
    fn sells_mirror_the_fraction_the_leader_sold() {
        let mut c = CopyTrader::new(config());
        let mut v = view(100);
        c.on_event(&swap(LEADER, MINT, true, 1_000, 1_000_000_000, 100, 1), &v);
        v.positions.insert(
            (WalletId(2), MINT),
            tool_types::PositionFacts {
                units: 400,
                cost_lamports: 400_000_000,
                opened_slot: Slot(101),
            },
        );
        let out = c.on_event(
            &swap(LEADER, MINT, false, 250, 250, 105, 2),
            &view(105).with_pool(pool_facts(MINT, WSOL)),
        );
        assert!(out.intents.is_empty(), "the other view holds nothing");
        assert_eq!(c.skips().last().unwrap().1, CopySkip::NotHeld);
        v.slot = Slot(106);
        let out = c.on_event(&swap(LEADER, MINT, false, 250, 250, 106, 3), &v);
        // Leader held 750 after the first sell and sold 250 more: a third.
        assert_eq!(out.intents[0].side, Side::Sell);
        assert_eq!(out.intents[0].size.raw(), 133);
    }

    #[test]
    fn one_cluster_is_copied_once_per_window() {
        let mut cfg = config();
        let other = Pubkey::new([51; 32]);
        let mut second = cfg.leaders[0].clone();
        second.leader = other;
        cfg.leaders.push(second);
        let mut c = CopyTrader::new(cfg);
        let mut v = view(100);
        v.clusters.insert(LEADER, 7);
        v.clusters.insert(other, 7);
        assert_eq!(
            c.on_event(&swap(LEADER, MINT, true, 100, 100_000_000, 100, 1), &v)
                .intents
                .len(),
            1
        );
        assert!(
            c.on_event(&swap(other, MINT, true, 100, 100_000_000, 100, 2), &v)
                .intents
                .is_empty()
        );
        assert_eq!(c.skips().last().unwrap().1, CopySkip::SameCluster(7));
    }

    #[test]
    fn followed_wallets_become_leaders_from_signals() {
        let mut cfg = config();
        cfg.followed_template = Some(cfg.leaders[0].clone());
        cfg.leaders.clear();
        let mut c = CopyTrader::new(cfg);
        let w = Pubkey::new([77; 32]);
        let v = view(100);
        assert!(
            c.on_event(&swap(w, MINT, true, 100, 100_000_000, 100, 1), &v)
                .intents
                .is_empty()
        );
        c.on_signal(
            &Signal {
                kind: SignalKind::LeaderTrade,
                source: StrategyId("follow".into()),
                subject: w,
                slot: Slot(100),
                strength_bps: 8_000,
            },
            &v,
        );
        assert_eq!(
            c.on_event(&swap(w, MINT, true, 100, 100_000_000, 100, 2), &v)
                .intents
                .len(),
            1
        );
    }
}
