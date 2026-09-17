//! PumpSwap pricing: constant product on the vault balances, with the pool's
//! boost reserves added to the quote side.
//!
//! Established from recorded trades (and consistent with the official
//! client's AMM helpers):
//!
//! - effective quote reserve `Q = quote vault + virtual_quote_reserves`,
//!   base reserve `B = base vault`;
//! - **sell** `base_in`: `raw = floor(base_in × Q / (B + base_in))`;
//! - **buy** exact `base_out`: `raw = ceil(Q × base_out / (B − base_out))`;
//! - LP, protocol and creator fees are each `ceil(raw × bps / 10⁴)`, and the
//!   buyback share is `floor(protocol × buyback bps / 10⁴)` taken out of the
//!   protocol fee, not added to it;
//! - the seller receives `raw − lp − protocol − creator`; the buyer pays
//!   `raw + lp + protocol + creator`;
//! - the quote vault only moves by `raw − lp` on a sell and `raw + lp` on a
//!   buy: the LP fee stays in the pool.

use tool_types::{Pubkey, Slot};

use super::layout::{GlobalConfig, Pool};
use crate::QuoteError;
use crate::math::{mul_div_ceil, mul_div_floor, to_u64};
use crate::token_safety::{SafetyVerdict, Tristate};

/// Fee rates a trade on this pool is charged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolFees {
    /// Liquidity-provider fee, bps.
    pub lp_bps: u64,
    /// Protocol fee, bps.
    pub protocol_bps: u64,
    /// Coin-creator fee, bps; charged only when the pool has a coin creator.
    pub creator_bps: u64,
    /// Share of the protocol fee routed to buyback, bps.
    pub buyback_share_bps: u64,
}

/// Everything a PumpSwap quote needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolSnapshot {
    /// Pool account.
    pub pool: Pubkey,
    /// Pool state.
    pub state: Pool,
    /// Base vault balance.
    pub base_reserve: u64,
    /// Quote vault balance.
    pub quote_reserve: u64,
    /// Base decimals.
    pub base_decimals: u8,
    /// Quote decimals.
    pub quote_decimals: u8,
    /// Charged rates.
    pub fees: PoolFees,
    /// Base mint safety verdict.
    pub base_safety: SafetyVerdict,
    /// Whether buys are disabled globally.
    pub buys_disabled: bool,
    /// Whether sells are disabled globally.
    pub sells_disabled: bool,
    /// Slot of the state.
    pub slot: Slot,
    /// Permitted protocol fee recipients.
    pub protocol_fee_recipients: Vec<Pubkey>,
    /// Permitted buyback fee recipients.
    pub buyback_fee_recipients: Vec<Pubkey>,
    /// Token program owning the base mint.
    pub base_token_program: Pubkey,
    /// Token program owning the quote mint.
    pub quote_token_program: Pubkey,
}

/// The arithmetic outcome of a pool trade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolFill {
    /// Base tokens moved.
    pub base_amount: u64,
    /// Quote from the curve, before fees (the event's `quote_amount`).
    pub quote_amount: u64,
    /// LP fee; stays in the pool.
    pub lp_fee: u64,
    /// Protocol fee, buyback share included.
    pub protocol_fee: u64,
    /// Buyback share of the protocol fee.
    pub buyback_fee: u64,
    /// Coin-creator fee.
    pub creator_fee: u64,
}

impl PoolFill {
    /// Every fee the trader bears.
    #[must_use]
    pub const fn total_fee(&self) -> u64 {
        self.lp_fee
            .saturating_add(self.protocol_fee)
            .saturating_add(self.creator_fee)
    }
}

/// Resolve the rates from the config accounts, mirroring the client's
/// `compute_amm_fee_bps`: a canonical pump pool pays the market-cap tier for
/// its quote mint, any other pool the flat schedule.
///
/// `fee_config` is the shared pump-fees account; `None` falls back to the
/// global config's flat rates.
///
/// # Errors
/// [`QuoteError`] when the market cap cannot be computed.
pub fn resolve_fees(
    global: &GlobalConfig,
    fee_config: Option<&crate::pump::layout::FeeConfig>,
    pool: &Pool,
    base_reserve: u64,
    quote_reserve: u64,
    base_mint_supply: u64,
    is_pump_pool: bool,
) -> Result<PoolFees, QuoteError> {
    let (lp_bps, protocol_bps, schedule_creator_bps) = if let Some(config) = fee_config {
        if base_reserve == 0 {
            return Err(QuoteError::NotTradable("base reserve is zero"));
        }
        let market_cap = mul_div_floor(
            u128::from(quote_reserve),
            u128::from(base_mint_supply),
            u128::from(base_reserve),
        )
        .ok_or(QuoteError::Overflow("pool market cap"))?;
        let fees = if is_pump_pool {
            crate::pump::curve::select_tier_for_quote_mint(config, &pool.quote_mint, market_cap)
                .ok_or(QuoteError::NotTradable("fee config has no tiers"))?
        } else {
            config.flat_fees
        };
        (fees.lp_fee_bps, fees.protocol_fee_bps, fees.creator_fee_bps)
    } else {
        (
            global.lp_fee_basis_points,
            global.protocol_fee_basis_points,
            global.coin_creator_fee_basis_points,
        )
    };
    let creator_bps =
        if fee_config.is_some() && global.creator_fee_configurable && pool.creator_fee_bps != 0 {
            pool.creator_fee_bps
        } else {
            schedule_creator_bps
        };
    Ok(PoolFees {
        lp_bps,
        protocol_bps,
        creator_bps,
        buyback_share_bps: if pool.is_mayhem_mode {
            0
        } else {
            global.buyback_basis_points
        },
    })
}

impl PoolSnapshot {
    /// Quote reserves the pool prices against: the vault plus boost.
    ///
    /// # Errors
    /// [`QuoteError::NotTradable`] if boost would make it negative.
    pub fn effective_quote_reserve(&self) -> Result<u128, QuoteError> {
        let effective = i128::from(self.quote_reserve)
            .checked_add(self.state.virtual_quote_reserves)
            .ok_or(QuoteError::Overflow("effective quote reserve"))?;
        u128::try_from(effective)
            .map_err(|_| QuoteError::NotTradable("negative effective quote reserve"))
    }

    fn creator_bps(&self) -> u64 {
        if self.state.coin_creator == Pubkey::default() {
            0
        } else {
            self.fees.creator_bps
        }
    }

    fn check_tradable(&self, is_buy: bool) -> Result<(), QuoteError> {
        if is_buy && self.buys_disabled {
            return Err(QuoteError::NotTradable("buys are disabled globally"));
        }
        if !is_buy && self.sells_disabled {
            return Err(QuoteError::NotTradable("sells are disabled globally"));
        }
        if self.state.is_cashback_coin {
            return Err(QuoteError::NotSupported(
                "cashback pools (deprecated by the protocol)",
            ));
        }
        if self.base_reserve == 0 {
            return Err(QuoteError::NotTradable("empty base reserve"));
        }
        match self.base_safety.sellable {
            Tristate::Yes => Ok(()),
            Tristate::No | Tristate::Unknown => {
                Err(QuoteError::TokenBlocked(self.base_safety.clone()))
            }
        }
    }

    fn fees_on(&self, raw: u128) -> Result<(u64, u64, u64, u64), QuoteError> {
        let ceil_bps = |bps: u64, what: &'static str| -> Result<u64, QuoteError> {
            mul_div_ceil(raw, u128::from(bps), 10_000)
                .and_then(to_u64)
                .ok_or(QuoteError::Overflow(what))
        };
        let lp = ceil_bps(self.fees.lp_bps, "lp fee")?;
        let protocol = ceil_bps(self.fees.protocol_bps, "protocol fee")?;
        let creator = ceil_bps(self.creator_bps(), "creator fee")?;
        let buyback = mul_div_floor(
            u128::from(protocol),
            u128::from(self.fees.buyback_share_bps),
            10_000,
        )
        .and_then(to_u64)
        .ok_or(QuoteError::Overflow("buyback share"))?;
        Ok((lp, protocol, creator, buyback))
    }

    /// Sell exactly `base_in` base tokens.
    ///
    /// # Errors
    /// [`QuoteError`].
    pub fn sell_exact_base(&self, base_in: u64) -> Result<PoolFill, QuoteError> {
        self.check_tradable(false)?;
        if base_in == 0 {
            return Err(QuoteError::ZeroAmount);
        }
        let q = self.effective_quote_reserve()?;
        let b = u128::from(self.base_reserve);
        let n = u128::from(base_in);
        let raw = mul_div_floor(n, q, b + n).ok_or(QuoteError::Overflow("sell output"))?;
        let (lp_fee, protocol_fee, creator_fee, buyback_fee) = self.fees_on(raw)?;
        let fill = PoolFill {
            base_amount: base_in,
            quote_amount: to_u64(raw).ok_or(QuoteError::Overflow("sell output"))?,
            lp_fee,
            protocol_fee,
            buyback_fee,
            creator_fee,
        };
        if u128::from(fill.total_fee()) > raw {
            return Err(QuoteError::FeesExceedTrade);
        }
        // The payout leaves the real vault; boost is pricing only.
        if raw - u128::from(lp_fee) > u128::from(self.quote_reserve) {
            return Err(QuoteError::InsufficientLiquidity(
                "payout exceeds the real quote vault",
            ));
        }
        Ok(fill)
    }

    /// Buy exactly `base_out` base tokens.
    ///
    /// # Errors
    /// [`QuoteError`].
    pub fn buy_exact_base(&self, base_out: u64) -> Result<PoolFill, QuoteError> {
        self.check_tradable(true)?;
        if base_out == 0 {
            return Err(QuoteError::ZeroAmount);
        }
        let q = self.effective_quote_reserve()?;
        let b = u128::from(self.base_reserve);
        let n = u128::from(base_out);
        if n >= b {
            return Err(QuoteError::InsufficientLiquidity(
                "more base than the pool holds",
            ));
        }
        let raw = mul_div_ceil(q, n, b - n).ok_or(QuoteError::Overflow("buy cost"))?;
        let (lp_fee, protocol_fee, creator_fee, buyback_fee) = self.fees_on(raw)?;
        Ok(PoolFill {
            base_amount: base_out,
            quote_amount: to_u64(raw).ok_or(QuoteError::Overflow("buy cost"))?,
            lp_fee,
            protocol_fee,
            buyback_fee,
            creator_fee,
        })
    }

    /// Spend exactly `spend` quote (`buy_exact_quote_in`).
    ///
    /// The net is `floor(spend × 10⁴ / (10⁴ + lp + protocol + creator))`;
    /// when the ceiled fees push the total past `spend` the excess is shaved
    /// off the net; base out is priced from `net − 1`, rounding in the pool's
    /// favour.
    ///
    /// # Errors
    /// [`QuoteError`].
    pub fn buy_exact_quote(&self, spend: u64) -> Result<PoolFill, QuoteError> {
        self.check_tradable(true)?;
        if spend == 0 {
            return Err(QuoteError::ZeroAmount);
        }
        let spend_wide = u128::from(spend);
        let total_bps = u128::from(self.fees.lp_bps)
            + u128::from(self.fees.protocol_bps)
            + u128::from(self.creator_bps());
        let mut net = mul_div_floor(spend_wide, 10_000, 10_000 + total_bps)
            .ok_or(QuoteError::Overflow("net spend"))?;
        let mut fees = self.fees_on(net)?;
        let total = |net: u128, fees: (u64, u64, u64, u64)| {
            net + u128::from(fees.0) + u128::from(fees.1) + u128::from(fees.2)
        };
        if total(net, fees) > spend_wide {
            net = net
                .checked_sub(total(net, fees) - spend_wide)
                .ok_or(QuoteError::FeesExceedTrade)?;
            fees = self.fees_on(net)?;
        }
        if net <= 1 {
            return Err(QuoteError::FeesExceedTrade);
        }
        let q = self.effective_quote_reserve()?;
        let b = u128::from(self.base_reserve);
        let priced = net - 1;
        let base_out =
            mul_div_floor(b, priced, q + priced).ok_or(QuoteError::Overflow("base out"))?;
        if base_out == 0 {
            return Err(QuoteError::InsufficientLiquidity(
                "spend buys no base tokens",
            ));
        }
        if base_out >= b {
            return Err(QuoteError::InsufficientLiquidity(
                "more base than the pool holds",
            ));
        }
        Ok(PoolFill {
            base_amount: to_u64(base_out).ok_or(QuoteError::Overflow("base out"))?,
            quote_amount: to_u64(net).ok_or(QuoteError::Overflow("net spend"))?,
            lp_fee: fees.0,
            protocol_fee: fees.1,
            buyback_fee: fees.3,
            creator_fee: fees.2,
        })
    }
}
