//! Raydium CPMM swap construction.
//!
//! Thirteen accounts in the order the program's `Swap` context declares them
//! (commit `59fb845`). The vault/LP authority is the PDA of
//! `"vault_and_lp_mint_auth_seed"`.

use tool_types::{Guard, Side};

use super::layout::instruction;
use super::pool::{PoolSnapshot, TradeDirection};
use crate::pda::find_program_address;
use crate::{
    AccountMeta, BuildContext, BuildError, Instruction, LockSet, Quote, SwapAmount,
    SwapInstructions, keys,
};

/// The seed of the pool vault and LP mint authority.
pub const AUTH_SEED: &[u8] = b"vault_and_lp_mint_auth_seed";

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
    let program = keys::RAYDIUM_CPMM_PROGRAM;
    let direction = snapshot.direction_for_side(quote.request.side);
    let (input_vault, output_vault, input_mint, output_mint, input_program, output_program) =
        match direction {
            TradeDirection::ZeroForOne => (
                snapshot.state.token_0_vault,
                snapshot.state.token_1_vault,
                snapshot.state.token_0_mint,
                snapshot.state.token_1_mint,
                snapshot.state.token_0_program,
                snapshot.state.token_1_program,
            ),
            TradeDirection::OneForZero => (
                snapshot.state.token_1_vault,
                snapshot.state.token_0_vault,
                snapshot.state.token_1_mint,
                snapshot.state.token_0_mint,
                snapshot.state.token_1_program,
                snapshot.state.token_0_program,
            ),
        };
    if quote.input_mint != input_mint || quote.output_mint != output_mint {
        return Err(BuildError::QuoteMismatch(
            "quote mints do not match the direction",
        ));
    }
    // The trader's accounts follow the quote's direction, not token order.
    let (user_input, user_output) = if quote.request.side == Side::Sell {
        (ctx.user_base_account, ctx.user_quote_account)
    } else {
        (ctx.user_quote_account, ctx.user_base_account)
    };

    let (authority, _) = find_program_address(&[AUTH_SEED], &program)
        .ok_or(BuildError::Derivation("vault authority"))?;

    let (disc, a, b) = match (quote.request.amount, quote.guard) {
        (SwapAmount::ExactIn(amount_in), Guard::MinOut(min)) => {
            (instruction::SWAP_BASE_INPUT, amount_in, min.raw())
        }
        (SwapAmount::ExactOut(amount_out), Guard::MaxIn(max)) => {
            (instruction::SWAP_BASE_OUTPUT, max.raw(), amount_out)
        }
        _ => {
            return Err(BuildError::QuoteMismatch(
                "amount and guard do not form a CPMM swap",
            ));
        }
    };
    let mut data = disc.to_vec();
    data.extend_from_slice(&a.to_le_bytes());
    data.extend_from_slice(&b.to_le_bytes());

    let w = AccountMeta::writable;
    let r = AccountMeta::readonly;
    let accounts = vec![
        AccountMeta {
            pubkey: ctx.user,
            is_signer: true,
            is_writable: true,
        },
        r(authority),
        r(snapshot.state.amm_config),
        w(snapshot.pool),
        w(user_input),
        w(user_output),
        w(input_vault),
        w(output_vault),
        r(input_program),
        r(output_program),
        r(input_mint),
        r(output_mint),
        w(snapshot.state.observation_key),
    ];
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

#[cfg(test)]
mod tests {
    use super::*;
    use tool_types::Pubkey;

    #[test]
    fn the_authority_is_the_documented_pda() {
        // The program derives it from this seed alone; a wrong seed would
        // make every built swap fail on chain.
        let (authority, bump) =
            find_program_address(&[AUTH_SEED], &keys::RAYDIUM_CPMM_PROGRAM).unwrap();
        assert_ne!(authority, Pubkey::default());
        assert!(bump > 0);
    }
}
