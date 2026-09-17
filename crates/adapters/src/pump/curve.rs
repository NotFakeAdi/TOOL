//! Bonding-curve pricing.
//!
//! The formulas mirror the official `pump-rust-client` 0.1.13 math module
//! (`math/bonding_curve.rs`, `math/fees.rs`), which documents itself as the
//! on-chain rule. Because the program is closed source, *every* formula here
//! is held to recorded mainnet trades in the fixture tests; where those
//! disagree with the client, the recorded chain result wins and the
//! difference is documented at the formula.

use tool_types::{Pubkey, Slot};

use super::layout::{BondingCurve, FeeConfig, FeeTier, Fees, Global};
use crate::QuoteError;
use crate::keys;
use crate::math::{mul_div_ceil, mul_div_floor, to_u64};
use crate::token_safety::{SafetyVerdict, Tristate};

/// Fixed supply used for fee-tier market caps of non-mayhem coins.
pub const ONE_BILLION_SUPPLY: u64 = 1_000_000_000_000_000;

/// Fee rates a trade on this curve is charged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CurveFees {
    /// Protocol fee, bps of the pre-fee quote amount.
    pub protocol_bps: u64,
    /// Creator fee, bps; charged only when the curve has a creator.
    pub creator_bps: u64,
    /// Share of the protocol fee routed to buyback, bps of the protocol fee.
    pub buyback_share_bps: u64,
}

/// Everything a curve quote needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurveSnapshot {
    /// Curve account.
    pub curve: Pubkey,
    /// Base mint.
    pub base_mint: Pubkey,
    /// Quote mint, resolved (wrapped SOL for SOL curves).
    pub quote_mint: Pubkey,
    /// Base decimals.
    pub base_decimals: u8,
    /// Quote decimals.
    pub quote_decimals: u8,
    /// Curve state.
    pub state: BondingCurve,
    /// Charged fee rates.
    pub fees: CurveFees,
    /// Base mint safety verdict.
    pub base_safety: SafetyVerdict,
    /// Token program owning the base mint.
    pub base_token_program: Pubkey,
    /// Token program owning the quote mint (SPL Token for wrapped SOL).
    pub quote_token_program: Pubkey,
    /// Slot of the state.
    pub slot: Slot,
    /// Normal or reserved fee recipients, as the curve's mode requires.
    pub fee_recipients: Vec<Pubkey>,
    /// Buyback fee recipients.
    pub buyback_fee_recipients: Vec<Pubkey>,
}

/// The arithmetic outcome of a curve trade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CurveFill {
    /// Tokens moved.
    pub tokens: u64,
    /// Quote moved before fees (the event's `sol_amount`/`quote_amount`).
    pub quote: u64,
    /// Protocol fee, buyback share included.
    pub protocol_fee: u64,
    /// Buyback share of the protocol fee.
    pub buyback_fee: u64,
    /// Creator fee.
    pub creator_fee: u64,
}

impl CurveFill {
    /// Total fee the trader bears.
    #[must_use]
    pub const fn total_fee(&self) -> u64 {
        self.protocol_fee.saturating_add(self.creator_fee)
    }
}

fn fee(amount: u128, bps: u64) -> Option<u128> {
    mul_div_ceil(amount, u128::from(bps), 10_000)
}

/// Pick the tier for a market cap: the highest threshold at or below it,
/// or the first tier when below all (`calculate_fee_tier`).
#[must_use]
pub fn select_tier(tiers: &[FeeTier], market_cap: u128) -> Option<Fees> {
    let first = tiers.first()?;
    if market_cap < first.market_cap_threshold {
        return Some(first.fees);
    }
    tiers
        .iter()
        .rev()
        .find(|t| market_cap >= t.market_cap_threshold)
        .map(|t| t.fees)
        .or(Some(first.fees))
}

/// The schedule a canonical pump curve or pool pays for `quote_mint`, as
/// `FeeConfig::fees_for_quote_mint` selects it with `is_pump_pool = true`:
/// SOL-like quotes pay the market-cap tier, listed stables the stable tier,
/// everything else the exotic flat fees, falling back to the flat fees while
/// the exotic schedule is unset (all zero).
#[must_use]
pub fn select_tier_for_quote_mint(
    config: &FeeConfig,
    quote_mint: &Pubkey,
    market_cap: u128,
) -> Option<Fees> {
    if is_sol_like(quote_mint) {
        return select_tier(&config.fee_tiers, market_cap);
    }
    if *quote_mint == keys::USDC_MINT {
        let tiers = if config.stable_fee_tiers.is_empty() {
            &config.fee_tiers
        } else {
            &config.stable_fee_tiers
        };
        return select_tier(tiers, market_cap);
    }
    Some(if config.exotic_flat_fees == Fees::default() {
        config.flat_fees
    } else {
        config.exotic_flat_fees
    })
}

fn is_sol_like(quote_mint: &Pubkey) -> bool {
    *quote_mint == Pubkey::default()
        || *quote_mint == keys::WSOL_MINT
        || *quote_mint == keys::TOKEN_2022_NATIVE_MINT
}

/// Resolve the charged rates from the fee accounts (`compute_bonding_curve_fee_bps`).
///
/// # Errors
/// [`QuoteError::Overflow`] if the market cap cannot be computed.
pub fn resolve_fees(
    global: &Global,
    fee_config: Option<&FeeConfig>,
    curve: &BondingCurve,
    mint_supply: u64,
) -> Result<CurveFees, QuoteError> {
    let supply = if curve.is_mayhem_mode {
        mint_supply
    } else {
        ONE_BILLION_SUPPLY
    };
    let (protocol_bps, schedule_creator_bps) = if let Some(config) = fee_config {
        if curve.virtual_token_reserves == 0 {
            return Err(QuoteError::NotTradable("virtual token reserves are zero"));
        }
        let market_cap = mul_div_floor(
            u128::from(curve.virtual_quote_reserves),
            u128::from(supply),
            u128::from(curve.virtual_token_reserves),
        )
        .ok_or(QuoteError::Overflow("market cap"))?;
        let fees = select_tier_for_quote_mint(config, &curve.quote_mint, market_cap)
            .ok_or(QuoteError::NotTradable("fee config has no tiers"))?;
        (fees.protocol_fee_bps, fees.creator_fee_bps)
    } else {
        (global.fee_basis_points, global.creator_fee_basis_points)
    };
    let creator_bps =
        if fee_config.is_some() && global.creator_fee_configurable && curve.creator_fee_bps != 0 {
            curve.creator_fee_bps
        } else {
            schedule_creator_bps
        };
    Ok(CurveFees {
        protocol_bps,
        creator_bps,
        buyback_share_bps: if curve.is_mayhem_mode {
            0
        } else {
            global.buyback_basis_points
        },
    })
}

impl CurveSnapshot {
    fn creator_bps(&self) -> u64 {
        if self.state.creator == Pubkey::default() {
            0
        } else {
            self.fees.creator_bps
        }
    }

    fn check_tradable(&self) -> Result<(), QuoteError> {
        if self.state.complete {
            return Err(QuoteError::NotTradable("bonding curve is complete"));
        }
        if self.state.virtual_token_reserves == 0 || self.state.virtual_quote_reserves == 0 {
            return Err(QuoteError::NotTradable(
                "curve reserves are zero (migrated)",
            ));
        }
        if self.state.is_cashback_coin {
            return Err(QuoteError::NotSupported(
                "cashback coins (deprecated by the protocol)",
            ));
        }
        match self.base_safety.sellable {
            Tristate::Yes => Ok(()),
            Tristate::No | Tristate::Unknown => {
                Err(QuoteError::TokenBlocked(self.base_safety.clone()))
            }
        }
    }

    fn fees_on(&self, quote: u128) -> Result<(u64, u64, u64), QuoteError> {
        let protocol =
            fee(quote, self.fees.protocol_bps).ok_or(QuoteError::Overflow("protocol fee"))?;
        let creator = fee(quote, self.creator_bps()).ok_or(QuoteError::Overflow("creator fee"))?;
        let buyback = mul_div_floor(protocol, u128::from(self.fees.buyback_share_bps), 10_000)
            .ok_or(QuoteError::Overflow("buyback share"))?;
        Ok((
            to_u64(protocol).ok_or(QuoteError::Overflow("protocol fee"))?,
            to_u64(creator).ok_or(QuoteError::Overflow("creator fee"))?,
            to_u64(buyback).ok_or(QuoteError::Overflow("buyback share"))?,
        ))
    }

    /// Buy exactly `tokens` (`buy`, `buy_v2`).
    ///
    /// `cost = floor(n × vq / (vt − n)) + 1`, fees ceiled on `cost`.
    ///
    /// More tokens than the curve's real reserves is refused, not capped:
    /// executed against the dumped program, `buy_v2` for `real + 10⁶` fails
    /// with `NotEnoughTokensToBuy` (6021), while exactly `real` fills.
    ///
    /// # Errors
    /// [`QuoteError`].
    pub fn buy_exact_tokens(&self, tokens: u64) -> Result<CurveFill, QuoteError> {
        self.check_tradable()?;
        if tokens == 0 {
            return Err(QuoteError::ZeroAmount);
        }
        if tokens > self.state.real_token_reserves {
            return Err(QuoteError::InsufficientLiquidity(
                "more tokens than the curve holds",
            ));
        }
        let n = u128::from(tokens);
        let vt = u128::from(self.state.virtual_token_reserves);
        let vq = u128::from(self.state.virtual_quote_reserves);
        if n >= vt {
            return Err(QuoteError::InsufficientLiquidity(
                "would deplete virtual token reserves",
            ));
        }
        let cost = mul_div_floor(n, vq, vt - n)
            .and_then(|c| c.checked_add(1))
            .ok_or(QuoteError::Overflow("buy cost"))?;
        let (protocol_fee, creator_fee, buyback_fee) = self.fees_on(cost)?;
        Ok(CurveFill {
            tokens: to_u64(n).ok_or(QuoteError::Overflow("tokens"))?,
            quote: to_u64(cost).ok_or(QuoteError::Overflow("buy cost"))?,
            protocol_fee,
            buyback_fee,
            creator_fee,
        })
    }

    /// Sell exactly `tokens` (`sell`, `sell_v2`).
    ///
    /// `out = floor(n × vq / (vt + n))`, fees ceiled on `out`.
    ///
    /// # Errors
    /// [`QuoteError`].
    pub fn sell_exact_tokens(&self, tokens: u64) -> Result<CurveFill, QuoteError> {
        self.check_tradable()?;
        if tokens == 0 {
            return Err(QuoteError::ZeroAmount);
        }
        let n = u128::from(tokens);
        let vt = u128::from(self.state.virtual_token_reserves);
        let vq = u128::from(self.state.virtual_quote_reserves);
        let out = mul_div_floor(n, vq, vt + n).ok_or(QuoteError::Overflow("sell output"))?;
        if out > u128::from(self.state.real_quote_reserves) {
            return Err(QuoteError::InsufficientLiquidity(
                "output exceeds real quote reserves",
            ));
        }
        let (protocol_fee, creator_fee, buyback_fee) = self.fees_on(out)?;
        if u128::from(protocol_fee) + u128::from(creator_fee) > out {
            return Err(QuoteError::FeesExceedTrade);
        }
        Ok(CurveFill {
            tokens,
            quote: to_u64(out).ok_or(QuoteError::Overflow("sell output"))?,
            protocol_fee,
            buyback_fee,
            creator_fee,
        })
    }

    /// Spend exactly `spend` quote (`buy_exact_sol_in`, `buy_exact_quote_in_v2`).
    ///
    /// Established from recorded trades, not from the client (whose
    /// bonding-curve helper subtracts 1 from the spend and recomputes the
    /// cost from the tokens; 36 recorded trades contradicted that):
    ///
    /// 1. `net = floor(spend × 10⁴ / (10⁴ + protocol bps + creator bps))`;
    /// 2. fees are ceiled on `net`; if `net + fees` exceeds `spend`, the
    ///    excess is shaved off `net` (fees recomputed on the shaved net);
    /// 3. tokens are `floor((net − 1) × vt / (vq + net − 1))`, the `− 1`
    ///    rounding in the curve's favour; capped at real reserves;
    /// 4. the quote charged is `net` itself.
    ///
    /// Steps 2–3 are the rule the official client documents for PumpSwap's
    /// `buy_exact_quote_in`; the bonding curve evidently shares it.
    ///
    /// # Errors
    /// [`QuoteError`].
    pub fn buy_exact_quote(&self, spend: u64) -> Result<CurveFill, QuoteError> {
        self.check_tradable()?;
        if spend == 0 {
            return Err(QuoteError::ZeroAmount);
        }
        let spend_wide = u128::from(spend);
        let total_bps = u128::from(self.fees.protocol_bps) + u128::from(self.creator_bps());
        let mut net = mul_div_floor(spend_wide, 10_000, 10_000 + total_bps)
            .ok_or(QuoteError::Overflow("net spend"))?;
        let (mut protocol_fee, mut creator_fee, mut buyback_fee) = self.fees_on(net)?;
        let total = net + u128::from(protocol_fee) + u128::from(creator_fee);
        if total > spend_wide {
            net = net
                .checked_sub(total - spend_wide)
                .ok_or(QuoteError::FeesExceedTrade)?;
            (protocol_fee, creator_fee, buyback_fee) = self.fees_on(net)?;
        }
        if net <= 1 {
            return Err(QuoteError::FeesExceedTrade);
        }
        let vt = u128::from(self.state.virtual_token_reserves);
        let vq = u128::from(self.state.virtual_quote_reserves);
        let priced = net - 1;
        let tokens = mul_div_floor(priced, vt, vq + priced)
            .ok_or(QuoteError::Overflow("tokens"))?
            .min(u128::from(self.state.real_token_reserves));
        if tokens == 0 {
            return Err(QuoteError::InsufficientLiquidity("spend buys no tokens"));
        }
        Ok(CurveFill {
            tokens: to_u64(tokens).ok_or(QuoteError::Overflow("tokens"))?,
            quote: to_u64(net).ok_or(QuoteError::Overflow("net spend"))?,
            protocol_fee,
            buyback_fee,
            creator_fee,
        })
    }
}
