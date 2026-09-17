//! Integer arithmetic with explicit rounding direction.
//!
//! Every protocol rounds in the pool's favour, but *where* it rounds differs
//! (a fee ceiled then subtracted is not a floored net amount). Adapters name
//! the direction at each step with these helpers instead of writing `/`.

/// `floor(a × b / c)`; `None` if `c == 0` or the result exceeds `u128`.
#[must_use]
pub fn mul_div_floor(a: u128, b: u128, c: u128) -> Option<u128> {
    if c == 0 {
        return None;
    }
    a.checked_mul(b).map(|p| p / c)
}

/// `ceil(a × b / c)`; `None` if `c == 0` or on overflow.
#[must_use]
pub fn mul_div_ceil(a: u128, b: u128, c: u128) -> Option<u128> {
    if c == 0 {
        return None;
    }
    a.checked_mul(b).map(|p| p.div_ceil(c))
}

/// `ceil(a / b)`; `None` if `b == 0`.
#[must_use]
pub const fn ceil_div(a: u128, b: u128) -> Option<u128> {
    if b == 0 { None } else { Some(a.div_ceil(b)) }
}

/// Narrow to `u64`.
#[must_use]
pub fn to_u64(value: u128) -> Option<u64> {
    u64::try_from(value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn rounding_directions_differ_exactly_on_remainders() {
        assert_eq!(mul_div_floor(10, 1, 3), Some(3));
        assert_eq!(mul_div_ceil(10, 1, 3), Some(4));
        assert_eq!(mul_div_floor(9, 1, 3), Some(3));
        assert_eq!(mul_div_ceil(9, 1, 3), Some(3));
        assert_eq!(ceil_div(0, 5), Some(0));
    }

    #[test]
    fn division_by_zero_and_overflow_are_none() {
        assert_eq!(mul_div_floor(1, 1, 0), None);
        assert_eq!(mul_div_ceil(1, 1, 0), None);
        assert_eq!(ceil_div(1, 0), None);
        assert_eq!(mul_div_floor(u128::MAX, 2, 1), None);
        assert_eq!(to_u64(u128::from(u64::MAX) + 1), None);
    }

    proptest! {
        #[test]
        fn ceil_is_floor_or_floor_plus_one(a in any::<u64>(), b in any::<u64>(), c in 1u64..) {
            let f = mul_div_floor(a.into(), b.into(), c.into()).unwrap();
            let k = mul_div_ceil(a.into(), b.into(), c.into()).unwrap();
            prop_assert!(k == f || k == f + 1);
            prop_assert_eq!(k == f, (u128::from(a) * u128::from(b)) % u128::from(c) == 0);
        }
    }
}
