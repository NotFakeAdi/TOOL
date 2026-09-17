//! Raydium AMM v4 against recorded mainnet transactions and accounts.
//!
//! The `ray_log` line carries the reserves the program priced against, and
//! the pool's recorded `AmmInfo` account supplies the fee rate. Each swap is
//! quoted and must equal the chain to the base unit, against the log and
//! against the vault balance changes.

mod support;

use std::collections::BTreeMap;

use tool_adapters::raydium_amm_v4::layout::{self, SwapInstruction};
use tool_adapters::raydium_amm_v4::pool::PoolSnapshot;
use tool_adapters::raydium_amm_v4::{self, DecodedSwap};
use tool_adapters::token_safety::{SafetyVerdict, Tristate};
use tool_adapters::{DecodeError, Observed, ProtocolAdapter, keys};
use tool_chain_tx::pubkey_to_base58;
use tool_types::{Pubkey, Slot};

use support::{Recorded, RecordedAccount, load_accounts, load_protocol, token_delta};

fn allow_all() -> SafetyVerdict {
    SafetyVerdict {
        sellable: Tristate::Yes,
        blocks: Vec::new(),
        unknown: Vec::new(),
        risks: Vec::new(),
    }
}

#[derive(Default, Debug)]
struct Tally {
    transactions: usize,
    succeeded: usize,
    failed: usize,
    swaps: usize,
    exact_log: usize,
    exact_chain_deltas: usize,
    chain_delta_not_isolated: usize,
    by_instruction: BTreeMap<String, usize>,
    logs_truncated: usize,
    amm_account_not_recorded: usize,
    mismatches: Vec<String>,
    failures_amm: BTreeMap<String, usize>,
    failures_elsewhere: usize,
}

fn instruction_name(ix: &SwapInstruction) -> String {
    let (base, v2) = match ix {
        SwapInstruction::BaseIn { v2, .. } => ("swap_base_in", *v2),
        SwapInstruction::BaseOut { v2, .. } => ("swap_base_out", *v2),
    };
    format!("{base}{}", if v2 { "_v2" } else { "" })
}

/// The snapshot the program priced against: the pool's recorded account for
/// its fee rate and vault addresses, with the reserves the `ray_log`
/// reports and `need_take_pnl` zeroed (the log's figures are already net of
/// it).
fn snapshot_before(
    swap: &DecodedSwap,
    accounts: &BTreeMap<Pubkey, RecordedAccount>,
    slot: Slot,
    tally: &mut Tally,
) -> Option<PoolSnapshot> {
    let account = accounts.get(&swap.accounts.amm);
    let Some(account) = account else {
        tally.amm_account_not_recorded += 1;
        return None;
    };
    let mut state = layout::decode_amm_info(&account.data).expect("recorded AmmInfo decodes");
    state.need_take_pnl_coin = 0;
    state.need_take_pnl_pc = 0;
    Some(PoolSnapshot {
        amm: swap.accounts.amm,
        state,
        coin_vault_amount: swap.log.pool_coin,
        pc_vault_amount: swap.log.pool_pc,
        coin_safety: allow_all(),
        pc_safety: allow_all(),
        slot,
    })
}

fn check_swap(
    rec: &Recorded,
    swap: &DecodedSwap,
    accounts: &BTreeMap<Pubkey, RecordedAccount>,
    isolated: bool,
    tally: &mut Tally,
) {
    let name = instruction_name(&swap.instruction);
    *tally.by_instruction.entry(name.clone()).or_default() += 1;
    let Some(snapshot) = snapshot_before(swap, accounts, rec.tx.slot, tally) else {
        return;
    };
    let fill = match swap.instruction {
        SwapInstruction::BaseIn { amount_in, .. } => {
            snapshot.swap_base_in(swap.log.direction, amount_in)
        }
        SwapInstruction::BaseOut { amount_out, .. } => {
            snapshot.swap_base_out(swap.log.direction, amount_out)
        }
    };
    let fill = match fill {
        Ok(fill) => fill,
        Err(err) => {
            tally
                .mismatches
                .push(format!("{} {name}: quote refused: {err}", rec.signature));
            return;
        }
    };
    let got = (fill.amount_in, fill.amount_out);
    let want = (swap.log.amount_in(), swap.log.amount_out());
    if got != want {
        tally.mismatches.push(format!(
            "{} {name} {:?}: quote (in, out) = {got:?}, ray_log = {want:?}; reserves coin={} pc={} fee={}/{}",
            rec.signature,
            swap.instruction,
            swap.log.pool_coin,
            swap.log.pool_pc,
            snapshot.state.swap_fee_numerator,
            snapshot.state.swap_fee_denominator,
        ));
        return;
    }
    tally.exact_log += 1;

    let guard_ok = match swap.instruction {
        SwapInstruction::BaseIn {
            minimum_amount_out, ..
        } => fill.amount_out >= minimum_amount_out,
        SwapInstruction::BaseOut { max_amount_in, .. } => fill.amount_in <= max_amount_in,
    };
    if !guard_ok {
        tally.mismatches.push(format!(
            "{} {name}: executed swap violates its own guard",
            rec.signature
        ));
    }

    if !isolated {
        tally.chain_delta_not_isolated += 1;
        return;
    }
    let (in_vault, out_vault) = swap.vaults();
    let mut failures = Vec::new();
    let input_delta = token_delta(&rec.tx, &in_vault);
    let output_delta = token_delta(&rec.tx, &out_vault);
    if input_delta != Some(i128::from(fill.amount_in)) {
        failures.push(format!(
            "input vault: chain {input_delta:?}, quote {}",
            fill.amount_in
        ));
    }
    if output_delta != Some(-i128::from(fill.amount_out)) {
        failures.push(format!(
            "output vault: chain {output_delta:?}, quote -{}",
            fill.amount_out
        ));
    }
    if failures.is_empty() {
        tally.exact_chain_deltas += 1;
    } else {
        tally.mismatches.push(format!(
            "{} {name}: balance changes disagree: {}",
            rec.signature,
            failures.join("; ")
        ));
    }
}

#[test]
fn every_recorded_amm_v4_account_decodes() {
    let accounts = load_accounts("raydium-amm-v4");
    let mut pools = 0;
    for account in accounts.values() {
        assert_eq!(
            account.owner,
            keys::RAYDIUM_AMM_V4_PROGRAM,
            "{} is not an AMM v4 account",
            pubkey_to_base58(&account.pubkey)
        );
        let amm = layout::decode_amm_info(&account.data)
            .unwrap_or_else(|e| panic!("{}: {e}", pubkey_to_base58(&account.pubkey)));
        // Every live pool must have a usable fee and an authority nonce.
        assert!(amm.swap_fee_denominator > 0, "zero fee denominator");
        assert!(amm.swap_fee_numerator < amm.swap_fee_denominator);
        assert!(raydium_amm_v4::build::authority(amm.nonce).is_ok());
        pools += 1;
    }
    println!("amm v4 accounts: {pools} pools");
    assert!(pools >= 50, "only {pools} pool accounts recorded");
}

#[test]
fn every_recorded_amm_v4_swap_reconstructs_to_the_base_unit() {
    let corpus = load_protocol("raydium-amm-v4");
    let accounts = load_accounts("raydium-amm-v4");
    let adapter = raydium_amm_v4::RaydiumAmmV4Adapter;
    let mut tally = Tally::default();

    for rec in &corpus {
        tally.transactions += 1;
        if rec.tx.failed() {
            tally.failed += 1;
            match adapter.classify_failure(&rec.tx) {
                Some(f) => {
                    *tally
                        .failures_amm
                        .entry(format!(
                            "{} {:?} -> {:?}",
                            pubkey_to_base58(&f.program),
                            f.name,
                            f.class
                        ))
                        .or_default() += 1;
                    if f.program == keys::RAYDIUM_AMM_V4_PROGRAM {
                        assert!(
                            f.name.is_some(),
                            "{}: AMM v4's own error {:?} is not in the adapter's table",
                            rec.signature,
                            f.error
                        );
                    }
                }
                None => tally.failures_elsewhere += 1,
            }
            continue;
        }
        tally.succeeded += 1;
        let swaps = match raydium_amm_v4::decode_swaps(&rec.tx) {
            Ok(swaps) => swaps,
            Err(DecodeError::Unavailable { .. }) => {
                tally.logs_truncated += 1;
                continue;
            }
            Err(err) => panic!("{}: {err}", rec.signature),
        };
        let mut per_pool: BTreeMap<Pubkey, usize> = BTreeMap::new();
        for swap in &swaps {
            *per_pool.entry(swap.accounts.amm).or_default() += 1;
        }
        for swap in &swaps {
            tally.swaps += 1;
            check_swap(
                rec,
                swap,
                &accounts,
                per_pool[&swap.accounts.amm] == 1,
                &mut tally,
            );
        }
        let observed = adapter.decode_transaction(&rec.tx).unwrap();
        let count = observed
            .iter()
            .filter(|o| matches!(o, Observed::Swap(_)))
            .count();
        assert_eq!(
            count,
            swaps.len(),
            "{}: normalized swaps differ",
            rec.signature
        );
    }

    println!("raydium-amm-v4 corpus: {tally:#?}");
    assert!(
        tally.mismatches.is_empty(),
        "{} mismatches:\n{}",
        tally.mismatches.len(),
        tally.mismatches.join("\n")
    );
    assert!(
        tally.exact_log >= 50,
        "only {} exact swaps; acceptance needs at least 50",
        tally.exact_log
    );
}

/// How mainnet traders lock the AMM account: the evidence behind keeping it
/// writable in the adapter's lock set.
#[test]
fn amm_account_lock_usage_on_mainnet() {
    let mut counts: BTreeMap<(bool, bool, bool), usize> = BTreeMap::new();
    for rec in load_protocol("raydium-amm-v4") {
        let tx = &rec.tx;
        let Ok(swaps) = raydium_amm_v4::decode_swaps(tx) else {
            continue;
        };
        for s in swaps {
            let Some(index) = tx.account_keys.iter().position(|k| *k == s.accounts.amm) else {
                continue;
            };
            let v2 = matches!(
                s.instruction,
                SwapInstruction::BaseIn { v2: true, .. }
                    | SwapInstruction::BaseOut { v2: true, .. }
            );
            *counts
                .entry((v2, tx.is_requested_writable(index), tx.failed()))
                .or_default() += 1;
        }
    }
    println!("(v2, amm writable, failed) -> count: {counts:?}");
    let total: usize = counts.values().sum();
    assert!(total > 100, "{counts:?}");
    assert!(
        counts.keys().all(|(_, writable, _)| *writable),
        "a recorded swap locked the AMM read-only; revisit the adapter's lock set: {counts:?}"
    );
}
