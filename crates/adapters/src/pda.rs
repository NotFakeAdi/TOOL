//! Program-derived addresses and associated token accounts.
//!
//! A PDA is `sha256(seeds ‖ bump ‖ program_id ‖ "ProgramDerivedAddress")`
//! for the highest bump in 255..=0 whose hash is **not** a valid ed25519
//! point. The curve check uses `curve25519-dalek`'s point decompression, the
//! same test the Solana SDK performs. Derivations are verified in tests
//! against addresses published by the protocols and observed on mainnet.

use curve25519_dalek::edwards::CompressedEdwardsY;
use sha2::{Digest, Sha256};
use tool_types::Pubkey;

use crate::keys;

const PDA_MARKER: &[u8] = b"ProgramDerivedAddress";
const MAX_SEED_LEN: usize = 32;
const MAX_SEEDS: usize = 16;

fn is_on_curve(bytes: &[u8; 32]) -> bool {
    CompressedEdwardsY(*bytes).decompress().is_some()
}

/// `create_program_address`: `None` if a seed is too long or the result is on
/// the curve.
#[must_use]
pub fn create_program_address(seeds: &[&[u8]], program_id: &Pubkey) -> Option<Pubkey> {
    if seeds.len() > MAX_SEEDS || seeds.iter().any(|s| s.len() > MAX_SEED_LEN) {
        return None;
    }
    let mut hasher = Sha256::new();
    for seed in seeds {
        hasher.update(seed);
    }
    hasher.update(program_id.as_bytes());
    hasher.update(PDA_MARKER);
    let hash: [u8; 32] = hasher.finalize().into();
    (!is_on_curve(&hash)).then(|| Pubkey::new(hash))
}

/// `find_program_address`: the canonical PDA and its bump.
#[must_use]
pub fn find_program_address(seeds: &[&[u8]], program_id: &Pubkey) -> Option<(Pubkey, u8)> {
    if seeds.len() >= MAX_SEEDS {
        return None;
    }
    for bump in (0..=u8::MAX).rev() {
        let bump_seed = [bump];
        let mut with_bump: Vec<&[u8]> = seeds.to_vec();
        with_bump.push(&bump_seed);
        if let Some(address) = create_program_address(&with_bump, program_id) {
            return Some((address, bump));
        }
    }
    None
}

/// The associated token account for `owner`, `mint` and a token program.
#[must_use]
pub fn associated_token_account(
    owner: &Pubkey,
    mint: &Pubkey,
    token_program: &Pubkey,
) -> Option<Pubkey> {
    find_program_address(
        &[owner.as_bytes(), token_program.as_bytes(), mint.as_bytes()],
        &keys::ASSOCIATED_TOKEN_PROGRAM,
    )
    .map(|(address, _)| address)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::key;

    #[test]
    fn pump_global_matches_the_published_address() {
        // docs: "4wTV1YmiEkRvAtNtsSGPtUrqRYQMe5SKy2uB4Jjaxnjf (PDA-derived from ["global"])"
        let (global, _) = find_program_address(&[b"global"], &keys::PUMP_PROGRAM).unwrap();
        assert_eq!(global, key("4wTV1YmiEkRvAtNtsSGPtUrqRYQMe5SKy2uB4Jjaxnjf"));
    }

    #[test]
    fn overlong_seeds_are_refused() {
        assert_eq!(
            create_program_address(&[&[0u8; 33]], &keys::PUMP_PROGRAM),
            None
        );
    }
}
