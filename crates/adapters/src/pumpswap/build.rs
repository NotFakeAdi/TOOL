//! PumpSwap swap construction: `buy`, `buy_exact_quote_in`, `sell`.
//!
//! Account order follows the IDL, followed by the accounts the April upgrade
//! appended: `pool_v2` (only for pools whose base mint is not WSOL, see
//! [`needs_pool_v2`]), a buyback fee recipient, and that recipient's quote
//! ATA.

use tool_types::{Guard, Pubkey, Side};

use super::layout::instruction;
use super::pool::PoolSnapshot;
use crate::pda::{associated_token_account, find_program_address};
use crate::{
    AccountMeta, BuildContext, BuildError, Instruction, LockSet, Quote, SwapAmount,
    SwapInstructions, keys,
};

fn derive(seeds: &[&[u8]], program: &Pubkey, what: &'static str) -> Result<Pubkey, BuildError> {
    find_program_address(seeds, program)
        .map(|(k, _)| k)
        .ok_or(BuildError::Derivation(what))
}

fn ata(
    owner: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
    what: &'static str,
) -> Result<Pubkey, BuildError> {
    associated_token_account(owner, mint, token_program).ok_or(BuildError::Derivation(what))
}

/// Whether the trailer starts with `pool_v2`.
///
/// Established from recorded mainnet trades, not from source: all 127
/// recorded trades on pools whose base mint is WSOL omit `pool_v2`, and 131 of
/// the 133 on other pools include it (the other two show omission is also
/// accepted there). Executing the dumped program confirms the WSOL case: with
/// `pool_v2` present the program reads it as the buyback recipient and fails
/// with `BuybackFeeRecipientNotAuthorized` (6053).
#[must_use]
pub fn needs_pool_v2(base_mint: &Pubkey) -> bool {
    *base_mint != keys::WSOL_MINT
}

/// Build the swap for a quote produced from `snapshot`.
///
/// # Errors
/// [`BuildError`].
pub fn build_swap(
    snapshot: &PoolSnapshot,
    quote: &Quote,
    ctx: &BuildContext,
) -> Result<SwapInstructions, BuildError> {
    if quote.pool != snapshot.pool || quote.pool_slot != snapshot.slot {
        return Err(BuildError::QuoteMismatch(
            "quote was not computed from this snapshot",
        ));
    }
    let program = keys::PUMP_AMM_PROGRAM;
    let base_mint = snapshot.state.base_mint;
    let quote_mint = snapshot.state.quote_mint;

    let pick = |list: &[Pubkey], what: &'static str| -> Result<Pubkey, BuildError> {
        if list.is_empty() {
            return Err(BuildError::Derivation(what));
        }
        Ok(list[ctx.fee_recipient_index % list.len()])
    };
    let protocol_fee_recipient = pick(&snapshot.protocol_fee_recipients, "protocol fee recipient")?;
    let buyback_fee_recipient = pick(&snapshot.buyback_fee_recipients, "buyback fee recipient")?;

    let global_config = derive(&[b"global_config"], &program, "global config")?;
    let event_authority = derive(&[b"__event_authority"], &program, "event authority")?;
    let fee_config = derive(
        &[b"fee_config", program.as_bytes()],
        &keys::PUMP_FEES_PROGRAM,
        "fee config",
    )?;
    let coin_creator_vault_authority = derive(
        &[b"creator_vault", snapshot.state.coin_creator.as_bytes()],
        &program,
        "coin creator vault authority",
    )?;
    let coin_creator_vault_ata = ata(
        &coin_creator_vault_authority,
        &quote_mint,
        &snapshot.quote_token_program,
        "coin creator vault quote account",
    )?;
    let global_volume_accumulator = derive(
        &[b"global_volume_accumulator"],
        &program,
        "global volume accumulator",
    )?;
    let user_volume_accumulator = derive(
        &[b"user_volume_accumulator", ctx.user.as_bytes()],
        &program,
        "user volume accumulator",
    )?;
    let pool_v2 = derive(&[b"pool-v2", base_mint.as_bytes()], &program, "pool v2")?;

    let (disc, a, b, is_buy) = match (quote.request.side, quote.request.amount, quote.guard) {
        (Side::Buy, SwapAmount::ExactOut(base), Guard::MaxIn(max)) => {
            (instruction::BUY, base, max.raw(), true)
        }
        (Side::Buy, SwapAmount::ExactIn(spend), Guard::MinOut(min)) => {
            (instruction::BUY_EXACT_QUOTE_IN, spend, min.raw(), true)
        }
        (Side::Sell, SwapAmount::ExactIn(base), Guard::MinOut(min)) => {
            (instruction::SELL, base, min.raw(), false)
        }
        _ => {
            return Err(BuildError::QuoteMismatch(
                "request, side and guard do not form a PumpSwap trade",
            ));
        }
    };
    let mut data = disc.to_vec();
    data.extend_from_slice(&a.to_le_bytes());
    data.extend_from_slice(&b.to_le_bytes());

    let w = AccountMeta::writable;
    let r = AccountMeta::readonly;
    let mut accounts = vec![
        w(snapshot.pool),
        AccountMeta {
            pubkey: ctx.user,
            is_signer: true,
            is_writable: true,
        },
        r(global_config),
        r(base_mint),
        r(quote_mint),
        w(ctx.user_base_account),
        w(ctx.user_quote_account),
        w(snapshot.state.base_token_account),
        w(snapshot.state.quote_token_account),
        r(protocol_fee_recipient),
        w(ata(
            &protocol_fee_recipient,
            &quote_mint,
            &snapshot.quote_token_program,
            "protocol fee recipient quote account",
        )?),
        r(snapshot.base_token_program),
        r(snapshot.quote_token_program),
        r(keys::SYSTEM_PROGRAM),
        r(keys::ASSOCIATED_TOKEN_PROGRAM),
        r(event_authority),
        r(program),
        w(coin_creator_vault_ata),
        r(coin_creator_vault_authority),
    ];
    if is_buy {
        accounts.push(r(global_volume_accumulator));
        accounts.push(w(user_volume_accumulator));
    }
    accounts.extend([r(fee_config), r(keys::PUMP_FEES_PROGRAM)]);
    if needs_pool_v2(&base_mint) {
        accounts.push(r(pool_v2));
    }
    accounts.extend([
        r(buyback_fee_recipient),
        w(ata(
            &buyback_fee_recipient,
            &quote_mint,
            &snapshot.quote_token_program,
            "buyback fee recipient quote account",
        )?),
    ]);

    let instructions = vec![Instruction {
        program_id: program,
        accounts,
        data,
    }];
    let lock_set = LockSet::of(&instructions);
    Ok(SwapInstructions {
        instructions,
        lock_set,
    })
}
