//! The opportunity engine: what stands between strategy intents and
//! execution.
//!
//! ```text
//! candidates → validate → rank → dedupe/conflicts → risk reservation → approved
//! ```
//!
//! It never bypasses risk: the only way out as approved is a reservation the
//! risk engine granted. Atomic groups (arbitrage legs, multi-wallet bundles)
//! are approved whole or not at all; a partially reserved group releases
//! what it holds. A group may span wallets: each leg is reserved against its
//! own wallet.
//!
//! Ranking is deterministic and stated: exits before entries (reducing
//! exposure first), then configured strategy priority, then the older
//! trigger, then intent id. Two entries for the same wallet and mint in one
//! batch conflict, a group's legs included; the lower-ranked one is
//! rejected rather than stacked.

use std::collections::{BTreeMap, BTreeSet};

use tool_risk::{RejectReason, Reservation, RiskDecision, RiskEngine, RiskRequest, Settlement};
use tool_types::{IntentId, Mode, Pubkey, Side, StrategyId, SwapIntent, WalletId};

/// An intent offered for execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    /// The intent.
    pub intent: SwapIntent,
    /// Mode of the strategy that emitted it.
    pub mode: Mode,
}

/// Why a candidate did not become an approved trade.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rejection {
    /// Structurally invalid.
    Invalid(&'static str),
    /// Strategy is off.
    ModeOff,
    /// Same intent id offered twice (in this batch or already approved).
    Duplicate,
    /// Another candidate for the same wallet and mint ranked higher.
    Conflict {
        /// The candidate kept.
        kept: IntentId,
    },
    /// An atomic group is missing legs or mixes wallets.
    IncompleteGroup,
    /// Another leg of this atomic group was rejected.
    GroupLegRejected,
    /// The engine could not build the risk request (unknown balance, price).
    RiskInputs(String),
    /// Risk refused.
    Risk(RejectReason),
}

/// An approved trade: intent plus the reservation that holds its budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approved {
    /// The intent.
    pub intent: SwapIntent,
    /// Its reservation.
    pub reservation: Reservation,
}

/// The outcome of one batch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Batch {
    /// Approved, in execution order.
    pub approved: Vec<Approved>,
    /// Rejected, with reasons.
    pub rejected: Vec<(IntentId, Rejection)>,
}

/// Builds the risk request for an intent from engine state.
pub trait RiskInputs {
    /// The request.
    ///
    /// # Errors
    /// A description of the missing input; the candidate is rejected.
    fn request(&self, intent: &SwapIntent, mode: Mode) -> Result<RiskRequest, String>;
}

/// The opportunity engine.
#[derive(Debug, Default)]
pub struct OpportunityEngine {
    priorities: BTreeMap<StrategyId, u32>,
    approved_ids: BTreeSet<IntentId>,
}

fn validate(c: &Candidate) -> Result<(), Rejection> {
    if c.mode == Mode::Off {
        return Err(Rejection::ModeOff);
    }
    let i = &c.intent;
    if i.size.is_zero() {
        return Err(Rejection::Invalid("zero size"));
    }
    let guard = match i.guard {
        tool_types::Guard::MinOut(a) | tool_types::Guard::MaxIn(a) => a,
    };
    if guard.is_zero() {
        return Err(Rejection::Invalid(
            "zero guard: the trade would accept any price",
        ));
    }
    if i.max_slippage_bps > 10_000 {
        return Err(Rejection::Invalid("slippage above 100%"));
    }
    if i.pool == Pubkey::default() || i.base_mint == Pubkey::default() {
        return Err(Rejection::Invalid("no pool or mint"));
    }
    if let Some(g) = i.group
        && (g.count == 0 || g.index >= g.count)
    {
        return Err(Rejection::Invalid("group index out of range"));
    }
    Ok(())
}

impl OpportunityEngine {
    /// An engine with strategy priorities (higher first; unlisted are 0).
    #[must_use]
    pub fn new(priorities: BTreeMap<StrategyId, u32>) -> Self {
        Self {
            priorities,
            approved_ids: BTreeSet::new(),
        }
    }

    /// Forget approved ids older than the caller's retention (the engine
    /// calls this with ids whose attempts are terminal).
    pub fn forget(&mut self, ids: impl IntoIterator<Item = IntentId>) {
        for id in ids {
            self.approved_ids.remove(&id);
        }
    }

    fn rank_key(&self, c: &Candidate) -> (u8, std::cmp::Reverse<u32>, u64, IntentId) {
        (
            u8::from(c.intent.side == Side::Buy),
            std::cmp::Reverse(
                self.priorities
                    .get(&c.intent.strategy)
                    .copied()
                    .unwrap_or(0),
            ),
            c.intent.trigger_slot.0,
            c.intent.intent_id,
        )
    }

    /// Process one batch.
    pub fn process(
        &mut self,
        candidates: Vec<Candidate>,
        inputs: &dyn RiskInputs,
        risk: &mut dyn RiskEngine,
    ) -> Batch {
        let mut batch = Batch::default();
        let mut seen = BTreeSet::new();
        let mut valid = Vec::new();
        for c in candidates {
            let id = c.intent.intent_id;
            if self.approved_ids.contains(&id) || !seen.insert(id) {
                batch.rejected.push((id, Rejection::Duplicate));
                continue;
            }
            match validate(&c) {
                Ok(()) => valid.push(c),
                Err(r) => batch.rejected.push((id, r)),
            }
        }

        // Groups: complete, contiguous legs; else all rejected.
        let mut groups: BTreeMap<IntentId, Vec<Candidate>> = BTreeMap::new();
        let mut singles = Vec::new();
        for c in valid {
            match c.intent.group {
                Some(g) => groups.entry(g.group).or_default().push(c),
                None => singles.push(c),
            }
        }
        let mut units: Vec<Vec<Candidate>> = singles.into_iter().map(|c| vec![c]).collect();
        for (_, mut legs) in groups {
            legs.sort_by_key(|c| c.intent.group.map_or(0, |g| g.index));
            let count = legs[0].intent.group.map_or(0, |g| g.count);
            let complete = usize::from(count) == legs.len()
                && legs.iter().enumerate().all(|(i, c)| {
                    c.intent
                        .group
                        .is_some_and(|g| usize::from(g.index) == i && g.count == count)
                });
            if complete {
                units.push(legs);
            } else {
                for c in legs {
                    batch
                        .rejected
                        .push((c.intent.intent_id, Rejection::IncompleteGroup));
                }
            }
        }

        // Rank units by their first leg.
        units.sort_by_key(|u| self.rank_key(&u[0]));

        // Conflicts: one entry per (wallet, mint) per batch. Exits never
        // conflict with each other away (selling what is held is idempotent
        // per position at the strategy level), but an entry after an exit
        // for the same pair in the same batch is refused.
        let mut claimed: BTreeMap<(WalletId, Pubkey), IntentId> = BTreeMap::new();
        for unit in units {
            let clash = unit.iter().find_map(|c| {
                (c.intent.side == Side::Buy)
                    .then(|| claimed.get(&(c.intent.wallet, c.intent.base_mint)))
                    .flatten()
                    .copied()
            });
            if let Some(kept) = clash {
                for c in &unit {
                    batch
                        .rejected
                        .push((c.intent.intent_id, Rejection::Conflict { kept }));
                }
                continue;
            }
            let mut held: Vec<Approved> = Vec::new();
            let mut failure = None;
            for c in &unit {
                let request = match inputs.request(&c.intent, c.mode) {
                    Ok(r) => r,
                    Err(e) => {
                        failure = Some((c.intent.intent_id, Rejection::RiskInputs(e)));
                        break;
                    }
                };
                match risk.evaluate(&request) {
                    RiskDecision::Approved(reservation) => held.push(Approved {
                        intent: c.intent.clone(),
                        reservation,
                    }),
                    RiskDecision::Rejected(reason) => {
                        failure = Some((c.intent.intent_id, Rejection::Risk(reason)));
                        break;
                    }
                }
            }
            if let Some((id, reason)) = failure {
                for a in held {
                    risk.release(a.reservation.id, Settlement::default());
                }
                for c in &unit {
                    if c.intent.intent_id == id {
                        batch.rejected.push((id, reason.clone()));
                    } else {
                        batch
                            .rejected
                            .push((c.intent.intent_id, Rejection::GroupLegRejected));
                    }
                }
                continue;
            }
            for a in held {
                claimed.insert((a.intent.wallet, a.intent.base_mint), a.intent.intent_id);
                self.approved_ids.insert(a.intent.intent_id);
                batch.approved.push(a);
            }
        }
        batch
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_risk::{Direction, LimitEngine, RiskLimits};
    use tool_types::{Amount, Guard, Lamports, LegOf, Slot};

    fn intent(strategy: &str, wallet: u32, mint: u8, side: Side, n: u8) -> SwapIntent {
        let s = StrategyId(strategy.into());
        SwapIntent {
            intent_id: IntentId::derive(&s, &[n, mint], 0, 0),
            strategy: s,
            wallet: WalletId(wallet),
            base_mint: Pubkey::new([mint; 32]),
            pool: Pubkey::new([mint.wrapping_add(100); 32]),
            side,
            size: Amount::new(10_000_000, 9),
            guard: Guard::MinOut(Amount::new(1, 6)),
            max_slippage_bps: 100,
            trigger_slot: Slot(10),
            fee_cap: Lamports::new(10_000),
            tip_cap: Lamports::ZERO,
            group: None,
        }
    }

    struct Inputs;
    impl RiskInputs for Inputs {
        fn request(&self, i: &SwapIntent, mode: Mode) -> Result<RiskRequest, String> {
            if i.base_mint == Pubkey::new([13; 32]) {
                return Err("wallet balance unknown".into());
            }
            Ok(RiskRequest {
                intent_id: i.intent_id,
                strategy: i.strategy.clone(),
                mode,
                wallet: i.wallet,
                mint: i.base_mint,
                direction: match i.side {
                    Side::Buy => Direction::Entry,
                    Side::Sell => Direction::Exit,
                },
                worst_case: Lamports::new(i.size.raw()),
                max_fee: i.fee_cap,
                tip: i.tip_cap,
                transfer_fees: Lamports::ZERO,
                safety_blocked: false,
                wallet_balance: Lamports::new(10_000_000_000),
                slot: Slot(10),
                day: 0,
            })
        }
    }

    fn risk() -> LimitEngine {
        LimitEngine::new(RiskLimits::canary())
    }

    fn c(intent: SwapIntent) -> Candidate {
        Candidate {
            intent,
            mode: Mode::Paper,
        }
    }

    #[test]
    fn exits_rank_first_and_conflicting_entries_are_refused() {
        let mut e = OpportunityEngine::new(BTreeMap::from([(StrategyId("copy".into()), 5)]));
        let mut r = risk();
        let sniper_buy = intent("sniper", 1, 1, Side::Buy, 1);
        let copy_buy = intent("copy", 1, 1, Side::Buy, 2);
        let exit = intent("sniper", 1, 2, Side::Sell, 3);
        let b = e.process(
            vec![c(sniper_buy.clone()), c(copy_buy.clone()), c(exit.clone())],
            &Inputs,
            &mut r,
        );
        let order: Vec<IntentId> = b.approved.iter().map(|a| a.intent.intent_id).collect();
        assert_eq!(order, vec![exit.intent_id, copy_buy.intent_id]);
        assert_eq!(
            b.rejected,
            vec![(
                sniper_buy.intent_id,
                Rejection::Conflict {
                    kept: copy_buy.intent_id
                }
            )]
        );
        let again = e.process(vec![c(copy_buy.clone())], &Inputs, &mut r);
        assert_eq!(
            again.rejected,
            vec![(copy_buy.intent_id, Rejection::Duplicate)]
        );
    }

    #[test]
    fn invalid_and_off_candidates_never_reach_risk() {
        let mut e = OpportunityEngine::default();
        let mut r = risk();
        let mut zero_guard = intent("s", 1, 1, Side::Buy, 1);
        zero_guard.guard = Guard::MinOut(Amount::new(0, 6));
        let off = Candidate {
            intent: intent("s", 1, 2, Side::Buy, 2),
            mode: Mode::Off,
        };
        let missing = intent("s", 1, 13, Side::Buy, 3);
        let b = e.process(
            vec![c(zero_guard), off, c(missing.clone())],
            &Inputs,
            &mut r,
        );
        assert!(b.approved.is_empty());
        assert_eq!(b.rejected.len(), 3);
        assert_eq!(b.rejected[1].1, Rejection::ModeOff);
        assert_eq!(
            b.rejected[2],
            (
                missing.intent_id,
                Rejection::RiskInputs("wallet balance unknown".into())
            )
        );
        assert_eq!(r.open_count(), 0);
    }

    fn group(n: u8, count: u8, legs: &[u8]) -> Vec<Candidate> {
        let g = IntentId::derive(&StrategyId("arb".into()), &[n], 9, 0);
        legs.iter()
            .map(|&i| {
                let mut x = intent(
                    "arb",
                    4,
                    7,
                    if i == 0 { Side::Buy } else { Side::Sell },
                    n * 10 + i,
                );
                x.group = Some(LegOf {
                    group: g,
                    index: i,
                    count,
                });
                c(x)
            })
            .collect()
    }

    #[test]
    fn atomic_groups_are_approved_whole_or_not_at_all() {
        let mut e = OpportunityEngine::default();
        let mut r = risk();
        let b = e.process(group(1, 2, &[1, 0]), &Inputs, &mut r);
        assert_eq!(b.approved.len(), 2);
        assert_eq!(b.approved[0].intent.group.unwrap().index, 0);

        let b = e.process(group(2, 2, &[0]), &Inputs, &mut r);
        assert_eq!(
            b.rejected,
            vec![(b.rejected[0].0, Rejection::IncompleteGroup)]
        );

        // Second leg refused by risk: the first leg's hold is released.
        let mut tight = RiskLimits::canary();
        tight.max_open_reservations = 1;
        let mut r = LimitEngine::new(tight);
        let b = e.process(group(3, 2, &[0, 1]), &Inputs, &mut r);
        assert!(b.approved.is_empty());
        assert!(
            b.rejected
                .iter()
                .any(|(_, x)| *x == Rejection::GroupLegRejected)
        );
        assert_eq!(r.open_count(), 0);
    }

    #[test]
    fn a_group_may_span_wallets_and_its_entries_do_not_stack() {
        let mut e = OpportunityEngine::default();
        let mut r = risk();
        let g = IntentId::derive(&StrategyId("sniper".into()), &[1], 0, 0);
        let legs: Vec<Candidate> = [4u32, 5]
            .iter()
            .enumerate()
            .map(|(i, &wallet)| {
                let mut x = intent(
                    "sniper",
                    wallet,
                    7,
                    Side::Buy,
                    40 + u8::try_from(i).unwrap(),
                );
                x.group = Some(LegOf {
                    group: g,
                    index: u8::try_from(i).unwrap(),
                    count: 2,
                });
                c(x)
            })
            .collect();
        let b = e.process(legs.clone(), &Inputs, &mut r);
        assert_eq!(b.approved.len(), 2, "{:?}", b.rejected);
        assert_eq!(
            b.approved
                .iter()
                .map(|a| a.intent.wallet)
                .collect::<Vec<_>>(),
            vec![WalletId(4), WalletId(5)],
            "each leg keeps its own wallet and reservation"
        );
        assert_eq!(r.open_count(), 2);

        // A higher-ranked single entry for one of the group's pairs, in the
        // same batch: the group is refused whole rather than stacked.
        let mut e = OpportunityEngine::default();
        let mut r = risk();
        let mut single = intent("sniper", 5, 7, Side::Buy, 1);
        single.trigger_slot = Slot(0);
        let mut batch = vec![c(single)];
        batch.extend(legs);
        let b = e.process(batch, &Inputs, &mut r);
        assert_eq!(b.approved.len(), 1);
        assert!(b.approved[0].intent.group.is_none());
        assert_eq!(
            b.rejected
                .iter()
                .filter(|(_, x)| matches!(x, Rejection::Conflict { .. }))
                .count(),
            2
        );
        assert_eq!(r.open_count(), 1, "nothing held for the refused group");
    }
}
