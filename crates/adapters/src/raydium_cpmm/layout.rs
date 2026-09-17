//! Raydium CPMM byte layouts.
//!
//! Source: the `raydium-io/raydium-cp-swap` program at commit
//! `59fb845a9e5bb569c8b2f3415f13b0c0ebcc6b92` (2026-09-10), which is the
//! deployed program's public source. Anchor discriminators are
//! `sha256("global:<ix>")[..8]` and `sha256("account:<T>")[..8]`; the
//! `SwapEvent` discriminator is `sha256("event:SwapEvent")[..8]`. The
//! constants are checked against the source's own names in tests and against
//! recorded mainnet transactions in the fixture tests.

use tool_types::Pubkey;

use crate::DecodeError;
use crate::bytes::Reader;

/// Fee rates are per million (`FEE_RATE_DENOMINATOR_VALUE`).
pub const FEE_RATE_DENOMINATOR: u64 = 1_000_000;

/// Account discriminators.
pub mod discriminator {
    /// `PoolState`.
    pub const POOL_STATE: [u8; 8] = [247, 237, 227, 245, 215, 195, 222, 70];
    /// `AmmConfig`.
    pub const AMM_CONFIG: [u8; 8] = [218, 244, 33, 104, 203, 203, 43, 111];
}

/// Instruction discriminators.
pub mod instruction {
    /// `swap_base_input(amount_in, minimum_amount_out)`.
    pub const SWAP_BASE_INPUT: [u8; 8] = [143, 190, 90, 218, 196, 30, 51, 222];
    /// `swap_base_output(max_amount_in, amount_out)`.
    pub const SWAP_BASE_OUTPUT: [u8; 8] = [55, 217, 98, 86, 163, 74, 180, 173];
}

/// Event discriminators.
pub mod event {
    /// `SwapEvent`, written to the logs by `emit!`.
    pub const SWAP: [u8; 8] = [64, 198, 205, 232, 38, 8, 113, 226];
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

/// Which token a pool's creator fee is charged in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreatorFeeOn {
    /// Whichever token is the input.
    BothToken,
    /// Always token 0.
    OnlyToken0,
    /// Always token 1.
    OnlyToken1,
}

/// `PoolState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolState {
    /// Config account holding the fee rates.
    pub amm_config: Pubkey,
    /// Token 0 vault.
    pub token_0_vault: Pubkey,
    /// Token 1 vault.
    pub token_1_vault: Pubkey,
    /// Token 0 mint.
    pub token_0_mint: Pubkey,
    /// Token 1 mint.
    pub token_1_mint: Pubkey,
    /// Token 0's token program.
    pub token_0_program: Pubkey,
    /// Token 1's token program.
    pub token_1_program: Pubkey,
    /// Observation (oracle) account.
    pub observation_key: Pubkey,
    /// Vault/LP authority bump.
    pub auth_bump: u8,
    /// Bit 0 disables deposit, bit 1 withdraw, bit 2 swap.
    pub status: u8,
    /// Token 0 decimals.
    pub mint_0_decimals: u8,
    /// Token 1 decimals.
    pub mint_1_decimals: u8,
    /// Accrued protocol fees, token 0.
    pub protocol_fees_token_0: u64,
    /// Accrued protocol fees, token 1.
    pub protocol_fees_token_1: u64,
    /// Accrued fund fees, token 0.
    pub fund_fees_token_0: u64,
    /// Accrued fund fees, token 1.
    pub fund_fees_token_1: u64,
    /// First timestamp swaps are allowed.
    pub open_time: u64,
    /// Which token creator fees are taken in.
    pub creator_fee_on: CreatorFeeOn,
    /// Whether a creator fee is charged at all.
    pub enable_creator_fee: bool,
    /// Accrued creator fees, token 0.
    pub creator_fees_token_0: u64,
    /// Accrued creator fees, token 1.
    pub creator_fees_token_1: u64,
}

impl PoolState {
    /// Whether swapping is enabled (status bit 2 clear).
    #[must_use]
    pub const fn swap_enabled(&self) -> bool {
        self.status & 0b100 == 0
    }

    /// Reserves the curve prices against: the vault minus every accrued fee
    /// (`vault_amount_without_fee`).
    ///
    /// # Errors
    /// [`DecodeError::Invalid`] if the accrued fees exceed the vault.
    pub fn reserves_without_fees(
        &self,
        vault_0: u64,
        vault_1: u64,
    ) -> Result<(u64, u64), DecodeError> {
        let fees_0 = self
            .protocol_fees_token_0
            .checked_add(self.fund_fees_token_0)
            .and_then(|v| v.checked_add(self.creator_fees_token_0));
        let fees_1 = self
            .protocol_fees_token_1
            .checked_add(self.fund_fees_token_1)
            .and_then(|v| v.checked_add(self.creator_fees_token_1));
        let reserve = |vault: u64, fees: Option<u64>| {
            fees.and_then(|f| vault.checked_sub(f))
                .ok_or(DecodeError::Invalid {
                    what: "Raydium CPMM PoolState",
                    reason: "accrued fees exceed the vault balance",
                })
        };
        Ok((reserve(vault_0, fees_0)?, reserve(vault_1, fees_1)?))
    }
}

/// Decode a pool.
///
/// # Errors
/// [`DecodeError`].
pub fn decode_pool_state(data: &[u8]) -> Result<PoolState, DecodeError> {
    const WHAT: &str = "Raydium CPMM PoolState";
    expect_discriminator(data, &discriminator::POOL_STATE, WHAT)?;
    let mut r = Reader::new(&data[8..], WHAT);
    let amm_config = r.pubkey()?;
    let _pool_creator = r.pubkey()?;
    let token_0_vault = r.pubkey()?;
    let token_1_vault = r.pubkey()?;
    let _lp_mint = r.pubkey()?;
    let token_0_mint = r.pubkey()?;
    let token_1_mint = r.pubkey()?;
    let token_0_program = r.pubkey()?;
    let token_1_program = r.pubkey()?;
    let observation_key = r.pubkey()?;
    let auth_bump = r.u8()?;
    let status = r.u8()?;
    let _lp_mint_decimals = r.u8()?;
    let mint_0_decimals = r.u8()?;
    let mint_1_decimals = r.u8()?;
    let _lp_supply = r.u64()?;
    let protocol_fees_token_0 = r.u64()?;
    let protocol_fees_token_1 = r.u64()?;
    let fund_fees_token_0 = r.u64()?;
    let fund_fees_token_1 = r.u64()?;
    let open_time = r.u64()?;
    let _recent_epoch = r.u64()?;
    let creator_fee_on = match r.u8()? {
        0 => CreatorFeeOn::BothToken,
        1 => CreatorFeeOn::OnlyToken0,
        2 => CreatorFeeOn::OnlyToken1,
        _ => {
            return Err(DecodeError::Invalid {
                what: WHAT,
                reason: "unknown creator fee model",
            });
        }
    };
    let enable_creator_fee = r.bool()?;
    r.skip(6)?;
    let creator_fees_token_0 = r.u64()?;
    let creator_fees_token_1 = r.u64()?;
    // 28 u64 of reserved padding follow; anything non-zero there is a layout
    // this build does not know.
    r.finish_zero_padded()?;
    Ok(PoolState {
        amm_config,
        token_0_vault,
        token_1_vault,
        token_0_mint,
        token_1_mint,
        token_0_program,
        token_1_program,
        observation_key,
        auth_bump,
        status,
        mint_0_decimals,
        mint_1_decimals,
        protocol_fees_token_0,
        protocol_fees_token_1,
        fund_fees_token_0,
        fund_fees_token_1,
        open_time,
        creator_fee_on,
        enable_creator_fee,
        creator_fees_token_0,
        creator_fees_token_1,
    })
}

/// `AmmConfig`: the fee rates, per million.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmmConfig {
    /// Total trade fee rate.
    pub trade_fee_rate: u64,
    /// Share of the trade fee taken by the protocol.
    pub protocol_fee_rate: u64,
    /// Share of the trade fee taken by the fund.
    pub fund_fee_rate: u64,
    /// Creator fee rate.
    pub creator_fee_rate: u64,
}

/// Decode an `AmmConfig`.
///
/// # Errors
/// [`DecodeError`].
pub fn decode_amm_config(data: &[u8]) -> Result<AmmConfig, DecodeError> {
    const WHAT: &str = "Raydium CPMM AmmConfig";
    expect_discriminator(data, &discriminator::AMM_CONFIG, WHAT)?;
    let mut r = Reader::new(&data[8..], WHAT);
    let _bump = r.u8()?;
    let _disable_create_pool = r.bool()?;
    let _index = r.u16()?;
    let trade_fee_rate = r.u64()?;
    let protocol_fee_rate = r.u64()?;
    let fund_fee_rate = r.u64()?;
    let _create_pool_fee = r.u64()?;
    let _protocol_owner = r.pubkey()?;
    let _fund_owner = r.pubkey()?;
    let creator_fee_rate = r.u64()?;
    r.finish_zero_padded()?;
    Ok(AmmConfig {
        trade_fee_rate,
        protocol_fee_rate,
        fund_fee_rate,
        creator_fee_rate,
    })
}

/// The `SwapEvent` the program emits to its logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapEvent {
    /// Pool.
    pub pool_id: Pubkey,
    /// Input reserve before the swap, vault minus accrued fees.
    pub input_vault_before: u64,
    /// Output reserve before the swap, vault minus accrued fees.
    pub output_vault_before: u64,
    /// Input amount the curve saw (after any input transfer fee).
    pub input_amount: u64,
    /// Output amount the curve produced (before any output transfer fee).
    pub output_amount: u64,
    /// Token-2022 transfer fee withheld on the input transfer.
    pub input_transfer_fee: u64,
    /// Token-2022 transfer fee withheld on the output transfer.
    pub output_transfer_fee: u64,
    /// True for `swap_base_input`.
    pub base_input: bool,
    /// Input mint.
    pub input_mint: Pubkey,
    /// Output mint.
    pub output_mint: Pubkey,
    /// Trade fee, net of the creator's share.
    pub trade_fee: u64,
    /// Creator fee.
    pub creator_fee: u64,
    /// Whether the creator fee was taken from the input side.
    pub creator_fee_on_input: bool,
}

/// Decode a `SwapEvent` body.
///
/// # Errors
/// [`DecodeError`].
pub fn decode_swap_event(body: &[u8]) -> Result<SwapEvent, DecodeError> {
    let mut r = Reader::new(body, "Raydium CPMM SwapEvent");
    let event = SwapEvent {
        pool_id: r.pubkey()?,
        input_vault_before: r.u64()?,
        output_vault_before: r.u64()?,
        input_amount: r.u64()?,
        output_amount: r.u64()?,
        input_transfer_fee: r.u64()?,
        output_transfer_fee: r.u64()?,
        base_input: r.bool()?,
        input_mint: r.pubkey()?,
        output_mint: r.pubkey()?,
        trade_fee: r.u64()?,
        creator_fee: r.u64()?,
        creator_fee_on_input: r.bool()?,
    };
    r.finish()?;
    Ok(event)
}

/// A decoded swap instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapInstruction {
    /// `swap_base_input`.
    BaseInput {
        /// Input amount, including any input transfer fee.
        amount_in: u64,
        /// Guard: minimum received after any output transfer fee.
        minimum_amount_out: u64,
    },
    /// `swap_base_output`.
    BaseOutput {
        /// Guard: maximum spent including any input transfer fee.
        max_amount_in: u64,
        /// Output wanted, before the output transfer fee is added back.
        amount_out: u64,
    },
}

/// Accounts of a CPMM swap, by position.
pub mod accounts {
    /// Signer.
    pub const PAYER: usize = 0;
    /// Vault and LP authority.
    pub const AUTHORITY: usize = 1;
    /// Fee config.
    pub const AMM_CONFIG: usize = 2;
    /// Pool.
    pub const POOL_STATE: usize = 3;
    /// Trader's input token account.
    pub const INPUT_TOKEN_ACCOUNT: usize = 4;
    /// Trader's output token account.
    pub const OUTPUT_TOKEN_ACCOUNT: usize = 5;
    /// Pool's input vault.
    pub const INPUT_VAULT: usize = 6;
    /// Pool's output vault.
    pub const OUTPUT_VAULT: usize = 7;
    /// Input token program.
    pub const INPUT_TOKEN_PROGRAM: usize = 8;
    /// Output token program.
    pub const OUTPUT_TOKEN_PROGRAM: usize = 9;
    /// Input mint.
    pub const INPUT_MINT: usize = 10;
    /// Output mint.
    pub const OUTPUT_MINT: usize = 11;
    /// Oracle observation account.
    pub const OBSERVATION_STATE: usize = 12;
    /// Accounts the instruction requires.
    pub const COUNT: usize = 13;
}

/// Decode swap instruction data.
///
/// # Errors
/// [`DecodeError::Truncated`] when the two amounts are not present.
pub fn decode_swap_instruction(data: &[u8]) -> Result<Option<SwapInstruction>, DecodeError> {
    let Some(disc) = data.get(..8) else {
        return Ok(None);
    };
    let args = &data[8..];
    let two = |what: &'static str| -> Result<(u64, u64), DecodeError> {
        let mut r = Reader::new(args, what);
        Ok((r.u64()?, r.u64()?))
    };
    let ix = if disc == instruction::SWAP_BASE_INPUT {
        let (amount_in, minimum_amount_out) = two("Raydium CPMM swap_base_input args")?;
        SwapInstruction::BaseInput {
            amount_in,
            minimum_amount_out,
        }
    } else if disc == instruction::SWAP_BASE_OUTPUT {
        let (max_amount_in, amount_out) = two("Raydium CPMM swap_base_output args")?;
        SwapInstruction::BaseOutput {
            max_amount_in,
            amount_out,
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

    /// `PoolState::LEN` from the program source.
    const POOL_LEN: usize = 8 + 10 * 32 + 5 + 8 * 7 + 2 + 6 + 2 * 8 + 8 * 28;

    fn pool_bytes() -> Vec<u8> {
        let mut d = discriminator::POOL_STATE.to_vec();
        for _ in 0..10 {
            d.extend_from_slice(&[4u8; 32]);
        }
        d.extend_from_slice(&[253, 0, 9, 6, 9]); // auth_bump, status, decimals
        d.extend_from_slice(&1_000u64.to_le_bytes()); // lp_supply
        for value in [11u64, 12, 13, 14] {
            d.extend_from_slice(&value.to_le_bytes()); // protocol/fund fees
        }
        d.extend_from_slice(&0u64.to_le_bytes()); // open_time
        d.extend_from_slice(&700u64.to_le_bytes()); // recent_epoch
        d.push(0); // creator_fee_on: BothToken
        d.push(1); // enable_creator_fee
        d.extend_from_slice(&[0u8; 6]);
        d.extend_from_slice(&15u64.to_le_bytes());
        d.extend_from_slice(&16u64.to_le_bytes());
        d.resize(POOL_LEN, 0);
        d
    }

    #[test]
    fn every_discriminator_matches_its_anchor_name() {
        use sha2::{Digest, Sha256};
        let disc = |name: &str| -> [u8; 8] {
            let hash: [u8; 32] = Sha256::digest(name.as_bytes()).into();
            hash[..8].try_into().expect("8 bytes")
        };
        assert_eq!(discriminator::POOL_STATE, disc("account:PoolState"));
        assert_eq!(discriminator::AMM_CONFIG, disc("account:AmmConfig"));
        assert_eq!(instruction::SWAP_BASE_INPUT, disc("global:swap_base_input"));
        assert_eq!(
            instruction::SWAP_BASE_OUTPUT,
            disc("global:swap_base_output")
        );
        assert_eq!(event::SWAP, disc("event:SwapEvent"));
    }

    #[test]
    fn a_pool_decodes_at_the_source_length() {
        let pool = decode_pool_state(&pool_bytes()).unwrap();
        assert_eq!(pool.auth_bump, 253);
        assert_eq!(pool.mint_0_decimals, 6);
        assert_eq!(pool.mint_1_decimals, 9);
        assert_eq!(pool.protocol_fees_token_0, 11);
        assert_eq!(pool.creator_fees_token_1, 16);
        assert!(pool.swap_enabled());
        assert!(pool.enable_creator_fee);
    }

    #[test]
    fn reserves_subtract_every_accrued_fee() {
        let pool = decode_pool_state(&pool_bytes()).unwrap();
        // token 0: protocol 11 + fund 13 + creator 15 = 39
        // token 1: protocol 12 + fund 14 + creator 16 = 42
        assert_eq!(
            pool.reserves_without_fees(1_000, 2_000).unwrap(),
            (961, 1_958)
        );
        assert!(pool.reserves_without_fees(10, 2_000).is_err());
    }

    #[test]
    fn the_swap_status_bit_is_read() {
        let mut d = pool_bytes();
        d[8 + 320 + 1] = 0b100;
        assert!(!decode_pool_state(&d).unwrap().swap_enabled());
    }

    #[test]
    fn an_unknown_creator_fee_model_is_rejected() {
        let mut d = pool_bytes();
        d[8 + 320 + 5 + 8 * 7] = 3;
        assert!(matches!(
            decode_pool_state(&d),
            Err(DecodeError::Invalid { .. })
        ));
    }

    #[test]
    fn non_zero_reserved_padding_is_rejected() {
        let mut d = pool_bytes();
        let last = d.len() - 1;
        d[last] = 1;
        assert!(matches!(
            decode_pool_state(&d),
            Err(DecodeError::UnsupportedLayout { .. })
        ));
    }

    #[test]
    fn swap_instructions_decode() {
        let mut data = instruction::SWAP_BASE_INPUT.to_vec();
        data.extend_from_slice(&100u64.to_le_bytes());
        data.extend_from_slice(&90u64.to_le_bytes());
        assert_eq!(
            decode_swap_instruction(&data).unwrap(),
            Some(SwapInstruction::BaseInput {
                amount_in: 100,
                minimum_amount_out: 90
            })
        );
        let mut data = instruction::SWAP_BASE_OUTPUT.to_vec();
        data.extend_from_slice(&120u64.to_le_bytes());
        data.extend_from_slice(&100u64.to_le_bytes());
        assert_eq!(
            decode_swap_instruction(&data).unwrap(),
            Some(SwapInstruction::BaseOutput {
                max_amount_in: 120,
                amount_out: 100
            })
        );
        assert_eq!(decode_swap_instruction(&[1; 24]).unwrap(), None);
    }

    proptest! {
        #[test]
        fn hostile_bytes_never_panic(data in proptest::collection::vec(any::<u8>(), 0..800)) {
            let _ = decode_pool_state(&data);
            let _ = decode_amm_config(&data);
            let _ = decode_swap_event(&data);
            let _ = decode_swap_instruction(&data);
        }

        #[test]
        fn discriminator_prefixed_garbage_never_panics(tail in proptest::collection::vec(any::<u8>(), 0..800)) {
            for disc in [discriminator::POOL_STATE, discriminator::AMM_CONFIG] {
                let mut d = disc.to_vec();
                d.extend_from_slice(&tail);
                let _ = decode_pool_state(&d);
                let _ = decode_amm_config(&d);
            }
        }
    }
}
