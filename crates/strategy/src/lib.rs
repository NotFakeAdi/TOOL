//! The strategy framework.
//!
//! Strategies may emit **intents and signals, and nothing else**. This crate
//! depends only on `tool-types` and `tool-errors`: there is no path from here
//! to a signer, a submission client, a wallet secret, or an RPC client, and
//! `cargo xtask check-deps` fails the build if one appears.
//!
//! Families split into two roles (ADR-023):
//! - **producers** (launch intelligence, whale/flow, wallet-following) emit
//!   signals
//! - **executors** (sniper, copy trading, momentum, arbitrage) emit intents
//!
//! The split is enforced, not documented: see [`StrategyOutput::validate`].

pub mod arb;
pub mod common;
pub mod copy;
pub mod flow;
pub mod following;
pub mod launch;
pub mod momentum;
pub mod sniper;
#[cfg(test)]
mod test_view;

use thiserror::Error;
use tool_types::{
    Certainty, Fill, IntentId, PoolFacts, PositionFacts, Pubkey, QuoteFacts, Side, Slot,
    StrategyId, SwapIntent, TokenFacts, WalletFacts, WalletId,
};

/// The strategy families the framework supports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StrategyKind {
    /// Buys new launches.
    Sniper,
    /// Mirrors another wallet's trades.
    CopyTrade,
    /// Trades price divergence between venues. Interface-only in Phase 0.
    Arbitrage,
    /// Trades derived price/volume signals.
    Momentum,
    /// Watches and scores wallets, producing leader lists.
    WalletFollowing,
    /// Scores launches and their creators.
    LaunchIntelligence,
    /// Watches large flows.
    WhaleFlow,
}

/// Whether a strategy produces signals or executes trades.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrategyRole {
    /// Emits signals only.
    Producer,
    /// Emits intents.
    Executor,
}

impl StrategyKind {
    /// The role this family has.
    #[must_use]
    pub const fn role(self) -> StrategyRole {
        match self {
            Self::Sniper | Self::CopyTrade | Self::Arbitrage | Self::Momentum => {
                StrategyRole::Executor
            }
            Self::WalletFollowing | Self::LaunchIntelligence | Self::WhaleFlow => {
                StrategyRole::Producer
            }
        }
    }
}

pub use tool_types::Mode;

/// What a strategy declares about itself at startup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StrategySpec {
    /// Its id.
    pub id: StrategyId,
    /// Its family.
    pub kind: StrategyKind,
    /// Its mode.
    pub mode: Mode,
    /// Events below this certainty are never delivered to it.
    pub min_certainty: Certainty,
    /// Whether it needs account state.
    pub needs_account_updates: bool,
    /// Wallets it may use. Empty for producers.
    pub wallets: Vec<WalletId>,
}

impl StrategySpec {
    /// The role implied by the family.
    #[must_use]
    pub const fn role(&self) -> StrategyRole {
        self.kind.role()
    }
}

/// Kinds of signal a producer can emit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SignalKind {
    /// A launch worth looking at.
    LaunchDetected,
    /// Unusually large flow.
    WhaleFlow,
    /// A tracked leader traded.
    LeaderTrade,
    /// Derived price/volume momentum.
    Momentum,
}

/// A producer's output, consumed by executors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signal {
    /// What kind.
    pub kind: SignalKind,
    /// Who produced it.
    pub source: StrategyId,
    /// What it is about (a mint, a pool or a wallet).
    pub subject: Pubkey,
    /// Slot it refers to.
    pub slot: Slot,
    /// Strength in basis points, so consumers can size or filter.
    pub strength_bps: u16,
}

/// A runtime change to what a strategy watches.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubscriptionDelta {
    /// Accounts to start watching.
    pub add_accounts: Vec<Pubkey>,
    /// Accounts to stop watching.
    pub remove_accounts: Vec<Pubkey>,
}

impl SubscriptionDelta {
    /// Whether this delta changes anything.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.add_accounts.is_empty() && self.remove_accounts.is_empty()
    }
}

/// Everything a strategy may return from a callback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StrategyOutput {
    /// Trade requests. Must be empty for a producer.
    pub intents: Vec<SwapIntent>,
    /// Signals. Emitted mainly by producers.
    pub signals: Vec<Signal>,
    /// Subscription changes.
    pub subscriptions: SubscriptionDelta,
}

/// A strategy broke its role contract.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum RoleViolation {
    /// A producer tried to trade.
    #[error(
        "producer strategy '{strategy}' emitted {count} intent(s); producers may only emit signals"
    )]
    ProducerEmittedIntents {
        /// The offending strategy.
        strategy: String,
        /// How many intents it tried to emit.
        count: usize,
    },
    /// An executor emitted an intent for a wallet it was not assigned.
    #[error("strategy '{strategy}' emitted an intent for unassigned wallet {wallet:?}")]
    WalletNotAssigned {
        /// The offending strategy.
        strategy: String,
        /// The wallet it reached for.
        wallet: WalletId,
    },
    /// A strategy that is off emitted something.
    #[error("strategy '{strategy}' is off but emitted output")]
    OutputWhileOff {
        /// The offending strategy.
        strategy: String,
    },
}

impl StrategyOutput {
    /// Check the output against the strategy's declared role and wallets.
    ///
    /// This is the mechanical half of the producer/executor split: a producer
    /// that emits an intent is a caught bug, not a silent behaviour change.
    ///
    /// # Errors
    /// [`RoleViolation`] describing what the strategy did wrong.
    pub fn validate(&self, spec: &StrategySpec) -> Result<(), RoleViolation> {
        if spec.mode == Mode::Off && !(self.intents.is_empty() && self.signals.is_empty()) {
            return Err(RoleViolation::OutputWhileOff {
                strategy: spec.id.0.clone(),
            });
        }
        if spec.role() == StrategyRole::Producer && !self.intents.is_empty() {
            return Err(RoleViolation::ProducerEmittedIntents {
                strategy: spec.id.0.clone(),
                count: self.intents.len(),
            });
        }
        for intent in &self.intents {
            if !spec.wallets.contains(&intent.wallet) {
                return Err(RoleViolation::WalletNotAssigned {
                    strategy: spec.id.0.clone(),
                    wallet: intent.wallet,
                });
            }
        }
        Ok(())
    }
}

/// A read-only view of the market a strategy may consult.
///
/// Everything here is a fact the engine resolved from chain state, the
/// ledger or intelligence. Accessors return `None` when the fact is not
/// known; a strategy must treat unknown as a reason not to act, never as
/// zero. The defaults return `None`, so a view that cannot answer says so.
pub trait MarketView {
    /// The slot the engine currently believes is current.
    fn slot(&self) -> Slot;

    /// Whether any wallet holds a position in a mint.
    fn holds_position(&self, mint: &Pubkey) -> bool;

    /// Slots between the newest slot the cluster has produced and the newest
    /// slot ingest has delivered. `None` when not measured.
    fn stream_lag_slots(&self) -> Option<u64> {
        None
    }

    /// Facts for a pool.
    fn pool(&self, _pool: &Pubkey) -> Option<PoolFacts> {
        None
    }

    /// Resolved pools trading a mint.
    fn pools_for_mint(&self, _mint: &Pubkey) -> Vec<PoolFacts> {
        Vec::new()
    }

    /// An exact-in quote against current state, with the guard at
    /// `slippage_bps`.
    fn quote(
        &self,
        _pool: &Pubkey,
        _side: Side,
        _amount_in: u64,
        _slippage_bps: u16,
    ) -> Option<QuoteFacts> {
        None
    }

    /// What intelligence knows about a token.
    fn token(&self, mint: &Pubkey) -> TokenFacts {
        TokenFacts {
            mint: *mint,
            ..TokenFacts::default()
        }
    }

    /// A wallet's position in a mint, from the ledger.
    fn position(&self, _wallet: WalletId, _mint: &Pubkey) -> Option<PositionFacts> {
        None
    }

    /// What the wallet graph knows about an external wallet.
    fn wallet(&self, _wallet: &Pubkey) -> Option<WalletFacts> {
        None
    }

    /// The cluster an external wallet belongs to, when the graph infers one.
    fn wallet_cluster(&self, _wallet: &Pubkey) -> Option<u64> {
        None
    }

    /// Lamports of rent a trade in `mint` must deposit for `wallet`'s token
    /// accounts: `Some(0)` when they exist, `None` when unknown.
    fn token_account_rent(&self, _wallet: WalletId, _mint: &Pubkey) -> Option<u64> {
        None
    }
}

/// A strategy.
///
/// Determinism is required: no clock reads, no system randomness, no I/O.
/// Time arrives as `on_tick(slot)`, randomness through an injected
/// [`tool_types::Rng`]. That is what makes replay and backtesting possible.
pub trait Strategy {
    /// What this strategy is.
    fn spec(&self) -> StrategySpec;

    /// Called once before any event. Returns the initial subscriptions.
    fn on_start(&mut self) -> SubscriptionDelta {
        SubscriptionDelta::default()
    }

    /// A normalized market event, already filtered by certainty.
    fn on_event(
        &mut self,
        event: &tool_types::MarketEvent,
        view: &dyn MarketView,
    ) -> StrategyOutput;

    /// A signal from a producer.
    fn on_signal(&mut self, _signal: &Signal, _view: &dyn MarketView) -> StrategyOutput {
        StrategyOutput::default()
    }

    /// A slot boundary, for time-based logic.
    fn on_tick(&mut self, _slot: Slot, _view: &dyn MarketView) -> StrategyOutput {
        StrategyOutput::default()
    }

    /// A fill for one of this strategy's intents.
    fn on_fill(&mut self, _fill: &Fill) {}

    /// An intent this strategy emitted was rejected before execution.
    ///
    /// Delivered so a strategy can stop retrying something that will keep
    /// being refused; rejections are recorded centrally either way.
    fn on_rejected(&mut self, _intent_id: &IntentId, _reason: &str) {}

    /// Named facts about the strategy's own state for operators (skip
    /// reasons, leader statistics). Empty unless a strategy has any.
    fn diagnostics(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

/// Count values by their debug name (for skip-reason diagnostics).
pub fn count_by_name<'a, T: std::fmt::Debug + 'a>(
    items: impl Iterator<Item = &'a T>,
) -> Vec<(String, String)> {
    let mut counts: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    for item in items {
        let name = format!("{item:?}");
        let name = name
            .split(['(', ' ', '{'])
            .next()
            .unwrap_or_default()
            .to_owned();
        *counts.entry(format!("skip.{name}")).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(k, v)| (k, v.to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_types::{Amount, Guard};

    struct NoView;
    impl MarketView for NoView {
        fn slot(&self) -> Slot {
            Slot(1)
        }
        fn holds_position(&self, _mint: &Pubkey) -> bool {
            false
        }
    }

    fn spec(kind: StrategyKind, mode: Mode, wallets: Vec<WalletId>) -> StrategySpec {
        StrategySpec {
            id: StrategyId("s1".to_owned()),
            kind,
            mode,
            min_certainty: Certainty::Processed,
            needs_account_updates: false,
            wallets,
        }
    }

    fn intent(wallet: u32) -> SwapIntent {
        SwapIntent {
            intent_id: IntentId::derive(&StrategyId("s1".to_owned()), b"t", 0, 0),
            strategy: StrategyId("s1".to_owned()),
            wallet: WalletId(wallet),
            base_mint: Pubkey::default(),
            pool: Pubkey::default(),
            side: Side::Buy,
            size: Amount::new(1_000, 9),
            guard: Guard::MinOut(Amount::new(900, 6)),
            max_slippage_bps: 300,
            trigger_slot: Slot(1),
            fee_cap: tool_types::Lamports::new(100_000),
            tip_cap: tool_types::Lamports::ZERO,
            group: None,
        }
    }

    #[test]
    fn families_map_to_the_right_roles() {
        assert_eq!(StrategyKind::Sniper.role(), StrategyRole::Executor);
        assert_eq!(StrategyKind::CopyTrade.role(), StrategyRole::Executor);
        assert_eq!(StrategyKind::Arbitrage.role(), StrategyRole::Executor);
        assert_eq!(StrategyKind::Momentum.role(), StrategyRole::Executor);
        assert_eq!(StrategyKind::WalletFollowing.role(), StrategyRole::Producer);
        assert_eq!(
            StrategyKind::LaunchIntelligence.role(),
            StrategyRole::Producer
        );
        assert_eq!(StrategyKind::WhaleFlow.role(), StrategyRole::Producer);
    }

    #[test]
    fn a_producer_emitting_an_intent_is_a_caught_violation() {
        let output = StrategyOutput {
            intents: vec![intent(1)],
            ..StrategyOutput::default()
        };
        let err = output
            .validate(&spec(
                StrategyKind::LaunchIntelligence,
                Mode::Paper,
                vec![WalletId(1)],
            ))
            .expect_err("producers must not trade");
        assert_eq!(
            err,
            RoleViolation::ProducerEmittedIntents {
                strategy: "s1".to_owned(),
                count: 1
            }
        );
    }

    #[test]
    fn a_producer_emitting_signals_is_fine() {
        let output = StrategyOutput {
            signals: vec![Signal {
                kind: SignalKind::LaunchDetected,
                source: StrategyId("s1".to_owned()),
                subject: Pubkey::default(),
                slot: Slot(1),
                strength_bps: 5_000,
            }],
            ..StrategyOutput::default()
        };
        assert!(
            output
                .validate(&spec(StrategyKind::LaunchIntelligence, Mode::Paper, vec![]))
                .is_ok()
        );
    }

    #[test]
    fn an_executor_cannot_trade_a_wallet_it_was_not_assigned() {
        let output = StrategyOutput {
            intents: vec![intent(7)],
            ..StrategyOutput::default()
        };
        let err = output
            .validate(&spec(StrategyKind::Sniper, Mode::Paper, vec![WalletId(1)]))
            .expect_err("must refuse an unassigned wallet");
        assert_eq!(
            err,
            RoleViolation::WalletNotAssigned {
                strategy: "s1".to_owned(),
                wallet: WalletId(7)
            }
        );
    }

    #[test]
    fn an_executor_with_its_assigned_wallet_is_fine() {
        let output = StrategyOutput {
            intents: vec![intent(1)],
            ..StrategyOutput::default()
        };
        assert!(
            output
                .validate(&spec(StrategyKind::Sniper, Mode::Paper, vec![WalletId(1)]))
                .is_ok()
        );
    }

    #[test]
    fn a_strategy_that_is_off_may_not_emit_anything() {
        let output = StrategyOutput {
            intents: vec![intent(1)],
            ..StrategyOutput::default()
        };
        let err = output
            .validate(&spec(StrategyKind::Sniper, Mode::Off, vec![WalletId(1)]))
            .expect_err("off means off");
        assert_eq!(
            err,
            RoleViolation::OutputWhileOff {
                strategy: "s1".to_owned()
            }
        );
    }

    #[test]
    fn empty_output_is_always_valid() {
        let output = StrategyOutput::default();
        assert!(
            output
                .validate(&spec(StrategyKind::Sniper, Mode::Off, vec![]))
                .is_ok()
        );
        assert!(
            output
                .validate(&spec(StrategyKind::WhaleFlow, Mode::Live, vec![]))
                .is_ok()
        );
    }

    #[test]
    fn the_default_callbacks_emit_nothing() {
        struct Silent;
        impl Strategy for Silent {
            fn spec(&self) -> StrategySpec {
                spec(StrategyKind::Sniper, Mode::Paper, vec![WalletId(1)])
            }
            fn on_event(
                &mut self,
                _event: &tool_types::MarketEvent,
                _view: &dyn MarketView,
            ) -> StrategyOutput {
                StrategyOutput::default()
            }
        }
        let mut strategy = Silent;
        assert_eq!(
            strategy.on_tick(Slot(1), &NoView),
            StrategyOutput::default()
        );
        assert!(strategy.on_start().is_empty());
    }
}
