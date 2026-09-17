//! Launch sniper: buys new pools that pass every configured filter, and
//! exits them by rule.
//!
//! Every filter fails closed: a fact the engine cannot supply (holders,
//! stream lag, transfer fee, market cap) is a skip with a named reason, never
//! a pass. Skips are kept in a bounded log so the operator can see why a
//! launch was not bought.

use std::collections::{BTreeMap, VecDeque};

use tool_types::{
    EventKey, IntentId, Lamports, MarketEvent, MarketPayload, Mode, ProtocolId, Pubkey, Side, Slot,
    StrategyId, Tristate, WalletId,
};

use crate::common::{
    Cooldown, ExecutionCaps, ExitBook, ExitPolicy, SLOTS_PER_DAY, Seen, Trigger, WindowBudget,
    swap_intent, wallet_for,
};
use crate::{MarketView, Strategy, StrategyKind, StrategyOutput, StrategySpec};

/// Sniper configuration. Amounts are quote base units (lamports for
/// SOL-quoted pools, the only kind the sniper accepts by default).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SniperConfig {
    /// Strategy id.
    pub id: StrategyId,
    /// Mode; OFF unless configured.
    pub mode: Mode,
    /// Wallets it may use.
    pub wallets: Vec<WalletId>,
    /// Protocols whose launches it considers.
    pub protocols: Vec<ProtocolId>,
    /// Quote mints accepted (their base units are what spend limits count).
    pub quote_mints: Vec<Pubkey>,
    /// Spend per snipe.
    pub spend: u64,
    /// Most spent per day across snipes.
    pub daily_spend: u64,
    /// Minimum quote liquidity in the pool.
    pub min_liquidity: u64,
    /// Maximum quote liquidity (skip pools already too far along).
    pub max_liquidity: Option<u64>,
    /// Market cap bounds in quote units.
    pub min_market_cap: Option<u128>,
    /// See `min_market_cap`.
    pub max_market_cap: Option<u128>,
    /// Minimum observed holders; `None` disables the filter.
    pub min_holders: Option<u32>,
    /// Creators never bought.
    pub creator_denylist: Vec<Pubkey>,
    /// When set, only these creators are bought.
    pub creator_allowlist: Option<Vec<Pubkey>>,
    /// Skip creators with more prior launches than this (serial launchers).
    pub max_creator_prior_launches: Option<u32>,
    /// Refuse mints that can still be inflated.
    pub require_no_mint_authority: bool,
    /// Refuse mints whose accounts can be frozen.
    pub require_no_freeze_authority: bool,
    /// Largest Token-2022 transfer fee accepted, bps.
    pub max_transfer_fee_bps: u16,
    /// Slippage tolerance for the guard.
    pub slippage_bps: u16,
    /// Fee cap per trade.
    pub fee_cap: Lamports,
    /// Tip cap per trade.
    pub tip_cap: Lamports,
    /// Slots between snipes.
    pub cooldown_slots: u64,
    /// Oldest launch event still acted on.
    pub max_event_age_slots: u64,
    /// Largest ingest lag tolerated.
    pub max_stream_lag_slots: u64,
    /// How long to wait for a launch's pool facts to resolve.
    pub max_pending_slots: u64,
    /// Exit rules for held positions.
    pub exit: ExitPolicy,
}

/// Why a launch was not bought.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Skip {
    /// Protocol not enabled.
    Protocol,
    /// Quote mint not accepted.
    QuoteMint,
    /// Launch already handled.
    Duplicate,
    /// Event older than allowed.
    Stale {
        /// Age in slots.
        age: u64,
    },
    /// Ingest lagging, or lag not measured.
    StreamLag(Option<u64>),
    /// Pool facts did not resolve in time.
    Unresolved,
    /// Pool not tradable.
    NotTradable,
    /// Token cannot be shown sellable.
    NotSellable(Tristate),
    /// Mint authority present.
    MintAuthority,
    /// Freeze authority present.
    FreezeAuthority,
    /// Transfer fee too high or unknown.
    TransferFee(Option<u16>),
    /// Liquidity outside bounds.
    Liquidity(u64),
    /// Market cap outside bounds or unknown.
    MarketCap(Option<u128>),
    /// Holders below minimum or unknown.
    Holders(Option<u32>),
    /// Creator refused (deny list, allow list, unknown when listed).
    Creator,
    /// Creator launched too often before, or history unknown.
    SerialCreator(Option<u32>),
    /// Cooldown active.
    Cooldown,
    /// Daily spend exhausted.
    DailySpend,
    /// No quote.
    NoQuote,
    /// No wallet assigned.
    NoWallet,
}

#[derive(Clone, Debug)]
struct Pending {
    pool: Pubkey,
    creator: Option<Pubkey>,
    slot: Slot,
    key: EventKey,
}

const LOG: usize = 256;

/// The sniper.
pub struct Sniper {
    config: SniperConfig,
    seen_events: Seen<EventKey>,
    bought: Seen<Pubkey>,
    pending: BTreeMap<Pubkey, Pending>,
    cooldown: Cooldown,
    budget: WindowBudget<()>,
    book: ExitBook,
    skips: VecDeque<(Pubkey, Skip)>,
}

impl Sniper {
    /// A sniper from configuration.
    #[must_use]
    pub fn new(config: SniperConfig) -> Self {
        Self {
            cooldown: Cooldown::new(config.cooldown_slots),
            budget: WindowBudget::new(SLOTS_PER_DAY, config.daily_spend),
            seen_events: Seen::new(65_536),
            bought: Seen::new(65_536),
            pending: BTreeMap::new(),
            book: ExitBook::default(),
            skips: VecDeque::new(),
            config,
        }
    }

    /// Recent skips, oldest first.
    pub fn skips(&self) -> impl Iterator<Item = &(Pubkey, Skip)> {
        self.skips.iter()
    }

    fn skip(&mut self, mint: Pubkey, reason: Skip) {
        if self.skips.len() == LOG {
            self.skips.pop_front();
        }
        self.skips.push_back((mint, reason));
    }

    fn filters(&mut self, mint: &Pubkey, p: &Pending, view: &dyn MarketView) -> Result<(), Skip> {
        let c = &self.config;
        let now = view.slot();
        let age = now.0.saturating_sub(p.slot.0);
        if age > c.max_event_age_slots {
            return Err(Skip::Stale { age });
        }
        match view.stream_lag_slots() {
            Some(lag) if lag <= c.max_stream_lag_slots => {}
            other => return Err(Skip::StreamLag(other)),
        }
        let facts = view.pool(&p.pool).ok_or(Skip::Unresolved)?;
        if !c.quote_mints.contains(&facts.quote_mint) {
            return Err(Skip::QuoteMint);
        }
        if !facts.tradable {
            return Err(Skip::NotTradable);
        }
        if facts.sellable != Tristate::Yes {
            return Err(Skip::NotSellable(facts.sellable));
        }
        if c.require_no_mint_authority && facts.mint_authority {
            return Err(Skip::MintAuthority);
        }
        if c.require_no_freeze_authority && facts.freeze_authority {
            return Err(Skip::FreezeAuthority);
        }
        match facts.transfer_fee_bps {
            Some(bps) if bps <= c.max_transfer_fee_bps => {}
            other => return Err(Skip::TransferFee(other)),
        }
        if facts.quote_reserve < c.min_liquidity
            || c.max_liquidity.is_some_and(|max| facts.quote_reserve > max)
        {
            return Err(Skip::Liquidity(facts.quote_reserve));
        }
        if c.min_market_cap.is_some() || c.max_market_cap.is_some() {
            let Some(cap) = facts.market_cap_quote else {
                return Err(Skip::MarketCap(None));
            };
            if c.min_market_cap.is_some_and(|m| cap < m)
                || c.max_market_cap.is_some_and(|m| cap > m)
            {
                return Err(Skip::MarketCap(Some(cap)));
            }
        }
        let token = view.token(mint);
        if let Some(min) = c.min_holders {
            match token.observed_holders {
                Some(h) if h >= min => {}
                other => return Err(Skip::Holders(other)),
            }
        }
        let creator = p.creator.or(token.creator);
        if creator.is_some_and(|k| c.creator_denylist.contains(&k)) {
            return Err(Skip::Creator);
        }
        if let Some(allow) = &c.creator_allowlist
            && !creator.is_some_and(|k| allow.contains(&k))
        {
            return Err(Skip::Creator);
        }
        if let Some(max) = c.max_creator_prior_launches {
            match token.creator_prior_launches {
                Some(n) if n <= max => {}
                other => return Err(Skip::SerialCreator(other)),
            }
        }
        if self.budget.remaining(&(), now) < c.spend {
            return Err(Skip::DailySpend);
        }
        Ok(())
    }

    fn try_snipe(&mut self, mint: Pubkey, view: &dyn MarketView, out: &mut StrategyOutput) {
        let Some(p) = self.pending.get(&mint).cloned() else {
            return;
        };
        match self.filters(&mint, &p, view) {
            Ok(()) => {}
            Err(Skip::Unresolved)
                if view.slot().0.saturating_sub(p.slot.0) <= self.config.max_pending_slots =>
            {
                return; // keep waiting for state
            }
            Err(reason) => {
                self.pending.remove(&mint);
                self.skip(mint, reason);
                return;
            }
        }
        self.pending.remove(&mint);
        let Some(wallet) = wallet_for(&mint, &self.config.wallets) else {
            self.skip(mint, Skip::NoWallet);
            return;
        };
        let Some(quote) = view.quote(
            &p.pool,
            Side::Buy,
            self.config.spend,
            self.config.slippage_bps,
        ) else {
            self.skip(mint, Skip::NoQuote);
            return;
        };
        let now = view.slot();
        if !self.cooldown.allow(now) {
            self.skip(mint, Skip::Cooldown);
            return;
        }
        let Some(facts) = view.pool(&p.pool) else {
            self.skip(mint, Skip::Unresolved);
            return;
        };
        let mut key = Vec::with_capacity(67);
        key.extend_from_slice(p.key.signature.as_bytes());
        key.extend_from_slice(&p.key.index.to_le_bytes());
        key.push(0);
        let intent = swap_intent(
            &self.config.id,
            wallet,
            mint,
            &quote,
            (facts.base_decimals, facts.quote_decimals),
            self.caps(),
            Trigger {
                key: &key,
                slot: p.slot,
            },
        );
        self.budget.record((), now, quote.amount_in);
        self.bought.insert(mint);
        self.book.opened(&intent);
        out.intents.push(intent);
    }

    const fn caps(&self) -> ExecutionCaps {
        ExecutionCaps {
            fee_cap: self.config.fee_cap,
            tip_cap: self.config.tip_cap,
            slippage_bps: self.config.slippage_bps,
        }
    }
}

impl Strategy for Sniper {
    fn spec(&self) -> StrategySpec {
        StrategySpec {
            id: self.config.id.clone(),
            kind: StrategyKind::Sniper,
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
        let MarketPayload::PoolCreated {
            protocol,
            pool,
            base_mint,
            creator,
            ..
        } = &event.payload
        else {
            return out;
        };
        if !self.config.protocols.contains(protocol) {
            self.skip(*base_mint, Skip::Protocol);
            return out;
        }
        if !self.seen_events.insert(event.key)
            || self.bought.contains(base_mint)
            || self.pending.contains_key(base_mint)
        {
            self.skip(*base_mint, Skip::Duplicate);
            return out;
        }
        self.pending.insert(
            *base_mint,
            Pending {
                pool: *pool,
                creator: *creator,
                slot: event.provenance.slot,
                key: event.key,
            },
        );
        self.try_snipe(*base_mint, view, &mut out);
        out
    }

    fn on_tick(&mut self, _slot: Slot, view: &dyn MarketView) -> StrategyOutput {
        let mut out = StrategyOutput::default();
        if self.config.mode == Mode::Off {
            return out;
        }
        for mint in self.pending.keys().copied().collect::<Vec<_>>() {
            self.try_snipe(mint, view, &mut out);
        }
        let caps = self.caps();
        out.intents.extend(self.book.exits(
            &self.config.id,
            &self.config.wallets,
            &self.config.exit,
            caps,
            view,
        ));
        out
    }

    fn on_fill(&mut self, fill: &tool_types::Fill) {
        self.book.filled(&fill.intent_id);
    }

    fn diagnostics(&self) -> Vec<(String, String)> {
        let mut out = vec![(
            "pending_launches".to_owned(),
            self.pending.len().to_string(),
        )];
        out.extend(crate::count_by_name(self.skips.iter().map(|(_, s)| s)));
        out
    }

    fn on_rejected(&mut self, intent_id: &IntentId, _reason: &str) {
        self.book.rejected(intent_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::ExitRule;
    use crate::test_view::{FakeView, launch, pool_facts};
    use tool_types::Fill;

    const WSOL: Pubkey = Pubkey::new([6; 32]);

    fn config() -> SniperConfig {
        SniperConfig {
            id: StrategyId("sniper".into()),
            mode: Mode::Paper,
            wallets: vec![WalletId(1)],
            protocols: vec![ProtocolId::PumpFun],
            quote_mints: vec![WSOL],
            spend: 100_000_000,
            daily_spend: 250_000_000,
            min_liquidity: 1,
            max_liquidity: None,
            min_market_cap: Some(1),
            max_market_cap: Some(u128::MAX),
            min_holders: None,
            creator_denylist: vec![Pubkey::new([66; 32])],
            creator_allowlist: None,
            max_creator_prior_launches: None,
            require_no_mint_authority: true,
            require_no_freeze_authority: true,
            max_transfer_fee_bps: 0,
            slippage_bps: 500,
            fee_cap: Lamports::new(100_000),
            tip_cap: Lamports::ZERO,
            cooldown_slots: 0,
            max_event_age_slots: 5,
            max_stream_lag_slots: 2,
            max_pending_slots: 3,
            exit: ExitPolicy::new(vec![ExitRule::TakeProfit { gain_bps: 5_000 }]),
        }
    }

    fn mint(n: u8) -> Pubkey {
        Pubkey::new([n; 32])
    }

    #[test]
    fn a_launch_passing_every_filter_is_bought_once_with_its_quote_as_guard() {
        let view = FakeView::new(100).with_pool(pool_facts(mint(1), WSOL));
        let mut s = Sniper::new(config());
        let out = s.on_event(&launch(mint(1), None, 100, 1), &view);
        assert_eq!(out.intents.len(), 1);
        let i = &out.intents[0];
        assert_eq!(
            (i.side, i.size.raw(), i.base_mint),
            (Side::Buy, 100_000_000, mint(1))
        );
        assert_eq!(
            i.guard,
            tool_types::Guard::MinOut(tool_types::Amount::new(95, 6))
        );
        assert!(out.validate(&s.spec()).is_ok());
        assert!(
            s.on_event(&launch(mint(1), None, 100, 1), &view)
                .intents
                .is_empty()
        );
        assert!(
            s.on_event(&launch(mint(1), None, 100, 2), &view)
                .intents
                .is_empty()
        );
    }

    #[test]
    fn unknown_facts_fail_closed() {
        let mut facts = pool_facts(mint(1), WSOL);
        facts.transfer_fee_bps = None;
        let mut s = Sniper::new(config());
        let view = FakeView::new(100).with_pool(facts);
        assert!(
            s.on_event(&launch(mint(1), None, 100, 1), &view)
                .intents
                .is_empty()
        );
        assert_eq!(s.skips().last().unwrap().1, Skip::TransferFee(None));

        let mut lagging = FakeView::new(100).with_pool(pool_facts(mint(2), WSOL));
        lagging.lag = None;
        assert!(
            s.on_event(&launch(mint(2), None, 100, 2), &lagging)
                .intents
                .is_empty()
        );
        assert_eq!(s.skips().last().unwrap().1, Skip::StreamLag(None));

        let mut c = config();
        c.min_holders = Some(10);
        let mut s = Sniper::new(c);
        let view = FakeView::new(100).with_pool(pool_facts(mint(3), WSOL));
        assert!(
            s.on_event(&launch(mint(3), None, 100, 3), &view)
                .intents
                .is_empty()
        );
        assert_eq!(s.skips().last().unwrap().1, Skip::Holders(None));
    }

    #[test]
    fn hard_filters_refuse() {
        type Mutation = Box<dyn Fn(&mut tool_types::PoolFacts)>;
        let cases: Vec<(Mutation, Skip)> = vec![
            (Box::new(|f| f.mint_authority = true), Skip::MintAuthority),
            (
                Box::new(|f| f.freeze_authority = true),
                Skip::FreezeAuthority,
            ),
            (
                Box::new(|f| f.sellable = Tristate::Unknown),
                Skip::NotSellable(Tristate::Unknown),
            ),
            (Box::new(|f| f.tradable = false), Skip::NotTradable),
            (
                Box::new(|f| f.transfer_fee_bps = Some(1)),
                Skip::TransferFee(Some(1)),
            ),
            (
                Box::new(|f| f.market_cap_quote = None),
                Skip::MarketCap(None),
            ),
            (Box::new(|f| f.quote_reserve = 0), Skip::Liquidity(0)),
        ];
        for (i, (mutate, want)) in cases.into_iter().enumerate() {
            let m = mint(10 + u8::try_from(i).unwrap());
            let mut facts = pool_facts(m, WSOL);
            mutate(&mut facts);
            let mut s = Sniper::new(config());
            let view = FakeView::new(100).with_pool(facts);
            assert!(
                s.on_event(&launch(m, None, 100, 1), &view)
                    .intents
                    .is_empty()
            );
            assert_eq!(s.skips().last().unwrap().1, want);
        }
        let mut s = Sniper::new(config());
        let view = FakeView::new(100).with_pool(pool_facts(mint(30), WSOL));
        assert!(
            s.on_event(&launch(mint(30), Some(mint(66)), 100, 1), &view)
                .intents
                .is_empty()
        );
        assert_eq!(s.skips().last().unwrap().1, Skip::Creator);
        let view = FakeView::new(110).with_pool(pool_facts(mint(31), WSOL));
        assert!(
            s.on_event(&launch(mint(31), None, 100, 2), &view)
                .intents
                .is_empty()
        );
        assert_eq!(s.skips().last().unwrap().1, Skip::Stale { age: 10 });
    }

    #[test]
    fn daily_spend_and_off_mode_bound_activity() {
        let mut view = FakeView::new(100);
        for n in 1..=3 {
            view = view.with_pool(pool_facts(mint(n), WSOL));
        }
        let mut s = Sniper::new(config());
        let bought: usize = (1..=3)
            .map(|n| {
                s.on_event(&launch(mint(n), None, 100, n.into()), &view)
                    .intents
                    .len()
            })
            .sum();
        assert_eq!(bought, 2, "250M daily at 100M per snipe");
        assert_eq!(s.skips().last().unwrap().1, Skip::DailySpend);

        let mut c = config();
        c.mode = Mode::Off;
        let mut off = Sniper::new(c);
        assert!(
            off.on_event(&launch(mint(1), None, 100, 1), &view)
                .intents
                .is_empty()
        );
    }

    #[test]
    fn a_launch_waits_for_its_pool_then_expires() {
        let mut s = Sniper::new(config());
        let empty = FakeView::new(100);
        assert!(
            s.on_event(&launch(mint(1), None, 100, 1), &empty)
                .intents
                .is_empty()
        );
        let later = FakeView::new(102).with_pool(pool_facts(mint(1), WSOL));
        assert_eq!(s.on_tick(Slot(102), &later).intents.len(), 1);

        assert!(
            s.on_event(&launch(mint(2), None, 100, 2), &empty)
                .intents
                .is_empty()
        );
        assert!(s.on_tick(Slot(104), &FakeView::new(104)).intents.is_empty());
        assert_eq!(s.skips().last().unwrap().1, Skip::Unresolved);
    }

    #[test]
    fn held_positions_exit_by_rule_once() {
        let mut view = FakeView::new(100).with_pool(pool_facts(mint(1), WSOL));
        let mut s = Sniper::new(config());
        let buy = s
            .on_event(&launch(mint(1), None, 100, 1), &view)
            .intents
            .remove(0);
        s.on_fill(&Fill {
            intent_id: buy.intent_id,
            slot: Slot(101),
            base_delta: tool_types::Amount::new(100, 6),
            quote_delta: tool_types::Amount::new(0, 9),
        });
        view.positions.insert(
            (WalletId(1), mint(1)),
            tool_types::PositionFacts {
                units: 100,
                cost_lamports: 50,
                opened_slot: Slot(101),
            },
        );
        view.slot = Slot(120);
        let out = s.on_tick(Slot(120), &view);
        assert_eq!(out.intents.len(), 1);
        assert_eq!(out.intents[0].side, Side::Sell);
        assert!(
            s.on_tick(Slot(121), &view).intents.is_empty(),
            "one exit in flight"
        );
    }
}
