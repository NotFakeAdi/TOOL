//! Raydium AMM v4 swap construction, using the order-book-free v2
//! instructions (tags 16 and 17): eight accounts, no market accounts.
//!
//! The vault authority is `create_program_address(["amm authority", nonce])`
//! with the pool's own nonce, as the program's `authority_id` derives it.

use tool_types::{Guard, Pubkey, Side};

use super::layout::tag;
use super::pool::PoolSnapshot;
use crate::pda::create_program_address;
use crate::{
    AccountMeta, BuildContext, BuildError, Instruction, LockSet, Quote, SwapAmount,
    SwapInstructions, keys,
};

/// The seed of the AMM vault authority.
pub const AUTHORITY_SEED: &[u8] = b"amm authority";

/// Derive a pool's vault authority from its nonce.
///
/// # Errors
/// [`BuildError::Derivation`] if the nonce does not yield an off-curve
/// address, which cannot happen for a live pool.
pub fn authority(nonce: u64) -> Result<Pubkey, BuildError> {
    let bump = u8::try_from(nonce).map_err(|_| BuildError::Derivation("authority nonce"))?;
    create_program_address(&[AUTHORITY_SEED, &[bump]], &keys::RAYDIUM_AMM_V4_PROGRAM)
        .ok_or(BuildError::Derivation("vault authority"))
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
    if quote.pool != snapshot.amm || quote.pool_slot != snapshot.slot {
        return Err(BuildError::QuoteMismatch(
            "quote was not computed from this snapshot",
        ));
    }
    let direction = snapshot.direction_for_side(quote.request.side);
    let (input_mint, output_mint) = snapshot.mints(direction);
    if quote.input_mint != input_mint || quote.output_mint != output_mint {
        return Err(BuildError::QuoteMismatch(
            "quote mints do not match the direction",
        ));
    }
    let (user_source, user_destination) = if quote.request.side == Side::Sell {
        (ctx.user_base_account, ctx.user_quote_account)
    } else {
        (ctx.user_quote_account, ctx.user_base_account)
    };
    let (tag_byte, a, b) = match (quote.request.amount, quote.guard) {
        (SwapAmount::ExactIn(amount_in), Guard::MinOut(min)) => {
            (tag::SWAP_BASE_IN_V2, amount_in, min.raw())
        }
        (SwapAmount::ExactOut(amount_out), Guard::MaxIn(max)) => {
            (tag::SWAP_BASE_OUT_V2, max.raw(), amount_out)
        }
        _ => {
            return Err(BuildError::QuoteMismatch(
                "amount and guard do not form an AMM v4 swap",
            ));
        }
    };
    let mut data = vec![tag_byte];
    data.extend_from_slice(&a.to_le_bytes());
    data.extend_from_slice(&b.to_le_bytes());

    // The program requires the legacy SPL Token program specifically.
    let w = AccountMeta::writable;
    let r = AccountMeta::readonly;
    let accounts = vec![
        r(keys::TOKEN_PROGRAM),
        w(snapshot.amm),
        r(authority(snapshot.state.nonce)?),
        w(snapshot.state.coin_vault),
        w(snapshot.state.pc_vault),
        w(user_source),
        w(user_destination),
        AccountMeta {
            pubkey: ctx.user,
            is_signer: true,
            is_writable: false,
        },
    ];
    let instructions = vec![Instruction {
        program_id: keys::RAYDIUM_AMM_V4_PROGRAM,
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

    #[test]
    fn the_authority_derives_from_the_pools_nonce() {
        // Live pools carry a nonce that yields an off-curve address; nonce
        // 255 downwards is the space the program searched when creating them.
        let mut found = 0;
        for nonce in 240..=255u64 {
            if authority(nonce).is_ok() {
                found += 1;
            }
        }
        assert!(found > 0, "no nonce in the top range derived an authority");
        assert!(
            matches!(authority(300), Err(BuildError::Derivation(_))),
            "a nonce must fit a byte"
        );
    }

    #[test]
    fn the_authority_seed_is_the_program_constant() {
        assert_eq!(AUTHORITY_SEED, b"amm authority");
    }
}
