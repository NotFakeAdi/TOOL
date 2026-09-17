//! Yellowstone protobuf → normalized [`ChainTransaction`].
//!
//! The same normalized transaction the RPC path produces, so protocol
//! adapters never see a provider format (ADR-028). Every field is converted
//! explicitly; a shape the conversion does not understand is an error, never
//! a guess.
//!
//! Transaction errors arrive as bincode-serialized `TransactionError`
//! values. They are decoded here against the variant order of
//! `solana-transaction-error` 3.3 and `solana-instruction-error` 2.4 (checked
//! against those crates in tests) and rendered exactly as the RPC renders
//! them, so both sources produce identical `TransactionFailure` values.

use tool_chain_tx::wire::{
    AddressTableLookup, CompiledInstruction, MessageHeader, MessageVersion, V1Config,
    WireTransaction,
};
use tool_chain_tx::{
    ChainTransaction, InnerInstruction, InnerInstructions, InstructionFailure, TokenBalance,
    TransactionFailure, TransactionMeta,
};
use tool_types::{Pubkey, Signature, Slot};
use yellowstone_grpc_proto::prelude::{
    SubscribeUpdateTransactionInfo, TokenBalance as ProtoTokenBalance, TransactionConfig,
};

use crate::IngestError;

fn decode_error(what: impl Into<String>) -> IngestError {
    IngestError::Decode(what.into())
}

fn key(bytes: &[u8], what: &str) -> Result<Pubkey, IngestError> {
    <[u8; 32]>::try_from(bytes)
        .map(Pubkey::new)
        .map_err(|_| decode_error(format!("{what} is {} bytes, expected 32", bytes.len())))
}

fn base58_key(text: &str, what: &str) -> Result<Pubkey, IngestError> {
    tool_chain_tx::pubkey_from_base58(text).map_err(|e| decode_error(format!("{what}: {e}")))
}

fn optional_base58_key(text: &str, what: &str) -> Result<Option<Pubkey>, IngestError> {
    if text.is_empty() {
        Ok(None)
    } else {
        base58_key(text, what).map(Some)
    }
}

fn index_u8(value: u32, what: &str) -> Result<u8, IngestError> {
    u8::try_from(value).map_err(|_| decode_error(format!("{what} {value} exceeds u8")))
}

/// `TransactionError` variant names, in declaration (bincode tag) order.
pub const TRANSACTION_ERRORS: [&str; 39] = [
    "AccountInUse",
    "AccountLoadedTwice",
    "AccountNotFound",
    "ProgramAccountNotFound",
    "InsufficientFundsForFee",
    "InvalidAccountForFee",
    "AlreadyProcessed",
    "BlockhashNotFound",
    "InstructionError",
    "CallChainTooDeep",
    "MissingSignatureForFee",
    "InvalidAccountIndex",
    "SignatureFailure",
    "InvalidProgramForExecution",
    "SanitizeFailure",
    "ClusterMaintenance",
    "AccountBorrowOutstanding",
    "WouldExceedMaxBlockCostLimit",
    "UnsupportedVersion",
    "InvalidWritableAccount",
    "WouldExceedMaxAccountCostLimit",
    "WouldExceedAccountDataBlockLimit",
    "TooManyAccountLocks",
    "AddressLookupTableNotFound",
    "InvalidAddressLookupTableOwner",
    "InvalidAddressLookupTableData",
    "InvalidAddressLookupTableIndex",
    "InvalidRentPayingAccount",
    "WouldExceedMaxVoteCostLimit",
    "WouldExceedAccountDataTotalLimit",
    "DuplicateInstruction",
    "InsufficientFundsForRent",
    "MaxLoadedAccountsDataSizeExceeded",
    "InvalidLoadedAccountsDataSizeLimit",
    "ResanitizationNeeded",
    "ProgramExecutionTemporarilyRestricted",
    "UnbalancedTransaction",
    "ProgramCacheHitMaxLimit",
    "CommitCancelled",
];

/// `InstructionError` variant names, in declaration (bincode tag) order.
pub const INSTRUCTION_ERRORS: [&str; 54] = [
    "GenericError",
    "InvalidArgument",
    "InvalidInstructionData",
    "InvalidAccountData",
    "AccountDataTooSmall",
    "InsufficientFunds",
    "IncorrectProgramId",
    "MissingRequiredSignature",
    "AccountAlreadyInitialized",
    "UninitializedAccount",
    "UnbalancedInstruction",
    "ModifiedProgramId",
    "ExternalAccountLamportSpend",
    "ExternalAccountDataModified",
    "ReadonlyLamportChange",
    "ReadonlyDataModified",
    "DuplicateAccountIndex",
    "ExecutableModified",
    "RentEpochModified",
    "NotEnoughAccountKeys",
    "AccountDataSizeChanged",
    "AccountNotExecutable",
    "AccountBorrowFailed",
    "AccountBorrowOutstanding",
    "DuplicateAccountOutOfSync",
    "Custom",
    "InvalidError",
    "ExecutableDataModified",
    "ExecutableLamportChange",
    "ExecutableAccountNotRentExempt",
    "UnsupportedProgramId",
    "CallDepth",
    "MissingAccount",
    "ReentrancyNotAllowed",
    "MaxSeedLengthExceeded",
    "InvalidSeeds",
    "InvalidRealloc",
    "ComputationalBudgetExceeded",
    "PrivilegeEscalation",
    "ProgramEnvironmentSetupFailure",
    "ProgramFailedToComplete",
    "ProgramFailedToCompile",
    "Immutable",
    "IncorrectAuthority",
    "BorshIoError",
    "AccountNotRentExempt",
    "InvalidAccountOwner",
    "ArithmeticOverflow",
    "UnsupportedSysvar",
    "IllegalOwner",
    "MaxAccountsDataAllocationsExceeded",
    "MaxAccountsExceeded",
    "MaxInstructionTraceLengthExceeded",
    "BuiltinProgramsMustConsumeComputeUnits",
];

struct BincodeReader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl BincodeReader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], IngestError> {
        let end = self.at.checked_add(N).filter(|e| *e <= self.bytes.len());
        let end = end.ok_or_else(|| decode_error("transaction error bytes truncated"))?;
        let mut out = [0u8; N];
        out.copy_from_slice(&self.bytes[self.at..end]);
        self.at = end;
        Ok(out)
    }
    fn u8(&mut self) -> Result<u8, IngestError> {
        Ok(self.take::<1>()?[0])
    }
    fn u32(&mut self) -> Result<u32, IngestError> {
        Ok(u32::from_le_bytes(self.take::<4>()?))
    }
}

/// Decode a bincode `TransactionError` into the RPC-equivalent failure.
///
/// # Errors
/// [`IngestError::Decode`] for an unknown variant, truncation or trailing
/// bytes — a new runtime error must be added deliberately, not guessed.
pub fn decode_transaction_error(bytes: &[u8]) -> Result<TransactionFailure, IngestError> {
    let mut r = BincodeReader { bytes, at: 0 };
    let tag = r.u32()?;
    let name = TRANSACTION_ERRORS
        .get(usize::try_from(tag).unwrap_or(usize::MAX))
        .ok_or_else(|| decode_error(format!("unknown TransactionError variant {tag}")))?;
    let failure = match tag {
        8 => {
            let index = r.u8()?;
            let inner = r.u32()?;
            let error = if inner == 25 {
                InstructionFailure::Custom(r.u32()?)
            } else {
                let name = INSTRUCTION_ERRORS
                    .get(usize::try_from(inner).unwrap_or(usize::MAX))
                    .ok_or_else(|| {
                        decode_error(format!("unknown InstructionError variant {inner}"))
                    })?;
                InstructionFailure::Runtime((*name).to_owned())
            };
            TransactionFailure::Instruction { index, error }
        }
        30 => TransactionFailure::Transaction(format!("{{\"{name}\":{}}}", r.u8()?)),
        31 | 35 => TransactionFailure::Transaction(format!(
            "{{\"{name}\":{{\"account_index\":{}}}}}",
            r.u8()?
        )),
        _ => TransactionFailure::Transaction((*name).to_owned()),
    };
    if r.at != bytes.len() {
        return Err(decode_error(format!(
            "{} trailing bytes after TransactionError",
            bytes.len() - r.at
        )));
    }
    Ok(failure)
}

fn v1_config(config: &TransactionConfig) -> V1Config {
    let mut mask = 0u32;
    let mut values = Vec::new();
    if let Some(fee) = config.priority_fee {
        mask |= 0b11;
        values.extend_from_slice(&fee.to_le_bytes());
    }
    for (bit, value) in [
        (2, config.compute_unit_limit),
        (3, config.loaded_accounts_data_size_limit),
        (4, config.heap_size),
    ] {
        if let Some(v) = value {
            mask |= 1 << bit;
            values.extend_from_slice(&v.to_le_bytes());
        }
    }
    V1Config { mask, values }
}

fn token_balances(list: &[ProtoTokenBalance]) -> Result<Vec<TokenBalance>, IngestError> {
    list.iter()
        .map(|b| {
            let amount = b
                .ui_token_amount
                .as_ref()
                .ok_or_else(|| decode_error("token balance without amount"))?;
            Ok(TokenBalance {
                account_index: index_u8(b.account_index, "token balance index")?,
                mint: base58_key(&b.mint, "token balance mint")?,
                owner: optional_base58_key(&b.owner, "token balance owner")?,
                program_id: optional_base58_key(&b.program_id, "token balance program")?,
                amount: amount
                    .amount
                    .parse()
                    .map_err(|_| decode_error("token amount is not a u64"))?,
                decimals: index_u8(amount.decimals, "token decimals")?,
            })
        })
        .collect()
}

/// Convert one geyser transaction update.
///
/// # Errors
/// [`IngestError::Decode`] for any missing or malformed field, including a
/// signature that disagrees with the one the update is keyed by.
pub fn chain_transaction(
    slot: u64,
    info: &SubscribeUpdateTransactionInfo,
) -> Result<ChainTransaction, IngestError> {
    let tx = info
        .transaction
        .as_ref()
        .ok_or_else(|| decode_error("transaction update without transaction"))?;
    let message = tx
        .message
        .as_ref()
        .ok_or_else(|| decode_error("transaction without message"))?;
    let header = message
        .header
        .as_ref()
        .ok_or_else(|| decode_error("message without header"))?;
    let proto_meta = info
        .meta
        .as_ref()
        .ok_or_else(|| decode_error("transaction update without meta"))?;

    let signatures = tx
        .signatures
        .iter()
        .map(|s| {
            <[u8; 64]>::try_from(s.as_slice())
                .map(Signature::new)
                .map_err(|_| decode_error("signature is not 64 bytes"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let version = match (&message.config, message.versioned) {
        (Some(_), _) => MessageVersion::V1,
        (None, true) => MessageVersion::V0,
        (None, false) => MessageVersion::Legacy,
    };
    let instructions = message
        .instructions
        .iter()
        .map(|ix| {
            Ok(CompiledInstruction {
                program_id_index: index_u8(ix.program_id_index, "program id index")?,
                accounts: ix.accounts.clone(),
                data: ix.data.clone(),
            })
        })
        .collect::<Result<Vec<_>, IngestError>>()?;
    let wire = WireTransaction {
        version,
        signatures,
        header: MessageHeader {
            num_required_signatures: index_u8(header.num_required_signatures, "header")?,
            num_readonly_signed: index_u8(header.num_readonly_signed_accounts, "header")?,
            num_readonly_unsigned: index_u8(header.num_readonly_unsigned_accounts, "header")?,
        },
        static_keys: message
            .account_keys
            .iter()
            .map(|k| key(k, "account key"))
            .collect::<Result<_, _>>()?,
        recent_blockhash: <[u8; 32]>::try_from(message.recent_blockhash.as_slice())
            .map_err(|_| decode_error("recent blockhash is not 32 bytes"))?,
        instructions,
        lookups: message
            .address_table_lookups
            .iter()
            .map(|l| {
                Ok(AddressTableLookup {
                    table: key(&l.account_key, "lookup table")?,
                    writable_indexes: l.writable_indexes.clone(),
                    readonly_indexes: l.readonly_indexes.clone(),
                })
            })
            .collect::<Result<_, IngestError>>()?,
        v1_config: message.config.as_ref().map(v1_config),
    };

    let inner_instructions = if proto_meta.inner_instructions_none {
        None
    } else {
        Some(
            proto_meta
                .inner_instructions
                .iter()
                .map(|group| {
                    Ok(InnerInstructions {
                        index: index_u8(group.index, "inner instruction group")?,
                        instructions: group
                            .instructions
                            .iter()
                            .map(|ix| {
                                Ok(InnerInstruction {
                                    instruction: CompiledInstruction {
                                        program_id_index: index_u8(
                                            ix.program_id_index,
                                            "inner program index",
                                        )?,
                                        accounts: ix.accounts.clone(),
                                        data: ix.data.clone(),
                                    },
                                    stack_height: ix.stack_height,
                                })
                            })
                            .collect::<Result<_, IngestError>>()?,
                    })
                })
                .collect::<Result<_, IngestError>>()?,
        )
    };
    let meta = TransactionMeta {
        failure: proto_meta
            .err
            .as_ref()
            .map(|e| decode_transaction_error(&e.err))
            .transpose()?,
        fee: proto_meta.fee,
        pre_balances: proto_meta.pre_balances.clone(),
        post_balances: proto_meta.post_balances.clone(),
        pre_token_balances: token_balances(&proto_meta.pre_token_balances)?,
        post_token_balances: token_balances(&proto_meta.post_token_balances)?,
        inner_instructions,
        log_messages: (!proto_meta.log_messages_none).then(|| proto_meta.log_messages.clone()),
        loaded_writable: proto_meta
            .loaded_writable_addresses
            .iter()
            .map(|k| key(k, "loaded writable address"))
            .collect::<Result<_, _>>()?,
        loaded_readonly: proto_meta
            .loaded_readonly_addresses
            .iter()
            .map(|k| key(k, "loaded readonly address"))
            .collect::<Result<_, _>>()?,
        compute_units_consumed: proto_meta.compute_units_consumed,
    };
    let signature = <[u8; 64]>::try_from(info.signature.as_slice())
        .map(Signature::new)
        .map_err(|_| decode_error("update signature is not 64 bytes"))?;
    ChainTransaction::assemble(signature, Slot(slot), None, wire, meta)
        .map_err(|e| decode_error(format!("inconsistent transaction: {e}")))
}
