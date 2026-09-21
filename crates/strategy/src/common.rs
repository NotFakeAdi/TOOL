//! Building blocks shared by strategy families, so seven families do not grow
//! seven subtly different versions of the same logic.
//!
//! Everything here is slot-driven. Nothing reads a clock.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use tool_types::{
    Amount, Guard, IntentId, Lamports, Pubkey, QuoteFacts, Side, Slot, StrategyId, SwapIntent,
    WalletId,
};

/// Suppresses repeated action on the same subject for a number of slots.
///
/// The failure this prevents: one launch producing a burst of events and
/// therefore a burst of intents for the same token.
#[derive(Clone, Debug)]
pub struct Cooldown {
    slots: u64,
    last: Option<Slot>,
}

impl Cooldown {
    /// A cooldown of `slots` slots.
    #[must_use]
    pub const fn new(slots: u64) -> Self {
        Self { slots, last: None }
    }

    /// Whether action is allowed at `now`, recording it if so.
    pub fn allow(&mut self, now: Slot) -> bool {
        // `checked_add` rather than `saturating_add`: a cooldown so long that
        // the next allowed slot overflows means "not again", and saturating at
        // u64::MAX would instead let one more action through at the ceiling.
        let blocked = match self.last {
            Some(last) => match last.0.checked_add(self.slots) {
                Some(next_allowed) => now.0 < next_allowed,
                None => true,
            },
            None => false,
        };
        if blocked {
            return false;
        }
        self.last = Some(now);
        true
    }

    /// Slots remaining before the next action is allowed.
    #[must_use]
    pub fn remaining(&self, now: Slot) -> u64 {
        match self.last {
            Some(last) => last
                .0
                .checked_add(self.slots)
                .map_or(u64::MAX, |next_allowed| next_allowed.saturating_sub(now.0)),
            None => 0,
        }
    }

    /// Forget the last action.
    pub const fn reset(&mut self) {
        self.last = None;
    }
}

/// How a strategy sizes an intent from a signal.
///
/// A trait rather than a function so sizing can be swapped per strategy
/// without touching strategy logic.
pub trait SizingPolicy {
    /// Size in base units of the input asset, given signal strength and the
    /// cap the strategy is allowed.
    fn size(&self, strength_bps: u16, cap_raw: u64) -> u64;
}

/// Size proportionally to signal strength, capped.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProportionalSizing;

impl SizingPolicy for ProportionalSizing {
    fn size(&self, strength_bps: u16, cap_raw: u64) -> u64 {
        let bps = u64::from(strength_bps.min(10_000));
        u64::try_from(u128::from(cap_raw) * u128::from(bps) / 10_000).unwrap_or(cap_raw)
    }
}

/// An exit rule, expressed in slots and basis points so it is deterministic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitRule {
    /// Take profit at a gain in basis points.
    TakeProfit {
        /// Gain that triggers the exit.
        gain_bps: u16,
    },
    /// Stop out at a loss in basis points.
    StopLoss {
        /// Loss that triggers the exit.
        loss_bps: u16,
    },
    /// Exit after a number of slots regardless of price.
    TimeStop {
        /// How many slots to hold.
        slots: u64,
    },
}

/// Evaluates exit rules against a position's current state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExitPolicy {
    rules: Vec<ExitRule>,
}

impl ExitPolicy {
    /// A policy from a rule set.
    #[must_use]
    pub fn new(rules: Vec<ExitRule>) -> Self {
        Self { rules }
    }

    /// The first rule that fires, if any.
    ///
    /// `pnl_bps` is signed: negative is a loss.
    #[must_use]
    pub fn should_exit(&self, pnl_bps: i32, slots_held: u64) -> Option<ExitRule> {
        self.rules.iter().copied().find(|rule| match *rule {
            ExitRule::TakeProfit { gain_bps } => pnl_bps >= i32::from(gain_bps),
            ExitRule::StopLoss { loss_bps } => pnl_bps <= -i32::from(loss_bps),
            ExitRule::TimeStop { slots } => slots_held >= slots,
        })
    }
}

/// Slots in a trading day at the nominal 400 ms slot time. Daily limits are
/// slot windows so replays reproduce them exactly.
pub const SLOTS_PER_DAY: u64 = 216_000;

/// A bounded set of recently seen keys: duplicate protection that cannot
/// grow without limit. The oldest key is forgotten first.
#[derive(Clone, Debug)]
pub struct Seen<K: Ord + Clone> {
    order: VecDeque<K>,
    set: BTreeSet<K>,
    capacity: usize,
}

impl<K: Ord + Clone> Seen<K> {
    /// Remember at most `capacity` keys.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            order: VecDeque::new(),
            set: BTreeSet::new(),
            capacity: capacity.max(1),
        }
    }

    /// Record `key`; `false` if it was already present.
    pub fn insert(&mut self, key: K) -> bool {
        if self.set.contains(&key) {
            return false;
        }
        if self.order.len() == self.capacity
            && let Some(old) = self.order.pop_front()
        {
            self.set.remove(&old);
        }
        self.order.push_back(key.clone());
        self.set.insert(key);
        true
    }

    /// Whether `key` is remembered.
    #[must_use]
    pub fn contains(&self, key: &K) -> bool {
        self.set.contains(key)
    }
}

/// Spend within a rolling slot window, per key.
#[derive(Clone, Debug)]
pub struct WindowBudget<K: Ord + Clone> {
    window: u64,
    cap: u64,
    spends: BTreeMap<K, VecDeque<(Slot, u64)>>,
}

impl<K: Ord + Clone> WindowBudget<K> {
    /// At most `cap` per `window` slots.
    #[must_use]
    pub const fn new(window: u64, cap: u64) -> Self {
        Self {
            window,
            cap,
            spends: BTreeMap::new(),
        }
    }

    /// Spent by `key` in the window ending at `now`.
    pub fn spent(&mut self, key: &K, now: Slot) -> u64 {
        let Some(entries) = self.spends.get_mut(key) else {
            return 0;
        };
        while entries
            .front()
            .is_some_and(|(slot, _)| slot.0.saturating_add(self.window) <= now.0)
        {
            entries.pop_front();
        }
        entries
            .iter()
            .map(|(_, a)| *a)
            .fold(0u64, u64::saturating_add)
    }

    /// What may still be spent.
    pub fn remaining(&mut self, key: &K, now: Slot) -> u64 {
        self.cap.saturating_sub(self.spent(key, now))
    }

    /// Record a spend.
    pub fn record(&mut self, key: K, now: Slot, amount: u64) {
        self.spends.entry(key).or_default().push_back((now, amount));
    }
}

/// Pick a wallet deterministically for a subject, so replays choose the same
/// wallet and one subject does not spread over wallets.
#[must_use]
pub fn wallet_for(subject: &Pubkey, wallets: &[WalletId]) -> Option<WalletId> {
    if wallets.is_empty() {
        return None;
    }
    let bytes = subject.as_bytes();
    let n = u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let index = usize::try_from(n % wallets.len() as u64).unwrap_or(0);
    Some(wallets[index])
}

/// Caps an intent carries to execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionCaps {
    /// Base + priority fee cap per trade.
    pub fee_cap: Lamports,
    /// Tip cap per trade.
    pub tip_cap: Lamports,
    /// Slippage tolerance, bps.
    pub slippage_bps: u16,
}

/// Everything identifying the trigger of an intent.
#[derive(Clone, Copy, Debug)]
pub struct Trigger<'a> {
    /// Unique trigger bytes (event signature and index, or subject and slot).
    pub key: &'a [u8],
    /// Slot of the trigger.
    pub slot: Slot,
}

/// An exact-in swap intent from a quote.
#[must_use]
pub fn swap_intent(
    strategy: &StrategyId,
    wallet: WalletId,
    base_mint: Pubkey,
    quote: &QuoteFacts,
    decimals: (u8, u8),
    caps: ExecutionCaps,
    trigger: Trigger<'_>,
) -> SwapIntent {
    let (in_decimals, out_decimals) = match quote.side {
        Side::Buy => (decimals.1, decimals.0),
        Side::Sell => (decimals.0, decimals.1),
    };
    SwapIntent {
        intent_id: IntentId::derive(strategy, trigger.key, 0, 0),
        strategy: strategy.clone(),
        wallet,
        base_mint,
        pool: quote.pool,
        side: quote.side,
        size: Amount::new(quote.amount_in, in_decimals),
        guard: Guard::MinOut(Amount::new(quote.guard_limit, out_decimals)),
        max_slippage_bps: caps.slippage_bps,
        trigger_slot: trigger.slot,
        fee_cap: caps.fee_cap,
        tip_cap: caps.tip_cap,
        group: None,
    }
}

/// Gain or loss in bps of cost: `value / cost − 1`. `None` without a cost.
#[must_use]
pub fn pnl_bps(value: u128, cost: u128) -> Option<i32> {
    if cost == 0 {
        return None;
    }
    let scaled = i128::try_from(value).ok()? * 10_000 / i128::try_from(cost).ok()? - 10_000;
    Some(i32::try_from(scaled.clamp(i128::from(i32::MIN), i128::from(i32::MAX))).unwrap_or(0))
}

/// Positions an executor opened, and their exits: one exit in flight per
/// wallet and mint, retried after a rejection, cleared by the sell's fill.
/// A mint several wallets hold is exited by each of them.
#[derive(Clone, Debug, Default)]
pub struct ExitBook {
    open: BTreeMap<IntentId, (WalletId, Pubkey, Side)>,
    held: BTreeSet<(WalletId, Pubkey)>,
    exiting: BTreeSet<(WalletId, Pubkey)>,
}

impl ExitBook {
    /// Record an emitted intent.
    pub fn opened(&mut self, intent: &SwapIntent) {
        self.open.insert(
            intent.intent_id,
            (intent.wallet, intent.base_mint, intent.side),
        );
        if intent.side == Side::Sell {
            self.exiting.insert((intent.wallet, intent.base_mint));
        }
    }

    /// A fill arrived.
    pub fn filled(&mut self, intent_id: &IntentId) {
        match self.open.remove(intent_id) {
            Some((wallet, mint, Side::Buy)) => {
                self.held.insert((wallet, mint));
            }
            Some((wallet, mint, Side::Sell)) => {
                self.exiting.remove(&(wallet, mint));
                self.held.remove(&(wallet, mint));
            }
            None => {}
        }
    }

    /// An intent was rejected before execution.
    pub fn rejected(&mut self, intent_id: &IntentId) {
        if let Some((wallet, mint, Side::Sell)) = self.open.remove(intent_id) {
            self.exiting.remove(&(wallet, mint));
        }
    }

    /// Whether a buy or position exists for `mint` in any wallet.
    #[must_use]
    pub fn involved(&self, mint: &Pubkey) -> bool {
        self.held.iter().any(|(_, m)| m == mint) || self.open.values().any(|(_, m, _)| m == mint)
    }

    /// Mints held, or being bought, by any wallet.
    #[must_use]
    pub fn open_positions(&self) -> usize {
        let mut mints: BTreeSet<&Pubkey> = self.held.iter().map(|(_, m)| m).collect();
        mints.extend(
            self.open
                .values()
                .filter(|(_, _, side)| *side == Side::Buy)
                .map(|(_, m, _)| m),
        );
        mints.len()
    }

    /// Exit intents for held positions whose rule fires, one per wallet
    /// holding the mint. A position the engine cannot price still honours
    /// time stops (its PnL is taken as flat, which fires neither take-profit
    /// nor stop-loss).
    pub fn exits(
        &mut self,
        strategy: &StrategyId,
        wallets: &[WalletId],
        policy: &ExitPolicy,
        caps: ExecutionCaps,
        view: &dyn crate::MarketView,
    ) -> Vec<SwapIntent> {
        let now = view.slot();
        let mut out = Vec::new();
        for (wallet, mint) in self.held.clone() {
            if self.exiting.contains(&(wallet, mint)) || !wallets.contains(&wallet) {
                continue;
            }
            let Some(position) = view.position(wallet, &mint) else {
                continue;
            };
            let Ok(units) = u64::try_from(position.units) else {
                continue;
            };
            let Some(pool) = view.pools_for_mint(&mint).into_iter().find(|f| f.tradable) else {
                continue;
            };
            let Some(quote) = view.quote(&pool.pool, Side::Sell, units, caps.slippage_bps) else {
                continue;
            };
            let pnl = pnl_bps(u128::from(quote.amount_out), position.cost_lamports).unwrap_or(0);
            let held_for = now.0.saturating_sub(position.opened_slot.0);
            if policy.should_exit(pnl, held_for).is_none() {
                continue;
            }
            // The wallet is part of the trigger: two wallets exiting the same
            // mint opened in the same slot are two intents.
            let mut key = Vec::with_capacity(45);
            key.extend_from_slice(mint.as_bytes());
            key.extend_from_slice(&position.opened_slot.0.to_le_bytes());
            key.push(0xE0);
            key.extend_from_slice(&wallet.0.to_le_bytes());
            let intent = swap_intent(
                strategy,
                wallet,
                mint,
                &quote,
                (pool.base_decimals, pool.quote_decimals),
                caps,
                Trigger {
                    key: &key,
                    slot: now,
                },
            );
            self.opened(&intent);
            out.push(intent);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cooldown_allows_the_first_action_then_suppresses() {
        let mut cooldown = Cooldown::new(10);
        assert!(cooldown.allow(Slot(100)));
        assert!(!cooldown.allow(Slot(100)));
        assert!(!cooldown.allow(Slot(109)));
        assert!(cooldown.allow(Slot(110)));
    }

    #[test]
    fn cooldown_reports_remaining_slots() {
        let mut cooldown = Cooldown::new(10);
        assert_eq!(cooldown.remaining(Slot(100)), 0);
        cooldown.allow(Slot(100));
        assert_eq!(cooldown.remaining(Slot(103)), 7);
        assert_eq!(cooldown.remaining(Slot(200)), 0);
    }

    #[test]
    fn a_reset_cooldown_allows_immediately() {
        let mut cooldown = Cooldown::new(50);
        cooldown.allow(Slot(10));
        cooldown.reset();
        assert!(cooldown.allow(Slot(11)));
    }

    #[test]
    fn cooldown_does_not_overflow_at_the_slot_ceiling() {
        let mut cooldown = Cooldown::new(u64::MAX);
        assert!(cooldown.allow(Slot(u64::MAX - 1)));
        assert!(!cooldown.allow(Slot(u64::MAX)));
    }

    #[test]
    fn proportional_sizing_scales_with_strength_and_respects_the_cap() {
        let sizing = ProportionalSizing;
        assert_eq!(sizing.size(10_000, 1_000), 1_000);
        assert_eq!(sizing.size(5_000, 1_000), 500);
        assert_eq!(sizing.size(0, 1_000), 0);
        assert_eq!(
            sizing.size(u16::MAX, 1_000),
            1_000,
            "strength above full must clamp, not overflow"
        );
    }

    #[test]
    fn take_profit_and_stop_loss_fire_on_their_own_side_only() {
        let policy = ExitPolicy::new(vec![
            ExitRule::TakeProfit { gain_bps: 2_000 },
            ExitRule::StopLoss { loss_bps: 1_000 },
        ]);
        assert_eq!(
            policy.should_exit(2_500, 0),
            Some(ExitRule::TakeProfit { gain_bps: 2_000 })
        );
        assert_eq!(
            policy.should_exit(-1_200, 0),
            Some(ExitRule::StopLoss { loss_bps: 1_000 })
        );
        assert_eq!(policy.should_exit(500, 0), None);
    }

    #[test]
    fn a_time_stop_fires_on_slots_held_alone() {
        let policy = ExitPolicy::new(vec![ExitRule::TimeStop { slots: 150 }]);
        assert_eq!(policy.should_exit(0, 149), None);
        assert_eq!(
            policy.should_exit(0, 150),
            Some(ExitRule::TimeStop { slots: 150 })
        );
    }

    #[test]
    fn rules_are_evaluated_in_order_so_precedence_is_predictable() {
        let policy = ExitPolicy::new(vec![
            ExitRule::StopLoss { loss_bps: 1_000 },
            ExitRule::TimeStop { slots: 1 },
        ]);
        assert_eq!(
            policy.should_exit(-5_000, 500),
            Some(ExitRule::StopLoss { loss_bps: 1_000 }),
            "the first matching rule wins"
        );
    }

    #[test]
    fn seen_is_bounded_and_forgets_oldest_first() {
        let mut seen = Seen::new(2);
        assert!(seen.insert(1));
        assert!(!seen.insert(1));
        assert!(seen.insert(2));
        assert!(seen.insert(3));
        assert!(!seen.contains(&1));
        assert!(seen.contains(&3));
    }

    #[test]
    fn window_budget_expires_old_spends() {
        let mut budget = WindowBudget::new(100, 1_000);
        budget.record("a", Slot(10), 600);
        assert_eq!(budget.remaining(&"a", Slot(50)), 400);
        assert_eq!(budget.remaining(&"a", Slot(110)), 1_000);
    }

    #[test]
    fn pnl_bps_is_relative_to_cost_and_unknown_without_one() {
        assert_eq!(pnl_bps(150, 100), Some(5_000));
        assert_eq!(pnl_bps(50, 100), Some(-5_000));
        assert_eq!(pnl_bps(1, 0), None);
    }

    #[test]
    fn no_rules_never_exits() {
        assert_eq!(ExitPolicy::default().should_exit(100_000, 100_000), None);
    }
}
