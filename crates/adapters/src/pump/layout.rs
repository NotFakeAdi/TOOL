//! pump.fun byte layouts: accounts, events and instruction data.
//!
//! Source: the program IDL in `pump-fun/pump-public-docs` (`idl/pump.json`,
//! fetched 2026-09-16) and the account-length history documented in
//! `pump-rust-client` 0.1.13. The program is closed source, so every layout
//! here is also checked against recorded mainnet data in the fixture tests.
//!
//! Anchor accounts and events are an 8-byte discriminator followed by borsh.
//! Accounts grown by later upgrades are shorter when written before a field
//! existed; missing trailing fields read as zero, *but only at a known field
//! boundary*, and any bytes past the known fields must be zero padding.

use tool_types::Pubkey;

use crate::DecodeError;
use crate::bytes::Reader;

/// Account discriminators.
pub mod discriminator {
    /// `BondingCurve`.
    pub const BONDING_CURVE: [u8; 8] = [23, 183, 248, 55, 96, 216, 172, 96];
    /// `Global`.
    pub const GLOBAL: [u8; 8] = [167, 232, 232, 177, 200, 108, 114, 127];
    /// `FeeConfig` (owned by the pump fees program).
    pub const FEE_CONFIG: [u8; 8] = [143, 52, 146, 187, 219, 123, 76, 155];
}

/// Instruction discriminators.
pub mod instruction {
    /// `buy(amount, max_sol_cost, track_volume)`.
    pub const BUY: [u8; 8] = [102, 6, 61, 18, 1, 218, 235, 234];
    /// `sell(amount, min_sol_output)`.
    pub const SELL: [u8; 8] = [51, 230, 133, 164, 1, 127, 131, 173];
    /// `buy_exact_sol_in(spendable_sol_in, min_tokens_out, track_volume)`.
    pub const BUY_EXACT_SOL_IN: [u8; 8] = [56, 252, 116, 8, 158, 223, 205, 95];
    /// `buy_v2(amount, max_sol_cost)`.
    pub const BUY_V2: [u8; 8] = [184, 23, 238, 97, 103, 197, 211, 61];
    /// `sell_v2(amount, min_sol_output)`.
    pub const SELL_V2: [u8; 8] = [93, 246, 130, 60, 231, 233, 64, 178];
    /// `buy_exact_quote_in_v2(spendable_quote_in, min_tokens_out)`.
    pub const BUY_EXACT_QUOTE_IN_V2: [u8; 8] = [194, 171, 28, 70, 104, 77, 91, 47];
}

/// Event discriminators.
pub mod event {
    /// `TradeEvent`.
    pub const TRADE: [u8; 8] = [189, 219, 127, 211, 78, 230, 97, 238];
    /// `CreateEvent`.
    pub const CREATE: [u8; 8] = [27, 114, 169, 77, 222, 235, 99, 118];
    /// `CompletePumpAmmMigrationEvent`.
    pub const COMPLETE_PUMP_AMM_MIGRATION: [u8; 8] = [189, 233, 93, 185, 92, 148, 234, 148];
}

fn expect_discriminator(
    data: &[u8],
    expected: &[u8; 8],
    what: &'static str,
) -> Result<(), DecodeError> {
    match data.get(..8) {
        Some(d) if d == expected => Ok(()),
        Some(_) => Err(DecodeError::WrongDiscriminator { what }),
        None => Err(DecodeError::Truncated {
            what,
            needed: 8,
            available: data.len(),
        }),
    }
}

/// `BondingCurve` account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BondingCurve {
    /// Virtual token reserves.
    pub virtual_token_reserves: u64,
    /// Virtual quote reserves (lamports for SOL curves).
    pub virtual_quote_reserves: u64,
    /// Real token reserves.
    pub real_token_reserves: u64,
    /// Real quote reserves.
    pub real_quote_reserves: u64,
    /// Token total supply.
    pub token_total_supply: u64,
    /// Whether the curve has completed.
    pub complete: bool,
    /// Creator fee destination owner; default when unset.
    pub creator: Pubkey,
    /// Mayhem mode.
    pub is_mayhem_mode: bool,
    /// Cashback coin.
    pub is_cashback_coin: bool,
    /// Quote mint; default for SOL.
    pub quote_mint: Pubkey,
    /// Per-coin creator fee rate; 0 means the schedule.
    pub creator_fee_bps: u64,
    /// Reserved.
    pub can_edit_creator_fee: bool,
    /// Holder-reward coin.
    pub is_holder_reward: bool,
}

/// Account lengths at which `BondingCurve` fields end, oldest first.
/// 49: reserves + complete; 81: +creator; 82: +mayhem; 83: +cashback;
/// 115: +quote_mint; 125: +creator_fee_bps, can_edit, holder_reward.
const CURVE_BOUNDARIES: [usize; 6] = [49, 81, 82, 83, 115, 125];

/// Decode a bonding curve.
///
/// # Errors
/// [`DecodeError`] for a wrong discriminator, a length that does not end on a
/// known field boundary, or non-zero bytes beyond the known fields.
pub fn decode_bonding_curve(data: &[u8]) -> Result<BondingCurve, DecodeError> {
    const WHAT: &str = "pump BondingCurve";
    expect_discriminator(data, &discriminator::BONDING_CURVE, WHAT)?;
    let len = data.len();
    let known = CURVE_BOUNDARIES
        .iter()
        .rev()
        .find(|b| len >= **b)
        .copied()
        .ok_or(DecodeError::Truncated {
            what: WHAT,
            needed: CURVE_BOUNDARIES[0],
            available: len,
        })?;
    if len < CURVE_BOUNDARIES[CURVE_BOUNDARIES.len() - 1] && len != known {
        return Err(DecodeError::UnsupportedLayout {
            what: WHAT,
            detail: "length does not end on a known field boundary",
        });
    }
    let mut r = Reader::new(&data[8..], WHAT);
    let mut curve = BondingCurve {
        virtual_token_reserves: r.u64()?,
        virtual_quote_reserves: r.u64()?,
        real_token_reserves: r.u64()?,
        real_quote_reserves: r.u64()?,
        token_total_supply: r.u64()?,
        complete: r.bool()?,
        creator: Pubkey::default(),
        is_mayhem_mode: false,
        is_cashback_coin: false,
        quote_mint: Pubkey::default(),
        creator_fee_bps: 0,
        can_edit_creator_fee: false,
        is_holder_reward: false,
    };
    if known >= 81 {
        curve.creator = r.pubkey()?;
    }
    if known >= 82 {
        curve.is_mayhem_mode = r.bool()?;
    }
    if known >= 83 {
        curve.is_cashback_coin = r.bool()?;
    }
    if known >= 115 {
        curve.quote_mint = r.pubkey()?;
    }
    if known >= 125 {
        curve.creator_fee_bps = r.u64()?;
        curve.can_edit_creator_fee = r.bool()?;
        curve.is_holder_reward = r.bool()?;
    }
    r.finish_zero_padded()?;
    Ok(curve)
}

/// The subset of `Global` quoting and building need, decoded strictly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Global {
    /// Fee rate used when no fee config exists.
    pub fee_basis_points: u64,
    /// Creator rate used when no fee config exists.
    pub creator_fee_basis_points: u64,
    /// Normal fee recipients: `fee_recipient` then `fee_recipients`.
    pub fee_recipients: Vec<Pubkey>,
    /// Mayhem-mode fee recipients: `reserved_fee_recipient` then the list.
    pub reserved_fee_recipients: Vec<Pubkey>,
    /// Buyback fee recipients.
    pub buyback_fee_recipients: Vec<Pubkey>,
    /// Share of the protocol fee routed to buyback, bps.
    pub buyback_basis_points: u64,
    /// Whether per-coin creator rates override the schedule.
    pub creator_fee_configurable: bool,
}

/// Decode `Global`. Accepts the documented lengths 1045, 1054 and 1087
/// (fields added by upgrades) followed only by zero padding.
///
/// # Errors
/// [`DecodeError`].
pub fn decode_global(data: &[u8]) -> Result<Global, DecodeError> {
    const WHAT: &str = "pump Global";
    expect_discriminator(data, &discriminator::GLOBAL, WHAT)?;
    let mut r = Reader::new(&data[8..], WHAT);
    let _initialized = r.bool()?;
    let _authority = r.pubkey()?;
    let fee_recipient = r.pubkey()?;
    let _initial_virtual_token_reserves = r.u64()?;
    let _initial_virtual_sol_reserves = r.u64()?;
    let _initial_real_token_reserves = r.u64()?;
    let _token_total_supply = r.u64()?;
    let fee_basis_points = r.u64()?;
    let _withdraw_authority = r.pubkey()?;
    let _enable_migrate = r.bool()?;
    let _pool_migration_fee = r.u64()?;
    let creator_fee_basis_points = r.u64()?;
    let mut fee_recipients = vec![fee_recipient];
    for _ in 0..7 {
        fee_recipients.push(r.pubkey()?);
    }
    let _set_creator_authority = r.pubkey()?;
    let _admin_set_creator_authority = r.pubkey()?;
    let _create_v2_enabled = r.bool()?;
    let _whitelist_pda = r.pubkey()?;
    let reserved = r.pubkey()?;
    let _mayhem_mode_enabled = r.bool()?;
    let mut reserved_fee_recipients = vec![reserved];
    for _ in 0..7 {
        reserved_fee_recipients.push(r.pubkey()?);
    }
    let _is_cashback_enabled = r.bool()?;
    let mut buyback_fee_recipients = Vec::with_capacity(8);
    for _ in 0..8 {
        buyback_fee_recipients.push(r.pubkey()?);
    }
    let buyback_basis_points = r.u64()?;
    let _initial_virtual_quote_reserves = r.u64()?;
    let _whitelisted_quote_mint = r.pubkey()?;
    // 1045 bytes end here.
    let mut creator_fee_configurable = false;
    if data.len() >= 1054 {
        creator_fee_configurable = r.bool()?;
        let _max_configurable_creator_fee_bps = r.u64()?;
    }
    if data.len() >= 1087 {
        let _holder_reward_claim_authority = r.pubkey()?;
        let _is_holder_reward_enabled = r.bool()?;
    }
    // Anything beyond the newest known field must be zero padding.
    r.finish_zero_padded()?;
    Ok(Global {
        fee_basis_points,
        creator_fee_basis_points,
        fee_recipients,
        reserved_fee_recipients,
        buyback_fee_recipients,
        buyback_basis_points,
        creator_fee_configurable,
    })
}

/// A fee schedule entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Fees {
    /// LP fee (AMM only).
    pub lp_fee_bps: u64,
    /// Protocol fee.
    pub protocol_fee_bps: u64,
    /// Creator fee.
    pub creator_fee_bps: u64,
}

/// A market-cap tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeeTier {
    /// Tier applies at or above this market cap (quote base units).
    pub market_cap_threshold: u128,
    /// Rates.
    pub fees: Fees,
}

/// The pump fees program's `FeeConfig`, shared by pump and PumpSwap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeeConfig {
    /// Non-canonical pools.
    pub flat_fees: Fees,
    /// SOL-like quotes.
    pub fee_tiers: Vec<FeeTier>,
    /// USDC quotes.
    pub stable_fee_tiers: Vec<FeeTier>,
    /// Other quotes; all-zero means "unset, use flat".
    pub exotic_flat_fees: Fees,
}

fn read_fees(r: &mut Reader<'_>) -> Result<Fees, DecodeError> {
    Ok(Fees {
        lp_fee_bps: r.u64()?,
        protocol_fee_bps: r.u64()?,
        creator_fee_bps: r.u64()?,
    })
}

fn read_tiers(r: &mut Reader<'_>) -> Result<Vec<FeeTier>, DecodeError> {
    let n = r.vec_len(40)?;
    (0..n)
        .map(|_| {
            Ok(FeeTier {
                market_cap_threshold: r.u128()?,
                fees: read_fees(r)?,
            })
        })
        .collect()
}

/// Decode `FeeConfig`. The account is fixed-size and zero-padded; an account
/// written before `exotic_flat_fees` existed ends in zero padding where that
/// field would be, which decodes as unset.
///
/// # Errors
/// [`DecodeError`].
pub fn decode_fee_config(data: &[u8]) -> Result<FeeConfig, DecodeError> {
    const WHAT: &str = "pump FeeConfig";
    expect_discriminator(data, &discriminator::FEE_CONFIG, WHAT)?;
    let mut r = Reader::new(&data[8..], WHAT);
    let _bump = r.u8()?;
    let _admin = r.pubkey()?;
    let flat_fees = read_fees(&mut r)?;
    let fee_tiers = read_tiers(&mut r)?;
    let stable_fee_tiers = read_tiers(&mut r)?;
    let exotic_flat_fees = if r.remaining() >= 24 {
        read_fees(&mut r)?
    } else {
        Fees::default()
    };
    r.finish_zero_padded()?;
    if fee_tiers.is_empty() {
        return Err(DecodeError::Invalid {
            what: WHAT,
            reason: "no fee tiers",
        });
    }
    Ok(FeeConfig {
        flat_fees,
        fee_tiers,
        stable_fee_tiers,
        exotic_flat_fees,
    })
}

/// `TradeEvent`, decoded strictly at its current layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TradeEvent {
    /// Base mint.
    pub mint: Pubkey,
    /// Quote moved before fees, lamports (0 for non-SOL quotes).
    pub sol_amount: u64,
    /// Tokens moved.
    pub token_amount: u64,
    /// Buy or sell.
    pub is_buy: bool,
    /// Trader.
    pub user: Pubkey,
    /// Post-trade virtual SOL reserves.
    pub virtual_sol_reserves: u64,
    /// Post-trade virtual token reserves.
    pub virtual_token_reserves: u64,
    /// Post-trade real SOL reserves.
    pub real_sol_reserves: u64,
    /// Post-trade real token reserves.
    pub real_token_reserves: u64,
    /// Fee recipient used.
    pub fee_recipient: Pubkey,
    /// Protocol fee rate charged.
    pub fee_basis_points: u64,
    /// Protocol fee charged (includes the buyback share).
    pub fee: u64,
    /// Creator.
    pub creator: Pubkey,
    /// Creator fee rate charged.
    pub creator_fee_basis_points: u64,
    /// Creator fee charged.
    pub creator_fee: u64,
    /// Which instruction ran, as named by the program.
    pub ix_name: String,
    /// Mayhem mode.
    pub mayhem_mode: bool,
    /// Cashback charged.
    pub cashback: u64,
    /// Buyback share rate of the protocol fee.
    pub buyback_fee_basis_points: u64,
    /// Buyback share of the protocol fee.
    pub buyback_fee: u64,
    /// Quote mint (default for SOL).
    pub quote_mint: Pubkey,
    /// Quote moved before fees, in quote base units.
    pub quote_amount: u64,
    /// Post-trade virtual quote reserves.
    pub virtual_quote_reserves: u64,
    /// Post-trade real quote reserves.
    pub real_quote_reserves: u64,
    /// Holder-reward share.
    pub holder_rewards: u64,
}

/// Decode a `TradeEvent` body (after the discriminator).
///
/// # Errors
/// [`DecodeError`], including [`DecodeError::UnsupportedLayout`] for any
/// length other than the current layout's.
pub fn decode_trade_event(body: &[u8]) -> Result<TradeEvent, DecodeError> {
    let mut r = Reader::new(body, "pump TradeEvent");
    let mint = r.pubkey()?;
    let sol_amount = r.u64()?;
    let token_amount = r.u64()?;
    let is_buy = r.bool()?;
    let user = r.pubkey()?;
    let _timestamp = r.i64()?;
    let virtual_sol_reserves = r.u64()?;
    let virtual_token_reserves = r.u64()?;
    let real_sol_reserves = r.u64()?;
    let real_token_reserves = r.u64()?;
    let fee_recipient = r.pubkey()?;
    let fee_basis_points = r.u64()?;
    let fee = r.u64()?;
    let creator = r.pubkey()?;
    let creator_fee_basis_points = r.u64()?;
    let creator_fee = r.u64()?;
    let _track_volume = r.bool()?;
    let _total_unclaimed_tokens = r.u64()?;
    let _total_claimed_tokens = r.u64()?;
    let _current_sol_volume = r.u64()?;
    let _last_update_timestamp = r.i64()?;
    let ix_name = r.string()?;
    let mayhem_mode = r.bool()?;
    let _cashback_fee_basis_points = r.u64()?;
    let cashback = r.u64()?;
    let buyback_fee_basis_points = r.u64()?;
    let buyback_fee = r.u64()?;
    let shareholders = r.vec_len(34)?;
    for _ in 0..shareholders {
        let _address = r.pubkey()?;
        let _share_bps = r.u16()?;
    }
    let quote_mint = r.pubkey()?;
    let quote_amount = r.u64()?;
    let virtual_quote_reserves = r.u64()?;
    let real_quote_reserves = r.u64()?;
    let _holder_rewards_bps = r.u64()?;
    let holder_rewards = r.u64()?;
    r.finish()?;
    Ok(TradeEvent {
        mint,
        sol_amount,
        token_amount,
        is_buy,
        user,
        virtual_sol_reserves,
        virtual_token_reserves,
        real_sol_reserves,
        real_token_reserves,
        fee_recipient,
        fee_basis_points,
        fee,
        creator,
        creator_fee_basis_points,
        creator_fee,
        ix_name,
        mayhem_mode,
        cashback,
        buyback_fee_basis_points,
        buyback_fee,
        quote_mint,
        quote_amount,
        virtual_quote_reserves,
        real_quote_reserves,
        holder_rewards,
    })
}

/// `CreateEvent` fields the adapter uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CreateEvent {
    /// Mint.
    pub mint: Pubkey,
    /// Curve.
    pub bonding_curve: Pubkey,
    /// Creator.
    pub creator: Pubkey,
    /// Quote mint (default for SOL).
    pub quote_mint: Pubkey,
}

/// Decode a `CreateEvent` body.
///
/// # Errors
/// [`DecodeError`].
pub fn decode_create_event(body: &[u8]) -> Result<CreateEvent, DecodeError> {
    let mut r = Reader::new(body, "pump CreateEvent");
    let _name = r.string()?;
    let _symbol = r.string()?;
    let _uri = r.string()?;
    let mint = r.pubkey()?;
    let bonding_curve = r.pubkey()?;
    let _user = r.pubkey()?;
    let creator = r.pubkey()?;
    let _timestamp = r.i64()?;
    for _ in 0..4 {
        r.u64()?;
    }
    let _token_program = r.pubkey()?;
    let _is_mayhem_mode = r.bool()?;
    let _is_cashback_enabled = r.bool()?;
    let quote_mint = r.pubkey()?;
    let _virtual_quote_reserves = r.u64()?;
    let _creator_fee_bps = r.u64()?;
    let _is_holder_reward = r.bool()?;
    r.finish()?;
    Ok(CreateEvent {
        mint,
        bonding_curve,
        creator,
        quote_mint,
    })
}

/// `CompletePumpAmmMigrationEvent` fields the adapter uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MigrationEvent {
    /// Mint.
    pub mint: Pubkey,
    /// Curve.
    pub bonding_curve: Pubkey,
    /// Destination PumpSwap pool.
    pub pool: Pubkey,
}

/// Decode a `CompletePumpAmmMigrationEvent` body.
///
/// # Errors
/// [`DecodeError`].
pub fn decode_migration_event(body: &[u8]) -> Result<MigrationEvent, DecodeError> {
    let mut r = Reader::new(body, "pump CompletePumpAmmMigrationEvent");
    let _user = r.pubkey()?;
    let mint = r.pubkey()?;
    let _mint_amount = r.u64()?;
    let _sol_amount = r.u64()?;
    let _pool_migration_fee = r.u64()?;
    let bonding_curve = r.pubkey()?;
    let _timestamp = r.i64()?;
    let pool = r.pubkey()?;
    let _quote_mint = r.pubkey()?;
    r.finish()?;
    Ok(MigrationEvent {
        mint,
        bonding_curve,
        pool,
    })
}

/// A decoded trade instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TradeInstruction {
    /// `buy`: exact tokens out, at most `max_quote` in.
    Buy {
        /// Tokens.
        amount: u64,
        /// Guard.
        max_quote: u64,
    },
    /// `buy_exact_sol_in`: exact quote in, at least `min_tokens` out.
    BuyExactSolIn {
        /// Quote to spend.
        spendable: u64,
        /// Guard.
        min_tokens: u64,
    },
    /// `sell`: exact tokens in, at least `min_quote` out.
    Sell {
        /// Tokens.
        amount: u64,
        /// Guard.
        min_quote: u64,
    },
    /// `buy_v2`.
    BuyV2 {
        /// Tokens.
        amount: u64,
        /// Guard.
        max_quote: u64,
    },
    /// `sell_v2`.
    SellV2 {
        /// Tokens.
        amount: u64,
        /// Guard.
        min_quote: u64,
    },
    /// `buy_exact_quote_in_v2`.
    BuyExactQuoteInV2 {
        /// Quote to spend.
        spendable: u64,
        /// Guard.
        min_tokens: u64,
    },
}

impl TradeInstruction {
    /// Whether this is a v2 (27/26-account unified) instruction.
    #[must_use]
    pub const fn is_v2(&self) -> bool {
        matches!(
            self,
            Self::BuyV2 { .. } | Self::SellV2 { .. } | Self::BuyExactQuoteInV2 { .. }
        )
    }

    /// Minimum account count the layout names.
    #[must_use]
    pub const fn named_accounts(&self) -> usize {
        match self {
            Self::Buy { .. } | Self::BuyExactSolIn { .. } => 16,
            Self::Sell { .. } => 14,
            Self::BuyV2 { .. } | Self::BuyExactQuoteInV2 { .. } => 27,
            Self::SellV2 { .. } => 26,
        }
    }

    /// Index of the bonding curve account.
    #[must_use]
    pub const fn curve_index(&self) -> usize {
        if self.is_v2() { 10 } else { 3 }
    }

    /// Index of the base mint account.
    #[must_use]
    pub const fn mint_index(&self) -> usize {
        if self.is_v2() { 1 } else { 2 }
    }

    /// Index of the user (signer) account.
    #[must_use]
    pub const fn user_index(&self) -> usize {
        if self.is_v2() { 13 } else { 6 }
    }
}

/// Decode trade instruction data. `None` when the discriminator is not a
/// trade instruction (other pump instructions are not errors).
///
/// Only the two leading `u64` arguments are read. Bytes after them are
/// **accepted and ignored**, because the program accepts them: successful
/// mainnet `buy` instructions carry 0, 1 and 2 bytes after the amounts
/// (e.g. `5pmqoi4TvkwXFyUhZZDkkE1uk6fPisr41VcAD5iq1bzdqoAt26C2brEmkCjP6p295fNGyRB8VwLCs1DUnqgj9rdx`,
/// 26 bytes, `…0101`), consistent with Anchor reading only the bytes its
/// argument types need. Nothing the adapter relies on lives in those bytes.
///
/// # Errors
/// [`DecodeError::Truncated`] when the discriminator is a trade but the two
/// amounts are not present.
pub fn decode_trade_instruction(data: &[u8]) -> Result<Option<TradeInstruction>, DecodeError> {
    let Some(disc) = data.get(..8) else {
        return Ok(None);
    };
    let args = &data[8..];
    let two = |what: &'static str| -> Result<(u64, u64), DecodeError> {
        let mut r = Reader::new(args, what);
        Ok((r.u64()?, r.u64()?))
    };
    let ix = if disc == instruction::BUY {
        let (amount, max_quote) = two("pump buy args")?;
        TradeInstruction::Buy { amount, max_quote }
    } else if disc == instruction::BUY_EXACT_SOL_IN {
        let (spendable, min_tokens) = two("pump buy_exact_sol_in args")?;
        TradeInstruction::BuyExactSolIn {
            spendable,
            min_tokens,
        }
    } else if disc == instruction::SELL {
        let (amount, min_quote) = two("pump sell args")?;
        TradeInstruction::Sell { amount, min_quote }
    } else if disc == instruction::BUY_V2 {
        let (amount, max_quote) = two("pump buy_v2 args")?;
        TradeInstruction::BuyV2 { amount, max_quote }
    } else if disc == instruction::SELL_V2 {
        let (amount, min_quote) = two("pump sell_v2 args")?;
        TradeInstruction::SellV2 { amount, min_quote }
    } else if disc == instruction::BUY_EXACT_QUOTE_IN_V2 {
        let (spendable, min_tokens) = two("pump buy_exact_quote_in_v2 args")?;
        TradeInstruction::BuyExactQuoteInV2 {
            spendable,
            min_tokens,
        }
    } else {
        return Ok(None);
    };
    Ok(Some(ix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn curve_bytes(len: usize) -> Vec<u8> {
        let mut d = discriminator::BONDING_CURVE.to_vec();
        d.extend_from_slice(&1_000u64.to_le_bytes());
        d.extend_from_slice(&30u64.to_le_bytes());
        d.extend_from_slice(&800u64.to_le_bytes());
        d.extend_from_slice(&0u64.to_le_bytes());
        d.extend_from_slice(&1_000u64.to_le_bytes());
        d.push(0);
        d.resize(len, 0);
        d
    }

    #[test]
    fn a_curve_decodes_at_every_known_length() {
        for len in [49, 81, 82, 83, 115, 125, 151] {
            let curve = decode_bonding_curve(&curve_bytes(len)).unwrap();
            assert_eq!(curve.virtual_token_reserves, 1_000, "len {len}");
        }
    }

    #[test]
    fn a_curve_at_an_unknown_length_is_rejected() {
        for len in [50, 80, 100, 124] {
            assert!(
                matches!(
                    decode_bonding_curve(&curve_bytes(len)),
                    Err(DecodeError::UnsupportedLayout { .. })
                ),
                "len {len}"
            );
        }
    }

    #[test]
    fn unknown_bytes_past_the_known_curve_fields_are_rejected() {
        let mut d = curve_bytes(151);
        d[140] = 1;
        assert!(matches!(
            decode_bonding_curve(&d),
            Err(DecodeError::UnsupportedLayout { .. })
        ));
    }

    #[test]
    fn wrong_discriminators_are_rejected() {
        let mut d = curve_bytes(151);
        d[0] ^= 1;
        assert!(matches!(
            decode_bonding_curve(&d),
            Err(DecodeError::WrongDiscriminator { .. })
        ));
        assert!(matches!(
            decode_global(&d),
            Err(DecodeError::WrongDiscriminator { .. })
        ));
        assert!(matches!(
            decode_fee_config(&d),
            Err(DecodeError::WrongDiscriminator { .. })
        ));
    }

    #[test]
    fn trade_instruction_arguments_decode_and_truncation_is_rejected() {
        let mut buy = instruction::BUY.to_vec();
        buy.extend_from_slice(&5u64.to_le_bytes());
        buy.extend_from_slice(&7u64.to_le_bytes());
        assert_eq!(
            decode_trade_instruction(&buy).unwrap(),
            Some(TradeInstruction::Buy {
                amount: 5,
                max_quote: 7
            })
        );
        // Mainnet carries 0, 1 and 2 trailing bytes on successful buys; the
        // program accepts them, so the adapter must too.
        for trailing in [&[1u8][..], &[1, 1], &[0]] {
            let mut data = buy.clone();
            data.extend_from_slice(trailing);
            assert_eq!(
                decode_trade_instruction(&data).unwrap(),
                Some(TradeInstruction::Buy {
                    amount: 5,
                    max_quote: 7
                })
            );
        }
        assert!(
            matches!(
                decode_trade_instruction(&buy[..20]),
                Err(DecodeError::Truncated { .. })
            ),
            "a missing amount is an error"
        );
        let mut sell = instruction::SELL.to_vec();
        sell.extend_from_slice(&3u64.to_le_bytes());
        assert!(
            decode_trade_instruction(&sell).is_err(),
            "sell without its guard"
        );

        assert_eq!(
            decode_trade_instruction(&[1, 2, 3]).unwrap(),
            None,
            "too short to be a trade"
        );
        assert_eq!(
            decode_trade_instruction(&[9; 24]).unwrap(),
            None,
            "another instruction"
        );
    }

    proptest! {
        #[test]
        fn hostile_bytes_never_panic(data in proptest::collection::vec(any::<u8>(), 0..1200)) {
            let _ = decode_bonding_curve(&data);
            let _ = decode_global(&data);
            let _ = decode_fee_config(&data);
            let _ = decode_trade_event(&data);
            let _ = decode_create_event(&data);
            let _ = decode_migration_event(&data);
            let _ = decode_trade_instruction(&data);
        }

        #[test]
        fn discriminator_prefixed_garbage_never_panics(tail in proptest::collection::vec(any::<u8>(), 0..1200)) {
            for disc in [discriminator::BONDING_CURVE, discriminator::GLOBAL, discriminator::FEE_CONFIG] {
                let mut d = disc.to_vec();
                d.extend_from_slice(&tail);
                let _ = decode_bonding_curve(&d);
                let _ = decode_global(&d);
                let _ = decode_fee_config(&d);
            }
            for disc in [instruction::BUY, instruction::SELL, instruction::BUY_EXACT_SOL_IN, instruction::BUY_V2, instruction::SELL_V2, instruction::BUY_EXACT_QUOTE_IN_V2] {
                let mut d = disc.to_vec();
                d.extend_from_slice(&tail);
                let _ = decode_trade_instruction(&d);
            }
        }
    }
}
