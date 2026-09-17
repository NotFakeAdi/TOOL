//! Swap instruction construction: `buy_v2`, `buy_exact_quote_in_v2`,
//! `sell_v2`.
//!
//! The v2 instructions are the protocol's documented, non-deprecated
//! interface (`docs/instructions/BUY.md`, `SELL.md`). Account order follows
//! the IDL; addresses are derived here, and the caller's token accounts are
//! checked against the derivations, because the program seeds-constrains
//! them and a mismatch would only fail on chain.

use tool_types::{Guard, Side};

use super::curve::CurveSnapshot;
use super::layout::instruction;
use crate::pda::{associated_token_account, find_program_address};
use crate::{
    AccountMeta, BuildContext, BuildError, Instruction, LockSet, Quote, SwapAmount,
    SwapInstructions, keys,
};

fn derive(
    seeds: &[&[u8]],
    program: &tool_types::Pubkey,
    what: &'static str,
) -> Result<tool_types::Pubkey, BuildError> {
    find_program_address(seeds, program)
        .map(|(k, _)| k)
        .ok_or(BuildError::Derivation(what))
}

fn ata(
    owner: &tool_types::Pubkey,
    mint: &tool_types::Pubkey,
    program: &tool_types::Pubkey,
    what: &'static str,
) -> Result<tool_types::Pubkey, BuildError> {
    associated_token_account(owner, mint, program).ok_or(BuildError::Derivation(what))
}

/// Build the v2 instruction for a quote produced from `snapshot`.
///
/// # Errors
/// [`BuildError`] if the quote is not from this snapshot, a derivation
/// fails, or the caller's token accounts are not the derived ones.
pub fn build_swap(
    snapshot: &CurveSnapshot,
    quote: &Quote,
    ctx: &BuildContext,
) -> Result<SwapInstructions, BuildError> {
    if quote.pool != snapshot.curve || quote.pool_slot != snapshot.slot {
        return Err(BuildError::QuoteMismatch(
            "quote was not computed from this snapshot",
        ));
    }
    // SOL curves trade through wrapped SOL, which only the legacy token
    // program owns; recorded v2 trades on SOL curves pass exactly that.
    if snapshot.quote_mint == keys::WSOL_MINT && snapshot.quote_token_program != keys::TOKEN_PROGRAM
    {
        return Err(BuildError::QuoteMismatch(
            "wrapped SOL is owned by the legacy token program",
        ));
    }
    let program = keys::PUMP_PROGRAM;
    let quote_token_program = snapshot.quote_token_program;
    let base_token_program = snapshot.base_token_program;
    let base_mint = snapshot.base_mint;
    let quote_mint = snapshot.quote_mint;

    let fee_recipient = *snapshot
        .fee_recipients
        .get(ctx.fee_recipient_index % snapshot.fee_recipients.len().max(1))
        .ok_or(BuildError::Derivation("fee recipient"))?;
    let buyback = *snapshot
        .buyback_fee_recipients
        .get(ctx.fee_recipient_index % snapshot.buyback_fee_recipients.len().max(1))
        .ok_or(BuildError::Derivation("buyback fee recipient"))?;

    let global = derive(&[b"global"], &program, "global")?;
    let curve = derive(
        &[b"bonding-curve", base_mint.as_bytes()],
        &program,
        "bonding curve",
    )?;
    if curve != snapshot.curve {
        return Err(BuildError::QuoteMismatch(
            "snapshot curve is not the mint's bonding curve",
        ));
    }
    let creator_vault = derive(
        &[b"creator-vault", snapshot.state.creator.as_bytes()],
        &program,
        "creator vault",
    )?;
    let user_volume_accumulator = derive(
        &[b"user_volume_accumulator", ctx.user.as_bytes()],
        &program,
        "user volume accumulator",
    )?;
    let global_volume_accumulator = derive(
        &[b"global_volume_accumulator"],
        &program,
        "global volume accumulator",
    )?;
    let event_authority = derive(&[b"__event_authority"], &program, "event authority")?;
    let fee_config = derive(
        &[b"fee_config", program.as_bytes()],
        &keys::PUMP_FEES_PROGRAM,
        "fee config",
    )?;
    let sharing_config = derive(
        &[b"sharing-config", base_mint.as_bytes()],
        &keys::PUMP_FEES_PROGRAM,
        "sharing config",
    )?;

    let user_base = ata(
        &ctx.user,
        &base_mint,
        &base_token_program,
        "user base account",
    )?;
    let user_quote = ata(
        &ctx.user,
        &quote_mint,
        &quote_token_program,
        "user quote account",
    )?;
    if ctx.user_base_account != user_base || ctx.user_quote_account != user_quote {
        return Err(BuildError::QuoteMismatch(
            "pump v2 seeds-constrains the user token accounts to their associated addresses",
        ));
    }

    let (disc, a, b, is_buy) = match (quote.request.side, quote.request.amount, quote.guard) {
        (Side::Buy, SwapAmount::ExactOut(tokens), Guard::MaxIn(max)) => {
            (instruction::BUY_V2, tokens, max.raw(), true)
        }
        (Side::Buy, SwapAmount::ExactIn(spend), Guard::MinOut(min)) => {
            (instruction::BUY_EXACT_QUOTE_IN_V2, spend, min.raw(), true)
        }
        (Side::Sell, SwapAmount::ExactIn(tokens), Guard::MinOut(min)) => {
            (instruction::SELL_V2, tokens, min.raw(), false)
        }
        _ => {
            return Err(BuildError::QuoteMismatch(
                "request, side and guard do not form a pump trade",
            ));
        }
    };
    let mut data = disc.to_vec();
    data.extend_from_slice(&a.to_le_bytes());
    data.extend_from_slice(&b.to_le_bytes());

    let w = AccountMeta::writable;
    let r = AccountMeta::readonly;
    let mut accounts = vec![
        r(global),
        r(base_mint),
        r(quote_mint),
        r(base_token_program),
        r(quote_token_program),
        r(keys::ASSOCIATED_TOKEN_PROGRAM),
        w(fee_recipient),
        w(ata(
            &fee_recipient,
            &quote_mint,
            &quote_token_program,
            "fee recipient quote account",
        )?),
        w(buyback),
        w(ata(
            &buyback,
            &quote_mint,
            &quote_token_program,
            "buyback quote account",
        )?),
        w(curve),
        w(ata(
            &curve,
            &base_mint,
            &base_token_program,
            "curve base account",
        )?),
        w(ata(
            &curve,
            &quote_mint,
            &quote_token_program,
            "curve quote account",
        )?),
        AccountMeta {
            pubkey: ctx.user,
            is_signer: true,
            is_writable: true,
        },
        w(user_base),
        w(user_quote),
        w(creator_vault),
        w(ata(
            &creator_vault,
            &quote_mint,
            &quote_token_program,
            "creator vault quote account",
        )?),
        r(sharing_config),
    ];
    if is_buy {
        accounts.push(r(global_volume_accumulator));
    }
    accounts.extend([
        w(user_volume_accumulator),
        w(ata(
            &user_volume_accumulator,
            &quote_mint,
            &quote_token_program,
            "volume accumulator quote account",
        )?),
        r(fee_config),
        r(keys::PUMP_FEES_PROGRAM),
        r(keys::SYSTEM_PROGRAM),
        r(event_authority),
        r(program),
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
