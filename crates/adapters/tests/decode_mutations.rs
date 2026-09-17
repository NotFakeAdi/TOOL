//! Every adapter against deliberately broken copies of real swaps.
//!
//! For each protocol, recorded successful transactions that decode to swaps
//! are altered one way at a time — the swap's program replaced, its accounts
//! cut short, its data truncated, its discriminator changed, the transaction
//! marked failed — and the adapter must never report the original swap from
//! the broken copy. Where the breakage makes the transaction unreadable
//! (missing accounts, truncated data) it must say so with an error rather
//! than skip the swap silently.

mod support;

use tool_adapters::{DecodeError, Observed, ProtocolAdapter, keys};
use tool_chain_tx::{ChainTransaction, InstructionFailure, InvocationPosition, TransactionFailure};
use tool_types::Pubkey;

use support::load_protocol;

/// How many swap transactions per protocol are mutated.
const PER_PROTOCOL: usize = 12;

struct Case {
    protocol: &'static str,
    adapter: &'static dyn ProtocolAdapter,
    program: Pubkey,
    /// Length of the instruction selector (Anchor discriminator or tag).
    selector_len: usize,
}

const CASES: &[Case] = &[
    Case {
        protocol: "pump",
        adapter: &tool_adapters::pump::PumpAdapter,
        program: keys::PUMP_PROGRAM,
        selector_len: 8,
    },
    Case {
        protocol: "pumpswap",
        adapter: &tool_adapters::pumpswap::PumpSwapAdapter,
        program: keys::PUMP_AMM_PROGRAM,
        selector_len: 8,
    },
    Case {
        protocol: "raydium-cpmm",
        adapter: &tool_adapters::raydium_cpmm::RaydiumCpmmAdapter,
        program: keys::RAYDIUM_CPMM_PROGRAM,
        selector_len: 8,
    },
    Case {
        protocol: "raydium-amm-v4",
        adapter: &tool_adapters::raydium_amm_v4::RaydiumAmmV4Adapter,
        program: keys::RAYDIUM_AMM_V4_PROGRAM,
        selector_len: 1,
    },
];

fn swap_positions(result: &Result<Vec<Observed>, DecodeError>) -> Vec<InvocationPosition> {
    match result {
        Ok(observed) => observed
            .iter()
            .filter_map(|o| match o {
                Observed::Swap(s) => Some(s.position),
                _ => None,
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// The compiled instruction at `position`, for mutation.
fn instruction_at(
    tx: &mut ChainTransaction,
    position: InvocationPosition,
) -> &mut tool_chain_tx::wire::CompiledInstruction {
    match position.inner {
        None => &mut tx.wire.instructions[position.outer],
        Some(i) => {
            let groups = tx
                .meta
                .inner_instructions
                .as_mut()
                .expect("inner instructions");
            let group = groups
                .iter_mut()
                .find(|g| usize::from(g.index) == position.outer)
                .expect("inner group");
            &mut group.instructions[i].instruction
        }
    }
}

fn describe(result: &Result<Vec<Observed>, DecodeError>) -> String {
    match result {
        Ok(o) => format!("Ok({} observations)", o.len()),
        Err(e) => format!("Err({e})"),
    }
}

#[test]
fn broken_copies_of_real_swaps_never_decode_as_the_original() {
    let mut report = Vec::new();
    for case in CASES {
        let corpus = load_protocol(case.protocol);
        let mut checked = 0;
        let mut errors_seen = std::collections::BTreeMap::<String, usize>::new();
        for rec in corpus.iter().filter(|r| !r.tx.failed()) {
            if checked == PER_PROTOCOL {
                break;
            }
            let baseline = case.adapter.decode_transaction(&rec.tx);
            let positions = swap_positions(&baseline);
            let Some(&position) = positions.first() else {
                continue;
            };
            checked += 1;
            let sig = &rec.signature;

            // The program replaced everywhere it is named: nothing may be
            // attributed to a program that did not run.
            let mut tx = rec.tx.clone();
            let impostor = Pubkey::new([0xAB; 32]);
            for key in tx
                .account_keys
                .iter_mut()
                .chain(tx.wire.static_keys.iter_mut())
            {
                if *key == case.program {
                    *key = impostor;
                }
            }
            let result = case.adapter.decode_transaction(&tx);
            assert!(
                swap_positions(&result).is_empty(),
                "{} {sig}: swaps decoded after replacing the program: {}",
                case.protocol,
                describe(&result)
            );

            // Accounts cut short: unreadable, so an error.
            let mut tx = rec.tx.clone();
            instruction_at(&mut tx, position).accounts.truncate(3);
            let result = case.adapter.decode_transaction(&tx);
            match &result {
                Err(
                    DecodeError::MissingAccounts { .. } | DecodeError::UnsupportedLayout { .. },
                ) => {}
                other => panic!(
                    "{} {sig}: a swap with 3 accounts must be a missing-accounts error, got {}",
                    case.protocol,
                    describe(other)
                ),
            }
            *errors_seen
                .entry("missing accounts".to_owned())
                .or_default() += 1;

            // Data truncated just past the selector: unreadable, so an error.
            let mut tx = rec.tx.clone();
            instruction_at(&mut tx, position)
                .data
                .truncate(case.selector_len + 1);
            let result = case.adapter.decode_transaction(&tx);
            match &result {
                Err(
                    DecodeError::Truncated { .. }
                    | DecodeError::UnsupportedLayout { .. }
                    | DecodeError::Invalid { .. },
                ) => {}
                other => panic!(
                    "{} {sig}: truncated swap data must be a decode error, got {}",
                    case.protocol,
                    describe(other)
                ),
            }

            // An unknown selector that still produced the trade's event or
            // log: a trade the adapter cannot read, as a new instruction
            // version would be. It must fail closed, not vanish.
            let mut tx = rec.tx.clone();
            for byte in &mut instruction_at(&mut tx, position).data[..case.selector_len] {
                *byte = 0xEE;
            }
            let result = case.adapter.decode_transaction(&tx);
            match &result {
                Err(DecodeError::UnsupportedLayout { .. }) => {}
                other => panic!(
                    "{} {sig}: a trade from an unknown instruction must be an unsupported-layout error, got {}",
                    case.protocol,
                    describe(other)
                ),
            }
            *errors_seen
                .entry("unknown selector".to_owned())
                .or_default() += 1;

            // Marked failed: a failed transaction changed nothing.
            let mut tx = rec.tx.clone();
            tx.meta.failure = Some(TransactionFailure::Instruction {
                index: u8::try_from(position.outer).expect("outer index"),
                error: InstructionFailure::Custom(1),
            });
            let result = case.adapter.decode_transaction(&tx);
            assert!(
                matches!(&result, Ok(o) if o.is_empty()),
                "{} {sig}: a failed transaction produced observations: {}",
                case.protocol,
                describe(&result)
            );
        }
        assert!(
            checked >= PER_PROTOCOL,
            "{}: only {checked} swap transactions available to mutate",
            case.protocol
        );
        report.push(format!(
            "{}: {checked} swaps mutated 5 ways; errors asserted: {errors_seen:?}",
            case.protocol
        ));
    }
    println!("{}", report.join("\n"));
}
