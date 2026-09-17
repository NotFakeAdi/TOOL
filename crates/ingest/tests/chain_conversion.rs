//! Yellowstone protobuf → `ChainTransaction` equivalence.
//!
//! Every recorded mainnet transaction is rendered into the geyser protobuf
//! shape and converted back; the result must equal what the RPC path
//! produced from the same fixture. Error bytes are produced by the upstream
//! `solana-transaction-error` types through bincode, so the variant tables
//! are checked against the real serialization, not against themselves.
//!
//! What this does not prove: that a live geyser plugin populates every field
//! the way this rendering does (e.g. `inner_instructions_none`). That needs a
//! real endpoint and is recorded as a limitation.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use solana_transaction_error::TransactionError;
use tool_chain_tx::wire::MessageVersion;
use tool_chain_tx::{ChainTransaction, rpc};
use tool_ingest::chain::{
    INSTRUCTION_ERRORS, TRANSACTION_ERRORS, chain_transaction, decode_transaction_error,
};
use tool_ingest::{IngestEvent, Recorder, Recording, TransactionView};
use tool_types::{Certainty, Slot};
use yellowstone_grpc_proto::prelude::{
    CompiledInstruction, InnerInstruction, InnerInstructions, Message, MessageAddressTableLookup,
    MessageHeader, SubscribeUpdateTransactionInfo, TokenBalance, Transaction, TransactionConfig,
    TransactionError as ProtoError, TransactionStatusMeta, UiTokenAmount,
};

fn fixtures() -> Vec<(String, Value)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mainnet");
    let mut out = Vec::new();
    for protocol in fs::read_dir(&root).unwrap() {
        for corpus in fs::read_dir(protocol.unwrap().path()).unwrap() {
            let Ok(entries) = fs::read_dir(corpus.unwrap().path().join("tx")) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                let sig = path.file_stem().unwrap().to_string_lossy().into_owned();
                out.push((
                    sig,
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap(),
                ));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

fn keys(list: &[tool_types::Pubkey]) -> Vec<Vec<u8>> {
    list.iter().map(|k| k.as_bytes().to_vec()).collect()
}

fn balances(list: &[tool_chain_tx::TokenBalance]) -> Vec<TokenBalance> {
    list.iter()
        .map(|b| TokenBalance {
            account_index: u32::from(b.account_index),
            mint: tool_chain_tx::pubkey_to_base58(&b.mint),
            ui_token_amount: Some(UiTokenAmount {
                ui_amount: 0.0,
                decimals: u32::from(b.decimals),
                amount: b.amount.to_string(),
                ui_amount_string: String::new(),
            }),
            owner: b
                .owner
                .map(|k| tool_chain_tx::pubkey_to_base58(&k))
                .unwrap_or_default(),
            program_id: b
                .program_id
                .map(|k| tool_chain_tx::pubkey_to_base58(&k))
                .unwrap_or_default(),
        })
        .collect()
}

/// The geyser rendering of a transaction; error bytes from upstream bincode.
fn to_proto(tx: &ChainTransaction, rpc_err: &Value) -> SubscribeUpdateTransactionInfo {
    let w = &tx.wire;
    let config = w.v1_config.as_ref().map(|c| {
        let mut at = 0;
        let mut take = |n: usize| {
            let v = &c.values[at..at + n];
            at += n;
            v.to_vec()
        };
        let u32_of = |v: Vec<u8>| u32::from_le_bytes(v.try_into().unwrap());
        TransactionConfig {
            priority_fee: (c.mask & 0b11 == 0b11)
                .then(|| u64::from_le_bytes(take(8).try_into().unwrap())),
            compute_unit_limit: (c.mask & 0b100 != 0).then(|| u32_of(take(4))),
            loaded_accounts_data_size_limit: (c.mask & 0b1000 != 0).then(|| u32_of(take(4))),
            heap_size: (c.mask & 0b1_0000 != 0).then(|| u32_of(take(4))),
        }
    });
    let err = (!rpc_err.is_null()).then(|| {
        let upstream: TransactionError =
            serde_json::from_value(rpc_err.clone()).expect("upstream error type");
        ProtoError {
            err: bincode::serialize(&upstream).unwrap(),
        }
    });
    let m = &tx.meta;
    SubscribeUpdateTransactionInfo {
        signature: tx.signature.as_bytes().to_vec(),
        is_vote: false,
        transaction: Some(Transaction {
            signatures: w.signatures.iter().map(|s| s.as_bytes().to_vec()).collect(),
            message: Some(Message {
                header: Some(MessageHeader {
                    num_required_signatures: u32::from(w.header.num_required_signatures),
                    num_readonly_signed_accounts: u32::from(w.header.num_readonly_signed),
                    num_readonly_unsigned_accounts: u32::from(w.header.num_readonly_unsigned),
                }),
                account_keys: keys(&w.static_keys),
                recent_blockhash: w.recent_blockhash.to_vec(),
                instructions: w
                    .instructions
                    .iter()
                    .map(|ix| CompiledInstruction {
                        program_id_index: u32::from(ix.program_id_index),
                        accounts: ix.accounts.clone(),
                        data: ix.data.clone(),
                    })
                    .collect(),
                versioned: w.version != MessageVersion::Legacy,
                address_table_lookups: w
                    .lookups
                    .iter()
                    .map(|l| MessageAddressTableLookup {
                        account_key: l.table.as_bytes().to_vec(),
                        writable_indexes: l.writable_indexes.clone(),
                        readonly_indexes: l.readonly_indexes.clone(),
                    })
                    .collect(),
                config,
            }),
        }),
        meta: Some(TransactionStatusMeta {
            err,
            fee: m.fee,
            pre_balances: m.pre_balances.clone(),
            post_balances: m.post_balances.clone(),
            inner_instructions: m
                .inner_instructions
                .iter()
                .flatten()
                .map(|g| InnerInstructions {
                    index: u32::from(g.index),
                    instructions: g
                        .instructions
                        .iter()
                        .map(|ix| InnerInstruction {
                            program_id_index: u32::from(ix.instruction.program_id_index),
                            accounts: ix.instruction.accounts.clone(),
                            data: ix.instruction.data.clone(),
                            stack_height: ix.stack_height,
                        })
                        .collect(),
                })
                .collect(),
            inner_instructions_none: m.inner_instructions.is_none(),
            log_messages: m.log_messages.clone().unwrap_or_default(),
            log_messages_none: m.log_messages.is_none(),
            pre_token_balances: balances(&m.pre_token_balances),
            post_token_balances: balances(&m.post_token_balances),
            loaded_writable_addresses: keys(&m.loaded_writable),
            loaded_readonly_addresses: keys(&m.loaded_readonly),
            compute_units_consumed: m.compute_units_consumed,
            ..TransactionStatusMeta::default()
        }),
        index: 0,
    }
}

#[test]
fn every_recorded_transaction_converts_identically_from_geyser_protobuf() {
    let all = fixtures();
    let mut failed = 0;
    for (sig, doc) in &all {
        let mut want = rpc::from_get_transaction(sig, doc).unwrap();
        want.block_time = None; // geyser transaction updates carry no block time
        let info = to_proto(&want, &doc["meta"]["err"]);
        let got = chain_transaction(want.slot.0, &info).unwrap_or_else(|e| panic!("{sig}: {e}"));
        assert_eq!(
            got, want,
            "{sig}: geyser conversion differs from RPC conversion"
        );
        failed += usize::from(want.meta.failure.is_some());
    }
    println!(
        "converted {} transactions, {failed} failed on chain",
        all.len()
    );
    assert!(all.len() > 1_500 && failed > 500);
}

fn upstream_failure(bytes: &[u8]) -> Option<tool_chain_tx::TransactionFailure> {
    let upstream: TransactionError = bincode::deserialize(bytes).ok()?;
    rpc::parse_failure(&serde_json::to_value(upstream).unwrap()).unwrap()
}

#[test]
fn every_error_variant_decodes_as_the_upstream_type_renders_it() {
    let tag = |t: u32| t.to_le_bytes().to_vec();
    for (t, _) in (0u32..).zip(TRANSACTION_ERRORS) {
        let mut bytes = tag(t);
        if [30, 31, 35].contains(&t) {
            bytes.push(7);
        }
        if t == 8 {
            for (i, _) in (0u32..).zip(INSTRUCTION_ERRORS) {
                let mut b = bytes.clone();
                b.push(3);
                b.extend(tag(i));
                if i == 25 {
                    b.extend(6023u32.to_le_bytes());
                }
                assert_eq!(
                    decode_transaction_error(&b).ok(),
                    upstream_failure(&b),
                    "instruction error {i}"
                );
            }
            continue;
        }
        let ours = decode_transaction_error(&bytes).unwrap();
        assert_eq!(
            Some(ours),
            upstream_failure(&bytes),
            "transaction error {t}"
        );
    }
    // One past the end of each table is not a known variant, upstream or here.
    assert!(upstream_failure(&tag(39)).is_none());
    assert!(decode_transaction_error(&tag(39)).is_err());
    let mut past = tag(8);
    past.push(0);
    past.extend(tag(54));
    assert!(upstream_failure(&past).is_none() && decode_transaction_error(&past).is_err());
    // Truncation and trailing bytes are errors.
    assert!(decode_transaction_error(&[0, 0]).is_err());
    assert!(decode_transaction_error(&[0, 0, 0, 0, 1]).is_err());
}

#[test]
fn a_recording_carries_full_transactions_through_replay() {
    let (sig, doc) = fixtures()
        .into_iter()
        .find(|(_, d)| !d["meta"]["err"].is_null())
        .unwrap();
    let tx = rpc::from_get_transaction(&sig, &doc).unwrap();
    let event = IngestEvent::Transaction(TransactionView {
        signature: tx.signature,
        slot: Slot(tx.slot.0),
        index: 4,
        is_vote: false,
        failed: true,
        account_keys: tx.account_keys.clone(),
        instruction_count: tx.wire.instructions.len(),
        certainty: Certainty::Confirmed,
        transaction: Some(Arc::new(tx)),
    });
    let dir = std::env::temp_dir().join(format!("tool-ingest-full-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("full.jsonl");
    let mut recorder = Recorder::create(&path).unwrap();
    recorder.push(&event).unwrap();
    recorder.finish().unwrap();
    let loaded = Recording::load(&path).unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert_eq!(loaded.events, vec![event]);
}
