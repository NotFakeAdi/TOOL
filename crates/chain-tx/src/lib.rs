//! The normalized Solana transaction representation.
//!
//! This is the middle layer of
//! `raw chain data → normalized transaction → protocol adapter → normalized
//! swap → strategy`. It knows Solana — wire formats, lookup-table
//! resolution, inner instructions, logs, balances — and nothing about any
//! protocol. Every source (recorded RPC responses, Yellowstone updates)
//! converges on [`ChainTransaction`], so an adapter cannot tell where a
//! transaction came from.
//!
//! What it deliberately does not do: interpret instruction data, name
//! programs, or decode any protocol's accounts or events. [`anchor`] holds
//! only the *framework* mechanics shared by Anchor programs (how an event is
//! carried), never a specific program's layouts.

pub mod anchor;
pub mod logs;
pub mod rpc;
pub mod wire;

use thiserror::Error;
use tool_types::{Pubkey, Signature, Slot};

pub use logs::{FrameOutcome, LogFrame, LogFrames};
pub use wire::{
    AddressTableLookup, CompiledInstruction, MessageHeader, MessageVersion, V1Config,
    WireTransaction,
};

/// Decode a base58 account address.
///
/// # Errors
/// [`ChainTxError::Base58`] if the text is not base58 or not 32 bytes.
pub fn pubkey_from_base58(text: &str) -> Result<Pubkey, ChainTxError> {
    let mut out = [0u8; 32];
    let written = bs58::decode(text)
        .onto(&mut out)
        .map_err(|_| ChainTxError::Base58(text.to_owned()))?;
    if written != 32 {
        return Err(ChainTxError::Base58(text.to_owned()));
    }
    Ok(Pubkey::new(out))
}

/// Decode a base58 signature.
///
/// # Errors
/// [`ChainTxError::Base58`] if the text is not base58 or not 64 bytes.
pub fn signature_from_base58(text: &str) -> Result<Signature, ChainTxError> {
    let mut out = [0u8; 64];
    let written = bs58::decode(text)
        .onto(&mut out)
        .map_err(|_| ChainTxError::Base58(text.to_owned()))?;
    if written != 64 {
        return Err(ChainTxError::Base58(text.to_owned()));
    }
    Ok(Signature::new(out))
}

/// Encode an address as base58, for logs and fixtures.
#[must_use]
pub fn pubkey_to_base58(key: &Pubkey) -> String {
    bs58::encode(key.as_bytes()).into_string()
}

/// Encode a signature as base58.
#[must_use]
pub fn signature_to_base58(sig: &Signature) -> String {
    bs58::encode(sig.as_bytes()).into_string()
}

/// Failures building or reading a [`ChainTransaction`].
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ChainTxError {
    /// Wire bytes did not decode.
    #[error("wire decoding failed: {0}")]
    Wire(#[from] wire::WireError),
    /// A source document was the wrong shape.
    #[error("source document is malformed: {0}")]
    Malformed(String),
    /// Text that should be base58 was not.
    #[error("not a valid base58 value: {0}")]
    Base58(String),
    /// An instruction referenced an account index that does not exist.
    #[error("account index {index} out of range ({len} keys)")]
    AccountIndex {
        /// The index.
        index: usize,
        /// Resolved key count.
        len: usize,
    },
    /// Lookup-table resolution disagrees with the message.
    #[error("loaded addresses do not match the message lookups: {0}")]
    LookupMismatch(&'static str),
    /// The signature the source reported is not the transaction's first.
    #[error("reported signature does not match the transaction's fee-payer signature")]
    SignatureMismatch,
    /// Logs cannot be aligned with invocations.
    #[error("logs do not align with invocations: {0}")]
    LogAlignment(String),
}

/// Why an instruction failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstructionFailure {
    /// A program-defined error code.
    Custom(u32),
    /// A runtime error, by its canonical name (e.g. `InvalidAccountData`).
    Runtime(String),
}

/// Why a transaction failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransactionFailure {
    /// Instruction `index` (top level) failed.
    Instruction {
        /// Top-level instruction index.
        index: u8,
        /// The error.
        error: InstructionFailure,
    },
    /// A transaction-level error, in the source's canonical text form.
    Transaction(String),
}

/// A token balance snapshot from transaction metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenBalance {
    /// Index into the resolved account keys.
    pub account_index: u8,
    /// Token mint.
    pub mint: Pubkey,
    /// Token account owner, when the source provides it.
    pub owner: Option<Pubkey>,
    /// Token program, when the source provides it.
    pub program_id: Option<Pubkey>,
    /// Raw amount in base units.
    pub amount: u64,
    /// Mint decimals.
    pub decimals: u8,
}

/// One inner instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InnerInstruction {
    /// The instruction.
    pub instruction: CompiledInstruction,
    /// Invocation stack height (2 = called by a top-level instruction).
    pub stack_height: Option<u32>,
}

/// Inner instructions of one top-level instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InnerInstructions {
    /// Top-level instruction index.
    pub index: u8,
    /// Its inner instructions, in execution order.
    pub instructions: Vec<InnerInstruction>,
}

/// Execution metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactionMeta {
    /// `None` when the transaction succeeded.
    pub failure: Option<TransactionFailure>,
    /// Fee charged, in lamports.
    pub fee: u64,
    /// Lamport balances before, by resolved account index.
    pub pre_balances: Vec<u64>,
    /// Lamport balances after.
    pub post_balances: Vec<u64>,
    /// Token balances before.
    pub pre_token_balances: Vec<TokenBalance>,
    /// Token balances after.
    pub post_token_balances: Vec<TokenBalance>,
    /// Inner instructions; `None` when the source did not provide them.
    pub inner_instructions: Option<Vec<InnerInstructions>>,
    /// Log lines; `None` when the source did not provide them.
    pub log_messages: Option<Vec<String>>,
    /// Addresses loaded writable from lookup tables.
    pub loaded_writable: Vec<Pubkey>,
    /// Addresses loaded read-only from lookup tables.
    pub loaded_readonly: Vec<Pubkey>,
    /// Compute units consumed, when reported.
    pub compute_units_consumed: Option<u64>,
}

/// A transaction with its execution metadata, sources converged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainTransaction {
    /// Fee-payer signature: the transaction's identity.
    pub signature: Signature,
    /// Slot it executed in.
    pub slot: Slot,
    /// Block time, when the source provides it. Informational only.
    pub block_time: Option<i64>,
    /// The decoded message.
    pub wire: WireTransaction,
    /// Execution metadata.
    pub meta: TransactionMeta,
    /// Static keys, then loaded writable, then loaded read-only.
    pub account_keys: Vec<Pubkey>,
}

/// Where an invocation sits in the instruction tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InvocationPosition {
    /// Top-level instruction index.
    pub outer: usize,
    /// Index within that instruction's inner instructions; `None` for the
    /// top-level instruction itself.
    pub inner: Option<usize>,
}

/// One program invocation with its accounts resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation<'a> {
    /// Position in the tree.
    pub position: InvocationPosition,
    /// Stack height: 1 for top level.
    pub stack_height: u32,
    /// The invoked program.
    pub program_id: Pubkey,
    /// Account indices, as compiled.
    pub account_indices: &'a [u8],
    /// Resolved accounts, in instruction order.
    pub accounts: Vec<Pubkey>,
    /// Instruction data.
    pub data: &'a [u8],
}

/// A token account's balance across the transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenChange {
    /// Mint.
    pub mint: Pubkey,
    /// Decimals.
    pub decimals: u8,
    /// Amount before; 0 if the account did not exist.
    pub pre: u64,
    /// Amount after; 0 if the account was closed.
    pub post: u64,
}

impl ChainTransaction {
    /// Assemble from a decoded message and metadata, resolving lookup tables
    /// and checking the pieces agree.
    ///
    /// # Errors
    /// If the reported signature is not the first signature, if loaded
    /// addresses do not match the message's lookups, or if balance vectors do
    /// not cover the resolved keys.
    pub fn assemble(
        signature: Signature,
        slot: Slot,
        block_time: Option<i64>,
        wire: WireTransaction,
        meta: TransactionMeta,
    ) -> Result<Self, ChainTxError> {
        if wire.signatures.first() != Some(&signature) {
            return Err(ChainTxError::SignatureMismatch);
        }
        let expected_writable: usize = wire.lookups.iter().map(|l| l.writable_indexes.len()).sum();
        let expected_readonly: usize = wire.lookups.iter().map(|l| l.readonly_indexes.len()).sum();
        if meta.loaded_writable.len() != expected_writable {
            return Err(ChainTxError::LookupMismatch("writable count"));
        }
        if meta.loaded_readonly.len() != expected_readonly {
            return Err(ChainTxError::LookupMismatch("read-only count"));
        }
        let mut account_keys = wire.static_keys.clone();
        account_keys.extend_from_slice(&meta.loaded_writable);
        account_keys.extend_from_slice(&meta.loaded_readonly);
        if meta.pre_balances.len() != account_keys.len()
            || meta.post_balances.len() != account_keys.len()
        {
            return Err(ChainTxError::Malformed(format!(
                "{} keys but {} pre and {} post balances",
                account_keys.len(),
                meta.pre_balances.len(),
                meta.post_balances.len()
            )));
        }
        Ok(Self {
            signature,
            slot,
            block_time,
            wire,
            meta,
            account_keys,
        })
    }

    /// Whether the transaction failed.
    #[must_use]
    pub const fn failed(&self) -> bool {
        self.meta.failure.is_some()
    }

    /// The fee payer.
    #[must_use]
    pub fn fee_payer(&self) -> Pubkey {
        // `assemble` guarantees at least one signer and therefore one key.
        self.account_keys[0]
    }

    /// Whether a resolved index was a required signer.
    #[must_use]
    pub fn is_signer(&self, index: usize) -> bool {
        index < usize::from(self.wire.header.num_required_signatures)
    }

    /// Whether a resolved index was *requested* writable by the message.
    ///
    /// This is the message's request, before the runtime's demotion of
    /// reserved accounts and program ids; it is what lock scheduling sees.
    #[must_use]
    pub fn is_requested_writable(&self, index: usize) -> bool {
        let header = self.wire.header;
        let static_len = self.wire.static_keys.len();
        let signers = usize::from(header.num_required_signatures);
        if index < signers {
            return index < signers - usize::from(header.num_readonly_signed);
        }
        if index < static_len {
            return index < static_len - usize::from(header.num_readonly_unsigned);
        }
        index < static_len + self.meta.loaded_writable.len()
    }

    fn resolve(&self, indices: &[u8]) -> Result<Vec<Pubkey>, ChainTxError> {
        indices
            .iter()
            .map(|&i| {
                self.account_keys
                    .get(usize::from(i))
                    .copied()
                    .ok_or(ChainTxError::AccountIndex {
                        index: usize::from(i),
                        len: self.account_keys.len(),
                    })
            })
            .collect()
    }

    /// Every invocation, top level and inner, in execution order.
    ///
    /// # Errors
    /// [`ChainTxError::AccountIndex`] for an out-of-range index, or
    /// [`ChainTxError::Malformed`] if inner instructions reference a
    /// top-level index that does not exist or were not provided.
    pub fn invocations(&self) -> Result<Vec<Invocation<'_>>, ChainTxError> {
        let inner = self.meta.inner_instructions.as_ref().ok_or_else(|| {
            ChainTxError::Malformed("source did not provide inner instructions".to_owned())
        })?;
        for group in inner {
            if usize::from(group.index) >= self.wire.instructions.len() {
                return Err(ChainTxError::Malformed(format!(
                    "inner instructions for missing top-level index {}",
                    group.index
                )));
            }
        }
        let mut out = Vec::new();
        for (outer, ix) in self.wire.instructions.iter().enumerate() {
            out.push(self.invocation(
                InvocationPosition { outer, inner: None },
                1,
                &ix.program_id_index,
                &ix.accounts,
                &ix.data,
            )?);
            for group in inner.iter().filter(|g| usize::from(g.index) == outer) {
                for (i, inner_ix) in group.instructions.iter().enumerate() {
                    let height = inner_ix.stack_height.ok_or_else(|| {
                        ChainTxError::Malformed("inner instruction without stack height".to_owned())
                    })?;
                    out.push(self.invocation(
                        InvocationPosition {
                            outer,
                            inner: Some(i),
                        },
                        height,
                        &inner_ix.instruction.program_id_index,
                        &inner_ix.instruction.accounts,
                        &inner_ix.instruction.data,
                    )?);
                }
            }
        }
        Ok(out)
    }

    fn invocation<'a>(
        &self,
        position: InvocationPosition,
        stack_height: u32,
        program_id_index: &u8,
        accounts: &'a [u8],
        data: &'a [u8],
    ) -> Result<Invocation<'a>, ChainTxError> {
        let program_id = *self
            .account_keys
            .get(usize::from(*program_id_index))
            .ok_or(ChainTxError::AccountIndex {
                index: usize::from(*program_id_index),
                len: self.account_keys.len(),
            })?;
        Ok(Invocation {
            position,
            stack_height,
            program_id,
            account_indices: accounts,
            accounts: self.resolve(accounts)?,
            data,
        })
    }

    /// Log frames aligned one-to-one with [`Self::invocations`].
    ///
    /// Entry `i` is the frame for invocation `i`, or `None` when the logs end
    /// before it (a failure or truncation). Alignment is *verified*: the
    /// program of every frame must equal the program of its invocation, and
    /// there must not be more frames than invocations.
    ///
    /// # Errors
    /// [`ChainTxError::LogAlignment`] when logs were not provided or do not
    /// line up.
    pub fn frames_by_invocation(&self) -> Result<(Vec<Option<LogFrame>>, LogFrames), ChainTxError> {
        let lines =
            self.meta.log_messages.as_ref().ok_or_else(|| {
                ChainTxError::LogAlignment("source did not provide logs".to_owned())
            })?;
        let parsed = LogFrames::parse(lines);
        let invocations = self.invocations()?;
        if parsed.frames.len() > invocations.len() {
            return Err(ChainTxError::LogAlignment(format!(
                "{} frames for {} invocations",
                parsed.frames.len(),
                invocations.len()
            )));
        }
        let mut aligned = vec![None; invocations.len()];
        for (i, frame) in parsed.frames.iter().enumerate() {
            let invocation = &invocations[i];
            if frame.program != invocation.program_id || frame.depth != invocation.stack_height {
                return Err(ChainTxError::LogAlignment(format!(
                    "frame {i} is {} at depth {}, invocation is {} at height {}",
                    pubkey_to_base58(&frame.program),
                    frame.depth,
                    pubkey_to_base58(&invocation.program_id),
                    invocation.stack_height
                )));
            }
            aligned[i] = Some(frame.clone());
        }
        Ok((aligned, parsed))
    }

    /// Index of an account in the resolved keys.
    #[must_use]
    pub fn index_of(&self, key: &Pubkey) -> Option<usize> {
        self.account_keys.iter().position(|k| k == key)
    }

    /// Lamport balance before and after, for a resolved account.
    #[must_use]
    pub fn lamports(&self, key: &Pubkey) -> Option<(u64, u64)> {
        let i = self.index_of(key)?;
        Some((self.meta.pre_balances[i], self.meta.post_balances[i]))
    }

    /// Token balance before and after, for a token account.
    ///
    /// `None` when the account appears in neither snapshot. A mint or
    /// decimals disagreement between the snapshots is also `None`, because it
    /// cannot be a single token account's history.
    #[must_use]
    pub fn token_change(&self, account: &Pubkey) -> Option<TokenChange> {
        let index = u8::try_from(self.index_of(account)?).ok()?;
        let pre = self
            .meta
            .pre_token_balances
            .iter()
            .find(|b| b.account_index == index);
        let post = self
            .meta
            .post_token_balances
            .iter()
            .find(|b| b.account_index == index);
        let (mint, decimals) = match (pre, post) {
            (None, None) => return None,
            (Some(a), Some(b)) if a.mint != b.mint || a.decimals != b.decimals => return None,
            (Some(a), _) | (None, Some(a)) => (a.mint, a.decimals),
        };
        Some(TokenChange {
            mint,
            decimals,
            pre: pre.map_or(0, |b| b.amount),
            post: post.map_or(0, |b| b.amount),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(b: u8) -> Pubkey {
        Pubkey::new([b; 32])
    }

    fn meta(keys: usize) -> TransactionMeta {
        TransactionMeta {
            failure: None,
            fee: 5000,
            pre_balances: vec![0; keys],
            post_balances: vec![0; keys],
            pre_token_balances: Vec::new(),
            post_token_balances: Vec::new(),
            inner_instructions: Some(Vec::new()),
            log_messages: Some(Vec::new()),
            loaded_writable: Vec::new(),
            loaded_readonly: Vec::new(),
            compute_units_consumed: None,
        }
    }

    fn wire_tx(header: MessageHeader, keys: Vec<Pubkey>) -> WireTransaction {
        WireTransaction {
            version: MessageVersion::V0,
            signatures: vec![Signature::new([1; 64]); usize::from(header.num_required_signatures)],
            header,
            static_keys: keys,
            recent_blockhash: [0; 32],
            instructions: vec![CompiledInstruction {
                program_id_index: 3,
                accounts: vec![0, 1, 2, 4],
                data: vec![1],
            }],
            lookups: vec![AddressTableLookup {
                table: key(99),
                writable_indexes: vec![0],
                readonly_indexes: vec![1],
            }],
            v1_config: None,
        }
    }

    fn sample() -> ChainTransaction {
        let header = MessageHeader {
            num_required_signatures: 2,
            num_readonly_signed: 1,
            num_readonly_unsigned: 1,
        };
        let mut meta = meta(6);
        meta.loaded_writable = vec![key(10)];
        meta.loaded_readonly = vec![key(11)];
        ChainTransaction::assemble(
            Signature::new([1; 64]),
            Slot(5),
            None,
            wire_tx(header, vec![key(0), key(1), key(2), key(3)]),
            meta,
        )
        .unwrap()
    }

    #[test]
    fn writability_follows_the_header_and_lookup_order() {
        let tx = sample();
        // keys: 0 payer (w, signer), 1 readonly signer, 2 writable unsigned,
        // 3 readonly unsigned, 4 loaded writable, 5 loaded readonly
        let writable: Vec<bool> = (0..6).map(|i| tx.is_requested_writable(i)).collect();
        assert_eq!(writable, vec![true, false, true, false, true, false]);
        assert!(tx.is_signer(1));
        assert!(!tx.is_signer(2));
        assert_eq!(tx.account_keys[4], key(10));
    }

    #[test]
    fn invocations_resolve_loaded_addresses() {
        let tx = sample();
        let inv = tx.invocations().unwrap();
        assert_eq!(inv.len(), 1);
        assert_eq!(inv[0].program_id, key(3));
        assert_eq!(inv[0].accounts, vec![key(0), key(1), key(2), key(10)]);
    }

    #[test]
    fn lookup_counts_must_match_loaded_addresses() {
        let header = MessageHeader {
            num_required_signatures: 1,
            num_readonly_signed: 0,
            num_readonly_unsigned: 0,
        };
        let result = ChainTransaction::assemble(
            Signature::new([1; 64]),
            Slot(5),
            None,
            wire_tx(header, vec![key(0), key(1), key(2), key(3)]),
            meta(4),
        );
        assert_eq!(result, Err(ChainTxError::LookupMismatch("writable count")));
    }

    #[test]
    fn a_wrong_reported_signature_is_rejected() {
        let tx = sample();
        let result = ChainTransaction::assemble(
            Signature::new([2; 64]),
            tx.slot,
            None,
            tx.wire.clone(),
            tx.meta.clone(),
        );
        assert_eq!(result, Err(ChainTxError::SignatureMismatch));
    }

    #[test]
    fn an_out_of_range_account_index_is_an_error() {
        let mut tx = sample();
        tx.wire.instructions[0].accounts.push(200);
        assert!(matches!(
            tx.invocations(),
            Err(ChainTxError::AccountIndex { index: 200, .. })
        ));
    }

    #[test]
    fn missing_inner_instructions_are_an_error_not_an_empty_list() {
        let mut tx = sample();
        tx.meta.inner_instructions = None;
        assert!(matches!(tx.invocations(), Err(ChainTxError::Malformed(_))));
    }

    #[test]
    fn token_changes_treat_absence_as_zero_only_on_one_side() {
        let mut tx = sample();
        let balance = |amount| TokenBalance {
            account_index: 2,
            mint: key(50),
            owner: None,
            program_id: None,
            amount,
            decimals: 6,
        };
        assert_eq!(tx.token_change(&key(2)), None);
        tx.meta.post_token_balances.push(balance(700));
        assert_eq!(
            tx.token_change(&key(2)),
            Some(TokenChange {
                mint: key(50),
                decimals: 6,
                pre: 0,
                post: 700
            })
        );
        let mut other = balance(1);
        other.mint = key(51);
        tx.meta.pre_token_balances.push(other);
        assert_eq!(
            tx.token_change(&key(2)),
            None,
            "mint changed: not one account"
        );
    }

    #[test]
    fn base58_round_trips_and_rejects_wrong_lengths() {
        let k = pubkey_from_base58("6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P").unwrap();
        assert_eq!(
            pubkey_to_base58(&k),
            "6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P"
        );
        assert!(pubkey_from_base58("abc").is_err());
        assert!(pubkey_from_base58("0OIl").is_err());
        assert!(signature_from_base58("6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P").is_err());
    }
}
