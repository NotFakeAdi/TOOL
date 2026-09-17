//! Raydium AMM v4 pricing, transcribed from the program's `Calculator`
//! (commit `d26944b`).
//!
//! - reserves are `vault − need_take_pnl` on each side;
//! - exact input: `fee = ceil(amount_in × num / den)`, then
//!   `out = floor((amount_in − fee) × reserve_out / (reserve_in + amount_in − fee))`;
//! - exact output: `in_before_fee = ceil(reserve_in × amount_out /
//!   (reserve_out − amount_out))`, then
//!   `in = ceil(in_before_fee × den / (den − num))`.
//!
//! The v1 and v2 swap paths share this arithmetic: the order-book accounts
//! v1 still takes are ignored by the program.

use tool_types::{Pubkey, Slot};

use super::layout::{AmmInfo, SwapDirection};
use crate::QuoteError;
use crate::math::{mul_div_ceil, mul_div_floor, to_u64};
use crate::token_safety::{SafetyVerdict, Tristate};

/// Everything an AMM v4 quote needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolSnapshot {
    /// AMM account.
    pub amm: Pubkey,
    /// AMM state.
    pub state: AmmInfo,
    /// Coin vault balance.
    pub coin_vault_amount: u64,
    /// Priced-coin vault balance.
    pub pc_vault_amount: u64,
    /// Verdict for the coin mint.
    pub coin_safety: SafetyVerdict,
    /// Verdict for the priced-coin mint.
    pub pc_safety: SafetyVerdict,
    /// Slot of the state.
    pub slot: Slot,
}

/// The arithmetic outcome of an AMM v4 swap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolFill {
    /// What the trader sends.
    pub amount_in: u64,
    /// What the trader receives.
    pub amount_out: u64,
    /// Swap fee, kept by the pool.
    pub fee: u64,
    /// Direction.
    pub direction: SwapDirection,
}

impl PoolSnapshot {
    /// Reserves for a direction: input first, then output.
    ///
    /// # Errors
    /// [`QuoteError::NotTradable`] if the owed amounts exceed a vault.
    pub fn reserves(&self, direction: SwapDirection) -> Result<(u64, u64), QuoteError> {
        let (coin, pc) = self
            .state
            .reserves(self.coin_vault_amount, self.pc_vault_amount)
            .map_err(|_| QuoteError::NotTradable("need_take_pnl exceeds a vault balance"))?;
        Ok(match direction {
            SwapDirection::CoinToPc => (coin, pc),
            SwapDirection::PcToCoin => (pc, coin),
        })
    }

    /// Input and output decimals for a direction.
    #[must_use]
    pub const fn decimals(&self, direction: SwapDirection) -> (u8, u8) {
        match direction {
            SwapDirection::CoinToPc => (self.state.coin_decimals, self.state.pc_decimals),
            SwapDirection::PcToCoin => (self.state.pc_decimals, self.state.coin_decimals),
        }
    }

    /// Input and output mints for a direction.
    #[must_use]
    pub const fn mints(&self, direction: SwapDirection) -> (Pubkey, Pubkey) {
        match direction {
            SwapDirection::CoinToPc => (self.state.coin_mint, self.state.pc_mint),
            SwapDirection::PcToCoin => (self.state.pc_mint, self.state.coin_mint),
        }
    }

    fn check_tradable(&self) -> Result<(), QuoteError> {
        if !self.state.swap_permitted() {
            return Err(QuoteError::NotTradable("AMM status does not permit swaps"));
        }
        if self.state.swap_fee_denominator == 0 {
            return Err(QuoteError::NotTradable("zero fee denominator"));
        }
        for verdict in [&self.coin_safety, &self.pc_safety] {
            if verdict.sellable != Tristate::Yes {
                return Err(QuoteError::TokenBlocked(verdict.clone()));
            }
        }
        Ok(())
    }

    /// Swap an exact input amount.
    ///
    /// # Errors
    /// [`QuoteError`].
    pub fn swap_base_in(
        &self,
        direction: SwapDirection,
        amount_in: u64,
    ) -> Result<PoolFill, QuoteError> {
        self.check_tradable()?;
        if amount_in == 0 {
            return Err(QuoteError::ZeroAmount);
        }
        let (reserve_in, reserve_out) = self.reserves(direction)?;
        let fee = mul_div_ceil(
            u128::from(amount_in),
            u128::from(self.state.swap_fee_numerator),
            u128::from(self.state.swap_fee_denominator),
        )
        .ok_or(QuoteError::Overflow("swap fee"))?;
        let after_fee = u128::from(amount_in)
            .checked_sub(fee)
            .ok_or(QuoteError::FeesExceedTrade)?;
        let out = mul_div_floor(
            after_fee,
            u128::from(reserve_out),
            u128::from(reserve_in) + after_fee,
        )
        .ok_or(QuoteError::Overflow("constant product"))?;
        if out == 0 {
            return Err(QuoteError::InsufficientLiquidity("output rounds to zero"));
        }
        if out >= u128::from(reserve_out) {
            return Err(QuoteError::InsufficientLiquidity(
                "output exceeds the reserve",
            ));
        }
        Ok(PoolFill {
            amount_in,
            amount_out: to_u64(out).ok_or(QuoteError::Overflow("output"))?,
            fee: to_u64(fee).ok_or(QuoteError::Overflow("swap fee"))?,
            direction,
        })
    }

    /// Swap for an exact output amount.
    ///
    /// # Errors
    /// [`QuoteError`].
    pub fn swap_base_out(
        &self,
        direction: SwapDirection,
        amount_out: u64,
    ) -> Result<PoolFill, QuoteError> {
        self.check_tradable()?;
        if amount_out == 0 {
            return Err(QuoteError::ZeroAmount);
        }
        let (reserve_in, reserve_out) = self.reserves(direction)?;
        if u128::from(amount_out) >= u128::from(reserve_out) {
            return Err(QuoteError::InsufficientLiquidity(
                "more output than the reserve holds",
            ));
        }
        let before_fee = mul_div_ceil(
            u128::from(reserve_in),
            u128::from(amount_out),
            u128::from(reserve_out) - u128::from(amount_out),
        )
        .ok_or(QuoteError::Overflow("constant product"))?;
        let denominator = self
            .state
            .swap_fee_denominator
            .checked_sub(self.state.swap_fee_numerator)
            .ok_or(QuoteError::NotTradable(
                "fee numerator exceeds the denominator",
            ))?;
        if denominator == 0 {
            return Err(QuoteError::NotTradable("fee consumes the whole trade"));
        }
        let amount_in = mul_div_ceil(
            before_fee,
            u128::from(self.state.swap_fee_denominator),
            u128::from(denominator),
        )
        .ok_or(QuoteError::Overflow("input with fee"))?;
        let fee = amount_in
            .checked_sub(before_fee)
            .ok_or(QuoteError::Overflow("swap fee"))?;
        Ok(PoolFill {
            amount_in: to_u64(amount_in).ok_or(QuoteError::Overflow("input"))?,
            amount_out,
            fee: to_u64(fee).ok_or(QuoteError::Overflow("swap fee"))?,
            direction,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token_safety::Tristate;

    fn snapshot(coin: u64, pc: u64) -> PoolSnapshot {
        let allow = SafetyVerdict {
            sellable: Tristate::Yes,
            blocks: Vec::new(),
            unknown: Vec::new(),
            risks: Vec::new(),
        };
        PoolSnapshot {
            amm: Pubkey::default(),
            state: AmmInfo {
                status: 6,
                nonce: 254,
                coin_decimals: 6,
                pc_decimals: 9,
                swap_fee_numerator: 25,
                swap_fee_denominator: 10_000,
                need_take_pnl_coin: 0,
                need_take_pnl_pc: 0,
                pool_open_time: 0,
                coin_vault: Pubkey::new([1; 32]),
                pc_vault: Pubkey::new([2; 32]),
                coin_mint: Pubkey::new([3; 32]),
                pc_mint: Pubkey::new([4; 32]),
                market: Pubkey::default(),
            },
            coin_vault_amount: coin,
            pc_vault_amount: pc,
            coin_safety: allow.clone(),
            pc_safety: allow,
            slot: Slot(1),
        }
    }

    #[test]
    fn the_fee_is_ceiled_and_the_output_floored() {
        let pool = snapshot(1_000_000, 2_000_000);
        // fee = ceil(1000 * 25 / 10000) = 3 (2.5 rounds up)
        let fill = pool.swap_base_in(SwapDirection::CoinToPc, 1_000).unwrap();
        assert_eq!(fill.fee, 3);
        let after: u128 = 1_000 - 3;
        let expected = after * 2_000_000 / (1_000_000 + after);
        assert_eq!(u128::from(fill.amount_out), expected);
    }

    #[test]
    fn exact_output_grosses_the_input_up_and_round_trips_within_a_unit() {
        let pool = snapshot(1_000_000_000, 5_000_000_000);
        let want = 1_000_000u64;
        let fill = pool.swap_base_out(SwapDirection::PcToCoin, want).unwrap();
        // Feeding that input back in must yield at least the requested output.
        let back = pool
            .swap_base_in(SwapDirection::PcToCoin, fill.amount_in)
            .unwrap();
        assert!(
            back.amount_out >= want,
            "exact-output input {} yielded {} for a request of {want}",
            fill.amount_in,
            back.amount_out
        );
    }

    #[test]
    fn a_status_that_forbids_swaps_refuses() {
        let mut pool = snapshot(1_000, 1_000);
        pool.state.status = 2; // Disabled
        assert!(matches!(
            pool.swap_base_in(SwapDirection::CoinToPc, 10),
            Err(QuoteError::NotTradable(_))
        ));
    }

    #[test]
    fn zero_amounts_and_oversized_outputs_are_errors() {
        let pool = snapshot(1_000, 1_000);
        assert_eq!(
            pool.swap_base_in(SwapDirection::CoinToPc, 0),
            Err(QuoteError::ZeroAmount)
        );
        assert!(matches!(
            pool.swap_base_out(SwapDirection::CoinToPc, 1_000),
            Err(QuoteError::InsufficientLiquidity(_))
        ));
    }

    #[test]
    fn reserves_exclude_the_amounts_owed_to_the_fee_collector() {
        let mut pool = snapshot(1_000, 2_000);
        pool.state.need_take_pnl_coin = 100;
        pool.state.need_take_pnl_pc = 200;
        assert_eq!(
            pool.reserves(SwapDirection::CoinToPc).unwrap(),
            (900, 1_800)
        );
        assert_eq!(
            pool.reserves(SwapDirection::PcToCoin).unwrap(),
            (1_800, 900)
        );
    }
}
