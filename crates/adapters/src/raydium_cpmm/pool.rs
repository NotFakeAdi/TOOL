//! Raydium CPMM pricing, transcribed from the program's `CurveCalculator`
//! and `Fees` (commit `59fb845`), keeping each rounding direction:
//!
//! - the trade fee is `ceil(amount × rate / 1e6)`, and the protocol and fund
//!   shares of it are floored;
//! - a creator fee charged on the input is split out of the combined
//!   `trade + creator` ceiling with a floored share; charged on the output it
//!   is a separate ceiling on the swapped amount;
//! - the constant-product output is floored, and the exact-output input is
//!   ceiled;
//! - reserves are the vaults **minus every accrued fee**
//!   (`vault_amount_without_fee`), which is what the pool's `SwapEvent`
//!   reports as `input_vault_before` / `output_vault_before`.

use tool_types::{Pubkey, Slot};

use super::layout::{AmmConfig, CreatorFeeOn, FEE_RATE_DENOMINATOR, PoolState};
use crate::QuoteError;
use crate::math::{mul_div_ceil, mul_div_floor, to_u64};
use crate::token_safety::{MintInfo, SafetyVerdict, TransferFee, Tristate};

/// Which token is the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TradeDirection {
    /// Token 0 in, token 1 out.
    ZeroForOne,
    /// Token 1 in, token 0 out.
    OneForZero,
}

/// Everything a CPMM quote needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolSnapshot {
    /// Pool account.
    pub pool: Pubkey,
    /// Pool state.
    pub state: PoolState,
    /// Fee rates.
    pub config: AmmConfig,
    /// Token 0 vault balance.
    pub vault_0: u64,
    /// Token 1 vault balance.
    pub vault_1: u64,
    /// Token 0 mint, for transfer fees and safety.
    pub mint_0: MintInfo,
    /// Token 1 mint.
    pub mint_1: MintInfo,
    /// Verdict for token 0.
    pub safety_0: SafetyVerdict,
    /// Verdict for token 1.
    pub safety_1: SafetyVerdict,
    /// Epoch the transfer-fee schedules are read at.
    pub epoch: u64,
    /// Slot of the state.
    pub slot: Slot,
}

/// The arithmetic outcome of a CPMM swap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolFill {
    /// Input the curve saw, after any input transfer fee.
    pub input_amount: u64,
    /// Output the curve produced, before any output transfer fee.
    pub output_amount: u64,
    /// Input transfer fee withheld by the token program.
    pub input_transfer_fee: u64,
    /// Output transfer fee withheld by the token program.
    pub output_transfer_fee: u64,
    /// Trade fee, net of the creator's share.
    pub trade_fee: u64,
    /// Protocol share of the trade fee.
    pub protocol_fee: u64,
    /// Fund share of the trade fee.
    pub fund_fee: u64,
    /// Creator fee.
    pub creator_fee: u64,
    /// Whether the creator fee came off the input side.
    pub creator_fee_on_input: bool,
}

impl PoolFill {
    /// What leaves the trader's account, transfer fee included.
    #[must_use]
    pub const fn total_input(&self) -> u64 {
        self.input_amount.saturating_add(self.input_transfer_fee)
    }

    /// What arrives in the trader's account, transfer fee deducted.
    #[must_use]
    pub const fn received(&self) -> u64 {
        self.output_amount.saturating_sub(self.output_transfer_fee)
    }
}

fn ceil_rate(amount: u128, rate: u64) -> Option<u128> {
    mul_div_ceil(amount, u128::from(rate), u128::from(FEE_RATE_DENOMINATOR))
}

fn floor_rate(amount: u128, rate: u64) -> Option<u128> {
    mul_div_floor(amount, u128::from(rate), u128::from(FEE_RATE_DENOMINATOR))
}

impl PoolSnapshot {
    /// The trade direction implied by an input mint.
    ///
    /// # Errors
    /// [`QuoteError::NotSupported`] if the mint is not one of the pool's.
    pub fn direction_of(&self, input_mint: &Pubkey) -> Result<TradeDirection, QuoteError> {
        if *input_mint == self.state.token_0_mint {
            Ok(TradeDirection::ZeroForOne)
        } else if *input_mint == self.state.token_1_mint {
            Ok(TradeDirection::OneForZero)
        } else {
            Err(QuoteError::NotSupported("mint is not in this pool"))
        }
    }

    /// The direction a [`Side`](tool_types::Side) means for this pool, using the shared
    /// orientation rule: buying takes the quote asset in.
    #[must_use]
    pub fn direction_for_side(&self, side: tool_types::Side) -> TradeDirection {
        let (base, _quote, _side) = crate::orient(self.state.token_0_mint, self.state.token_1_mint);
        let base_is_token_0 = base == self.state.token_0_mint;
        match (side, base_is_token_0) {
            // Selling the base means the base goes in.
            (tool_types::Side::Sell, true) | (tool_types::Side::Buy, false) => {
                TradeDirection::ZeroForOne
            }
            (tool_types::Side::Sell, false) | (tool_types::Side::Buy, true) => {
                TradeDirection::OneForZero
            }
        }
    }

    /// Reserves for a direction: input first, then output.
    ///
    /// # Errors
    /// [`QuoteError`] if the accrued fees exceed a vault.
    pub fn reserves(&self, direction: TradeDirection) -> Result<(u64, u64), QuoteError> {
        let (r0, r1) = self
            .state
            .reserves_without_fees(self.vault_0, self.vault_1)
            .map_err(|_| QuoteError::NotTradable("accrued fees exceed a vault balance"))?;
        Ok(match direction {
            TradeDirection::ZeroForOne => (r0, r1),
            TradeDirection::OneForZero => (r1, r0),
        })
    }

    fn mints(&self, direction: TradeDirection) -> (&MintInfo, &MintInfo) {
        match direction {
            TradeDirection::ZeroForOne => (&self.mint_0, &self.mint_1),
            TradeDirection::OneForZero => (&self.mint_1, &self.mint_0),
        }
    }

    fn decimals(&self, direction: TradeDirection) -> (u8, u8) {
        match direction {
            TradeDirection::ZeroForOne => (self.state.mint_0_decimals, self.state.mint_1_decimals),
            TradeDirection::OneForZero => (self.state.mint_1_decimals, self.state.mint_0_decimals),
        }
    }

    /// Input and output decimals for a direction.
    #[must_use]
    pub fn decimals_of(&self, direction: TradeDirection) -> (u8, u8) {
        self.decimals(direction)
    }

    /// The creator fee rate in force, zero when creator fees are disabled
    /// (`adjust_creator_fee_rate`).
    #[must_use]
    pub const fn creator_fee_rate(&self) -> u64 {
        if self.state.enable_creator_fee {
            self.config.creator_fee_rate
        } else {
            0
        }
    }

    /// Whether the creator fee is taken from the input side
    /// (`is_creator_fee_on_input`).
    #[must_use]
    pub const fn creator_fee_on_input(&self, direction: TradeDirection) -> bool {
        match (self.state.creator_fee_on, direction) {
            (CreatorFeeOn::BothToken, _)
            | (CreatorFeeOn::OnlyToken0, TradeDirection::ZeroForOne)
            | (CreatorFeeOn::OnlyToken1, TradeDirection::OneForZero) => true,
            (CreatorFeeOn::OnlyToken0 | CreatorFeeOn::OnlyToken1, _) => false,
        }
    }

    fn check_tradable(&self, direction: TradeDirection) -> Result<(), QuoteError> {
        if !self.state.swap_enabled() {
            return Err(QuoteError::NotTradable("pool status disables swaps"));
        }
        let (input, output) = match direction {
            TradeDirection::ZeroForOne => (&self.safety_0, &self.safety_1),
            TradeDirection::OneForZero => (&self.safety_1, &self.safety_0),
        };
        for verdict in [input, output] {
            if verdict.sellable != Tristate::Yes {
                return Err(QuoteError::TokenBlocked(verdict.clone()));
            }
        }
        Ok(())
    }

    fn transfer_fee(mint: &MintInfo, epoch: u64, amount: u64) -> u64 {
        mint.transfer_fee
            .map_or(0, |config| config.at_epoch(epoch).fee(amount))
    }

    fn inverse_transfer_fee(mint: &MintInfo, epoch: u64, post_fee: u64) -> Result<u64, QuoteError> {
        match mint.transfer_fee {
            None => Ok(0),
            Some(config) => {
                let schedule: TransferFee = *config.at_epoch(epoch);
                let gross = schedule
                    .pre_fee_amount(post_fee)
                    .ok_or(QuoteError::Overflow("inverse transfer fee"))?;
                Ok(gross - post_fee)
            }
        }
    }

    /// Swap an exact input amount (`swap_base_input`).
    ///
    /// `amount_in` is what leaves the trader, so any input transfer fee is
    /// taken off it before the curve sees it, exactly as the program does.
    ///
    /// # Errors
    /// [`QuoteError`].
    pub fn swap_base_input(
        &self,
        direction: TradeDirection,
        amount_in: u64,
    ) -> Result<PoolFill, QuoteError> {
        self.check_tradable(direction)?;
        if amount_in == 0 {
            return Err(QuoteError::ZeroAmount);
        }
        let (input_mint, output_mint) = self.mints(direction);
        let input_transfer_fee = Self::transfer_fee(input_mint, self.epoch, amount_in);
        let actual_in = amount_in
            .checked_sub(input_transfer_fee)
            .ok_or(QuoteError::Overflow("input transfer fee"))?;
        if actual_in == 0 {
            return Err(QuoteError::ZeroAmount);
        }
        let (reserve_in, reserve_out) = self.reserves(direction)?;
        let trade_rate = self.config.trade_fee_rate;
        let creator_rate = self.creator_fee_rate();
        let on_input = self.creator_fee_on_input(direction);
        let actual = u128::from(actual_in);

        let (input_less_fees, trade_fee, mut creator_fee) = if on_input {
            let combined = trade_rate
                .checked_add(creator_rate)
                .ok_or(QuoteError::Overflow("combined fee rate"))?;
            let total_fee = ceil_rate(actual, combined).ok_or(QuoteError::Overflow("total fee"))?;
            let creator = if combined == 0 {
                0
            } else {
                mul_div_floor(total_fee, u128::from(creator_rate), u128::from(combined))
                    .ok_or(QuoteError::Overflow("creator share"))?
            };
            let trade = total_fee - creator;
            let net = actual
                .checked_sub(total_fee)
                .ok_or(QuoteError::FeesExceedTrade)?;
            (net, trade, creator)
        } else {
            let trade = ceil_rate(actual, trade_rate).ok_or(QuoteError::Overflow("trade fee"))?;
            let net = actual
                .checked_sub(trade)
                .ok_or(QuoteError::FeesExceedTrade)?;
            (net, trade, 0)
        };
        let protocol_fee = floor_rate(trade_fee, self.config.protocol_fee_rate)
            .ok_or(QuoteError::Overflow("protocol fee"))?;
        let fund_fee = floor_rate(trade_fee, self.config.fund_fee_rate)
            .ok_or(QuoteError::Overflow("fund fee"))?;

        let swapped = mul_div_floor(
            input_less_fees,
            u128::from(reserve_out),
            u128::from(reserve_in) + input_less_fees,
        )
        .ok_or(QuoteError::Overflow("constant product"))?;
        let output = if on_input {
            swapped
        } else {
            creator_fee =
                ceil_rate(swapped, creator_rate).ok_or(QuoteError::Overflow("creator fee"))?;
            swapped
                .checked_sub(creator_fee)
                .ok_or(QuoteError::FeesExceedTrade)?
        };
        if output == 0 {
            return Err(QuoteError::InsufficientLiquidity("zero trading tokens"));
        }
        let output_amount = to_u64(output).ok_or(QuoteError::Overflow("output"))?;
        Ok(PoolFill {
            input_amount: actual_in,
            output_amount,
            input_transfer_fee,
            output_transfer_fee: Self::transfer_fee(output_mint, self.epoch, output_amount),
            trade_fee: to_u64(trade_fee).ok_or(QuoteError::Overflow("trade fee"))?,
            protocol_fee: to_u64(protocol_fee).ok_or(QuoteError::Overflow("protocol fee"))?,
            fund_fee: to_u64(fund_fee).ok_or(QuoteError::Overflow("fund fee"))?,
            creator_fee: to_u64(creator_fee).ok_or(QuoteError::Overflow("creator fee"))?,
            creator_fee_on_input: on_input,
        })
    }

    /// Swap for an exact output amount (`swap_base_output`).
    ///
    /// `amount_out` is what the trader wants to receive, so any output
    /// transfer fee is added back before the curve is solved.
    ///
    /// # Errors
    /// [`QuoteError`].
    pub fn swap_base_output(
        &self,
        direction: TradeDirection,
        amount_out: u64,
    ) -> Result<PoolFill, QuoteError> {
        self.check_tradable(direction)?;
        if amount_out == 0 {
            return Err(QuoteError::ZeroAmount);
        }
        let (input_mint, output_mint) = self.mints(direction);
        let output_transfer_fee = Self::inverse_transfer_fee(output_mint, self.epoch, amount_out)?;
        let amount_out_with_fee = amount_out
            .checked_add(output_transfer_fee)
            .ok_or(QuoteError::Overflow("output transfer fee"))?;
        let (reserve_in, reserve_out) = self.reserves(direction)?;
        let trade_rate = self.config.trade_fee_rate;
        let creator_rate = self.creator_fee_rate();
        let on_input = self.creator_fee_on_input(direction);
        let wanted = u128::from(amount_out_with_fee);

        // Charged on the output, the creator fee is grossed up first.
        let (actual_out, mut creator_fee) = if on_input {
            (wanted, 0u128)
        } else {
            let pre_fee = pre_fee_amount(wanted, creator_rate)
                .ok_or(QuoteError::Overflow("creator pre-fee"))?;
            (pre_fee, pre_fee - wanted)
        };
        if actual_out >= u128::from(reserve_out) {
            return Err(QuoteError::InsufficientLiquidity(
                "more output than the pool holds",
            ));
        }
        let swapped_in = mul_div_ceil(
            u128::from(reserve_in),
            actual_out,
            u128::from(reserve_out) - actual_out,
        )
        .ok_or(QuoteError::Overflow("constant product"))?;
        let (input_amount, trade_fee) = if on_input {
            let combined = trade_rate
                .checked_add(creator_rate)
                .ok_or(QuoteError::Overflow("combined fee rate"))?;
            let with_fee = pre_fee_amount(swapped_in, combined)
                .ok_or(QuoteError::Overflow("input pre-fee"))?;
            let total_fee = with_fee - swapped_in;
            let creator = if combined == 0 {
                0
            } else {
                mul_div_floor(total_fee, u128::from(creator_rate), u128::from(combined))
                    .ok_or(QuoteError::Overflow("creator share"))?
            };
            creator_fee = creator;
            (with_fee, total_fee - creator)
        } else {
            let with_fee = pre_fee_amount(swapped_in, trade_rate)
                .ok_or(QuoteError::Overflow("input pre-fee"))?;
            (with_fee, with_fee - swapped_in)
        };
        let protocol_fee = floor_rate(trade_fee, self.config.protocol_fee_rate)
            .ok_or(QuoteError::Overflow("protocol fee"))?;
        let fund_fee = floor_rate(trade_fee, self.config.fund_fee_rate)
            .ok_or(QuoteError::Overflow("fund fee"))?;
        let input_amount = to_u64(input_amount).ok_or(QuoteError::Overflow("input"))?;
        Ok(PoolFill {
            input_amount,
            output_amount: amount_out_with_fee,
            input_transfer_fee: Self::inverse_transfer_fee(input_mint, self.epoch, input_amount)?,
            output_transfer_fee,
            trade_fee: to_u64(trade_fee).ok_or(QuoteError::Overflow("trade fee"))?,
            protocol_fee: to_u64(protocol_fee).ok_or(QuoteError::Overflow("protocol fee"))?,
            fund_fee: to_u64(fund_fee).ok_or(QuoteError::Overflow("fund fee"))?,
            creator_fee: to_u64(creator_fee).ok_or(QuoteError::Overflow("creator fee"))?,
            creator_fee_on_input: on_input,
        })
    }
}

/// `Fees::calculate_pre_fee_amount`: the smallest gross amount that leaves
/// `post_fee` after a `rate` fee, ceiling-divided.
fn pre_fee_amount(post_fee: u128, rate: u64) -> Option<u128> {
    if rate == 0 {
        return Some(post_fee);
    }
    let denominator = u128::from(FEE_RATE_DENOMINATOR).checked_sub(u128::from(rate))?;
    post_fee
        .checked_mul(u128::from(FEE_RATE_DENOMINATOR))?
        .checked_add(denominator)?
        .checked_sub(1)?
        .checked_div(denominator)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_fee_amount_inverts_a_ceiled_fee() {
        // 2500 per million = 0.25%.
        assert_eq!(pre_fee_amount(0, 2_500), Some(0));
        assert_eq!(pre_fee_amount(100, 0), Some(100));
        let gross = pre_fee_amount(1_000_000, 2_500).unwrap();
        let fee = ceil_rate(gross, 2_500).unwrap();
        assert!(gross - fee >= 1_000_000, "gross {gross} fee {fee}");
    }

    #[test]
    fn rates_round_in_the_documented_directions() {
        // A fee of 1 per million on 1 unit ceils to 1, and the protocol
        // share of it floors to 0.
        assert_eq!(ceil_rate(1, 1), Some(1));
        assert_eq!(floor_rate(1, 1), Some(0));
    }
}
