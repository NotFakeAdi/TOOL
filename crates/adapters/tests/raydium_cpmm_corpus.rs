//! Raydium CPMM against recorded mainnet transactions and accounts.
//!
//! The program's `SwapEvent` reports the reserves it priced against (vaults
//! minus accrued fees) but not the fee *rates*, so the rates come from the
//! pool's recorded `AmmConfig` account and the mint accounts supply decimals
//! and any Token-2022 transfer fee. Each swap is then quoted and must equal
//! the chain to the base unit, against the event and against the vault
//! balance changes.
//!
//! Every recorded pool, config and mint is also decoded, which is the
//! account-layout evidence for this adapter.

mod support;

use std::collections::BTreeMap;

use tool_adapters::raydium_cpmm::layout::{self, SwapInstruction};
use tool_adapters::raydium_cpmm::pool::PoolSnapshot;
use tool_adapters::raydium_cpmm::{self, DecodedSwap};
use tool_adapters::token_safety::{self, MintInfo, SafetyVerdict};
use tool_adapters::{DecodeError, Observed, ProtocolAdapter, QuoteError, keys};
use tool_chain_tx::pubkey_to_base58;
use tool_types::{Pubkey, Slot};

use support::{Recorded, RecordedAccount, load_accounts, load_protocol, token_delta};

/// A verdict that blocks nothing, for verifying arithmetic on pools whose
/// token the safety policy refuses.
fn allow_all() -> SafetyVerdict {
    SafetyVerdict {
        sellable: token_safety::Tristate::Yes,
        blocks: Vec::new(),
        unknown: Vec::new(),
        risks: Vec::new(),
    }
}

/// Mainnet slots per epoch, for reading the transfer-fee schedule in force.
const SLOTS_PER_EPOCH: u64 = 432_000;

struct Accounts(BTreeMap<Pubkey, RecordedAccount>);

impl Accounts {
    fn mint(&self, key: &Pubkey) -> Option<(MintInfo, SafetyVerdict)> {
        let account = self.0.get(key)?;
        let info = token_safety::decode_mint(&account.owner, &account.data).ok()?;
        let verdict = token_safety::assess(&info);
        Some((info, verdict))
    }
}

#[derive(Default, Debug)]
struct Tally {
    transactions: usize,
    succeeded: usize,
    failed: usize,
    swaps: usize,
    exact_event: usize,
    exact_chain_deltas: usize,
    chain_delta_not_isolated: usize,
    by_instruction: BTreeMap<&'static str, usize>,
    /// Pools whose token the safety module blocks (pausable, confidential
    /// transfer, a transfer hook). The adapter refuses to quote them; the
    /// arithmetic is still verified with the gate lifted.
    blocked_by_token_safety: usize,
    logs_truncated: usize,
    pool_account_not_recorded: usize,
    token_2022_mints: usize,
    mismatches: Vec<String>,
    failures_cpmm: BTreeMap<String, usize>,
    failures_elsewhere: usize,
}

fn instruction_name(ix: &SwapInstruction) -> &'static str {
    match ix {
        SwapInstruction::BaseInput { .. } => "swap_base_input",
        SwapInstruction::BaseOutput { .. } => "swap_base_output",
    }
}

/// Build the snapshot the program priced against: the pool's recorded
/// account for its configuration, with the reserves the event reports and
/// the accrued fees zeroed (the event's figures are already net of them).
fn snapshot_before(
    swap: &DecodedSwap,
    accounts: &Accounts,
    slot: Slot,
    tally: &mut Tally,
) -> Option<PoolSnapshot> {
    let pool_account = accounts.0.get(&swap.accounts.pool);
    let Some(pool_account) = pool_account else {
        tally.pool_account_not_recorded += 1;
        return None;
    };
    let mut state = layout::decode_pool_state(&pool_account.data).expect("recorded pool decodes");
    state.protocol_fees_token_0 = 0;
    state.protocol_fees_token_1 = 0;
    state.fund_fees_token_0 = 0;
    state.fund_fees_token_1 = 0;
    state.creator_fees_token_0 = 0;
    state.creator_fees_token_1 = 0;
    let config_account = accounts.0.get(&state.amm_config)?;
    let config = layout::decode_amm_config(&config_account.data).expect("recorded config decodes");
    let (mint_0, safety_0) = accounts.mint(&state.token_0_mint)?;
    let (mint_1, safety_1) = accounts.mint(&state.token_1_mint)?;
    for mint in [&mint_0, &mint_1] {
        if mint.program == token_safety::TokenProgramKind::Token2022 {
            tally.token_2022_mints += 1;
        }
    }
    let e = &swap.event;
    let (vault_0, vault_1) = if e.input_mint == state.token_0_mint {
        (e.input_vault_before, e.output_vault_before)
    } else {
        (e.output_vault_before, e.input_vault_before)
    };
    Some(PoolSnapshot {
        pool: swap.accounts.pool,
        state,
        config,
        vault_0,
        vault_1,
        mint_0,
        mint_1,
        safety_0,
        safety_1,
        epoch: slot.0 / SLOTS_PER_EPOCH,
        slot,
    })
}

fn check_swap(
    rec: &Recorded,
    swap: &DecodedSwap,
    accounts: &Accounts,
    isolated: bool,
    tally: &mut Tally,
) {
    let name = instruction_name(&swap.instruction);
    *tally.by_instruction.entry(name).or_default() += 1;
    let Some(snapshot) = snapshot_before(swap, accounts, rec.tx.slot, tally) else {
        return;
    };
    let e = &swap.event;
    let direction = match snapshot.direction_of(&e.input_mint) {
        Ok(direction) => direction,
        Err(err) => {
            tally
                .mismatches
                .push(format!("{} {name}: {err}", rec.signature));
            return;
        }
    };
    let quote_with = |snapshot: &PoolSnapshot| match swap.instruction {
        SwapInstruction::BaseInput { amount_in, .. } => {
            snapshot.swap_base_input(direction, amount_in)
        }
        SwapInstruction::BaseOutput { amount_out, .. } => {
            snapshot.swap_base_output(direction, amount_out)
        }
    };
    let fill = match quote_with(&snapshot) {
        Ok(fill) => fill,
        Err(QuoteError::TokenBlocked(verdict)) => {
            // Policy, not an arithmetic failure: the mint is pausable, has a
            // transfer hook, or carries an extension whose effect is not
            // understood. Check the block is real, then verify the maths with
            // the gate lifted so the pricing is still covered.
            assert!(
                !verdict.blocks.is_empty() || !verdict.unknown.is_empty(),
                "{}: a blocked verdict must name a reason",
                rec.signature
            );
            tally.blocked_by_token_safety += 1;
            let mut permissive = snapshot.clone();
            permissive.safety_0 = allow_all();
            permissive.safety_1 = allow_all();
            match quote_with(&permissive) {
                Ok(fill) => fill,
                Err(err) => {
                    tally.mismatches.push(format!(
                        "{} {name}: quote refused with the safety gate lifted: {err}",
                        rec.signature
                    ));
                    return;
                }
            }
        }
        Err(err) => {
            tally
                .mismatches
                .push(format!("{} {name}: quote refused: {err}", rec.signature));
            return;
        }
    };

    let got = (
        fill.input_amount,
        fill.output_amount,
        fill.trade_fee,
        fill.creator_fee,
        fill.creator_fee_on_input,
        fill.input_transfer_fee,
        fill.output_transfer_fee,
    );
    let want = (
        e.input_amount,
        e.output_amount,
        e.trade_fee,
        e.creator_fee,
        e.creator_fee_on_input,
        e.input_transfer_fee,
        e.output_transfer_fee,
    );
    if got != want {
        tally.mismatches.push(format!(
            "{} {name} {:?}: quote (in, out, trade_fee, creator_fee, on_input, in_transfer, out_transfer) = {got:?}, event = {want:?}; reserves in={} out={} rates=(trade {}, creator {}, protocol {}, fund {})",
            rec.signature,
            swap.instruction,
            e.input_vault_before,
            e.output_vault_before,
            snapshot.config.trade_fee_rate,
            snapshot.creator_fee_rate(),
            snapshot.config.protocol_fee_rate,
            snapshot.config.fund_fee_rate,
        ));
        return;
    }
    tally.exact_event += 1;

    let guard_ok = match swap.instruction {
        SwapInstruction::BaseInput {
            minimum_amount_out, ..
        } => fill.received() >= minimum_amount_out,
        SwapInstruction::BaseOutput { max_amount_in, .. } => fill.total_input() <= max_amount_in,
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
    // The vaults move by what the curve saw, not by what the trader sent or
    // received: transfer fees are withheld by the token program.
    let mut failures = Vec::new();
    let input_vault = token_delta(&rec.tx, &swap.accounts.input_vault);
    let output_vault = token_delta(&rec.tx, &swap.accounts.output_vault);
    if input_vault != Some(i128::from(fill.input_amount)) {
        failures.push(format!(
            "input vault: chain {input_vault:?}, quote {}",
            fill.input_amount
        ));
    }
    if output_vault != Some(-i128::from(fill.output_amount)) {
        failures.push(format!(
            "output vault: chain {output_vault:?}, quote -{}",
            fill.output_amount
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
fn every_recorded_cpmm_account_decodes() {
    let accounts = load_accounts("raydium-cpmm");
    let mut pools = 0;
    let mut configs = 0;
    let mut mints = 0;
    for account in accounts.values() {
        if account.owner == keys::RAYDIUM_CPMM_PROGRAM {
            if layout::decode_pool_state(&account.data).is_ok() {
                pools += 1;
            } else {
                configs += layout::decode_amm_config(&account.data)
                    .map(|_| 1)
                    .unwrap_or_else(|e| panic!("{}: {e}", pubkey_to_base58(&account.pubkey)));
            }
        } else {
            token_safety::decode_mint(&account.owner, &account.data).unwrap_or_else(|e| {
                panic!("{} is not a mint: {e}", pubkey_to_base58(&account.pubkey))
            });
            mints += 1;
        }
    }
    println!("cpmm accounts: {pools} pools, {configs} configs, {mints} mints");
    assert!(pools >= 50, "only {pools} pool accounts recorded");
    assert!(configs > 0 && mints > 0);
}

#[test]
fn every_recorded_cpmm_swap_reconstructs_to_the_base_unit() {
    let corpus = load_protocol("raydium-cpmm");
    let accounts = Accounts(load_accounts("raydium-cpmm"));
    let adapter = raydium_cpmm::RaydiumCpmmAdapter;
    let mut tally = Tally::default();

    for rec in &corpus {
        tally.transactions += 1;
        if rec.tx.failed() {
            tally.failed += 1;
            match adapter.classify_failure(&rec.tx) {
                Some(f) => {
                    *tally
                        .failures_cpmm
                        .entry(format!(
                            "{} {:?} -> {:?}",
                            pubkey_to_base58(&f.program),
                            f.name,
                            f.class
                        ))
                        .or_default() += 1;
                    if f.program == keys::RAYDIUM_CPMM_PROGRAM {
                        assert!(
                            f.name.is_some(),
                            "{}: CPMM's own error {:?} is not in the adapter's table",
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
        let swaps = match raydium_cpmm::decode_swaps(&rec.tx) {
            Ok(swaps) => swaps,
            Err(DecodeError::Unavailable { .. }) => {
                // The runtime truncated the logs the event was written to.
                tally.logs_truncated += 1;
                continue;
            }
            Err(err) => panic!("{}: {err}", rec.signature),
        };
        let mut per_pool: BTreeMap<Pubkey, usize> = BTreeMap::new();
        for swap in &swaps {
            *per_pool.entry(swap.accounts.pool).or_default() += 1;
        }
        for swap in &swaps {
            tally.swaps += 1;
            check_swap(
                rec,
                swap,
                &accounts,
                per_pool[&swap.accounts.pool] == 1,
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

    println!("raydium-cpmm corpus: {tally:#?}");
    assert!(
        tally.mismatches.is_empty(),
        "{} mismatches:\n{}",
        tally.mismatches.len(),
        tally.mismatches.join("\n")
    );
    assert!(
        tally.exact_event >= 50,
        "only {} exact swaps; acceptance needs at least 50",
        tally.exact_event
    );
}
