//! The system program and the one instruction every layer needs to reason
//! about: a lamport transfer (tips, wSOL wrapping, top-ups).
//!
//! Protocol and SPL instruction builders live with the adapters; this is the
//! shared minimum so execution and the signer agree on one encoding.

use crate::Pubkey;
use crate::tx::{AccountMeta, Instruction};

/// `11111111111111111111111111111111`.
pub const SYSTEM_PROGRAM: Pubkey = Pubkey::new([0; 32]);

/// `SystemInstruction::Transfer` discriminant.
pub const SYSTEM_TRANSFER: u32 = 2;

/// A system transfer of `lamports` from a signing `from` to `to`.
#[must_use]
pub fn system_transfer(from: Pubkey, to: Pubkey, lamports: u64) -> Instruction {
    let mut data = SYSTEM_TRANSFER.to_le_bytes().to_vec();
    data.extend_from_slice(&lamports.to_le_bytes());
    Instruction {
        program_id: SYSTEM_PROGRAM,
        accounts: vec![
            AccountMeta {
                pubkey: from,
                is_signer: true,
                is_writable: true,
            },
            AccountMeta::writable(to),
        ],
        data,
    }
}

/// Decode a system transfer: `(from, to, lamports)`.
#[must_use]
pub fn decode_system_transfer(ix: &Instruction) -> Option<(Pubkey, Pubkey, u64)> {
    if ix.program_id != SYSTEM_PROGRAM || ix.data.len() != 12 {
        return None;
    }
    if u32::from_le_bytes(ix.data[..4].try_into().ok()?) != SYSTEM_TRANSFER {
        return None;
    }
    let lamports = u64::from_le_bytes(ix.data[4..12].try_into().ok()?);
    Some((
        ix.accounts.first()?.pubkey,
        ix.accounts.get(1)?.pubkey,
        lamports,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfers_round_trip_and_reject_other_shapes() {
        let ix = system_transfer(Pubkey::new([1; 32]), Pubkey::new([2; 32]), 5_000);
        assert_eq!(
            decode_system_transfer(&ix),
            Some((Pubkey::new([1; 32]), Pubkey::new([2; 32]), 5_000))
        );
        let mut other = ix.clone();
        other.data[0] = 0;
        assert_eq!(decode_system_transfer(&other), None);
        let mut other = ix;
        other.program_id = Pubkey::new([9; 32]);
        assert_eq!(decode_system_transfer(&other), None);
    }
}
