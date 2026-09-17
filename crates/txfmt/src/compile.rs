//! Account compilation shared by every format.
//!
//! Key order is the runtime's rule: signers first (writable, then read-only),
//! then non-signers (writable, then read-only). Within each group accounts
//! keep first-seen order, with the fee payer always first, so compilation is
//! deterministic without sorting away the builder's intent.

use thiserror::Error;
use tool_chain_tx::wire::{
    self, AddressTableLookup, CompiledInstruction, MessageHeader, MessageVersion, V1Config,
    WireTransaction,
};
use tool_types::{Pubkey, Signature};

use crate::{MAX_TX_SIZE_BYTES, MessageDraft, V1_MAX_TX_SIZE_BYTES};

/// Why a draft cannot be compiled.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum CompileError {
    /// The draft has no instructions.
    #[error("a message needs at least one instruction")]
    Empty,
    /// No fee directive was applied.
    #[error("the message has no fee directive")]
    MissingFee,
    /// The format cannot express this draft's fee encoding.
    #[error("fee encoding not supported by this format")]
    UnsupportedFee,
    /// The format has no lookup tables but the draft supplies some.
    #[error("this format cannot use address lookup tables")]
    LookupTablesUnsupported,
    /// More accounts than a u8 index can address.
    #[error("{0} accounts exceed the 256 a message can index")]
    TooManyAccounts(usize),
    /// The compiled transaction exceeds the size limit.
    #[error("transaction is {size} bytes, over the {limit}-byte limit")]
    TooLarge {
        /// Size with signatures.
        size: usize,
        /// The limit.
        limit: usize,
    },
    /// The wire encoder refused a field.
    #[error("wire encoding: {0}")]
    Wire(String),
}

/// A compiled, unsigned transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compiled {
    /// The transaction with zeroed signature slots.
    pub wire: WireTransaction,
    /// The exact bytes every required signer signs.
    pub message: Vec<u8>,
    /// Signers, in signature-slot order.
    pub signers: Vec<Pubkey>,
    /// Size on the wire, signatures included.
    pub size: usize,
}

impl Compiled {
    /// Wire bytes with the given signatures in slot order.
    ///
    /// # Errors
    /// [`CompileError::Wire`] if the count differs from the signer count.
    pub fn with_signatures(&self, signatures: &[Signature]) -> Result<Vec<u8>, CompileError> {
        if signatures.len() != self.signers.len() {
            return Err(CompileError::Wire(format!(
                "{} signatures for {} signers",
                signatures.len(),
                self.signers.len()
            )));
        }
        let mut tx = self.wire.clone();
        tx.signatures = signatures.to_vec();
        wire::encode(&tx).map_err(|e| CompileError::Wire(e.to_string()))
    }
}

#[derive(Clone, Copy)]
struct Role {
    key: Pubkey,
    signer: bool,
    writable: bool,
    invoked: bool,
}

fn roles(draft: &MessageDraft) -> Vec<Role> {
    let mut out: Vec<Role> = vec![Role {
        key: draft.payer,
        signer: true,
        writable: true,
        invoked: false,
    }];
    let mut merge = |key: Pubkey, signer: bool, writable: bool, invoked: bool| {
        if let Some(r) = out.iter_mut().find(|r| r.key == key) {
            r.signer |= signer;
            r.writable |= writable;
            r.invoked |= invoked;
        } else {
            out.push(Role {
                key,
                signer,
                writable,
                invoked,
            });
        }
    };
    for draft in &draft.instructions {
        for meta in &draft.instruction.accounts {
            merge(meta.pubkey, meta.is_signer, meta.is_writable, false);
        }
        merge(draft.instruction.program_id, false, false, true);
    }
    out
}

fn index_of(keys: &[Pubkey], key: &Pubkey) -> Result<u8, CompileError> {
    let at = keys
        .iter()
        .position(|k| k == key)
        .ok_or_else(|| CompileError::Wire("account missing from compiled keys".to_owned()))?;
    u8::try_from(at).map_err(|_| CompileError::TooManyAccounts(keys.len()))
}

/// Compile a draft whose fee directive has already been applied.
///
/// `lookups` enables v0 lookup-table resolution; `v1_config` selects the v1
/// layout with that configuration.
pub(crate) fn compile(
    draft: &MessageDraft,
    version: MessageVersion,
    v1_config: Option<V1Config>,
) -> Result<Compiled, CompileError> {
    if draft.instructions.is_empty() {
        return Err(CompileError::Empty);
    }
    if version != MessageVersion::V0 && !draft.lookup_tables.is_empty() {
        return Err(CompileError::LookupTablesUnsupported);
    }
    let all = roles(draft);

    // Accounts a lookup table may carry: never signers, never invoked
    // programs (the runtime requires both to be static keys).
    let mut loaded_writable: Vec<(Pubkey, usize, u8)> = Vec::new();
    let mut loaded_readonly: Vec<(Pubkey, usize, u8)> = Vec::new();
    let mut static_roles: Vec<Role> = Vec::new();
    for role in all {
        let from_table = (version == MessageVersion::V0 && !role.signer && !role.invoked)
            .then(|| {
                draft
                    .lookup_tables
                    .iter()
                    .enumerate()
                    .find_map(|(t, table)| {
                        table
                            .addresses
                            .iter()
                            .position(|a| *a == role.key)
                            .and_then(|i| u8::try_from(i).ok())
                            .map(|i| (t, i))
                    })
            })
            .flatten();
        match from_table {
            Some((t, i)) if role.writable => loaded_writable.push((role.key, t, i)),
            Some((t, i)) => loaded_readonly.push((role.key, t, i)),
            None => static_roles.push(role),
        }
    }

    let payer = static_roles[0];
    let rest = &static_roles[1..];
    let group = |signer: bool, writable: bool| {
        rest.iter()
            .filter(move |r| r.signer == signer && r.writable == writable)
            .map(|r| r.key)
    };
    let mut static_keys = vec![payer.key];
    static_keys.extend(group(true, true));
    static_keys.extend(group(true, false));
    let signers = static_keys.clone();
    static_keys.extend(group(false, true));
    static_keys.extend(group(false, false));

    let readonly_signed = rest.iter().filter(|r| r.signer && !r.writable).count();
    let readonly_unsigned = rest.iter().filter(|r| !r.signer && !r.writable).count();

    // Resolved order: static, then loaded writable, then loaded read-only,
    // each loaded group in table order.
    let mut lookups: Vec<AddressTableLookup> = Vec::new();
    let mut resolved = static_keys.clone();
    for (t, table) in draft.lookup_tables.iter().enumerate() {
        let writable: Vec<(Pubkey, u8)> = loaded_writable
            .iter()
            .filter(|(_, tt, _)| *tt == t)
            .map(|(k, _, i)| (*k, *i))
            .collect();
        let readonly: Vec<(Pubkey, u8)> = loaded_readonly
            .iter()
            .filter(|(_, tt, _)| *tt == t)
            .map(|(k, _, i)| (*k, *i))
            .collect();
        if writable.is_empty() && readonly.is_empty() {
            continue;
        }
        lookups.push(AddressTableLookup {
            table: table.key,
            writable_indexes: writable.iter().map(|(_, i)| *i).collect(),
            readonly_indexes: readonly.iter().map(|(_, i)| *i).collect(),
        });
    }
    for lookup in &lookups {
        let table = draft
            .lookup_tables
            .iter()
            .find(|t| t.key == lookup.table)
            .ok_or_else(|| CompileError::Wire("lookup table vanished".to_owned()))?;
        resolved.extend(
            lookup
                .writable_indexes
                .iter()
                .map(|i| table.addresses[usize::from(*i)]),
        );
    }
    for lookup in &lookups {
        let table = draft
            .lookup_tables
            .iter()
            .find(|t| t.key == lookup.table)
            .ok_or_else(|| CompileError::Wire("lookup table vanished".to_owned()))?;
        resolved.extend(
            lookup
                .readonly_indexes
                .iter()
                .map(|i| table.addresses[usize::from(*i)]),
        );
    }
    if resolved.len() > 256 {
        return Err(CompileError::TooManyAccounts(resolved.len()));
    }

    let instructions = draft
        .instructions
        .iter()
        .map(|d| {
            Ok(CompiledInstruction {
                program_id_index: index_of(&resolved, &d.instruction.program_id)?,
                accounts: d
                    .instruction
                    .accounts
                    .iter()
                    .map(|m| index_of(&resolved, &m.pubkey))
                    .collect::<Result<_, CompileError>>()?,
                data: d.instruction.data.clone(),
            })
        })
        .collect::<Result<Vec<_>, CompileError>>()?;

    let small = |n: usize| u8::try_from(n).map_err(|_| CompileError::TooManyAccounts(n));
    let tx = WireTransaction {
        version,
        signatures: vec![Signature::default(); signers.len()],
        header: MessageHeader {
            num_required_signatures: small(signers.len())?,
            num_readonly_signed: small(readonly_signed)?,
            num_readonly_unsigned: small(readonly_unsigned)?,
        },
        static_keys,
        recent_blockhash: draft.recent_blockhash,
        instructions,
        lookups,
        v1_config,
    };
    let message = wire::message_bytes(&tx).map_err(|e| CompileError::Wire(e.to_string()))?;
    let size = wire::encode(&tx)
        .map_err(|e| CompileError::Wire(e.to_string()))?
        .len();
    let limit = if version == MessageVersion::V1 {
        V1_MAX_TX_SIZE_BYTES
    } else {
        MAX_TX_SIZE_BYTES
    };
    if size > limit {
        return Err(CompileError::TooLarge { size, limit });
    }
    Ok(Compiled {
        wire: tx,
        message,
        signers,
        size,
    })
}
