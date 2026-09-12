//! Building blocks shared by strategy families, so seven families do not grow
//! seven subtly different versions of the same logic.
//!
//! Everything here is slot-driven. Nothing reads a clock.

use tool_types::Slot;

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
#[derive(Clone, Debug, Default)]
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
    fn no_rules_never_exits() {
        assert_eq!(ExitPolicy::default().should_exit(100_000, 100_000), None);
    }
}
