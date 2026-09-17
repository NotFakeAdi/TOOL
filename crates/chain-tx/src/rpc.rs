//! Conversion from a JSON-RPC `getTransaction` result.
//!
//! Expects the `base64` transaction encoding, so the message is decoded by
//! [`crate::wire`] from the exact bytes that were executed rather than from
//! an RPC node's re-rendering. Metadata comes from the JSON `meta` object.
//!
//! Recorded fixtures are stored in this form, so this module is also how the
//! fixture corpus is read.

use base64::Engine as _;
use serde_json::Value;
use tool_types::Slot;

use crate::wire::{self, CompiledInstruction};
use crate::{
    ChainTransaction, ChainTxError, InnerInstruction, InnerInstructions, InstructionFailure,
    TokenBalance, TransactionFailure, TransactionMeta, pubkey_from_base58, signature_from_base58,
};

fn malformed(what: impl Into<String>) -> ChainTxError {
    ChainTxError::Malformed(what.into())
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a Value, ChainTxError> {
    value
        .get(name)
        .ok_or_else(|| malformed(format!("missing field `{name}`")))
}

fn as_u64(value: &Value, what: &str) -> Result<u64, ChainTxError> {
    value
        .as_u64()
        .ok_or_else(|| malformed(format!("`{what}` is not an unsigned integer")))
}

fn as_str<'a>(value: &'a Value, what: &str) -> Result<&'a str, ChainTxError> {
    value
        .as_str()
        .ok_or_else(|| malformed(format!("`{what}` is not a string")))
}

fn as_array<'a>(value: &'a Value, what: &str) -> Result<&'a Vec<Value>, ChainTxError> {
    value
        .as_array()
        .ok_or_else(|| malformed(format!("`{what}` is not an array")))
}

fn u64_list(value: &Value, what: &str) -> Result<Vec<u64>, ChainTxError> {
    as_array(value, what)?
        .iter()
        .map(|v| as_u64(v, what))
        .collect()
}

fn small_u8(value: &Value, what: &str) -> Result<u8, ChainTxError> {
    u8::try_from(as_u64(value, what)?).map_err(|_| malformed(format!("`{what}` exceeds u8")))
}

/// Parse the JSON form of a transaction error.
///
/// The RPC renders `TransactionError` as either a bare string
/// (`"AccountInUse"`) or a single-key object. `InstructionError` is
/// `[index, "Name"]` or `[index, {"Custom": code}]`.
///
/// # Errors
/// [`ChainTxError::Malformed`] for a shape outside that grammar.
pub fn parse_failure(err: &Value) -> Result<Option<TransactionFailure>, ChainTxError> {
    if err.is_null() {
        return Ok(None);
    }
    if let Some(instruction) = err.get("InstructionError") {
        let pair = as_array(instruction, "InstructionError")?;
        let [index, error] = pair.as_slice() else {
            return Err(malformed("InstructionError is not a pair"));
        };
        let index = small_u8(index, "InstructionError index")?;
        let error = if let Some(code) = error.get("Custom") {
            InstructionFailure::Custom(
                u32::try_from(as_u64(code, "Custom")?)
                    .map_err(|_| malformed("Custom exceeds u32"))?,
            )
        } else if let Some(name) = error.as_str() {
            InstructionFailure::Runtime(name.to_owned())
        } else {
            // e.g. {"BorshIoError": "..."}: keep the canonical text.
            InstructionFailure::Runtime(error.to_string())
        };
        return Ok(Some(TransactionFailure::Instruction { index, error }));
    }
    Ok(Some(TransactionFailure::Transaction(match err.as_str() {
        Some(name) => name.to_owned(),
        None => err.to_string(),
    })))
}

fn token_balances(value: &Value) -> Result<Vec<TokenBalance>, ChainTxError> {
    as_array(value, "token balances")?
        .iter()
        .map(|b| {
            let amount = field(field(b, "uiTokenAmount")?, "amount")?;
            let amount = as_str(amount, "uiTokenAmount.amount")?
                .parse::<u64>()
                .map_err(|_| malformed("token amount is not a u64"))?;
            let decimals = small_u8(field(field(b, "uiTokenAmount")?, "decimals")?, "decimals")?;
            let optional_key = |name: &str| -> Result<Option<_>, ChainTxError> {
                match b.get(name) {
                    None | Some(Value::Null) => Ok(None),
                    Some(v) => pubkey_from_base58(as_str(v, name)?).map(Some),
                }
            };
            Ok(TokenBalance {
                account_index: small_u8(field(b, "accountIndex")?, "accountIndex")?,
                mint: pubkey_from_base58(as_str(field(b, "mint")?, "mint")?)?,
                owner: optional_key("owner")?,
                program_id: optional_key("programId")?,
                amount,
                decimals,
            })
        })
        .collect()
}

fn inner_instructions(value: &Value) -> Result<Option<Vec<InnerInstructions>>, ChainTxError> {
    if value.is_null() {
        return Ok(None);
    }
    as_array(value, "innerInstructions")?
        .iter()
        .map(|group| {
            let instructions = as_array(field(group, "instructions")?, "instructions")?
                .iter()
                .map(|ix| {
                    let accounts = as_array(field(ix, "accounts")?, "accounts")?
                        .iter()
                        .map(|a| small_u8(a, "account index"))
                        .collect::<Result<Vec<u8>, _>>()?;
                    let data = bs58::decode(as_str(field(ix, "data")?, "data")?)
                        .into_vec()
                        .map_err(|_| malformed("inner instruction data is not base58"))?;
                    let stack_height = match ix.get("stackHeight") {
                        None | Some(Value::Null) => None,
                        Some(v) => Some(
                            u32::try_from(as_u64(v, "stackHeight")?)
                                .map_err(|_| malformed("stackHeight exceeds u32"))?,
                        ),
                    };
                    Ok(InnerInstruction {
                        instruction: CompiledInstruction {
                            program_id_index: small_u8(
                                field(ix, "programIdIndex")?,
                                "programIdIndex",
                            )?,
                            accounts,
                            data,
                        },
                        stack_height,
                    })
                })
                .collect::<Result<Vec<_>, ChainTxError>>()?;
            Ok(InnerInstructions {
                index: small_u8(field(group, "index")?, "index")?,
                instructions,
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// Convert one `getTransaction` result (base64 encoding).
///
/// `signature` is the signature the transaction was requested by; it must
/// equal the fee-payer signature inside the bytes, which catches a fixture
/// file stored under the wrong name.
///
/// # Errors
/// [`ChainTxError`] describing the first inconsistency.
pub fn from_get_transaction(
    signature: &str,
    result: &Value,
) -> Result<ChainTransaction, ChainTxError> {
    let signature = signature_from_base58(signature)?;
    let slot = Slot(as_u64(field(result, "slot")?, "slot")?);
    let block_time = result.get("blockTime").and_then(Value::as_i64);

    let encoded = as_array(field(result, "transaction")?, "transaction")?;
    let [payload, encoding] = encoded.as_slice() else {
        return Err(malformed("transaction is not [payload, encoding]"));
    };
    if as_str(encoding, "encoding")? != "base64" {
        return Err(malformed("transaction encoding must be base64"));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(as_str(payload, "transaction payload")?)
        .map_err(|_| malformed("transaction payload is not base64"))?;
    let decoded = wire::decode(&bytes)?;

    // The RPC's version label must agree with the bytes.
    let label = field(result, "version")?;
    let label_ok = match decoded.version {
        wire::MessageVersion::Legacy => label.as_str() == Some("legacy"),
        wire::MessageVersion::V0 => label.as_u64() == Some(0),
        wire::MessageVersion::V1 => label.as_u64() == Some(1),
    };
    if !label_ok {
        return Err(malformed(format!(
            "version label {label} disagrees with decoded {:?}",
            decoded.version
        )));
    }

    let meta = field(result, "meta")?;
    let loaded = |kind: &str| -> Result<Vec<_>, ChainTxError> {
        match meta.get("loadedAddresses") {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(addresses) => as_array(field(addresses, kind)?, kind)?
                .iter()
                .map(|k| pubkey_from_base58(as_str(k, kind)?))
                .collect(),
        }
    };
    let log_messages = match meta.get("logMessages") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            as_array(v, "logMessages")?
                .iter()
                .map(|l| as_str(l, "log line").map(str::to_owned))
                .collect::<Result<Vec<_>, _>>()?,
        ),
    };
    let meta = TransactionMeta {
        failure: parse_failure(field(meta, "err")?)?,
        fee: as_u64(field(meta, "fee")?, "fee")?,
        pre_balances: u64_list(field(meta, "preBalances")?, "preBalances")?,
        post_balances: u64_list(field(meta, "postBalances")?, "postBalances")?,
        pre_token_balances: token_balances(field(meta, "preTokenBalances")?)?,
        post_token_balances: token_balances(field(meta, "postTokenBalances")?)?,
        inner_instructions: inner_instructions(field(meta, "innerInstructions")?)?,
        log_messages,
        loaded_writable: loaded("writable")?,
        loaded_readonly: loaded("readonly")?,
        compute_units_consumed: meta.get("computeUnitsConsumed").and_then(Value::as_u64),
    };
    ChainTransaction::assemble(signature, slot, block_time, decoded, meta)
}

/// Text that was stored from a JSON value goes back as that value; a bare
/// name goes back as a string.
fn name_or_json(text: &str) -> Value {
    serde_json::from_str::<Value>(text)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::String(text.to_owned()))
}

fn render_failure(failure: Option<&TransactionFailure>) -> Value {
    match failure {
        None => Value::Null,
        Some(TransactionFailure::Instruction { index, error }) => {
            let error = match error {
                InstructionFailure::Custom(code) => serde_json::json!({ "Custom": code }),
                InstructionFailure::Runtime(name) => name_or_json(name),
            };
            serde_json::json!({ "InstructionError": [index, error] })
        }
        Some(TransactionFailure::Transaction(name)) => name_or_json(name),
    }
}

fn render_token_balances(balances: &[TokenBalance]) -> Value {
    Value::Array(
        balances
            .iter()
            .map(|b| {
                let mut v = serde_json::json!({
                    "accountIndex": b.account_index,
                    "mint": crate::pubkey_to_base58(&b.mint),
                    "uiTokenAmount": { "amount": b.amount.to_string(), "decimals": b.decimals },
                });
                if let Some(owner) = b.owner {
                    v["owner"] = Value::String(crate::pubkey_to_base58(&owner));
                }
                if let Some(program) = b.program_id {
                    v["programId"] = Value::String(crate::pubkey_to_base58(&program));
                }
                v
            })
            .collect(),
    )
}

/// Render a transaction in the `getTransaction` (base64) result shape — the
/// inverse of [`from_get_transaction`], used to record full transactions from
/// any source so replay converts them exactly as it converts RPC fixtures.
///
/// # Errors
/// [`ChainTxError`] if the transaction cannot be re-encoded.
pub fn to_get_transaction(tx: &ChainTransaction) -> Result<Value, ChainTxError> {
    let bytes = wire::encode(&tx.wire)?;
    let version = match tx.wire.version {
        wire::MessageVersion::Legacy => Value::String("legacy".to_owned()),
        wire::MessageVersion::V0 => Value::from(0),
        wire::MessageVersion::V1 => Value::from(1),
    };
    let keys = |list: &[crate::Pubkey]| -> Value {
        Value::Array(
            list.iter()
                .map(|k| Value::String(crate::pubkey_to_base58(k)))
                .collect(),
        )
    };
    let m = &tx.meta;
    let inner = m.inner_instructions.as_ref().map_or(Value::Null, |groups| {
        Value::Array(
            groups
                .iter()
                .map(|g| {
                    serde_json::json!({
                        "index": g.index,
                        "instructions": g.instructions.iter().map(|ix| {
                            serde_json::json!({
                                "programIdIndex": ix.instruction.program_id_index,
                                "accounts": ix.instruction.accounts,
                                "data": bs58::encode(&ix.instruction.data).into_string(),
                                "stackHeight": ix.stack_height,
                            })
                        }).collect::<Vec<_>>(),
                    })
                })
                .collect(),
        )
    });
    Ok(serde_json::json!({
        "slot": tx.slot.0,
        "blockTime": tx.block_time,
        "version": version,
        "transaction": [base64::engine::general_purpose::STANDARD.encode(bytes), "base64"],
        "meta": {
            "err": render_failure(m.failure.as_ref()),
            "fee": m.fee,
            "preBalances": m.pre_balances,
            "postBalances": m.post_balances,
            "preTokenBalances": render_token_balances(&m.pre_token_balances),
            "postTokenBalances": render_token_balances(&m.post_token_balances),
            "innerInstructions": inner,
            "logMessages": m.log_messages,
            "loadedAddresses": { "writable": keys(&m.loaded_writable), "readonly": keys(&m.loaded_readonly) },
            "computeUnitsConsumed": m.compute_units_consumed,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn failures_parse_in_every_rpc_shape() {
        assert_eq!(parse_failure(&Value::Null).unwrap(), None);
        assert_eq!(
            parse_failure(&json!({"InstructionError": [2, {"Custom": 6023}]})).unwrap(),
            Some(TransactionFailure::Instruction {
                index: 2,
                error: InstructionFailure::Custom(6023)
            })
        );
        assert_eq!(
            parse_failure(&json!({"InstructionError": [0, "InvalidAccountData"]})).unwrap(),
            Some(TransactionFailure::Instruction {
                index: 0,
                error: InstructionFailure::Runtime("InvalidAccountData".to_owned())
            })
        );
        assert_eq!(
            parse_failure(&json!("AccountInUse")).unwrap(),
            Some(TransactionFailure::Transaction("AccountInUse".to_owned()))
        );
        assert!(matches!(
            parse_failure(&json!({"InsufficientFundsForRent": {"account_index": 2}})).unwrap(),
            Some(TransactionFailure::Transaction(_))
        ));
        assert!(parse_failure(&json!({"InstructionError": [0]})).is_err());
        assert!(parse_failure(&json!({"InstructionError": [300, "X"]})).is_err());
    }

    #[test]
    fn a_non_base64_encoding_is_refused() {
        let doc = json!({
            "slot": 1, "version": 0,
            "transaction": ["abc", "base58"],
            "meta": {}
        });
        let sig = bs58::encode([1u8; 64]).into_string();
        assert!(matches!(
            from_get_transaction(&sig, &doc),
            Err(ChainTxError::Malformed(_))
        ));
    }
}
