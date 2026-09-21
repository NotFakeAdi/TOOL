//! Launch sniper: buys new pools that pass every configured filter, and
//! exits them by rule.
//!
//! Every filter fails closed: a fact the engine cannot supply (holders,
//! stream lag, transfer fee, market cap) is a skip with a named reason, never
//! a pass. Skips are kept in a bounded log so the operator can see why a
//! launch was not bought.

use std::collections::{BTreeMap, VecDeque};

use tool_types::{
    EventKey, IntentId, Lamports, LegOf, MarketEvent, MarketPayload, Mode, ProtocolId, Pubkey,
    QuoteFacts, Side, Slot, StrategyId, Tristate, WalletId,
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
    /// Whether Token-2022 mints are bought at all.
    pub allow_token_2022: bool,
    /// Largest share of supply, bps, the ten largest observed holders (the
    /// token's own pools excluded) may hold. Unknown fails closed.
    pub max_top_holders_bps: Option<u16>,
    /// Largest share of supply, bps, the creator may hold. Unknown fails
    /// closed.
    pub max_creator_bps: Option<u16>,
    /// Youngest token bought, slots since its first pool was observed: a
    /// launch waits (up to `max_pending_slots`) until it is this old, and
    /// every other filter is judged then.
    pub min_token_age_slots: Option<u64>,
    /// Oldest token bought, slots since its first pool was observed.
    pub max_token_age_slots: Option<u64>,
    /// Most mints held or being bought at once.
    pub max_open_positions: Option<u32>,
    /// Buy with every configured wallet in one atomic bundle, `spend` each
    /// (at most five wallets, the block engine's bundle size).
    pub multi_wallet_bundle: bool,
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
    /// Token-2022 mints are not bought.
    Token2022,
    /// Largest holders hold too much of the supply (bps), or unknown.
    TopHolders(Option<u16>),
    /// Creator holds too much of the supply (bps), or unknown.
    CreatorHolding(Option<u16>),
    /// Token older than allowed.
    TokenAge {
        /// Slots since its first pool was observed.
        age: u64,
    },
    /// Token still younger than required when its wait ran out.
    Young {
        /// Slots since its first pool was observed.
        age: u64,
    },
    /// Too many positions open.
    OpenPositions,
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

/// Transactions in one block-engine bundle.
const MAX_BUNDLE_LEGS: usize = 5;

/// `part` of `whole` in bps, capped at 100%. `None` without a whole.
fn share_bps(part: u64, whole: u64) -> Option<u16> {
    let bps = (u128::from(part) * 10_000).checked_div(u128::from(whole))?;
    Some(u16::try_from(bps.min(10_000)).unwrap_or(10_000))
}

/// The least of `amount` accepted at `slippage_bps`.
fn min_out(amount: u64, slippage_bps: u16) -> u64 {
    let keep = 10_000u128.saturating_sub(u128::from(slippage_bps));
    u64::try_from(u128::from(amount) * keep / 10_000).unwrap_or(0)
}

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
        let token = view.token(mint);
        // The sniper saw the launch itself: its slot is known even when
        // intelligence has not caught up.
        let launched = token.launched_slot.unwrap_or(p.slot);
        let token_age = now.0.saturating_sub(launched.0);
        if c.max_token_age_slots.is_some_and(|max| token_age > max) {
            return Err(Skip::TokenAge { age: token_age });
        }
        if c.min_token_age_slots.is_some_and(|min| token_age < min) {
            return Err(Skip::Young { age: token_age });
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
        if !c.allow_token_2022 && facts.base_token_2022 {
            return Err(Skip::Token2022);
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
        if let Some(min) = c.min_holders {
            match token.observed_holders {
                Some(h) if h >= min => {}
                other => return Err(Skip::Holders(other)),
            }
        }
        if let Some(max) = c.max_top_holders_bps {
            match token
                .top_holders_units
                .and_then(|u| share_bps(u, facts.base_supply))
            {
                Some(share) if share <= max => {}
                other => return Err(Skip::TopHolders(other)),
            }
        }
        if let Some(max) = c.max_creator_bps {
            match token
                .creator_units
                .and_then(|u| share_bps(u, facts.base_supply))
            {
                Some(share) if share <= max => {}
                other => return Err(Skip::CreatorHolding(other)),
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
        if c.max_open_positions
            .is_some_and(|max| u32::try_from(self.book.open_positions()).unwrap_or(u32::MAX) >= max)
        {
            return Err(Skip::OpenPositions);
        }
        let legs = self.buyers(mint).len() as u64;
        if self.budget.remaining(&(), now) < c.spend.saturating_mul(legs) {
            return Err(Skip::DailySpend);
        }
        Ok(())
    }

    /// The wallets that buy a launch: every configured wallet (up to a
    /// bundle's size) for a multi-wallet bundle, else the one assigned.
    fn buyers(&self, mint: &Pubkey) -> Vec<WalletId> {
        if self.config.multi_wallet_bundle && self.config.wallets.len() > 1 {
            self.config
                .wallets
                .iter()
                .copied()
                .take(MAX_BUNDLE_LEGS)
                .collect()
        } else {
            wallet_for(mint, &self.config.wallets).into_iter().collect()
        }
    }

    /// One quote per buyer. A bundle's legs execute in order on the same
    /// pool, so leg `i` is priced at the margin after the legs before it:
    /// the difference between the quotes for `i + 1` and `i` spends.
    fn leg_quotes(
        &self,
        pool: &Pubkey,
        legs: usize,
        view: &dyn MarketView,
    ) -> Option<Vec<QuoteFacts>> {
        let c = &self.config;
        if legs == 1 {
            return view
                .quote(pool, Side::Buy, c.spend, c.slippage_bps)
                .map(|q| vec![q]);
        }
        let mut out = Vec::with_capacity(legs);
        let mut before: Option<QuoteFacts> = None;
        for i in 1..=legs as u64 {
            let upto = view.quote(pool, Side::Buy, c.spend.checked_mul(i)?, c.slippage_bps)?;
            let (prior_in, prior_out, prior_fees) =
                before.map_or((0, 0, 0), |b| (b.amount_in, b.amount_out, b.protocol_fees));
            let amount_out = upto.amount_out.checked_sub(prior_out)?;
            if amount_out == 0 {
                return None;
            }
            out.push(QuoteFacts {
                amount_in: upto.amount_in.checked_sub(prior_in)?,
                amount_out,
                guard_limit: min_out(amount_out, c.slippage_bps),
                protocol_fees: upto.protocol_fees.saturating_sub(prior_fees),
                ..upto
            });
            before = Some(upto);
        }
        Some(out)
    }

    fn try_snipe(&mut self, mint: Pubkey, view: &dyn MarketView, out: &mut StrategyOutput) {
        let Some(p) = self.pending.get(&mint).cloned() else {
            return;
        };
        match self.filters(&mint, &p, view) {
            Ok(()) => {}
            Err(Skip::Unresolved | Skip::Young { .. })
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
        let wallets = self.buyers(&mint);
        if wallets.is_empty() {
            self.skip(mint, Skip::NoWallet);
            return;
        }
        let Some(quotes) = self.leg_quotes(&p.pool, wallets.len(), view) else {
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
        let trigger = Trigger {
            key: &key,
            slot: p.slot,
        };
        let decimals = (facts.base_decimals, facts.quote_decimals);
        let group = IntentId::derive(&self.config.id, &key, 0, 0);
        let count = u8::try_from(wallets.len()).unwrap_or(u8::MAX);
        let mut spent = 0u64;
        for (i, (wallet, quote)) in wallets.iter().zip(&quotes).enumerate() {
            let mut intent = swap_intent(
                &self.config.id,
                *wallet,
                mint,
                quote,
                decimals,
                self.caps(),
                trigger,
            );
            if count > 1 {
                let index = u8::try_from(i).unwrap_or(u8::MAX);
                intent.intent_id = IntentId::derive(&self.config.id, &key, u16::from(index) + 1, 0);
                // Every wallet pays its own transaction fee; the tip rides in
                // the last leg, paid by the last wallet.
                if i + 1 < wallets.len() {
                    intent.tip_cap = Lamports::ZERO;
                }
                intent.group = Some(LegOf {
                    group,
                    index,
                    count,
                });
            }
            spent = spent.saturating_add(quote.amount_in);
            self.book.opened(&intent);
            out.intents.push(intent);
        }
        self.budget.record((), now, spent);
        self.bought.insert(mint);
    }

    /// Every filter in force, for the operator.
    fn filter_summary(&self) -> String {
        let c = &self.config;
        let mut f = vec![format!("protocols {:?}", c.protocols)];
        f.push(format!(
            "liquidity >= {}{}",
            c.min_liquidity,
            c.max_liquidity
                .map_or(String::new(), |m| format!(" and <= {m}"))
        ));
        if c.min_market_cap.is_some() || c.max_market_cap.is_some() {
            f.push(format!(
                "market cap {:?}..{:?}",
                c.min_market_cap, c.max_market_cap
            ));
        }
        if let Some(h) = c.min_holders {
            f.push(format!("holders >= {h}"));
        }
        if let Some(b) = c.max_top_holders_bps {
            f.push(format!("top-10 holders <= {b} bps of supply"));
        }
        if let Some(b) = c.max_creator_bps {
            f.push(format!("creator <= {b} bps of supply"));
        }
        if let Some(n) = c.max_creator_prior_launches {
            f.push(format!("creator prior launches <= {n}"));
        }
        if !c.creator_denylist.is_empty() {
            f.push(format!("{} creators denied", c.creator_denylist.len()));
        }
        if let Some(allow) = &c.creator_allowlist {
            f.push(format!("only {} allowed creators", allow.len()));
        }
        if c.require_no_mint_authority {
            f.push("no mint authority".to_owned());
        }
        if c.require_no_freeze_authority {
            f.push("no freeze authority".to_owned());
        }
        f.push(format!("transfer fee <= {} bps", c.max_transfer_fee_bps));
        if !c.allow_token_2022 {
            f.push("no Token-2022".to_owned());
        }
        if c.min_token_age_slots.is_some() || c.max_token_age_slots.is_some() {
            f.push(format!(
                "token age {:?}..{:?} slots",
                c.min_token_age_slots, c.max_token_age_slots
            ));
        }
        if let Some(n) = c.max_open_positions {
            f.push(format!("open positions <= {n}"));
        }
        f.push(format!(
            "cooldown {} slots, event age <= {}, stream lag <= {}",
            c.cooldown_slots, c.max_event_age_slots, c.max_stream_lag_slots
        ));
        f.join("; ")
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
        let c = &self.config;
        let mut out = vec![
            (
                "pending_launches".to_owned(),
                self.pending.len().to_string(),
            ),
            (
                "open_positions".to_owned(),
                self.book.open_positions().to_string(),
            ),
            (
                "config.spend".to_owned(),
                format!("{} lamports per wallet, {} per day", c.spend, c.daily_spend),
            ),
            (
                "config.wallets".to_owned(),
                format!(
                    "{:?}{}",
                    c.wallets.iter().map(|w| w.0).collect::<Vec<_>>(),
                    if c.multi_wallet_bundle {
                        " (all buy in one bundle)"
                    } else {
                        ""
                    }
                ),
            ),
            (
                "config.caps".to_owned(),
                format!(
                    "fee {} tip {} slippage {} bps",
                    c.fee_cap.get(),
                    c.tip_cap.get(),
                    c.slippage_bps
                ),
            ),
            ("config.filters".to_owned(), self.filter_summary()),
        ];
        out.extend(crate::count_by_name(self.skips.iter().map(|(_, s)| s)));
        for (i, (mint, skip)) in self.skips.iter().rev().take(5).enumerate() {
            out.push((format!("recent_skip.{i}"), format!("{mint:?} {skip:?}")));
        }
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
            allow_token_2022: true,
            max_top_holders_bps: None,
            max_creator_bps: None,
            min_token_age_slots: None,
            max_token_age_slots: None,
            max_open_positions: None,
            multi_wallet_bundle: false,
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

    #[test]
    fn a_multi_wallet_bundle_buys_with_every_wallet_as_one_atomic_group() {
        let mut c = config();
        c.wallets = vec![WalletId(1), WalletId(2), WalletId(3)];
        c.multi_wallet_bundle = true;
        c.tip_cap = Lamports::new(10_000);
        c.daily_spend = 1_000_000_000;
        let view = FakeView::new(100).with_pool(pool_facts(mint(1), WSOL));
        let mut s = Sniper::new(c.clone());
        let out = s.on_event(&launch(mint(1), None, 100, 1), &view);
        assert_eq!(out.intents.len(), 3);
        assert!(out.validate(&s.spec()).is_ok());
        let group = out.intents[0].group.unwrap().group;
        for (i, intent) in out.intents.iter().enumerate() {
            let leg = intent.group.expect("every leg is grouped");
            assert_eq!(
                (leg.group, usize::from(leg.index), leg.count),
                (group, i, 3)
            );
            assert_eq!(intent.wallet, c.wallets[i]);
            assert_eq!((intent.side, intent.size.raw()), (Side::Buy, 100_000_000));
            assert_eq!(
                intent.tip_cap.get(),
                if i == 2 { 10_000 } else { 0 },
                "the tip rides in the last leg only"
            );
            assert_eq!(intent.fee_cap, c.fee_cap, "each wallet pays its own fee");
        }
        let ids: std::collections::BTreeSet<_> = out.intents.iter().map(|i| i.intent_id).collect();
        assert_eq!(ids.len(), 3, "distinct intents");
        // Deterministic: the same launch gives the same group and intents.
        let again = Sniper::new(c).on_event(&launch(mint(1), None, 100, 1), &view);
        assert_eq!(
            again
                .intents
                .iter()
                .map(|i| i.intent_id)
                .collect::<Vec<_>>(),
            out.intents.iter().map(|i| i.intent_id).collect::<Vec<_>>()
        );
        // The legs together never ask for more than the whole spend buys.
        let whole = view
            .quote(&pool_facts(mint(1), WSOL).pool, Side::Buy, 300_000_000, 500)
            .unwrap();
        let guarded: u64 = out
            .intents
            .iter()
            .map(|i| match i.guard {
                tool_types::Guard::MinOut(a) => a.raw(),
                tool_types::Guard::MaxIn(_) => 0,
            })
            .sum();
        assert!(guarded <= whole.amount_out);
    }

    #[test]
    fn a_multi_wallet_bundle_is_bounded_by_the_daily_budget_as_a_whole() {
        let mut c = config();
        c.wallets = vec![WalletId(1), WalletId(2), WalletId(3)];
        c.multi_wallet_bundle = true;
        c.daily_spend = 250_000_000;
        let view = FakeView::new(100).with_pool(pool_facts(mint(1), WSOL));
        let mut s = Sniper::new(c);
        assert!(
            s.on_event(&launch(mint(1), None, 100, 1), &view)
                .intents
                .is_empty()
        );
        assert_eq!(s.skips().last().unwrap().1, Skip::DailySpend);
    }

    #[test]
    fn each_wallet_of_a_bundled_buy_exits_its_own_position() {
        let mut c = config();
        c.wallets = vec![WalletId(1), WalletId(2)];
        c.multi_wallet_bundle = true;
        let mut view = FakeView::new(100).with_pool(pool_facts(mint(1), WSOL));
        let mut s = Sniper::new(c);
        let buys = s.on_event(&launch(mint(1), None, 100, 1), &view).intents;
        assert_eq!(buys.len(), 2);
        for buy in &buys {
            s.on_fill(&Fill {
                intent_id: buy.intent_id,
                slot: Slot(101),
                base_delta: tool_types::Amount::new(100, 6),
                quote_delta: tool_types::Amount::new(0, 9),
            });
            view.positions.insert(
                (buy.wallet, mint(1)),
                tool_types::PositionFacts {
                    units: 100,
                    cost_lamports: 50,
                    opened_slot: Slot(101),
                },
            );
        }
        view.slot = Slot(120);
        let exits = s.on_tick(Slot(120), &view).intents;
        let mut sellers: Vec<WalletId> = exits.iter().map(|i| i.wallet).collect();
        sellers.sort_unstable();
        assert_eq!(
            sellers,
            vec![WalletId(1), WalletId(2)],
            "one exit per wallet"
        );
        assert_ne!(exits[0].intent_id, exits[1].intent_id);
        assert!(
            exits
                .iter()
                .all(|i| i.side == Side::Sell && i.group.is_none())
        );
        // One wallet's exit is rejected: only that wallet exits again.
        s.on_rejected(&exits[0].intent_id, "test");
        let retry = s.on_tick(Slot(121), &view).intents;
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].wallet, exits[0].wallet);
    }

    #[test]
    fn concentration_creator_holding_token_2022_and_age_filters_fail_closed() {
        let m = mint(1);
        let facts = pool_facts(m, WSOL); // supply 1e12
        let run = |c: SniperConfig, token: Option<tool_types::TokenFacts>, t22: bool| {
            let mut f = facts.clone();
            f.base_token_2022 = t22;
            let mut view = FakeView::new(100).with_pool(f);
            if let Some(t) = token {
                view.tokens.insert(m, t);
            }
            let mut s = Sniper::new(c);
            let bought = s.on_event(&launch(m, None, 100, 1), &view).intents.len();
            (bought, s.skips().last().map(|x| x.1.clone()))
        };
        let token = |top: Option<u64>, creator: Option<u64>| tool_types::TokenFacts {
            mint: m,
            top_holders_units: top,
            creator_units: creator,
            ..tool_types::TokenFacts::default()
        };

        let mut c = config();
        c.max_top_holders_bps = Some(2_000);
        assert_eq!(
            run(c.clone(), None, false),
            (0, Some(Skip::TopHolders(None)))
        );
        assert_eq!(
            run(c.clone(), Some(token(Some(300_000_000_000), None)), false),
            (0, Some(Skip::TopHolders(Some(3_000))))
        );
        assert_eq!(
            run(c, Some(token(Some(200_000_000_000), None)), false).0,
            1,
            "at the bound passes"
        );

        let mut c = config();
        c.max_creator_bps = Some(500);
        assert_eq!(
            run(c.clone(), None, false),
            (0, Some(Skip::CreatorHolding(None)))
        );
        assert_eq!(
            run(c.clone(), Some(token(None, Some(100_000_000_000))), false),
            (0, Some(Skip::CreatorHolding(Some(1_000))))
        );
        assert_eq!(run(c, Some(token(None, Some(0))), false).0, 1);

        let mut c = config();
        c.allow_token_2022 = false;
        assert_eq!(run(c.clone(), None, true), (0, Some(Skip::Token2022)));
        assert_eq!(run(c, None, false).0, 1);

        let mut c = config();
        c.max_token_age_slots = Some(10);
        let old = tool_types::TokenFacts {
            mint: m,
            launched_slot: Some(Slot(50)),
            ..tool_types::TokenFacts::default()
        };
        assert_eq!(
            run(c.clone(), Some(old), false),
            (0, Some(Skip::TokenAge { age: 50 }))
        );
        assert_eq!(run(c, None, false).0, 1, "the launch itself is age zero");
    }

    #[test]
    fn a_minimum_token_age_holds_the_launch_then_judges_it() {
        let m = mint(1);
        let mut c = config();
        c.min_token_age_slots = Some(2);
        let mut s = Sniper::new(c.clone());
        let at = |slot| FakeView::new(slot).with_pool(pool_facts(m, WSOL));
        assert!(
            s.on_event(&launch(m, None, 100, 1), &at(100))
                .intents
                .is_empty()
        );
        assert!(s.skips().next().is_none(), "waiting, not skipped");
        assert!(s.on_tick(Slot(101), &at(101)).intents.is_empty());
        assert_eq!(s.on_tick(Slot(102), &at(102)).intents.len(), 1);

        // Its wait runs out before it is old enough: skipped.
        c.min_token_age_slots = Some(5);
        let mut s = Sniper::new(c);
        assert!(
            s.on_event(&launch(m, None, 100, 1), &at(100))
                .intents
                .is_empty()
        );
        assert!(s.on_tick(Slot(104), &at(104)).intents.is_empty());
        assert_eq!(s.skips().last().unwrap().1, Skip::Young { age: 4 });
    }

    #[test]
    fn diagnostics_show_the_filters_in_force_and_why_recent_launches_were_skipped() {
        let mut c = config();
        c.max_top_holders_bps = Some(2_500);
        c.allow_token_2022 = false;
        let mut s = Sniper::new(c);
        let mut facts = pool_facts(mint(1), WSOL);
        facts.mint_authority = true;
        s.on_event(
            &launch(mint(1), None, 100, 1),
            &FakeView::new(100).with_pool(facts),
        );
        let d: BTreeMap<String, String> = s.diagnostics().into_iter().collect();
        let filters = &d["config.filters"];
        for part in [
            "top-10 holders <= 2500 bps of supply",
            "no Token-2022",
            "no mint authority",
        ] {
            assert!(filters.contains(part), "{filters}");
        }
        assert!(d["recent_skip.0"].contains("MintAuthority"), "{d:?}");
        assert_eq!(d["skip.MintAuthority"], "1");
        assert!(d["config.spend"].starts_with("100000000 lamports per wallet"));
    }

    #[test]
    fn open_positions_are_capped() {
        let mut c = config();
        c.max_open_positions = Some(1);
        let view = FakeView::new(100)
            .with_pool(pool_facts(mint(1), WSOL))
            .with_pool(pool_facts(mint(2), WSOL));
        let mut s = Sniper::new(c);
        assert_eq!(
            s.on_event(&launch(mint(1), None, 100, 1), &view)
                .intents
                .len(),
            1
        );
        assert!(
            s.on_event(&launch(mint(2), None, 100, 2), &view)
                .intents
                .is_empty()
        );
        assert_eq!(s.skips().last().unwrap().1, Skip::OpenPositions);
    }
}
