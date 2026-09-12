//! Integer money types. There is deliberately no `f64` anywhere in this file.

use core::cmp::Ordering;
use core::fmt;

use thiserror::Error;

/// Errors produced by checked arithmetic on [`Amount`] and [`Lamports`].
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum AmountError {
    /// Two amounts with different decimals were combined.
    #[error("decimals mismatch: {left} vs {right}")]
    DecimalsMismatch {
        /// Decimals of the left operand.
        left: u8,
        /// Decimals of the right operand.
        right: u8,
    },
    /// The result did not fit in the underlying integer.
    #[error("arithmetic overflow")]
    Overflow,
    /// The result would have been negative.
    #[error("arithmetic underflow")]
    Underflow,
}

/// SOL, in lamports. The only fee unit that crosses a module boundary
/// (see `docs/decisions.md` ADR-027).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Lamports(u64);

impl Lamports {
    /// Zero lamports.
    pub const ZERO: Self = Self(0);

    /// Wrap a raw lamport count.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// The raw lamport count.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Checked addition.
    ///
    /// # Errors
    /// [`AmountError::Overflow`] if the sum exceeds `u64::MAX`.
    pub fn checked_add(self, other: Self) -> Result<Self, AmountError> {
        self.0
            .checked_add(other.0)
            .map(Self)
            .ok_or(AmountError::Overflow)
    }

    /// Checked subtraction.
    ///
    /// # Errors
    /// [`AmountError::Underflow`] if `other` exceeds `self`.
    pub fn checked_sub(self, other: Self) -> Result<Self, AmountError> {
        self.0
            .checked_sub(other.0)
            .map(Self)
            .ok_or(AmountError::Underflow)
    }

    /// Saturating subtraction, for display paths that must not fail.
    #[must_use]
    pub const fn saturating_sub(self, other: Self) -> Self {
        Self(self.0.saturating_sub(other.0))
    }

    /// True when this is zero.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }
}

impl fmt::Debug for Lamports {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} lamports", self.0)
    }
}

impl fmt::Display for Lamports {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A token amount in base units, carrying its own decimals.
///
/// Decimals are part of the value so that two amounts of different mints can
/// never be combined by accident.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Amount {
    raw: u64,
    decimals: u8,
}

impl Amount {
    /// Construct from base units and decimals.
    #[must_use]
    pub const fn new(raw: u64, decimals: u8) -> Self {
        Self { raw, decimals }
    }

    /// Zero, with the given decimals.
    #[must_use]
    pub const fn zero(decimals: u8) -> Self {
        Self { raw: 0, decimals }
    }

    /// Base units.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.raw
    }

    /// Decimals this amount is denominated in.
    #[must_use]
    pub const fn decimals(self) -> u8 {
        self.decimals
    }

    /// True when this is zero.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.raw == 0
    }

    fn same_decimals(self, other: Self) -> Result<(), AmountError> {
        if self.decimals == other.decimals {
            Ok(())
        } else {
            Err(AmountError::DecimalsMismatch {
                left: self.decimals,
                right: other.decimals,
            })
        }
    }

    /// Checked addition of two amounts with identical decimals.
    ///
    /// # Errors
    /// [`AmountError::DecimalsMismatch`] or [`AmountError::Overflow`].
    pub fn checked_add(self, other: Self) -> Result<Self, AmountError> {
        self.same_decimals(other)?;
        let raw = self
            .raw
            .checked_add(other.raw)
            .ok_or(AmountError::Overflow)?;
        Ok(Self {
            raw,
            decimals: self.decimals,
        })
    }

    /// Checked subtraction of two amounts with identical decimals.
    ///
    /// # Errors
    /// [`AmountError::DecimalsMismatch`] or [`AmountError::Underflow`].
    pub fn checked_sub(self, other: Self) -> Result<Self, AmountError> {
        self.same_decimals(other)?;
        let raw = self
            .raw
            .checked_sub(other.raw)
            .ok_or(AmountError::Underflow)?;
        Ok(Self {
            raw,
            decimals: self.decimals,
        })
    }

    /// Multiply by a basis-point fraction, rounding **down**.
    ///
    /// Rounding down is deliberate: when this computes what we receive, the
    /// pool keeps the remainder, which is the direction that never overstates
    /// our side.
    ///
    /// # Errors
    /// [`AmountError::Overflow`] if the result does not fit in `u64`.
    pub fn checked_mul_bps(self, bps: u16) -> Result<Self, AmountError> {
        let product = u128::from(self.raw) * u128::from(bps) / 10_000u128;
        let raw = u64::try_from(product).map_err(|_| AmountError::Overflow)?;
        Ok(Self {
            raw,
            decimals: self.decimals,
        })
    }

    /// Compare two amounts, requiring identical decimals.
    ///
    /// # Errors
    /// [`AmountError::DecimalsMismatch`] when the decimals differ.
    pub fn checked_cmp(self, other: Self) -> Result<Ordering, AmountError> {
        self.same_decimals(other)?;
        Ok(self.raw.cmp(&other.raw))
    }
}

impl fmt::Debug for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Amount({} raw, {}dp)", self.raw, self.decimals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn decimals_mismatch_is_an_error() {
        let a = Amount::new(100, 6);
        let b = Amount::new(100, 9);
        assert_eq!(
            a.checked_add(b),
            Err(AmountError::DecimalsMismatch { left: 6, right: 9 })
        );
        assert!(a.checked_cmp(b).is_err());
    }

    #[test]
    fn underflow_and_overflow_are_errors_not_panics() {
        assert_eq!(
            Amount::new(1, 6).checked_sub(Amount::new(2, 6)),
            Err(AmountError::Underflow)
        );
        assert_eq!(
            Amount::new(u64::MAX, 6).checked_add(Amount::new(1, 6)),
            Err(AmountError::Overflow)
        );
        assert_eq!(
            Lamports::new(0).checked_sub(Lamports::new(1)),
            Err(AmountError::Underflow)
        );
    }

    #[test]
    fn mul_bps_rounds_down() {
        // 333 * 50 / 10_000 = 1.665 -> 1
        assert_eq!(Amount::new(333, 6).checked_mul_bps(50).unwrap().raw(), 1);
    }

    proptest! {
        #[test]
        fn add_then_sub_round_trips(a in 0u64..u64::MAX/2, b in 0u64..u64::MAX/2) {
            let x = Amount::new(a, 6);
            let y = Amount::new(b, 6);
            let sum = x.checked_add(y).unwrap();
            prop_assert_eq!(sum.checked_sub(y).unwrap(), x);
        }

        #[test]
        fn add_is_commutative(a in any::<u64>(), b in any::<u64>()) {
            let x = Amount::new(a, 9);
            let y = Amount::new(b, 9);
            prop_assert_eq!(x.checked_add(y).is_ok(), y.checked_add(x).is_ok());
            if let (Ok(l), Ok(r)) = (x.checked_add(y), y.checked_add(x)) {
                prop_assert_eq!(l, r);
            }
        }

        #[test]
        fn mul_bps_full_is_identity(a in any::<u64>()) {
            let x = Amount::new(a, 6);
            prop_assert_eq!(x.checked_mul_bps(10_000).unwrap(), x);
        }

        #[test]
        fn mul_bps_never_grows_below_full(a in any::<u64>(), bps in 0u16..=10_000) {
            let x = Amount::new(a, 6);
            prop_assert!(x.checked_mul_bps(bps).unwrap().raw() <= a);
        }

        #[test]
        fn lamport_ops_never_panic(a in any::<u64>(), b in any::<u64>()) {
            let _ = Lamports::new(a).checked_add(Lamports::new(b));
            let _ = Lamports::new(a).checked_sub(Lamports::new(b));
            prop_assert_eq!(Lamports::new(a).saturating_sub(Lamports::new(b)).get(), a.saturating_sub(b));
        }
    }
}
