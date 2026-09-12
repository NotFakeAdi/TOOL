//! Pre-trade risk and the reservation model.
//!
//! The reservation model is what makes duplicate execution survivable: an
//! attempt holds its **worst case** until it reaches a terminal state, so even
//! if a bug produced a second attempt for the same intent, both landing could
//! not exceed a limit.
//!
//! Every limit here is in lamports or a plain count. No compute units, no
//! micro-lamports: fee caps keep their meaning across transaction formats
//! (ADR-027), which is why this crate has no dependency on the format layer.

use std::collections::{HashMap, HashSet};

use thiserror::Error;
use tool_types::{IntentId, Lamports, WalletId};

/// Caps enforced before signing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RiskLimits {
    /// Maximum notional a single transaction may commit.
    pub max_notional_per_tx: Lamports,
    /// Maximum exposure one wallet may hold, including in-flight attempts.
    pub max_exposure_per_wallet: Lamports,
    /// Maximum exposure across every wallet.
    pub max_total_exposure: Lamports,
    /// Maximum base + priority fee per transaction.
    pub max_fee_per_tx: Lamports,
    /// Maximum tip per transaction.
    pub max_tip_per_tx: Lamports,
    /// Maximum simultaneous open reservations.
    pub max_open_reservations: u32,
}

impl RiskLimits {
    /// Small defaults, sized for a canary rather than for trading.
    ///
    /// 0.05 SOL per transaction; a bug costs a coffee, not a week.
    #[must_use]
    pub const fn canary() -> Self {
        Self {
            max_notional_per_tx: Lamports::new(50_000_000),
            max_exposure_per_wallet: Lamports::new(250_000_000),
            max_total_exposure: Lamports::new(500_000_000),
            max_fee_per_tx: Lamports::new(500_000),
            max_tip_per_tx: Lamports::new(2_000_000),
            max_open_reservations: 5,
        }
    }
}

/// Identifies a reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReservationId(pub u64);

/// A hold on capacity, live until the attempt reaches a terminal state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reservation {
    /// Its id.
    pub id: ReservationId,
    /// The intent it belongs to.
    pub intent_id: IntentId,
    /// The wallet whose capacity is held.
    pub wallet: WalletId,
    /// Worst-case notional this attempt could commit.
    pub worst_case: Lamports,
}

/// A request for approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RiskRequest {
    /// The intent being approved.
    pub intent_id: IntentId,
    /// Wallet that would execute it.
    pub wallet: WalletId,
    /// Worst-case notional.
    pub worst_case: Lamports,
    /// Fee the plan expects to pay.
    pub expected_fee: Lamports,
    /// Tip the plan expects to pay.
    pub expected_tip: Lamports,
}

/// Why a request was refused.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum RejectReason {
    /// The kill switch is engaged.
    #[error("kill switch engaged")]
    KillSwitchEngaged,
    /// Above the per-transaction notional cap.
    #[error("notional {requested} exceeds per-transaction cap {cap}")]
    PerTxCap {
        /// Requested notional.
        requested: u64,
        /// The cap.
        cap: u64,
    },
    /// Above the wallet's exposure cap, counting in-flight attempts.
    #[error("wallet exposure would reach {would_be}, cap is {cap}")]
    WalletCap {
        /// Resulting exposure.
        would_be: u64,
        /// The cap.
        cap: u64,
    },
    /// Above the total exposure cap.
    #[error("total exposure would reach {would_be}, cap is {cap}")]
    TotalCap {
        /// Resulting exposure.
        would_be: u64,
        /// The cap.
        cap: u64,
    },
    /// Fee above cap.
    #[error("fee {requested} exceeds cap {cap}")]
    FeeCap {
        /// Requested fee.
        requested: u64,
        /// The cap.
        cap: u64,
    },
    /// Tip above cap.
    #[error("tip {requested} exceeds cap {cap}")]
    TipCap {
        /// Requested tip.
        requested: u64,
        /// The cap.
        cap: u64,
    },
    /// This intent already holds a reservation.
    #[error("intent already has a live reservation")]
    DuplicateIntent,
    /// Too many open reservations.
    #[error("{open} open reservations, maximum is {cap}")]
    TooManyOpen {
        /// Currently open.
        open: u32,
        /// The cap.
        cap: u32,
    },
}

/// The outcome of a risk check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RiskDecision {
    /// Approved, with the hold that was placed.
    Approved(Reservation),
    /// Refused, with the reason. Recorded, never silently resized.
    Rejected(RejectReason),
}

/// Pre-trade risk.
pub trait RiskEngine {
    /// Evaluate a request.
    fn evaluate(&mut self, request: &RiskRequest) -> RiskDecision;

    /// Release a reservation once its attempt is terminal.
    fn release(&mut self, id: ReservationId) -> bool;
}

/// Limit-based engine with a reservation ledger.
#[derive(Debug)]
pub struct LimitEngine {
    limits: RiskLimits,
    reservations: HashMap<ReservationId, Reservation>,
    live_intents: HashSet<IntentId>,
    per_wallet: HashMap<WalletId, u64>,
    total: u64,
    kill_switch: bool,
    next_id: u64,
}

impl LimitEngine {
    /// New engine with the given limits.
    #[must_use]
    pub fn new(limits: RiskLimits) -> Self {
        Self {
            limits,
            reservations: HashMap::new(),
            live_intents: HashSet::new(),
            per_wallet: HashMap::new(),
            total: 0,
            kill_switch: false,
            next_id: 1,
        }
    }

    /// Engage the kill switch. Nothing un-engages itself.
    pub fn engage_kill_switch(&mut self) {
        self.kill_switch = true;
    }

    /// Release the kill switch. Deliberately explicit and manual.
    pub fn release_kill_switch(&mut self) {
        self.kill_switch = false;
    }

    /// Whether the kill switch is engaged.
    #[must_use]
    pub const fn kill_switch_engaged(&self) -> bool {
        self.kill_switch
    }

    /// Exposure held for one wallet.
    #[must_use]
    pub fn wallet_exposure(&self, wallet: WalletId) -> Lamports {
        Lamports::new(self.per_wallet.get(&wallet).copied().unwrap_or(0))
    }

    /// Exposure held across all wallets.
    #[must_use]
    pub const fn total_exposure(&self) -> Lamports {
        Lamports::new(self.total)
    }

    /// How many reservations are live.
    #[must_use]
    pub fn open_count(&self) -> u32 {
        u32::try_from(self.reservations.len()).unwrap_or(u32::MAX)
    }
}

impl RiskEngine for LimitEngine {
    fn evaluate(&mut self, request: &RiskRequest) -> RiskDecision {
        if self.kill_switch {
            return RiskDecision::Rejected(RejectReason::KillSwitchEngaged);
        }
        if self.live_intents.contains(&request.intent_id) {
            return RiskDecision::Rejected(RejectReason::DuplicateIntent);
        }

        let open = self.open_count();
        if open >= self.limits.max_open_reservations {
            return RiskDecision::Rejected(RejectReason::TooManyOpen {
                open,
                cap: self.limits.max_open_reservations,
            });
        }

        let requested = request.worst_case.get();
        if requested > self.limits.max_notional_per_tx.get() {
            return RiskDecision::Rejected(RejectReason::PerTxCap {
                requested,
                cap: self.limits.max_notional_per_tx.get(),
            });
        }
        if request.expected_fee.get() > self.limits.max_fee_per_tx.get() {
            return RiskDecision::Rejected(RejectReason::FeeCap {
                requested: request.expected_fee.get(),
                cap: self.limits.max_fee_per_tx.get(),
            });
        }
        if request.expected_tip.get() > self.limits.max_tip_per_tx.get() {
            return RiskDecision::Rejected(RejectReason::TipCap {
                requested: request.expected_tip.get(),
                cap: self.limits.max_tip_per_tx.get(),
            });
        }

        // In-flight attempts count at worst case: this is the check that makes
        // a second concurrent attempt safe rather than merely unlikely.
        let wallet_held = self.per_wallet.get(&request.wallet).copied().unwrap_or(0);
        let wallet_would_be = wallet_held.saturating_add(requested);
        if wallet_would_be > self.limits.max_exposure_per_wallet.get() {
            return RiskDecision::Rejected(RejectReason::WalletCap {
                would_be: wallet_would_be,
                cap: self.limits.max_exposure_per_wallet.get(),
            });
        }
        let total_would_be = self.total.saturating_add(requested);
        if total_would_be > self.limits.max_total_exposure.get() {
            return RiskDecision::Rejected(RejectReason::TotalCap {
                would_be: total_would_be,
                cap: self.limits.max_total_exposure.get(),
            });
        }

        let reservation = Reservation {
            id: ReservationId(self.next_id),
            intent_id: request.intent_id,
            wallet: request.wallet,
            worst_case: request.worst_case,
        };
        self.next_id += 1;
        self.reservations.insert(reservation.id, reservation);
        self.live_intents.insert(request.intent_id);
        self.per_wallet.insert(request.wallet, wallet_would_be);
        self.total = total_would_be;
        RiskDecision::Approved(reservation)
    }

    fn release(&mut self, id: ReservationId) -> bool {
        let Some(reservation) = self.reservations.remove(&id) else {
            return false;
        };
        self.live_intents.remove(&reservation.intent_id);
        let held = self.per_wallet.entry(reservation.wallet).or_insert(0);
        *held = held.saturating_sub(reservation.worst_case.get());
        self.total = self.total.saturating_sub(reservation.worst_case.get());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use tool_types::StrategyId;

    fn intent(n: u16) -> IntentId {
        IntentId::derive(&StrategyId("s".to_owned()), b"trigger", n, 0)
    }

    fn request(n: u16, wallet: u32, worst_case: u64) -> RiskRequest {
        RiskRequest {
            intent_id: intent(n),
            wallet: WalletId(wallet),
            worst_case: Lamports::new(worst_case),
            expected_fee: Lamports::new(5_000),
            expected_tip: Lamports::ZERO,
        }
    }

    fn engine() -> LimitEngine {
        LimitEngine::new(RiskLimits::canary())
    }

    #[test]
    fn a_request_within_every_limit_is_approved() {
        let mut engine = engine();
        let decision = engine.evaluate(&request(0, 1, 10_000_000));
        assert!(
            matches!(decision, RiskDecision::Approved(_)),
            "got {decision:?}"
        );
        assert_eq!(engine.total_exposure().get(), 10_000_000);
        assert_eq!(engine.wallet_exposure(WalletId(1)).get(), 10_000_000);
    }

    #[test]
    fn the_kill_switch_refuses_everything() {
        let mut engine = engine();
        engine.engage_kill_switch();
        assert_eq!(
            engine.evaluate(&request(0, 1, 1)),
            RiskDecision::Rejected(RejectReason::KillSwitchEngaged)
        );
        assert!(engine.kill_switch_engaged());
    }

    #[test]
    fn the_same_intent_cannot_hold_two_reservations() {
        let mut engine = engine();
        assert!(matches!(
            engine.evaluate(&request(0, 1, 1_000)),
            RiskDecision::Approved(_)
        ));
        assert_eq!(
            engine.evaluate(&request(0, 1, 1_000)),
            RiskDecision::Rejected(RejectReason::DuplicateIntent)
        );
    }

    #[test]
    fn releasing_frees_capacity_and_allows_the_intent_again() {
        let mut engine = engine();
        let RiskDecision::Approved(reservation) = engine.evaluate(&request(0, 1, 50_000_000))
        else {
            panic!("should approve");
        };
        assert!(engine.release(reservation.id));
        assert_eq!(engine.total_exposure().get(), 0);
        assert_eq!(engine.open_count(), 0);
        assert!(matches!(
            engine.evaluate(&request(0, 1, 50_000_000)),
            RiskDecision::Approved(_)
        ));
    }

    #[test]
    fn releasing_an_unknown_reservation_is_reported_not_silently_ignored() {
        let mut engine = engine();
        assert!(!engine.release(ReservationId(999)));
    }

    #[test]
    fn per_transaction_cap_is_enforced() {
        let mut engine = engine();
        let decision = engine.evaluate(&request(0, 1, 50_000_001));
        assert_eq!(
            decision,
            RiskDecision::Rejected(RejectReason::PerTxCap {
                requested: 50_000_001,
                cap: 50_000_000
            })
        );
    }

    #[test]
    fn in_flight_reservations_count_towards_the_wallet_cap() {
        // Five attempts of 50_000_000 would reach 250_000_000, which is the
        // wallet cap; the sixth must be refused even though each is individually
        // within the per-transaction cap.
        let mut engine = LimitEngine::new(RiskLimits {
            max_open_reservations: 100,
            ..RiskLimits::canary()
        });
        for n in 0..5 {
            assert!(
                matches!(
                    engine.evaluate(&request(n, 1, 50_000_000)),
                    RiskDecision::Approved(_)
                ),
                "attempt {n} should fit"
            );
        }
        let decision = engine.evaluate(&request(5, 1, 50_000_000));
        assert_eq!(
            decision,
            RiskDecision::Rejected(RejectReason::WalletCap {
                would_be: 300_000_000,
                cap: 250_000_000
            })
        );
    }

    #[test]
    fn total_exposure_is_capped_across_wallets() {
        let mut engine = LimitEngine::new(RiskLimits {
            max_open_reservations: 100,
            ..RiskLimits::canary()
        });
        // Two wallets, each within its own cap, together exceeding the total.
        for n in 0..5 {
            engine.evaluate(&request(n, 1, 50_000_000));
        }
        for n in 5..10 {
            engine.evaluate(&request(n, 2, 50_000_000));
        }
        let decision = engine.evaluate(&request(10, 3, 50_000_000));
        assert_eq!(
            decision,
            RiskDecision::Rejected(RejectReason::TotalCap {
                would_be: 550_000_000,
                cap: 500_000_000
            })
        );
    }

    #[test]
    fn fee_and_tip_caps_are_enforced() {
        let mut engine = engine();
        let mut over_fee = request(0, 1, 1_000);
        over_fee.expected_fee = Lamports::new(500_001);
        assert_eq!(
            engine.evaluate(&over_fee),
            RiskDecision::Rejected(RejectReason::FeeCap {
                requested: 500_001,
                cap: 500_000
            })
        );

        let mut over_tip = request(1, 1, 1_000);
        over_tip.expected_tip = Lamports::new(2_000_001);
        assert_eq!(
            engine.evaluate(&over_tip),
            RiskDecision::Rejected(RejectReason::TipCap {
                requested: 2_000_001,
                cap: 2_000_000
            })
        );
    }

    #[test]
    fn open_reservation_count_is_capped() {
        let mut engine = engine();
        for n in 0..5 {
            assert!(matches!(
                engine.evaluate(&request(n, 1, 1_000)),
                RiskDecision::Approved(_)
            ));
        }
        assert_eq!(
            engine.evaluate(&request(5, 1, 1_000)),
            RiskDecision::Rejected(RejectReason::TooManyOpen { open: 5, cap: 5 })
        );
    }

    proptest! {
        /// The property the whole model exists for: whatever sequence of
        /// approvals and releases happens, held exposure never exceeds a cap.
        #[test]
        fn no_sequence_of_requests_can_exceed_the_caps(
            operations in proptest::collection::vec((0u16..40, 1u32..4, 0u64..60_000_000, any::<bool>()), 1..200)
        ) {
            let limits = RiskLimits { max_open_reservations: 1_000, ..RiskLimits::canary() };
            let mut engine = LimitEngine::new(limits);
            let mut granted: Vec<ReservationId> = Vec::new();

            for (n, wallet, worst_case, release_one) in operations {
                if release_one
                    && let Some(id) = granted.pop()
                {
                    engine.release(id);
                }
                if let RiskDecision::Approved(reservation) = engine.evaluate(&request(n, wallet, worst_case)) {
                    granted.push(reservation.id);
                }

                prop_assert!(
                    engine.total_exposure().get() <= limits.max_total_exposure.get(),
                    "total exposure {} exceeded cap {}",
                    engine.total_exposure().get(),
                    limits.max_total_exposure.get()
                );
                for wallet_id in 1..4u32 {
                    prop_assert!(
                        engine.wallet_exposure(WalletId(wallet_id)).get() <= limits.max_exposure_per_wallet.get(),
                        "wallet {} exposure {} exceeded cap {}",
                        wallet_id,
                        engine.wallet_exposure(WalletId(wallet_id)).get(),
                        limits.max_exposure_per_wallet.get()
                    );
                }
            }
        }

        #[test]
        fn releasing_everything_returns_exposure_to_zero(
            sizes in proptest::collection::vec(1u64..50_000_000, 1..20)
        ) {
            let limits = RiskLimits { max_open_reservations: 1_000, ..RiskLimits::canary() };
            let mut engine = LimitEngine::new(limits);
            let mut ids = Vec::new();
            for (index, size) in sizes.iter().enumerate() {
                let n = u16::try_from(index).unwrap();
                if let RiskDecision::Approved(r) = engine.evaluate(&request(n, 1, *size)) {
                    ids.push(r.id);
                }
            }
            for id in ids {
                prop_assert!(engine.release(id));
            }
            prop_assert_eq!(engine.total_exposure().get(), 0);
            prop_assert_eq!(engine.open_count(), 0);
        }
    }
}
