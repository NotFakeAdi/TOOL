//! Raydium AMM v4 byte layouts.
//!
//! Source: `raydium-io/raydium-amm` at commit
//! `d26944bfb76fb5fa8f91e5d440c2050ed358ef81` (2026-09-11), the deployed
//! program's public source. This program is not Anchor: instructions carry a
//! one-byte tag and state is a `#[repr(C, packed)]` struct, so the offsets
//! below come from the field order in `state.rs` and are asserted against
//! `AmmInfo`'s 752-byte length. Trades are reported in `ray_log` lines,
//! base64 of a bincode struct.

use tool_types::Pubkey;

use crate::DecodeError;
use crate::bytes::Reader;

/// `AmmInfo`'s exact account length.
pub const AMM_INFO_LEN: usize = 752;

/// Instruction tags.
pub mod tag {
    /// `swap_base_in(amount_in, minimum_amount_out)`, 17 or 18 accounts.
    pub const SWAP_BASE_IN: u8 = 9;
    /// `swap_base_out(max_amount_in, amount_out)`, 17 or 18 accounts.
    pub const SWAP_BASE_OUT: u8 = 11;
    /// `swap_base_in_v2`, 8 accounts, no order-book accounts.
    pub const SWAP_BASE_IN_V2: u8 = 16;
    /// `swap_base_out_v2`, 8 accounts.
    pub const SWAP_BASE_OUT_V2: u8 = 17;
}

/// `ray_log` log-type discriminants.
pub mod log_type {
    /// `SwapBaseInLog`.
    pub const SWAP_BASE_IN: u8 = 3;
    /// `SwapBaseOutLog`.
    pub const SWAP_BASE_OUT: u8 = 4;
}

/// Which side the trader sold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapDirection {
    /// Priced coin in, coin out (`PC2Coin = 1`).
    PcToCoin,
    /// Coin in, priced coin out (`Coin2PC = 2`).
    CoinToPc,
}

impl SwapDirection {
    /// From the `direction` field of a `ray_log`.
    #[must_use]
    pub const fn from_u64(value: u64) -> Option<Self> {
        match value {
            1 => Some(Self::PcToCoin),
            2 => Some(Self::CoinToPc),
            _ => None,
        }
    }
}

/// The AMM state fields the adapter needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmmInfo {
    /// `AmmStatus`, as stored.
    pub status: u64,
    /// Authority nonce.
    pub nonce: u64,
    /// Coin decimals.
    pub coin_decimals: u8,
    /// Priced-coin decimals.
    pub pc_decimals: u8,
    /// Swap fee numerator.
    pub swap_fee_numerator: u64,
    /// Swap fee denominator.
    pub swap_fee_denominator: u64,
    /// Coin owed to the fee collector, excluded from the curve.
    pub need_take_pnl_coin: u64,
    /// Priced coin owed to the fee collector.
    pub need_take_pnl_pc: u64,
    /// First timestamp swaps are allowed.
    pub pool_open_time: u64,
    /// Coin vault.
    pub coin_vault: Pubkey,
    /// Priced-coin vault.
    pub pc_vault: Pubkey,
    /// Coin mint.
    pub coin_mint: Pubkey,
    /// Priced-coin mint.
    pub pc_mint: Pubkey,
    /// Serum/OpenBook market (unused by the v2 swap path).
    pub market: Pubkey,
}

impl AmmInfo {
    /// Whether the status permits swaps (`AmmStatus::swap_permission`).
    ///
    /// `Initialized`, `SwapOnly` and `WaitingTrade` allow swaps;
    /// `Uninitialized`, `Disabled`, `WithdrawOnly`, `LiquidityOnly` and
    /// `OrderBookOnly` do not.
    #[must_use]
    pub const fn swap_permitted(&self) -> bool {
        matches!(self.status, 1 | 6 | 7)
    }

    /// Reserves the curve prices against: the vaults minus the amounts owed
    /// to the fee collector (`calc_total_without_take_pnl_no_orderbook`).
    ///
    /// # Errors
    /// [`DecodeError::Invalid`] if the owed amounts exceed a vault.
    pub fn reserves(
        &self,
        coin_vault_amount: u64,
        pc_vault_amount: u64,
    ) -> Result<(u64, u64), DecodeError> {
        let invalid = || DecodeError::Invalid {
            what: "Raydium AMM v4 AmmInfo",
            reason: "need_take_pnl exceeds the vault balance",
        };
        let coin = coin_vault_amount
            .checked_sub(self.need_take_pnl_coin)
            .ok_or_else(invalid)?;
        let pc = pc_vault_amount
            .checked_sub(self.need_take_pnl_pc)
            .ok_or_else(invalid)?;
        Ok((coin, pc))
    }
}

/// Decode an `AmmInfo` account.
///
/// # Errors
/// [`DecodeError`] for any length other than 752 bytes.
pub fn decode_amm_info(data: &[u8]) -> Result<AmmInfo, DecodeError> {
    const WHAT: &str = "Raydium AMM v4 AmmInfo";
    if data.len() != AMM_INFO_LEN {
        return Err(if data.len() < AMM_INFO_LEN {
            DecodeError::Truncated {
                what: WHAT,
                needed: AMM_INFO_LEN,
                available: data.len(),
            }
        } else {
            DecodeError::UnsupportedLayout {
                what: WHAT,
                detail: "longer than the 752-byte AmmInfo",
            }
        });
    }
    let mut r = Reader::new(data, WHAT);
    let status = r.u64()?;
    let nonce = r.u64()?;
    let _order_num = r.u64()?;
    let _depth = r.u64()?;
    let coin_decimals = u8::try_from(r.u64()?).map_err(|_| DecodeError::Invalid {
        what: WHAT,
        reason: "coin decimals do not fit a byte",
    })?;
    let pc_decimals = u8::try_from(r.u64()?).map_err(|_| DecodeError::Invalid {
        what: WHAT,
        reason: "pc decimals do not fit a byte",
    })?;
    // state, reset_flag, min_size, vol_max_cut_ratio, amount_wave,
    // coin_lot_size, pc_lot_size, min_price_multiplier,
    // max_price_multiplier, sys_decimal_value.
    for _ in 0..10 {
        let _field = r.u64()?;
    }
    // Fees: min_separate (2), trade_fee (2), pnl (2), swap_fee (2).
    for _ in 0..6 {
        let _fee_field = r.u64()?;
    }
    let swap_fee_numerator = r.u64()?;
    let swap_fee_denominator = r.u64()?;
    // StateData.
    let need_take_pnl_coin = r.u64()?;
    let need_take_pnl_pc = r.u64()?;
    let _total_pnl_pc = r.u64()?;
    let _total_pnl_coin = r.u64()?;
    let pool_open_time = r.u64()?;
    r.skip(16)?; // padding[2]
    let _orderbook_to_init_time = r.u64()?;
    let _swap_coin_in_amount = r.u128()?;
    let _swap_pc_out_amount = r.u128()?;
    let _swap_acc_pc_fee = r.u64()?;
    let _swap_pc_in_amount = r.u128()?;
    let _swap_coin_out_amount = r.u128()?;
    let _swap_acc_coin_fee = r.u64()?;
    let coin_vault = r.pubkey()?;
    let pc_vault = r.pubkey()?;
    let coin_mint = r.pubkey()?;
    let pc_mint = r.pubkey()?;
    let _lp_mint = r.pubkey()?;
    let _open_orders = r.pubkey()?;
    let market = r.pubkey()?;
    let _market_program = r.pubkey()?;
    let _target_orders = r.pubkey()?;
    r.skip(64)?; // padding1[8]
    let _amm_owner = r.pubkey()?;
    let _lp_amount = r.u64()?;
    let _client_order_id = r.u64()?;
    let _recent_epoch = r.u64()?;
    let _padding2 = r.u64()?;
    // The struct is fixed size: nothing may remain.
    r.finish()?;
    Ok(AmmInfo {
        status,
        nonce,
        coin_decimals,
        pc_decimals,
        swap_fee_numerator,
        swap_fee_denominator,
        need_take_pnl_coin,
        need_take_pnl_pc,
        pool_open_time,
        coin_vault,
        pc_vault,
        coin_mint,
        pc_mint,
        market,
    })
}

/// A decoded `ray_log` trade line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RayLog {
    /// Whether this was the exact-input path.
    pub base_in: bool,
    /// `amount_in` for base-in, `max_amount_in` for base-out.
    pub input_field: u64,
    /// `minimum_amount_out` for base-in, `amount_out` for base-out.
    pub output_field: u64,
    /// Direction.
    pub direction: SwapDirection,
    /// Trader's source balance before the swap.
    pub user_source: u64,
    /// Coin reserve before the swap, net of `need_take_pnl_coin`.
    pub pool_coin: u64,
    /// Priced-coin reserve before the swap, net of `need_take_pnl_pc`.
    pub pool_pc: u64,
    /// `out_amount` for base-in, `deduct_in` for base-out.
    pub result: u64,
}

impl RayLog {
    /// Amount the trader sent, as the log reports it.
    #[must_use]
    pub const fn amount_in(&self) -> u64 {
        if self.base_in {
            self.input_field
        } else {
            self.result
        }
    }

    /// Amount the trader received.
    #[must_use]
    pub const fn amount_out(&self) -> u64 {
        if self.base_in {
            self.result
        } else {
            self.output_field
        }
    }
}

/// Decode a `ray_log` payload: a bincode struct of one byte and seven
/// little-endian `u64`s.
///
/// # Errors
/// [`DecodeError`] for a wrong length, an unknown log type or an unknown
/// direction. Non-trade `ray_log` lines (init, deposit, withdraw) return
/// `Ok(None)`.
pub fn decode_ray_log(body: &[u8]) -> Result<Option<RayLog>, DecodeError> {
    const WHAT: &str = "Raydium AMM v4 ray_log";
    let Some(&kind) = body.first() else {
        return Err(DecodeError::Truncated {
            what: WHAT,
            needed: 1,
            available: 0,
        });
    };
    let base_in = match kind {
        log_type::SWAP_BASE_IN => true,
        log_type::SWAP_BASE_OUT => false,
        // Init, deposit and withdraw logs share the prefix but are not trades.
        0..=2 => return Ok(None),
        _ => {
            return Err(DecodeError::Invalid {
                what: WHAT,
                reason: "unknown ray_log type",
            });
        }
    };
    let mut r = Reader::new(body, WHAT);
    let _kind = r.u8()?;
    let input_field = r.u64()?;
    let output_field = r.u64()?;
    let direction = SwapDirection::from_u64(r.u64()?).ok_or(DecodeError::Invalid {
        what: WHAT,
        reason: "unknown swap direction",
    })?;
    let user_source = r.u64()?;
    let pool_coin = r.u64()?;
    let pool_pc = r.u64()?;
    let result = r.u64()?;
    r.finish()?;
    Ok(Some(RayLog {
        base_in,
        input_field,
        output_field,
        direction,
        user_source,
        pool_coin,
        pool_pc,
        result,
    }))
}

/// A decoded swap instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapInstruction {
    /// `swap_base_in` / `swap_base_in_v2`.
    BaseIn {
        /// Input amount.
        amount_in: u64,
        /// Guard.
        minimum_amount_out: u64,
        /// Whether the order-book-free v2 variant was used.
        v2: bool,
    },
    /// `swap_base_out` / `swap_base_out_v2`.
    BaseOut {
        /// Guard.
        max_amount_in: u64,
        /// Output wanted.
        amount_out: u64,
        /// Whether the v2 variant was used.
        v2: bool,
    },
}

impl SwapInstruction {
    /// Whether this is the exact-input path.
    #[must_use]
    pub const fn base_in(&self) -> bool {
        matches!(self, Self::BaseIn { .. })
    }

    /// Whether the v2 (8-account) variant was used.
    #[must_use]
    pub const fn is_v2(&self) -> bool {
        match *self {
            Self::BaseIn { v2, .. } | Self::BaseOut { v2, .. } => v2,
        }
    }

    /// Index of the AMM account: 1 in both variants.
    pub const AMM_INDEX: usize = 1;

    /// Indices of the coin and priced-coin vaults for this variant.
    #[must_use]
    pub const fn vault_indices(&self, accounts: usize) -> Option<(usize, usize)> {
        if self.is_v2() {
            if accounts >= 8 { Some((3, 4)) } else { None }
        } else {
            // 17 accounts without `target_orders`, 18 with it.
            match accounts {
                17 => Some((4, 5)),
                18 => Some((5, 6)),
                _ => None,
            }
        }
    }

    /// Indices of the trader's source and destination token accounts, and of
    /// the owner.
    #[must_use]
    pub const fn user_indices(&self, accounts: usize) -> Option<(usize, usize, usize)> {
        if self.is_v2() {
            if accounts >= 8 { Some((5, 6, 7)) } else { None }
        } else {
            match accounts {
                17 => Some((14, 15, 16)),
                18 => Some((15, 16, 17)),
                _ => None,
            }
        }
    }
}

/// Decode swap instruction data.
///
/// # Errors
/// [`DecodeError::Truncated`] when the amounts are missing.
pub fn decode_swap_instruction(data: &[u8]) -> Result<Option<SwapInstruction>, DecodeError> {
    let Some(&tag_byte) = data.first() else {
        return Ok(None);
    };
    let v2 = match tag_byte {
        tag::SWAP_BASE_IN | tag::SWAP_BASE_OUT => false,
        tag::SWAP_BASE_IN_V2 | tag::SWAP_BASE_OUT_V2 => true,
        _ => return Ok(None),
    };
    let base_in = matches!(tag_byte, tag::SWAP_BASE_IN | tag::SWAP_BASE_IN_V2);
    let mut r = Reader::new(&data[1..], "Raydium AMM v4 swap args");
    let first = r.u64()?;
    let second = r.u64()?;
    Ok(Some(if base_in {
        SwapInstruction::BaseIn {
            amount_in: first,
            minimum_amount_out: second,
            v2,
        }
    } else {
        SwapInstruction::BaseOut {
            max_amount_in: first,
            amount_out: second,
            v2,
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn amm_bytes() -> Vec<u8> {
        let mut d = Vec::new();
        let mut push = |value: u64| d.extend_from_slice(&value.to_le_bytes());
        push(6); // status: SwapOnly
        push(254); // nonce
        push(7); // order_num
        push(3); // depth
        push(6); // coin_decimals
        push(9); // pc_decimals
        for _ in 0..10 {
            push(0);
        }
        for _ in 0..6 {
            push(0);
        }
        push(25); // swap_fee_numerator
        push(10_000); // swap_fee_denominator
        push(11); // need_take_pnl_coin
        push(13); // need_take_pnl_pc
        push(0);
        push(0);
        push(1_700_000_000); // pool_open_time
        d.resize(AMM_INFO_LEN, 0);
        // Vaults and mints at their offsets.
        d[336..368].copy_from_slice(&[1u8; 32]);
        d[368..400].copy_from_slice(&[2u8; 32]);
        d[400..432].copy_from_slice(&[3u8; 32]);
        d[432..464].copy_from_slice(&[4u8; 32]);
        d
    }

    #[test]
    fn an_amm_decodes_at_its_fixed_length_with_the_expected_offsets() {
        let amm = decode_amm_info(&amm_bytes()).unwrap();
        assert_eq!(amm.status, 6);
        assert_eq!(amm.nonce, 254);
        assert_eq!(amm.coin_decimals, 6);
        assert_eq!(amm.pc_decimals, 9);
        assert_eq!(amm.swap_fee_numerator, 25);
        assert_eq!(amm.swap_fee_denominator, 10_000);
        assert_eq!(amm.need_take_pnl_coin, 11);
        assert_eq!(amm.need_take_pnl_pc, 13);
        assert_eq!(amm.pool_open_time, 1_700_000_000);
        assert_eq!(amm.coin_vault, Pubkey::new([1; 32]));
        assert_eq!(amm.pc_vault, Pubkey::new([2; 32]));
        assert_eq!(amm.coin_mint, Pubkey::new([3; 32]));
        assert_eq!(amm.pc_mint, Pubkey::new([4; 32]));
        assert!(amm.swap_permitted());
        assert_eq!(amm.reserves(100, 200).unwrap(), (89, 187));
    }

    #[test]
    fn wrong_lengths_are_rejected() {
        let d = amm_bytes();
        assert!(matches!(
            decode_amm_info(&d[..751]),
            Err(DecodeError::Truncated { .. })
        ));
        let mut long = d.clone();
        long.push(0);
        assert!(matches!(
            decode_amm_info(&long),
            Err(DecodeError::UnsupportedLayout { .. })
        ));
    }

    #[test]
    fn statuses_that_forbid_swaps_are_refused() {
        for (status, allowed) in [
            (0u64, false),
            (1, true),
            (2, false),
            (3, false),
            (4, false),
            (5, false),
            (6, true),
            (7, true),
        ] {
            let mut d = amm_bytes();
            d[..8].copy_from_slice(&status.to_le_bytes());
            assert_eq!(
                decode_amm_info(&d).unwrap().swap_permitted(),
                allowed,
                "status {status}"
            );
        }
    }

    #[test]
    fn ray_logs_decode_and_non_trades_are_ignored() {
        let mut body = vec![log_type::SWAP_BASE_IN];
        for value in [100u64, 90, 2, 500, 1_000, 2_000, 95] {
            body.extend_from_slice(&value.to_le_bytes());
        }
        let log = decode_ray_log(&body).unwrap().unwrap();
        assert!(log.base_in);
        assert_eq!(log.direction, SwapDirection::CoinToPc);
        assert_eq!(log.amount_in(), 100);
        assert_eq!(log.amount_out(), 95);
        assert_eq!((log.pool_coin, log.pool_pc), (1_000, 2_000));

        let mut out = vec![log_type::SWAP_BASE_OUT];
        for value in [120u64, 100, 1, 500, 1_000, 2_000, 110] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        let log = decode_ray_log(&out).unwrap().unwrap();
        assert!(!log.base_in);
        assert_eq!(log.direction, SwapDirection::PcToCoin);
        assert_eq!(log.amount_in(), 110);
        assert_eq!(log.amount_out(), 100);

        assert_eq!(
            decode_ray_log(&[0]).unwrap(),
            None,
            "init log is not a trade"
        );
        assert!(decode_ray_log(&[9]).is_err(), "unknown log type");
        assert!(decode_ray_log(&body[..20]).is_err(), "truncated");
        let mut bad_direction = body.clone();
        bad_direction[17..25].copy_from_slice(&5u64.to_le_bytes());
        assert!(decode_ray_log(&bad_direction).is_err());
    }

    #[test]
    fn instruction_tags_and_account_positions() {
        let mut data = vec![tag::SWAP_BASE_IN];
        data.extend_from_slice(&7u64.to_le_bytes());
        data.extend_from_slice(&5u64.to_le_bytes());
        let ix = decode_swap_instruction(&data).unwrap().unwrap();
        assert_eq!(
            ix,
            SwapInstruction::BaseIn {
                amount_in: 7,
                minimum_amount_out: 5,
                v2: false
            }
        );
        assert_eq!(ix.vault_indices(17), Some((4, 5)));
        assert_eq!(ix.vault_indices(18), Some((5, 6)));
        assert_eq!(ix.vault_indices(8), None);
        assert_eq!(ix.user_indices(18), Some((15, 16, 17)));

        let mut v2 = vec![tag::SWAP_BASE_OUT_V2];
        v2.extend_from_slice(&9u64.to_le_bytes());
        v2.extend_from_slice(&4u64.to_le_bytes());
        let ix = decode_swap_instruction(&v2).unwrap().unwrap();
        assert!(ix.is_v2() && !ix.base_in());
        assert_eq!(ix.vault_indices(8), Some((3, 4)));
        assert_eq!(ix.user_indices(8), Some((5, 6, 7)));

        assert_eq!(
            decode_swap_instruction(&[4, 0]).unwrap(),
            None,
            "another instruction"
        );
        assert!(
            decode_swap_instruction(&[tag::SWAP_BASE_IN, 1]).is_err(),
            "truncated args"
        );
    }

    proptest! {
        #[test]
        fn hostile_bytes_never_panic(data in proptest::collection::vec(any::<u8>(), 0..900)) {
            let _ = decode_amm_info(&data);
            let _ = decode_ray_log(&data);
            let _ = decode_swap_instruction(&data);
        }

        #[test]
        fn corrupting_one_amm_byte_never_panics(index in 0usize..AMM_INFO_LEN, value in any::<u8>()) {
            let mut d = amm_bytes();
            d[index] = value;
            let _ = decode_amm_info(&d);
        }
    }
}
