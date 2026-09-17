//! PumpSwap byte layouts: accounts, events and instruction data.
//!
//! Source: `idl/pump_amm.json` in `pump-fun/pump-public-docs` (fetched
//! 2026-09-16) and the account-length history in `pump-rust-client` 0.1.13.
//! Every layout is held to recorded mainnet transactions in the fixture
//! tests, because the program is closed source.

use tool_types::Pubkey;

use crate::DecodeError;
use crate::bytes::Reader;

/// Account discriminators.
pub mod discriminator {
    /// `Pool`.
    pub const POOL: [u8; 8] = [241, 154, 109, 4, 17, 177, 109, 188];
    /// `GlobalConfig`.
    pub const GLOBAL_CONFIG: [u8; 8] = [149, 8, 156, 202, 160, 252, 176, 217];
}

/// Instruction discriminators.
pub mod instruction {
    /// `buy(base_amount_out, max_quote_amount_in, track_volume)`.
    pub const BUY: [u8; 8] = [102, 6, 61, 18, 1, 218, 235, 234];
    /// `sell(base_amount_in, min_quote_amount_out)`.
    pub const SELL: [u8; 8] = [51, 230, 133, 164, 1, 127, 131, 173];
    /// `buy_exact_quote_in(spendable_quote_in, min_base_amount_out, track_volume)`.
    pub const BUY_EXACT_QUOTE_IN: [u8; 8] = [198, 46, 21, 82, 180, 217, 232, 112];
    /// `boost_buy_and_burn(quote_amount_in, min_base_amount_burned)`: the
    /// boost authority buys with the pool's boost vault and burns the base.
    pub const BOOST_BUY_AND_BURN: [u8; 8] = [105, 68, 6, 175, 0, 7, 35, 162];
}

/// Event discriminators.
pub mod event {
    /// `BuyEvent`.
    pub const BUY: [u8; 8] = [103, 244, 82, 31, 44, 245, 119, 119];
    /// `SellEvent`.
    pub const SELL: [u8; 8] = [62, 47, 55, 10, 165, 3, 220, 42];
    /// `CreatePoolEvent`.
    pub const CREATE_POOL: [u8; 8] = [177, 49, 12, 210, 160, 118, 167, 116];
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

/// `Pool` account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pool {
    /// Pool index in its PDA seeds.
    pub index: u16,
    /// Pool creator: the pump pool authority for canonical pump pools.
    pub creator: Pubkey,
    /// Base mint.
    pub base_mint: Pubkey,
    /// Quote mint.
    pub quote_mint: Pubkey,
    /// Base vault.
    pub base_token_account: Pubkey,
    /// Quote vault.
    pub quote_token_account: Pubkey,
    /// LP supply.
    pub lp_supply: u64,
    /// Coin creator; default when the pool pays no creator fee.
    pub coin_creator: Pubkey,
    /// Mayhem mode.
    pub is_mayhem_mode: bool,
    /// Cashback coin.
    pub is_cashback_coin: bool,
    /// Boost: quote reserves the pool prices against beyond its vault.
    pub virtual_quote_reserves: i128,
    /// Per-pool creator rate; 0 means the schedule's.
    pub creator_fee_bps: u64,
    /// Reserved.
    pub can_edit_creator_fee: bool,
    /// Holder-reward pool.
    pub is_holder_reward: bool,
}

/// Lengths at which `Pool` fields end, oldest first: 211 without the coin
/// creator, 243 with it, 245 with the mayhem and cashback flags, 261 with
/// boost, 271 with the configurable creator fee.
const POOL_BOUNDARIES: [usize; 5] = [211, 243, 245, 261, 271];

/// Decode a pool.
///
/// # Errors
/// [`DecodeError`].
pub fn decode_pool(data: &[u8]) -> Result<Pool, DecodeError> {
    const WHAT: &str = "PumpSwap Pool";
    expect_discriminator(data, &discriminator::POOL, WHAT)?;
    let len = data.len();
    let known = POOL_BOUNDARIES
        .iter()
        .rev()
        .find(|b| len >= **b)
        .copied()
        .ok_or(DecodeError::Truncated {
            what: WHAT,
            needed: POOL_BOUNDARIES[0],
            available: len,
        })?;
    if len < POOL_BOUNDARIES[POOL_BOUNDARIES.len() - 1] && len != known {
        return Err(DecodeError::UnsupportedLayout {
            what: WHAT,
            detail: "length does not end on a known field boundary",
        });
    }
    let mut r = Reader::new(&data[8..], WHAT);
    let _pool_bump = r.u8()?;
    let index = r.u16()?;
    let creator = r.pubkey()?;
    let base_mint = r.pubkey()?;
    let quote_mint = r.pubkey()?;
    let _lp_mint = r.pubkey()?;
    let base_token_account = r.pubkey()?;
    let quote_token_account = r.pubkey()?;
    let lp_supply = r.u64()?;
    let mut pool = Pool {
        index,
        creator,
        base_mint,
        quote_mint,
        base_token_account,
        quote_token_account,
        lp_supply,
        coin_creator: Pubkey::default(),
        is_mayhem_mode: false,
        is_cashback_coin: false,
        virtual_quote_reserves: 0,
        creator_fee_bps: 0,
        can_edit_creator_fee: false,
        is_holder_reward: false,
    };
    if known >= 243 {
        pool.coin_creator = r.pubkey()?;
    }
    if known >= 245 {
        pool.is_mayhem_mode = r.bool()?;
        pool.is_cashback_coin = r.bool()?;
    }
    if known >= 261 {
        pool.virtual_quote_reserves = r.i128()?;
    }
    if known >= 271 {
        pool.creator_fee_bps = r.u64()?;
        pool.can_edit_creator_fee = r.bool()?;
        pool.is_holder_reward = r.bool()?;
    }
    r.finish_zero_padded()?;
    Ok(pool)
}

/// The `GlobalConfig` fields quoting and building need.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobalConfig {
    /// LP fee when no fee config exists.
    pub lp_fee_basis_points: u64,
    /// Protocol fee when no fee config exists.
    pub protocol_fee_basis_points: u64,
    /// Creator fee when no fee config exists.
    pub coin_creator_fee_basis_points: u64,
    /// Bit flags disabling create, deposit, withdraw, buy and sell.
    pub disable_flags: u8,
    /// Permitted protocol fee recipients.
    pub protocol_fee_recipients: Vec<Pubkey>,
    /// Permitted buyback fee recipients.
    pub buyback_fee_recipients: Vec<Pubkey>,
    /// Share of the protocol fee routed to buyback, bps.
    pub buyback_basis_points: u64,
    /// Whether per-pool creator rates override the schedule.
    pub creator_fee_configurable: bool,
}

impl GlobalConfig {
    /// Whether buys are disabled.
    #[must_use]
    pub const fn buys_disabled(&self) -> bool {
        self.disable_flags & 0b1000 != 0
    }

    /// Whether sells are disabled.
    #[must_use]
    pub const fn sells_disabled(&self) -> bool {
        self.disable_flags & 0b1_0000 != 0
    }
}

/// Decode `GlobalConfig`.
///
/// # Errors
/// [`DecodeError`].
pub fn decode_global_config(data: &[u8]) -> Result<GlobalConfig, DecodeError> {
    const WHAT: &str = "PumpSwap GlobalConfig";
    expect_discriminator(data, &discriminator::GLOBAL_CONFIG, WHAT)?;
    let mut r = Reader::new(&data[8..], WHAT);
    let _admin = r.pubkey()?;
    let lp_fee_basis_points = r.u64()?;
    let protocol_fee_basis_points = r.u64()?;
    let disable_flags = r.u8()?;
    let mut protocol_fee_recipients = Vec::with_capacity(8);
    for _ in 0..8 {
        protocol_fee_recipients.push(r.pubkey()?);
    }
    let coin_creator_fee_basis_points = r.u64()?;
    let _admin_set_coin_creator_authority = r.pubkey()?;
    let _whitelist_pda = r.pubkey()?;
    let _reserved_fee_recipient = r.pubkey()?;
    let _mayhem_mode_enabled = r.bool()?;
    for _ in 0..7 {
        let _reserved = r.pubkey()?;
    }
    let _is_cashback_enabled = r.bool()?;
    let mut buyback_fee_recipients = Vec::with_capacity(8);
    for _ in 0..8 {
        buyback_fee_recipients.push(r.pubkey()?);
    }
    let buyback_basis_points = r.u64()?;
    let _boost_authority = r.pubkey()?;
    let _boost_enabled = r.bool()?;
    let mut creator_fee_configurable = false;
    if r.remaining() >= 9 {
        creator_fee_configurable = r.bool()?;
        let _max_configurable_creator_fee_bps = r.u64()?;
    }
    r.finish_zero_padded()?;
    Ok(GlobalConfig {
        lp_fee_basis_points,
        protocol_fee_basis_points,
        coin_creator_fee_basis_points,
        disable_flags,
        protocol_fee_recipients,
        buyback_fee_recipients,
        buyback_basis_points,
        creator_fee_configurable,
    })
}

/// A buy or sell event. The reserve fields are **pre-trade**.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TradeEvent {
    /// True for `BuyEvent`.
    pub is_buy: bool,
    /// Base tokens that moved.
    pub base_amount: u64,
    /// Quote from the curve, before fees.
    pub quote_amount: u64,
    /// Pre-trade base vault balance.
    pub pool_base_reserves: u64,
    /// Pre-trade quote vault balance.
    pub pool_quote_reserves: u64,
    /// Pool.
    pub pool: Pubkey,
    /// Trader.
    pub user: Pubkey,
    /// LP fee rate.
    pub lp_fee_basis_points: u64,
    /// LP fee.
    pub lp_fee: u64,
    /// Protocol fee rate.
    pub protocol_fee_basis_points: u64,
    /// Protocol fee, buyback share included.
    pub protocol_fee: u64,
    /// Protocol fee recipient.
    pub protocol_fee_recipient: Pubkey,
    /// Coin creator.
    pub coin_creator: Pubkey,
    /// Creator fee rate.
    pub coin_creator_fee_basis_points: u64,
    /// Creator fee.
    pub coin_creator_fee: u64,
    /// Cashback charged.
    pub cashback: u64,
    /// Buyback share rate of the protocol fee.
    pub buyback_fee_basis_points: u64,
    /// Buyback share.
    pub buyback_fee: u64,
    /// Boost reserves the pool priced against.
    pub virtual_quote_reserves: i128,
    /// Base mint supply at the trade.
    pub base_supply: u64,
    /// Holder-reward share.
    pub holder_rewards: u64,
    /// Quote the trader paid (buy) or received (sell), net of fees.
    pub user_quote_amount: u64,
}

/// Decode a `BuyEvent` body.
///
/// # Errors
/// [`DecodeError`].
pub fn decode_buy_event(body: &[u8]) -> Result<TradeEvent, DecodeError> {
    let mut r = Reader::new(body, "PumpSwap BuyEvent");
    let _timestamp = r.i64()?;
    let base_amount = r.u64()?;
    let _max_quote_amount_in = r.u64()?;
    let _user_base_token_reserves = r.u64()?;
    let _user_quote_token_reserves = r.u64()?;
    let pool_base_reserves = r.u64()?;
    let pool_quote_reserves = r.u64()?;
    let quote_amount = r.u64()?;
    let lp_fee_basis_points = r.u64()?;
    let lp_fee = r.u64()?;
    let protocol_fee_basis_points = r.u64()?;
    let protocol_fee = r.u64()?;
    let _quote_amount_in_with_lp_fee = r.u64()?;
    let user_quote_amount = r.u64()?;
    let pool = r.pubkey()?;
    let user = r.pubkey()?;
    let _user_base_token_account = r.pubkey()?;
    let _user_quote_token_account = r.pubkey()?;
    let protocol_fee_recipient = r.pubkey()?;
    let _protocol_fee_recipient_token_account = r.pubkey()?;
    let coin_creator = r.pubkey()?;
    let coin_creator_fee_basis_points = r.u64()?;
    let coin_creator_fee = r.u64()?;
    let _track_volume = r.bool()?;
    let _total_unclaimed_tokens = r.u64()?;
    let _total_claimed_tokens = r.u64()?;
    let _current_sol_volume = r.u64()?;
    let _last_update_timestamp = r.i64()?;
    let _min_base_amount_out = r.u64()?;
    let _ix_name = r.string()?;
    let _cashback_fee_basis_points = r.u64()?;
    let cashback = r.u64()?;
    let buyback_fee_basis_points = r.u64()?;
    let buyback_fee = r.u64()?;
    let virtual_quote_reserves = r.i128()?;
    let _can_boost = r.bool()?;
    let base_supply = r.u64()?;
    let _holder_rewards_bps = r.u64()?;
    let holder_rewards = r.u64()?;
    r.finish()?;
    Ok(TradeEvent {
        is_buy: true,
        base_amount,
        quote_amount,
        pool_base_reserves,
        pool_quote_reserves,
        pool,
        user,
        lp_fee_basis_points,
        lp_fee,
        protocol_fee_basis_points,
        protocol_fee,
        protocol_fee_recipient,
        coin_creator,
        coin_creator_fee_basis_points,
        coin_creator_fee,
        cashback,
        buyback_fee_basis_points,
        buyback_fee,
        virtual_quote_reserves,
        base_supply,
        holder_rewards,
        user_quote_amount,
    })
}

/// Decode a `SellEvent` body.
///
/// # Errors
/// [`DecodeError`].
pub fn decode_sell_event(body: &[u8]) -> Result<TradeEvent, DecodeError> {
    let mut r = Reader::new(body, "PumpSwap SellEvent");
    let _timestamp = r.i64()?;
    let base_amount = r.u64()?;
    let _min_quote_amount_out = r.u64()?;
    let _user_base_token_reserves = r.u64()?;
    let _user_quote_token_reserves = r.u64()?;
    let pool_base_reserves = r.u64()?;
    let pool_quote_reserves = r.u64()?;
    let quote_amount = r.u64()?;
    let lp_fee_basis_points = r.u64()?;
    let lp_fee = r.u64()?;
    let protocol_fee_basis_points = r.u64()?;
    let protocol_fee = r.u64()?;
    let _quote_amount_out_without_lp_fee = r.u64()?;
    let user_quote_amount = r.u64()?;
    let pool = r.pubkey()?;
    let user = r.pubkey()?;
    let _user_base_token_account = r.pubkey()?;
    let _user_quote_token_account = r.pubkey()?;
    let protocol_fee_recipient = r.pubkey()?;
    let _protocol_fee_recipient_token_account = r.pubkey()?;
    let coin_creator = r.pubkey()?;
    let coin_creator_fee_basis_points = r.u64()?;
    let coin_creator_fee = r.u64()?;
    let _cashback_fee_basis_points = r.u64()?;
    let cashback = r.u64()?;
    let buyback_fee_basis_points = r.u64()?;
    let buyback_fee = r.u64()?;
    let virtual_quote_reserves = r.i128()?;
    let _can_boost = r.bool()?;
    let base_supply = r.u64()?;
    let _holder_rewards_bps = r.u64()?;
    let holder_rewards = r.u64()?;
    r.finish()?;
    Ok(TradeEvent {
        is_buy: false,
        base_amount,
        quote_amount,
        pool_base_reserves,
        pool_quote_reserves,
        pool,
        user,
        lp_fee_basis_points,
        lp_fee,
        protocol_fee_basis_points,
        protocol_fee,
        protocol_fee_recipient,
        coin_creator,
        coin_creator_fee_basis_points,
        coin_creator_fee,
        cashback,
        buyback_fee_basis_points,
        buyback_fee,
        virtual_quote_reserves,
        base_supply,
        holder_rewards,
        user_quote_amount,
    })
}

/// `CreatePoolEvent` fields the adapter uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CreatePoolEvent {
    /// Pool.
    pub pool: Pubkey,
    /// Base mint.
    pub base_mint: Pubkey,
    /// Quote mint.
    pub quote_mint: Pubkey,
    /// Pool creator.
    pub creator: Pubkey,
    /// Coin creator.
    pub coin_creator: Pubkey,
}

/// Decode a `CreatePoolEvent` body.
///
/// # Errors
/// [`DecodeError`].
pub fn decode_create_pool_event(body: &[u8]) -> Result<CreatePoolEvent, DecodeError> {
    let mut r = Reader::new(body, "PumpSwap CreatePoolEvent");
    let _timestamp = r.i64()?;
    let _index = r.u16()?;
    let creator = r.pubkey()?;
    let base_mint = r.pubkey()?;
    let quote_mint = r.pubkey()?;
    let _base_mint_decimals = r.u8()?;
    let _quote_mint_decimals = r.u8()?;
    // base_amount_in, quote_amount_in, pool_base_amount, pool_quote_amount,
    // minimum_liquidity, initial_liquidity, lp_token_amount_out.
    for _ in 0..7 {
        let _amount = r.u64()?;
    }
    let _pool_bump = r.u8()?;
    let pool = r.pubkey()?;
    let _lp_mint = r.pubkey()?;
    let _user_base_token_account = r.pubkey()?;
    let _user_quote_token_account = r.pubkey()?;
    let coin_creator = r.pubkey()?;
    let _is_mayhem_mode = r.bool()?;
    let _creator_fee_bps = r.u64()?;
    let _can_edit_creator_fee = r.bool()?;
    let _is_holder_reward = r.bool()?;
    r.finish()?;
    Ok(CreatePoolEvent {
        pool,
        base_mint,
        quote_mint,
        creator,
        coin_creator,
    })
}

/// A decoded trade instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TradeInstruction {
    /// `buy`: exact base out, at most `max_quote` in.
    Buy {
        /// Base tokens wanted.
        base_out: u64,
        /// Guard.
        max_quote: u64,
    },
    /// `buy_exact_quote_in`: exact quote in, at least `min_base` out.
    BuyExactQuoteIn {
        /// Quote to spend.
        spendable: u64,
        /// Guard.
        min_base: u64,
    },
    /// `sell`: exact base in, at least `min_quote` out.
    Sell {
        /// Base tokens sold.
        base_in: u64,
        /// Guard.
        min_quote: u64,
    },
}

impl TradeInstruction {
    /// Accounts the IDL names for this instruction.
    #[must_use]
    pub const fn named_accounts(&self) -> usize {
        match self {
            Self::Buy { .. } | Self::BuyExactQuoteIn { .. } => 23,
            Self::Sell { .. } => 21,
        }
    }

    /// Whether the trader receives base tokens.
    #[must_use]
    pub const fn is_buy(&self) -> bool {
        !matches!(self, Self::Sell { .. })
    }
}

/// Decode trade instruction data, reading only the two leading amounts and
/// ignoring trailing bytes, as the program does.
///
/// # Errors
/// [`DecodeError::Truncated`] when the amounts are not present.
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
        let (base_out, max_quote) = two("PumpSwap buy args")?;
        TradeInstruction::Buy {
            base_out,
            max_quote,
        }
    } else if disc == instruction::SELL {
        let (base_in, min_quote) = two("PumpSwap sell args")?;
        TradeInstruction::Sell { base_in, min_quote }
    } else if disc == instruction::BUY_EXACT_QUOTE_IN {
        let (spendable, min_base) = two("PumpSwap buy_exact_quote_in args")?;
        TradeInstruction::BuyExactQuoteIn {
            spendable,
            min_base,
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

    fn pool_bytes(len: usize) -> Vec<u8> {
        let mut d = discriminator::POOL.to_vec();
        d.push(250);
        d.extend_from_slice(&7u16.to_le_bytes());
        // creator, base mint, quote mint, lp mint, base vault, quote vault:
        // 8 + 1 + 2 + 6 × 32 + 8 = 211, the first boundary.
        for _ in 0..6 {
            d.extend_from_slice(&[3u8; 32]);
        }
        d.extend_from_slice(&11u64.to_le_bytes());
        d.resize(len, 0);
        d
    }

    #[test]
    fn a_pool_decodes_at_every_known_length() {
        for len in [211, 243, 245, 261, 271, 301] {
            let pool = decode_pool(&pool_bytes(len)).unwrap();
            assert_eq!(pool.index, 7, "len {len}");
            assert_eq!(pool.lp_supply, 11, "len {len}");
        }
    }

    #[test]
    fn a_pool_at_an_unknown_length_is_rejected() {
        for len in [212, 260, 270] {
            assert!(
                matches!(
                    decode_pool(&pool_bytes(len)),
                    Err(DecodeError::UnsupportedLayout { .. })
                ),
                "len {len}"
            );
        }
    }

    #[test]
    fn instruction_arguments_decode_with_and_without_trailing_bytes() {
        let mut buy = instruction::BUY.to_vec();
        buy.extend_from_slice(&9u64.to_le_bytes());
        buy.extend_from_slice(&5u64.to_le_bytes());
        let want = Some(TradeInstruction::Buy {
            base_out: 9,
            max_quote: 5,
        });
        assert_eq!(decode_trade_instruction(&buy).unwrap(), want);
        let mut with_tail = buy.clone();
        with_tail.extend_from_slice(&[1, 1]);
        assert_eq!(decode_trade_instruction(&with_tail).unwrap(), want);
        assert!(decode_trade_instruction(&buy[..18]).is_err());
        assert_eq!(decode_trade_instruction(&[7; 30]).unwrap(), None);
    }

    #[test]
    fn disable_flags_are_read_by_bit() {
        let config = |flags: u8| GlobalConfig {
            lp_fee_basis_points: 0,
            protocol_fee_basis_points: 0,
            coin_creator_fee_basis_points: 0,
            disable_flags: flags,
            protocol_fee_recipients: Vec::new(),
            buyback_fee_recipients: Vec::new(),
            buyback_basis_points: 0,
            creator_fee_configurable: false,
        };
        assert!(!config(0).buys_disabled() && !config(0).sells_disabled());
        assert!(config(0b1000).buys_disabled() && !config(0b1000).sells_disabled());
        assert!(config(0b1_0000).sells_disabled());
    }

    proptest! {
        #[test]
        fn hostile_bytes_never_panic(data in proptest::collection::vec(any::<u8>(), 0..1400)) {
            let _ = decode_pool(&data);
            let _ = decode_global_config(&data);
            let _ = decode_buy_event(&data);
            let _ = decode_sell_event(&data);
            let _ = decode_create_pool_event(&data);
            let _ = decode_trade_instruction(&data);
        }

        #[test]
        fn discriminator_prefixed_garbage_never_panics(tail in proptest::collection::vec(any::<u8>(), 0..1400)) {
            for disc in [discriminator::POOL, discriminator::GLOBAL_CONFIG] {
                let mut d = disc.to_vec();
                d.extend_from_slice(&tail);
                let _ = decode_pool(&d);
                let _ = decode_global_config(&d);
            }
        }
    }
}
