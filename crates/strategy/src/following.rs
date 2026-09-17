//! Wallet following: a producer. When a wallet whose observed record meets
//! the bar trades, emit a `LeaderTrade` signal naming the wallet. Copy
//! trading may adopt it as a leader. It never trades.
//!
//! The record is the wallet graph's facts (closed round trips, wins,
//! realized PnL), not a score; a wallet without a closed round trip has no
//! realized PnL and is never followed.

use std::collections::BTreeMap;

use tool_types::{MarketEvent, MarketPayload, Mode, Pubkey, Slot, StrategyId, WalletClass};

use crate::{MarketView, Signal, SignalKind, Strategy, StrategyKind, StrategyOutput, StrategySpec};

/// Following configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FollowingConfig {
    /// Strategy id.
    pub id: StrategyId,
    /// Mode.
    pub mode: Mode,
    /// Closed round trips needed.
    pub min_closed: u32,
    /// Win rate needed, bps of closed round trips.
    pub min_win_rate_bps: u16,
    /// Realized PnL needed, lamports.
    pub min_realized_pnl: i128,
    /// Behaviour classes followed.
    pub classes: Vec<WalletClass>,
    /// Slots between signals for one wallet.
    pub resignal_slots: u64,
}

/// The follower.
pub struct WalletFollowing {
    config: FollowingConfig,
    last: BTreeMap<Pubkey, Slot>,
}

impl WalletFollowing {
    /// A follower.
    #[must_use]
    pub const fn new(config: FollowingConfig) -> Self {
        Self {
            config,
            last: BTreeMap::new(),
        }
    }
}

impl Strategy for WalletFollowing {
    fn spec(&self) -> StrategySpec {
        StrategySpec {
            id: self.config.id.clone(),
            kind: StrategyKind::WalletFollowing,
            mode: self.config.mode,
            min_certainty: tool_types::Certainty::Confirmed,
            needs_account_updates: false,
            wallets: Vec::new(),
        }
    }

    fn diagnostics(&self) -> Vec<(String, String)> {
        vec![("wallets_signalled".to_owned(), self.last.len().to_string())]
    }

    fn on_event(&mut self, event: &MarketEvent, view: &dyn MarketView) -> StrategyOutput {
        let mut out = StrategyOutput::default();
        if self.config.mode == Mode::Off {
            return out;
        }
        let MarketPayload::Swap { trader, .. } = &event.payload else {
            return out;
        };
        let Some(f) = view.wallet(trader) else {
            return out;
        };
        let c = &self.config;
        let Some(pnl) = f.realized_pnl_lamports else {
            return out;
        };
        if f.closed < c.min_closed
            || u64::from(f.wins) * 10_000 < u64::from(c.min_win_rate_bps) * u64::from(f.closed)
            || pnl < c.min_realized_pnl
            || !c.classes.contains(&f.class)
        {
            return out;
        }
        let slot = event.provenance.slot;
        if self
            .last
            .get(trader)
            .is_some_and(|l| slot.0 < l.0.saturating_add(c.resignal_slots))
        {
            return out;
        }
        self.last.insert(*trader, slot);
        out.signals.push(Signal {
            kind: SignalKind::LeaderTrade,
            source: c.id.clone(),
            subject: *trader,
            slot,
            strength_bps: u16::try_from(u64::from(f.wins) * 10_000 / u64::from(f.closed.max(1)))
                .unwrap_or(10_000),
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_view::{FakeView, swap};
    use tool_types::WalletFacts;

    const W: Pubkey = Pubkey::new([30; 32]);

    fn facts(closed: u32, wins: u32, pnl: Option<i128>) -> WalletFacts {
        WalletFacts {
            wallet: W,
            trades: closed * 2,
            closed,
            wins,
            realized_pnl_lamports: pnl,
            closed_cost_lamports: 1,
            mean_hold_slots: Some(10),
            last_trade_slot: Some(Slot(1)),
            class: WalletClass::Scalper,
        }
    }

    fn follower() -> WalletFollowing {
        WalletFollowing::new(FollowingConfig {
            id: StrategyId("follow".into()),
            mode: Mode::Paper,
            min_closed: 10,
            min_win_rate_bps: 6_000,
            min_realized_pnl: 1_000_000_000,
            classes: vec![WalletClass::Scalper],
            resignal_slots: 100,
        })
    }

    #[test]
    fn only_wallets_with_a_proven_record_are_followed() {
        let mint = Pubkey::new([1; 32]);
        let cases = [
            (facts(10, 7, Some(2_000_000_000)), 1),
            (facts(9, 9, Some(2_000_000_000)), 0),
            (facts(10, 5, Some(2_000_000_000)), 0),
            (facts(10, 7, Some(1)), 0),
            (facts(10, 7, None), 0),
        ];
        for (i, (f, want)) in cases.into_iter().enumerate() {
            let mut v = FakeView::new(100);
            v.wallets.insert(W, f);
            let mut s = follower();
            let out = s.on_event(&swap(W, mint, true, 1, 1, 100, i as u64), &v);
            assert_eq!(out.signals.len(), want, "case {i}");
            assert!(out.validate(&s.spec()).is_ok());
        }
        let mut v = FakeView::new(100);
        v.wallets.insert(W, facts(10, 7, Some(2_000_000_000)));
        let mut s = follower();
        assert_eq!(
            s.on_event(&swap(W, mint, true, 1, 1, 100, 1), &v)
                .signals
                .len(),
            1
        );
        assert!(
            s.on_event(&swap(W, mint, true, 1, 1, 150, 2), &v)
                .signals
                .is_empty()
        );
        assert_eq!(
            s.on_event(&swap(W, mint, true, 1, 1, 200, 3), &v)
                .signals
                .len(),
            1
        );
    }
}
