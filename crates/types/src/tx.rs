//! Solana instructions with ordered account metas, and the lock set they
//! imply. Shared by protocol adapters, the transaction format layer and the
//! signer, so there is exactly one definition of "an instruction".

use crate::Pubkey;

/// An instruction account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountMeta {
    /// Address.
    pub pubkey: Pubkey,
    /// Must sign.
    pub is_signer: bool,
    /// Will be written.
    pub is_writable: bool,
}

impl AccountMeta {
    /// Writable, not signing.
    #[must_use]
    pub const fn writable(pubkey: Pubkey) -> Self {
        Self {
            pubkey,
            is_signer: false,
            is_writable: true,
        }
    }

    /// Read-only, not signing.
    #[must_use]
    pub const fn readonly(pubkey: Pubkey) -> Self {
        Self {
            pubkey,
            is_signer: false,
            is_writable: false,
        }
    }
}

/// A protocol instruction with ordered accounts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instruction {
    /// Target program.
    pub program_id: Pubkey,
    /// Accounts, in the order the program reads them.
    pub accounts: Vec<AccountMeta>,
    /// Data.
    pub data: Vec<u8>,
}

/// Accounts a swap reads and writes, for lock-conflict analysis.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct LockSet {
    /// Written, sorted and unique.
    pub writable: Vec<Pubkey>,
    /// Read only, sorted and unique, excluding anything writable.
    pub readonly: Vec<Pubkey>,
}

impl LockSet {
    /// The lock set implied by instructions: an account written by any
    /// instruction is writable.
    #[must_use]
    pub fn of(instructions: &[Instruction]) -> Self {
        let mut writable: Vec<Pubkey> = Vec::new();
        let mut readonly: Vec<Pubkey> = Vec::new();
        for ix in instructions {
            readonly.push(ix.program_id);
            for meta in &ix.accounts {
                if meta.is_writable {
                    writable.push(meta.pubkey);
                } else {
                    readonly.push(meta.pubkey);
                }
            }
        }
        writable.sort();
        writable.dedup();
        readonly.sort();
        readonly.dedup();
        readonly.retain(|k| writable.binary_search(k).is_err());
        Self { writable, readonly }
    }
}
