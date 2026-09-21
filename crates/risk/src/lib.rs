//! Pre-trade risk and the reservation model (07-risk.md).
//!
//! Checks run in the documented order; the first failure is the rejection,
//! and every rejection is data (the reason carries its inputs).
//!
//! The reservation model is what makes duplicate execution survivable: an
//! attempt holds its **worst case** until it reaches a terminal state, so even
//! if a bug produced a second attempt for the same intent, both landing could
//! not exceed a limit. Reservations are rebuilt from the journal at startup
//! before any strategy runs.
//!
//! Exits are deliberately looser than entries: they are not blocked by
//! exposure caps (an exit reduces exposure), token safety, the daily loss
//! stop, or `exit_only` kill mode — being unable to sell is worse than being
//! unable to buy.
//!
//! Every limit is lamports or a plain count, never compute units (ADR-027).

use std::collections::{HashMap, HashSet};

use thiserror::Error;
use tool_types::{IntentId, Lamports, Mode, Pubkey, Slot, StrategyId, WalletId};

/// Caps enforced before signing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RiskLimits {
    /// Maximum notional a single transaction may commit.
    pub max_notional_per_tx: Lamports,
    /// Maximum exposure one wallet may hold, including in-flight attempts.
    pub max_exposure_per_wallet: Lamports,
    /// Maximum exposure to one mint across wallets.
    pub max_exposure_per_mint: Lamports,
    /// Maximum exposure one strategy may hold.
    pub max_exposure_per_strategy: Lamports,
    /// Maximum exposure across every wallet.
    pub max_total_exposure: Lamports,
    /// Maximum base + priority fee per transaction.
    pub max_fee_per_tx: Lamports,
    /// Maximum tip per transaction.
    pub max_tip_per_tx: Lamports,
    /// Maximum simultaneous open reservations.
    pub max_open_reservations: u32,
    /// Maximum open positions (entries without exits).
    pub max_open_positions: u32,
    /// Realized loss per day at which entries stop.
    pub daily_loss_stop: Lamports,
    /// Fee + tip spend per day at which trading stops.
    pub daily_fee_tip_cap: Lamports,
    /// Entries per strategy within the rate window.
    pub max_trades_per_window: u32,
    /// Rate window length, in slots.
    pub rate_window_slots: u64,
    /// SOL kept for exits and rent; entries may not spend below it.
    pub sol_balance_floor: Lamports,
    /// Maximum (fee + tip + transfer fees) as bps of notional for entries.
    pub max_cost_bps: u32,
}

impl RiskLimits {
    /// Canary defaults from 07-risk.md §3, deliberately small.
    #[must_use]
    pub const fn canary() -> Self {
        Self {
            max_notional_per_tx: Lamports::new(50_000_000),
            max_exposure_per_wallet: Lamports::new(250_000_000),
            max_exposure_per_mint: Lamports::new(100_000_000),
            max_exposure_per_strategy: Lamports::new(250_000_000),
            max_total_exposure: Lamports::new(500_000_000),
            max_fee_per_tx: Lamports::new(500_000),
            max_tip_per_tx: Lamports::new(2_000_000),
            max_open_reservations: 5,
            max_open_positions: 5,
            daily_loss_stop: Lamports::new(100_000_000),
            daily_fee_tip_cap: Lamports::new(50_000_000),
            max_trades_per_window: 6,
            rate_window_slots: 150,
            sol_balance_floor: Lamports::new(50_000_000),
            max_cost_bps: 500,
        }
    }
}

/// Entry or exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Opens or adds to a position.
    Entry,
    /// Reduces or closes a position.
    Exit,
}

/// Kill-switch state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KillState {
    /// Trading allowed.
    #[default]
    Armed,
    /// Only exits allowed.
    ExitOnly,
    /// Nothing allowed.
    Engaged,
}

/// Identifies a reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReservationId(pub u64);

/// A hold on capacity, live until the attempt reaches a terminal state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reservation {
    /// Its id.
    pub id: ReservationId,
    /// The intent it belongs to.
    pub intent_id: IntentId,
    /// The strategy.
    pub strategy: StrategyId,
    /// The wallet whose capacity is held.
    pub wallet: WalletId,
    /// The mint.
    pub mint: Pubkey,
    /// Entry or exit.
    pub direction: Direction,
    /// Worst-case notional this attempt could commit.
    pub worst_case: Lamports,
    /// Worst-case fee + tip.
    pub worst_spend: Lamports,
    /// Slot the reservation was granted, for stuck-reservation detection.
    pub granted_slot: Slot,
}

/// A request for approval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RiskRequest {
    /// The intent being approved.
    pub intent_id: IntentId,
    /// Strategy that produced it.
    pub strategy: StrategyId,
    /// Mode it runs in.
    pub mode: Mode,
    /// Wallet that would execute it.
    pub wallet: WalletId,
    /// Mint traded.
    pub mint: Pubkey,
    /// Entry or exit.
    pub direction: Direction,
    /// Worst-case notional in lamports (SOL committed for entries; quote
    /// value at the guard for exits).
    pub worst_case: Lamports,
    /// Fee cap the plan carries.
    pub max_fee: Lamports,
    /// Tip the plan carries.
    pub tip: Lamports,
    /// Token-2022 transfer fees expected, in lamport value.
    pub transfer_fees: Lamports,
    /// Whether token safety refuses this mint (`No` or `Unknown`).
    pub safety_blocked: bool,
    /// The wallet's SOL balance as last reconciled.
    pub wallet_balance: Lamports,
    /// Current slot.
    pub slot: Slot,
    /// Current day index (UTC days since the epoch, from the injected clock).
    pub day: u32,
}

/// Why a request was refused.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum RejectReason {
    /// A kill switch refuses this direction.
    #[error("kill switch ({scope}) is {state:?}")]
    KillSwitch {
        /// Global, strategy or wallet.
        scope: &'static str,
        /// The state.
        state: KillState,
    },
    /// Mode `off`.
    #[error("strategy mode is off")]
    ModeOff,
    /// Token safety blocks the mint.
    #[error("token safety blocks mint {0:?}")]
    TokenBlocked(Pubkey),
    /// Above the per-transaction notional cap.
    #[error("notional {requested} exceeds per-transaction cap {cap}")]
    PerTxCap {
        /// Requested.
        requested: u64,
        /// Cap.
        cap: u64,
    },
    /// An exposure cap would be exceeded.
    #[error("{scope} exposure would reach {would_be}, cap is {cap}")]
    ExposureCap {
        /// Which cap.
        scope: &'static str,
        /// Resulting exposure.
        would_be: u64,
        /// Cap.
        cap: u64,
    },
    /// Open positions at the cap.
    #[error("{open} open positions, maximum is {cap}")]
    TooManyPositions {
        /// Open.
        open: u32,
        /// Cap.
        cap: u32,
    },
    /// The daily realized loss stop is hit.
    #[error("daily realized loss {loss} reached the stop {cap}")]
    DailyLossStop {
        /// Loss so far.
        loss: u64,
        /// Stop.
        cap: u64,
    },
    /// Fee + tip spend cap for the day.
    #[error("daily fee/tip spend would reach {would_be}, cap is {cap}")]
    DailySpendCap {
        /// Resulting spend.
        would_be: u64,
        /// Cap.
        cap: u64,
    },
    /// Rate limit.
    #[error("{count} entries within {window} slots for this strategy")]
    RateLimited {
        /// Entries in window.
        count: u32,
        /// Window.
        window: u64,
    },
    /// Would spend below the SOL floor.
    #[error("balance {balance} minus worst case {spend} is below the floor {floor}")]
    BalanceFloor {
        /// Balance.
        balance: u64,
        /// Worst-case spend.
        spend: u64,
        /// Floor.
        floor: u64,
    },
    /// Costs are too large a share of the trade.
    #[error("costs {cost} are {bps} bps of notional {notional}, maximum {cap_bps}")]
    CostTooHigh {
        /// Costs.
        cost: u64,
        /// Notional.
        notional: u64,
        /// Share.
        bps: u64,
        /// Cap.
        cap_bps: u32,
    },
    /// Fee above cap.
    #[error("fee {requested} exceeds cap {cap}")]
    FeeCap {
        /// Requested.
        requested: u64,
        /// Cap.
        cap: u64,
    },
    /// Tip above cap.
    #[error("tip {requested} exceeds cap {cap}")]
    TipCap {
        /// Requested.
        requested: u64,
        /// Cap.
        cap: u64,
    },
    /// This intent already holds a reservation.
    #[error("intent already has a live reservation")]
    DuplicateIntent,
    /// Too many open reservations.
    #[error("{open} open reservations, maximum is {cap}")]
    TooManyOpen {
        /// Open.
        open: u32,
        /// Cap.
        cap: u32,
    },
}

/// The outcome of a risk check.
#[derive(Clone, Debug, PartialEq, Eq)]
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

    /// Release a reservation once its attempt is terminal, recording what it
    /// actually spent and realized (from reconciliation, never from quotes).
    fn release(&mut self, id: ReservationId, settled: Settlement) -> bool;
}

/// What a terminal attempt actually cost and realized, from chain truth.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settlement {
    /// Fee + tip actually paid.
    pub spend: Lamports,
    /// Realized PnL in lamports (negative is a loss).
    pub realized_pnl: i128,
    /// Whether a position was opened (+1), closed (-1) or neither (0).
    pub position_delta: i8,
    /// Day index the settlement belongs to.
    pub day: u32,
}

#[derive(Debug, Default)]
struct DayBook {
    day: u32,
    realized_loss: u64,
    spend: u64,
}

/// Limit-based engine with a reservation ledger.
#[derive(Debug)]
pub struct LimitEngine {
    limits: RiskLimits,
    reservations: HashMap<ReservationId, Reservation>,
    live_intents: HashSet<IntentId>,
    kill_global: KillState,
    kill_strategy: HashMap<StrategyId, KillState>,
    kill_wallet: HashMap<WalletId, KillState>,
    open_positions: u32,
    entries: HashMap<StrategyId, Vec<Slot>>,
    day: DayBook,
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
            kill_global: KillState::Armed,
            kill_strategy: HashMap::new(),
            kill_wallet: HashMap::new(),
            open_positions: 0,
            entries: HashMap::new(),
            day: DayBook::default(),
            next_id: 1,
        }
    }

    /// Current limits.
    #[must_use]
    pub const fn limits(&self) -> &RiskLimits {
        &self.limits
    }

    /// Replace limits. Only lowering is permitted remotely; the caller that
    /// raises limits must be local configuration (enforced by the API layer).
    pub const fn set_limits(&mut self, limits: RiskLimits) {
        self.limits = limits;
    }

    /// Set the global kill switch. Nothing re-arms itself.
    pub const fn set_global_kill(&mut self, state: KillState) {
        self.kill_global = state;
    }

    /// Set a strategy's kill switch.
    pub fn set_strategy_kill(&mut self, strategy: StrategyId, state: KillState) {
        self.kill_strategy.insert(strategy, state);
    }

    /// Set a wallet's kill switch.
    pub fn set_wallet_kill(&mut self, wallet: WalletId, state: KillState) {
        self.kill_wallet.insert(wallet, state);
    }

    /// Global kill state.
    #[must_use]
    pub const fn global_kill(&self) -> KillState {
        self.kill_global
    }

    /// Set the open position count from the ledger at startup.
    pub const fn set_open_positions(&mut self, open: u32) {
        self.open_positions = open;
    }

    fn held(&self, filter: impl Fn(&Reservation) -> bool) -> u64 {
        self.reservations
            .values()
            .filter(|r| r.direction == Direction::Entry && filter(r))
            .fold(0u64, |acc, r| acc.saturating_add(r.worst_case.get()))
    }

    /// Exposure held for one wallet by live entry reservations.
    #[must_use]
    pub fn wallet_exposure(&self, wallet: WalletId) -> Lamports {
        Lamports::new(self.held(|r| r.wallet == wallet))
    }

    /// Exposure held across all wallets.
    #[must_use]
    pub fn total_exposure(&self) -> Lamports {
        Lamports::new(self.held(|_| true))
    }

    /// Realized loss and fee/tip spend booked on `day` (zero for any other
    /// day: the books roll at the first settlement of a new day).
    #[must_use]
    pub const fn day_totals(&self, day: u32) -> (u64, u64) {
        if self.day.day == day {
            (self.day.realized_loss, self.day.spend)
        } else {
            (0, 0)
        }
    }

    /// How many reservations are live.
    #[must_use]
    pub fn open_count(&self) -> u32 {
        u32::try_from(self.reservations.len()).unwrap_or(u32::MAX)
    }

    /// Reservations older than `max_age` slots at `now`.
    #[must_use]
    pub fn stuck(&self, now: Slot, max_age: u64) -> Vec<Reservation> {
        let mut out: Vec<Reservation> = self
            .reservations
            .values()
            .filter(|r| now.0.saturating_sub(r.granted_slot.0) > max_age)
            .cloned()
            .collect();
        out.sort_by_key(|r| r.id);
        out
    }

    /// Re-install a reservation rebuilt from the journal at startup.
    pub fn restore(&mut self, reservation: Reservation) {
        self.next_id = self.next_id.max(reservation.id.0 + 1);
        self.live_intents.insert(reservation.intent_id);
        self.reservations.insert(reservation.id, reservation);
    }

    fn roll_day(&mut self, day: u32) {
        if day != self.day.day {
            self.day = DayBook {
                day,
                ..DayBook::default()
            };
        }
    }

    fn kill_check(&self, request: &RiskRequest) -> Result<(), RejectReason> {
        let scopes = [
            ("global", self.kill_global),
            (
                "strategy",
                self.kill_strategy
                    .get(&request.strategy)
                    .copied()
                    .unwrap_or_default(),
            ),
            (
                "wallet",
                self.kill_wallet
                    .get(&request.wallet)
                    .copied()
                    .unwrap_or_default(),
            ),
        ];
        for (scope, state) in scopes {
            let refused = match state {
                KillState::Armed => false,
                KillState::ExitOnly => request.direction == Direction::Entry,
                KillState::Engaged => true,
            };
            if refused {
                return Err(RejectReason::KillSwitch { scope, state });
            }
        }
        Ok(())
    }

    fn check(&mut self, request: &RiskRequest) -> Result<(), RejectReason> {
        let entry = request.direction == Direction::Entry;
        // 1. Kill switches.
        self.kill_check(request)?;
        // 2. Mode.
        if request.mode == Mode::Off {
            return Err(RejectReason::ModeOff);
        }
        // Idempotency and capacity of the reservation table.
        if self.live_intents.contains(&request.intent_id) {
            return Err(RejectReason::DuplicateIntent);
        }
        let open = self.open_count();
        if open >= self.limits.max_open_reservations {
            return Err(RejectReason::TooManyOpen {
                open,
                cap: self.limits.max_open_reservations,
            });
        }
        // 3. Token safety (entries).
        if entry && request.safety_blocked {
            return Err(RejectReason::TokenBlocked(request.mint));
        }
        // Fee and tip caps apply to every direction.
        if request.max_fee > self.limits.max_fee_per_tx {
            return Err(RejectReason::FeeCap {
                requested: request.max_fee.get(),
                cap: self.limits.max_fee_per_tx.get(),
            });
        }
        if request.tip > self.limits.max_tip_per_tx {
            return Err(RejectReason::TipCap {
                requested: request.tip.get(),
                cap: self.limits.max_tip_per_tx.get(),
            });
        }
        let spend = request.max_fee.get().saturating_add(request.tip.get());
        if entry {
            let requested = request.worst_case.get();
            // 4. Per-transaction notional.
            if requested > self.limits.max_notional_per_tx.get() {
                return Err(RejectReason::PerTxCap {
                    requested,
                    cap: self.limits.max_notional_per_tx.get(),
                });
            }
            // 5-6. Exposure, counting in-flight reservations at worst case.
            let caps = [
                (
                    "wallet",
                    self.held(|r| r.wallet == request.wallet),
                    self.limits.max_exposure_per_wallet,
                ),
                (
                    "strategy",
                    self.held(|r| r.strategy == request.strategy),
                    self.limits.max_exposure_per_strategy,
                ),
                (
                    "mint",
                    self.held(|r| r.mint == request.mint),
                    self.limits.max_exposure_per_mint,
                ),
                ("total", self.held(|_| true), self.limits.max_total_exposure),
            ];
            for (scope, held, cap) in caps {
                let would_be = held.saturating_add(requested);
                if would_be > cap.get() {
                    return Err(RejectReason::ExposureCap {
                        scope,
                        would_be,
                        cap: cap.get(),
                    });
                }
            }
            // 7. Open positions (pending entries count as positions).
            let pending_entries = u32::try_from(
                self.reservations
                    .values()
                    .filter(|r| r.direction == Direction::Entry)
                    .count(),
            )
            .unwrap_or(u32::MAX);
            let open_positions = self.open_positions.saturating_add(pending_entries);
            if open_positions >= self.limits.max_open_positions {
                return Err(RejectReason::TooManyPositions {
                    open: open_positions,
                    cap: self.limits.max_open_positions,
                });
            }
            // 8a. Daily realized loss stop.
            if self.day.realized_loss >= self.limits.daily_loss_stop.get() {
                return Err(RejectReason::DailyLossStop {
                    loss: self.day.realized_loss,
                    cap: self.limits.daily_loss_stop.get(),
                });
            }
            // 9. Rate limit per strategy.
            let window = self.limits.rate_window_slots;
            let recent = self.entries.get(&request.strategy).map_or(0, |slots| {
                slots
                    .iter()
                    .filter(|s| request.slot.0.saturating_sub(s.0) < window)
                    .count()
            });
            let recent = u32::try_from(recent).unwrap_or(u32::MAX);
            if recent >= self.limits.max_trades_per_window {
                return Err(RejectReason::RateLimited {
                    count: recent,
                    window,
                });
            }
            // 10. Balance floor.
            let worst_spend = requested.saturating_add(spend);
            if request.wallet_balance.get().saturating_sub(worst_spend)
                < self.limits.sol_balance_floor.get()
                || request.wallet_balance.get() < worst_spend
            {
                return Err(RejectReason::BalanceFloor {
                    balance: request.wallet_balance.get(),
                    spend: worst_spend,
                    floor: self.limits.sol_balance_floor.get(),
                });
            }
            // 11. Cost sanity.
            let cost = spend.saturating_add(request.transfer_fees.get());
            let bps = if requested == 0 {
                u64::MAX
            } else {
                u64::try_from(u128::from(cost) * 10_000 / u128::from(requested)).unwrap_or(u64::MAX)
            };
            if bps > u64::from(self.limits.max_cost_bps) {
                return Err(RejectReason::CostTooHigh {
                    cost,
                    notional: requested,
                    bps,
                    cap_bps: self.limits.max_cost_bps,
                });
            }
        }
        // 8b. Daily fee/tip spend applies to exits too: a fee-burning loop is
        // a loop whatever the direction. Pending spend counts at worst case.
        let pending_spend = self
            .reservations
            .values()
            .fold(0u64, |a, r| a.saturating_add(r.worst_spend.get()));
        let would_be = self
            .day
            .spend
            .saturating_add(pending_spend)
            .saturating_add(spend);
        if would_be > self.limits.daily_fee_tip_cap.get() {
            return Err(RejectReason::DailySpendCap {
                would_be,
                cap: self.limits.daily_fee_tip_cap.get(),
            });
        }
        Ok(())
    }
}

impl RiskEngine for LimitEngine {
    fn evaluate(&mut self, request: &RiskRequest) -> RiskDecision {
        self.roll_day(request.day);
        if let Err(reason) = self.check(request) {
            return RiskDecision::Rejected(reason);
        }
        // 12. Reservation grant.
        let reservation = Reservation {
            id: ReservationId(self.next_id),
            intent_id: request.intent_id,
            strategy: request.strategy.clone(),
            wallet: request.wallet,
            mint: request.mint,
            direction: request.direction,
            worst_case: request.worst_case,
            worst_spend: Lamports::new(request.max_fee.get().saturating_add(request.tip.get())),
            granted_slot: request.slot,
        };
        self.next_id += 1;
        if request.direction == Direction::Entry {
            self.entries
                .entry(request.strategy.clone())
                .or_default()
                .push(request.slot);
        }
        self.live_intents.insert(request.intent_id);
        self.reservations
            .insert(reservation.id, reservation.clone());
        RiskDecision::Approved(reservation)
    }

    fn release(&mut self, id: ReservationId, settled: Settlement) -> bool {
        let Some(reservation) = self.reservations.remove(&id) else {
            return false;
        };
        self.live_intents.remove(&reservation.intent_id);
        self.roll_day(settled.day);
        self.day.spend = self.day.spend.saturating_add(settled.spend.get());
        if settled.realized_pnl < 0 {
            let loss = u64::try_from(settled.realized_pnl.unsigned_abs()).unwrap_or(u64::MAX);
            self.day.realized_loss = self.day.realized_loss.saturating_add(loss);
        }
        match settled.position_delta {
            d if d > 0 => self.open_positions = self.open_positions.saturating_add(1),
            d if d < 0 => self.open_positions = self.open_positions.saturating_sub(1),
            _ => {}
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn intent(n: u16) -> IntentId {
        IntentId::derive(&StrategyId("s".to_owned()), b"trigger", n, 0)
    }

    fn request(n: u16, wallet: u32, worst_case: u64) -> RiskRequest {
        RiskRequest {
            intent_id: intent(n),
            strategy: StrategyId("s".into()),
            mode: Mode::Paper,
            wallet: WalletId(wallet),
            mint: Pubkey::new([u8::try_from(n % 250).unwrap(); 32]),
            direction: Direction::Entry,
            worst_case: Lamports::new(worst_case),
            max_fee: Lamports::new(10_000),
            tip: Lamports::ZERO,
            transfer_fees: Lamports::ZERO,
            safety_blocked: false,
            wallet_balance: Lamports::new(1_000_000_000),
            slot: Slot(1_000),
            day: 1,
        }
    }

    fn engine() -> LimitEngine {
        LimitEngine::new(RiskLimits::canary())
    }

    fn rejected(engine: &mut LimitEngine, r: &RiskRequest) -> RejectReason {
        match engine.evaluate(r) {
            RiskDecision::Rejected(reason) => reason,
            RiskDecision::Approved(res) => panic!("unexpectedly approved {res:?}"),
        }
    }

    fn approve(engine: &mut LimitEngine, r: &RiskRequest) -> Reservation {
        match engine.evaluate(r) {
            RiskDecision::Approved(res) => res,
            RiskDecision::Rejected(reason) => panic!("rejected: {reason}"),
        }
    }

    #[test]
    fn a_request_within_every_limit_is_approved_and_held_at_worst_case() {
        let mut e = engine();
        approve(&mut e, &request(0, 1, 10_000_000));
        assert_eq!(e.wallet_exposure(WalletId(1)).get(), 10_000_000);
    }

    #[test]
    fn kill_switch_scopes_and_exit_only() {
        let mut e = engine();
        e.set_global_kill(KillState::ExitOnly);
        assert!(matches!(
            rejected(&mut e, &request(0, 1, 1_000_000)),
            RejectReason::KillSwitch {
                scope: "global",
                ..
            }
        ));
        let mut exit = request(1, 1, 1_000_000);
        exit.direction = Direction::Exit;
        approve(&mut e, &exit);
        e.set_global_kill(KillState::Armed);
        e.set_wallet_kill(WalletId(2), KillState::Engaged);
        let mut exit2 = request(2, 2, 1_000_000);
        exit2.direction = Direction::Exit;
        assert!(matches!(
            rejected(&mut e, &exit2),
            RejectReason::KillSwitch {
                scope: "wallet",
                ..
            }
        ));
        e.set_strategy_kill(StrategyId("s".into()), KillState::Engaged);
        assert!(matches!(
            rejected(&mut e, &request(3, 1, 1_000_000)),
            RejectReason::KillSwitch {
                scope: "strategy",
                ..
            }
        ));
    }

    #[test]
    fn off_mode_and_blocked_tokens_refuse_entries_but_blocked_tokens_can_exit() {
        let mut e = engine();
        let mut off = request(0, 1, 1_000_000);
        off.mode = Mode::Off;
        assert_eq!(rejected(&mut e, &off), RejectReason::ModeOff);
        let mut blocked = request(1, 1, 1_000_000);
        blocked.safety_blocked = true;
        assert!(matches!(
            rejected(&mut e, &blocked),
            RejectReason::TokenBlocked(_)
        ));
        blocked.direction = Direction::Exit;
        approve(&mut e, &blocked);
    }

    #[test]
    fn the_same_intent_cannot_hold_two_reservations_until_released() {
        let mut e = engine();
        let r = approve(&mut e, &request(0, 1, 1_000_000));
        assert_eq!(
            rejected(&mut e, &request(0, 1, 1_000_000)),
            RejectReason::DuplicateIntent
        );
        assert!(e.release(
            r.id,
            Settlement {
                day: 1,
                ..Settlement::default()
            }
        ));
        assert!(
            !e.release(r.id, Settlement::default()),
            "releasing twice is reported"
        );
        approve(&mut e, &request(0, 1, 1_000_000));
    }

    #[test]
    fn exposure_caps_count_in_flight_reservations_per_wallet_mint_and_total() {
        let mut e = LimitEngine::new(RiskLimits {
            max_exposure_per_wallet: Lamports::new(120_000_000),
            max_exposure_per_mint: Lamports::new(60_000_000),
            max_total_exposure: Lamports::new(200_000_000),
            ..RiskLimits::canary()
        });
        approve(&mut e, &request(0, 1, 50_000_000));
        approve(&mut e, &request(1, 1, 50_000_000));
        // 100M held + 30M would pass 120M: in-flight holds count.
        assert!(matches!(
            rejected(&mut e, &request(2, 1, 30_000_000)),
            RejectReason::ExposureCap {
                scope: "wallet",
                would_be: 130_000_000,
                ..
            }
        ));
        // Same mint as request 0 (mint [0;32]) on another wallet: 50M + 20M > 60M.
        let mut same_mint = request(3, 2, 20_000_000);
        same_mint.mint = Pubkey::new([0; 32]);
        assert!(matches!(
            rejected(&mut e, &same_mint),
            RejectReason::ExposureCap {
                scope: "mint",
                would_be: 70_000_000,
                ..
            }
        ));
        approve(&mut e, &request(4, 2, 50_000_000));
        // 150M held; a further 50M reaches the 200M total cap exactly, and
        // one lamport more exceeds it.
        assert!(
            matches!(
                rejected(&mut e, &request(5, 3, 50_000_000 + 1)),
                RejectReason::PerTxCap { .. }
            ),
            "per-tx cap is checked first"
        );
        e.set_limits(RiskLimits {
            max_notional_per_tx: Lamports::new(60_000_000),
            ..*e.limits()
        });
        assert!(matches!(
            rejected(&mut e, &request(6, 3, 50_000_001)),
            RejectReason::ExposureCap {
                scope: "total",
                would_be: 200_000_001,
                ..
            }
        ));
    }

    #[test]
    fn open_positions_rate_limit_and_daily_stops() {
        let mut e = LimitEngine::new(RiskLimits {
            max_open_positions: 2,
            max_trades_per_window: 3,
            ..RiskLimits::canary()
        });
        e.set_open_positions(1);
        approve(&mut e, &request(0, 1, 1_000_000));
        assert!(matches!(
            rejected(&mut e, &request(1, 1, 1_000_000)),
            RejectReason::TooManyPositions { open: 2, cap: 2 }
        ));

        let mut e = LimitEngine::new(RiskLimits {
            max_trades_per_window: 2,
            ..RiskLimits::canary()
        });
        for n in 0..2 {
            let r = approve(&mut e, &request(n, 1, 1_000_000));
            e.release(
                r.id,
                Settlement {
                    day: 1,
                    ..Settlement::default()
                },
            );
        }
        assert!(matches!(
            rejected(&mut e, &request(9, 1, 1_000_000)),
            RejectReason::RateLimited { count: 2, .. }
        ));
        let mut later = request(9, 1, 1_000_000);
        later.slot = Slot(1_200);
        approve(&mut e, &later);

        let mut e = engine();
        let r = approve(&mut e, &request(0, 1, 1_000_000));
        e.release(
            r.id,
            Settlement {
                realized_pnl: -100_000_000,
                day: 1,
                ..Settlement::default()
            },
        );
        assert!(matches!(
            rejected(&mut e, &request(1, 1, 1_000_000)),
            RejectReason::DailyLossStop { .. }
        ));
        let mut exit = request(2, 1, 1_000_000);
        exit.direction = Direction::Exit;
        approve(&mut e, &exit);
        let mut tomorrow = request(3, 1, 1_000_000);
        tomorrow.day = 2;
        approve(&mut e, &tomorrow);
    }

    #[test]
    fn spend_floor_cost_fee_and_tip_caps() {
        let mut e = engine();
        e.set_limits(RiskLimits {
            daily_fee_tip_cap: Lamports::new(19_000),
            ..RiskLimits::canary()
        });
        let r = approve(&mut e, &request(0, 1, 1_000_000));
        assert!(
            matches!(
                rejected(&mut e, &request(1, 1, 1_000_000)),
                RejectReason::DailySpendCap {
                    would_be: 20_000,
                    ..
                }
            ),
            "pending spend counts"
        );
        e.release(
            r.id,
            Settlement {
                spend: Lamports::new(8_000),
                day: 1,
                ..Settlement::default()
            },
        );
        approve(&mut e, &request(1, 1, 1_000_000));

        let mut e = engine();
        let mut poor = request(0, 1, 30_000_000);
        poor.wallet_balance = Lamports::new(70_000_000);
        assert!(matches!(
            rejected(&mut e, &poor),
            RejectReason::BalanceFloor { .. }
        ));
        let mut costly = request(1, 1, 100_000);
        costly.tip = Lamports::new(10_000);
        assert!(matches!(
            rejected(&mut e, &costly),
            RejectReason::CostTooHigh { bps: 2_000, .. }
        ));
        let mut fee = request(2, 1, 1_000_000);
        fee.max_fee = Lamports::new(600_000);
        assert!(matches!(
            rejected(&mut e, &fee),
            RejectReason::FeeCap { .. }
        ));
        let mut tip = request(3, 1, 1_000_000);
        tip.tip = Lamports::new(3_000_000);
        assert!(matches!(
            rejected(&mut e, &tip),
            RejectReason::TipCap { .. }
        ));
    }

    #[test]
    fn restored_reservations_block_and_are_reported_when_stuck() {
        let mut e = engine();
        let r = Reservation {
            id: ReservationId(41),
            intent_id: intent(7),
            strategy: StrategyId("s".into()),
            wallet: WalletId(1),
            mint: Pubkey::new([7; 32]),
            direction: Direction::Entry,
            worst_case: Lamports::new(240_000_000),
            worst_spend: Lamports::new(10_000),
            granted_slot: Slot(10),
        };
        e.restore(r.clone());
        assert_eq!(
            rejected(&mut e, &request(7, 1, 1_000)),
            RejectReason::DuplicateIntent
        );
        assert!(matches!(
            rejected(&mut e, &request(8, 1, 20_000_000)),
            RejectReason::ExposureCap {
                scope: "wallet",
                ..
            }
        ));
        assert_eq!(e.stuck(Slot(1_000), 500), vec![r]);
        let next = approve(&mut e, &request(9, 2, 1_000_000));
        assert!(next.id.0 > 41, "ids never collide with restored ones");
    }

    proptest! {
        /// Whatever sequence of requests and releases, live reservations never
        /// exceed the caps.
        #[test]
        fn caps_hold_under_any_sequence(ops in proptest::collection::vec((0u16..40, 1u32..4, 1u64..60_000_000, any::<bool>()), 1..80)) {
            let mut e = engine();
            let mut held: Vec<Reservation> = Vec::new();
            for (n, wallet, size, release) in ops {
                if release && !held.is_empty() {
                    let r = held.remove(0);
                    e.release(r.id, Settlement { day: 1, ..Settlement::default() });
                } else if let RiskDecision::Approved(r) = e.evaluate(&request(n, wallet, size)) {
                    held.push(r);
                }
                prop_assert!(e.total_exposure() <= e.limits().max_total_exposure);
                for w in 1..4 {
                    prop_assert!(e.wallet_exposure(WalletId(w)) <= e.limits().max_exposure_per_wallet);
                }
                prop_assert!(e.open_count() <= e.limits().max_open_reservations);
            }
        }
    }
}
