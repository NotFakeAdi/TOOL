//! Formats against every recorded mainnet transaction.
//!
//! Each recorded transaction is decompiled into a [`MessageDraft`] (keys and
//! roles from its header, lookup tables from its loaded addresses, fee from
//! its compute-budget instructions or v1 configuration) and recompiled. The
//! recompiled transaction must resolve to the same instructions with the same
//! account roles, and the fee the format derives must equal the fee the chain
//! charged.

use std::fs;
use std::path::Path;

use serde_json::Value;
use tool_chain_tx::wire::MessageVersion;
use tool_chain_tx::{ChainTransaction, rpc};
use tool_txfmt::v0::{COMPUTE_BUDGET_PROGRAM, LegacyFormat, V0Format};
use tool_txfmt::{
    FeeEncoding, InstructionDraft, InstructionTag, LookupTable, MessageDraft, TransactionFormat,
    V1Format,
};
use tool_types::Pubkey;
use tool_types::tx::{AccountMeta, Instruction};

fn transactions() -> Vec<ChainTransaction> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mainnet");
    let mut out: Vec<(String, ChainTransaction)> = Vec::new();
    for protocol in fs::read_dir(&root).unwrap() {
        for corpus in fs::read_dir(protocol.unwrap().path()).unwrap() {
            let Ok(entries) = fs::read_dir(corpus.unwrap().path().join("tx")) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                let sig = path.file_stem().unwrap().to_string_lossy().into_owned();
                let doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                out.push((sig.clone(), rpc::from_get_transaction(&sig, &doc).unwrap()));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    out.into_iter().map(|(_, t)| t).collect()
}

/// Resolved instructions with account roles, as (program, [(key, signer, writable)], data).
type Resolved = Vec<(Pubkey, Vec<(Pubkey, bool, bool)>, Vec<u8>)>;

fn role(
    tx: &tool_chain_tx::wire::WireTransaction,
    keys: &[Pubkey],
    loaded_writable: usize,
    i: usize,
) -> (Pubkey, bool, bool) {
    let h = &tx.header;
    let statics = tx.static_keys.len();
    let required = usize::from(h.num_required_signatures);
    let signer = i < required;
    let writable = if i < required {
        i < required - usize::from(h.num_readonly_signed)
    } else if i < statics {
        i < statics - usize::from(h.num_readonly_unsigned)
    } else {
        i < statics + loaded_writable
    };
    (keys[i], signer, writable)
}

fn resolve(
    tx: &tool_chain_tx::wire::WireTransaction,
    keys: &[Pubkey],
    loaded_writable: usize,
) -> Resolved {
    tx.instructions
        .iter()
        .map(|ix| {
            (
                keys[usize::from(ix.program_id_index)],
                ix.accounts
                    .iter()
                    .map(|a| role(tx, keys, loaded_writable, usize::from(*a)))
                    .collect(),
                ix.data.clone(),
            )
        })
        .filter(|(p, _, _)| *p != COMPUTE_BUDGET_PROGRAM)
        .collect()
}

#[test]
fn recorded_transactions_recompile_to_the_same_instructions_and_fee() {
    let (mut compiled, mut fee_equal, mut fee_other) = ([0usize; 3], 0usize, 0usize);
    let mut skipped_budget = 0usize;
    for tx in transactions() {
        let w = &tx.wire;
        let keys = &tx.account_keys;
        let loaded_writable = tx.meta.loaded_writable.len();

        // Fee directive, and whether the transaction uses budget
        // instructions this model does not re-emit (heap frame, data size).
        let mut limit = None;
        let mut price = None;
        let mut other_budget = false;
        for ix in &w.instructions {
            if keys[usize::from(ix.program_id_index)] != COMPUTE_BUDGET_PROGRAM {
                continue;
            }
            match ix.data.first() {
                Some(2) if ix.data.len() == 5 => {
                    limit = Some(u32::from_le_bytes(ix.data[1..5].try_into().unwrap()))
                }
                Some(3) if ix.data.len() == 9 => {
                    price = Some(u64::from_le_bytes(ix.data[1..9].try_into().unwrap()))
                }
                _ => other_budget = true,
            }
        }
        let (format, encoding): (&dyn TransactionFormat, FeeEncoding) = match w.version {
            MessageVersion::V1 => {
                let c = w.v1_config.as_ref().unwrap();
                let fee = if c.mask & 0b11 == 0b11 {
                    u64::from_le_bytes(c.values[..8].try_into().unwrap())
                } else {
                    0
                };
                (
                    &V1Format,
                    FeeEncoding::MessageLevelFee {
                        priority_fee_lamports: fee,
                        compute_unit_limit: 200_000,
                    },
                )
            }
            v => {
                if other_budget || limit.is_none() {
                    // Without an explicit limit the runtime's default depends
                    // on the instruction mix; not re-derived here.
                    skipped_budget += 1;
                    continue;
                }
                let encoding = FeeEncoding::ComputeBudget {
                    cu_limit: limit.unwrap(),
                    cu_price_micro_lamports: price.unwrap_or(0),
                };
                (
                    if v == MessageVersion::V0 {
                        &V0Format
                    } else {
                        &LegacyFormat
                    },
                    encoding,
                )
            }
        };

        // Lookup tables: the loaded addresses at their recorded indexes,
        // unused slots filled with addresses that appear nowhere else.
        let mut tables = Vec::new();
        let (mut wi, mut ri) = (0usize, 0usize);
        for (n, lookup) in w.lookups.iter().enumerate() {
            let size = lookup
                .writable_indexes
                .iter()
                .chain(&lookup.readonly_indexes)
                .map(|i| usize::from(*i) + 1)
                .max()
                .unwrap_or(0);
            let mut addresses: Vec<Pubkey> = (0..size)
                .map(|j| {
                    let mut b = [0xEE; 32];
                    b[0] = u8::try_from(n).unwrap();
                    b[1] = u8::try_from(j).unwrap();
                    Pubkey::new(b)
                })
                .collect();
            for i in &lookup.writable_indexes {
                addresses[usize::from(*i)] = tx.meta.loaded_writable[wi];
                wi += 1;
            }
            for i in &lookup.readonly_indexes {
                addresses[usize::from(*i)] = tx.meta.loaded_readonly[ri];
                ri += 1;
            }
            tables.push(LookupTable {
                key: lookup.table,
                addresses,
            });
        }

        let mut draft = MessageDraft::new(keys[0], w.recent_blockhash);
        draft.lookup_tables = tables;
        for ix in &w.instructions {
            let program_id = keys[usize::from(ix.program_id_index)];
            if program_id == COMPUTE_BUDGET_PROGRAM {
                continue;
            }
            draft.instructions.push(InstructionDraft {
                instruction: Instruction {
                    program_id,
                    accounts: ix
                        .accounts
                        .iter()
                        .map(|a| {
                            let (pubkey, is_signer, is_writable) =
                                role(w, keys, loaded_writable, usize::from(*a));
                            AccountMeta {
                                pubkey,
                                is_signer,
                                is_writable,
                            }
                        })
                        .collect(),
                    data: ix.data.clone(),
                },
                lamports: None,
                tag: InstructionTag::Trade,
            });
        }
        if draft.instructions.is_empty() {
            continue;
        }
        format.apply_fee(&mut draft, encoding).unwrap();
        let out = format.compile(&draft).unwrap_or_else(|e| {
            panic!(
                "{:?}: {e}; version {:?}, static {}, lookups {:?}, loaded w{} r{}, instructions {}",
                tx.signature,
                w.version,
                w.static_keys.len(),
                w.lookups
                    .iter()
                    .map(|l| (l.writable_indexes.len(), l.readonly_indexes.len()))
                    .collect::<Vec<_>>(),
                tx.meta.loaded_writable.len(),
                tx.meta.loaded_readonly.len(),
                w.instructions.len()
            )
        });
        let mut resolved_keys = out.wire.static_keys.clone();
        for l in &out.wire.lookups {
            let t = draft
                .lookup_tables
                .iter()
                .find(|t| t.key == l.table)
                .unwrap();
            resolved_keys.extend(
                l.writable_indexes
                    .iter()
                    .map(|i| t.addresses[usize::from(*i)]),
            );
        }
        let ours_loaded_writable = resolved_keys.len() - out.wire.static_keys.len();
        for l in &out.wire.lookups {
            let t = draft
                .lookup_tables
                .iter()
                .find(|t| t.key == l.table)
                .unwrap();
            resolved_keys.extend(
                l.readonly_indexes
                    .iter()
                    .map(|i| t.addresses[usize::from(*i)]),
            );
        }
        assert_eq!(
            resolve(&out.wire, &resolved_keys, ours_loaded_writable),
            resolve(w, keys, loaded_writable),
            "{:?}: recompiled instructions differ",
            tx.signature
        );
        assert_eq!(
            out.signers.len(),
            usize::from(w.header.num_required_signatures)
        );
        assert_eq!(
            tool_chain_tx::wire::decode(&out.with_signatures(&w.signatures).unwrap())
                .unwrap()
                .signatures,
            w.signatures
        );
        compiled[w.version as usize] += 1;

        let derived = format.fee_of(&draft).unwrap().get();
        if derived == tx.meta.fee {
            fee_equal += 1;
        } else {
            fee_other += 1;
            println!(
                "fee mismatch {:?}: derived {derived}, chain {}, sigs {}, programs {:?}",
                tx.signature,
                tx.meta.fee,
                w.header.num_required_signatures,
                w.instructions
                    .iter()
                    .map(|i| tool_chain_tx::pubkey_to_base58(
                        &keys[usize::from(i.program_id_index)]
                    ))
                    .collect::<Vec<_>>()
            );
        }
    }
    println!(
        "recompiled (legacy, v0, v1) = {compiled:?}; fee equal {fee_equal}, differs {fee_other}; skipped (no explicit budget) {skipped_budget}"
    );
    assert!(compiled.iter().all(|&n| n > 50), "{compiled:?}");
    assert_eq!(fee_other, 0, "the format's fee must equal the chain's fee");
}
