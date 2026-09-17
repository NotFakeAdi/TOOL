//! Raydium CPMM: adapter-built swaps executed against the dumped program.
//!
//! Covers three acceptance criteria for this adapter:
//!
//! - **execution**: the instructions `build_swap` produces execute against
//!   the real program on recorded accounts and fill exactly the quoted
//!   amount;
//! - **guard**: a quote that has gone stale fails on chain with the
//!   program's slippage error instead of filling at a worse price;
//! - **lock set**: every account the executed transaction wrote was declared
//!   writable by the adapter.

mod harness;

use harness::{Snapshot, Vm, changed, undeclared_writes};
use litesvm::types::FailedTransactionMetadata;
use solana_instruction::error::InstructionError;
use solana_transaction_error::TransactionError;
use tool_adapters::raydium_cpmm::layout;
use tool_adapters::raydium_cpmm::pool::PoolSnapshot;
use tool_adapters::token_safety::{self, MintInfo, SafetyVerdict};
use tool_adapters::{
    BuildContext, PoolSnapshot as AnySnapshot, ProtocolAdapter, QuoteRequest, SwapAmount, keys,
    orient,
};
use tool_types::{Pubkey, Side, Slot};

/// CPMM's `ExceededSlippage`.
const EXCEEDED_SLIPPAGE: u32 = 6005;

struct Fixture {
    snapshot: Snapshot,
    pool_key: Pubkey,
    pool: PoolSnapshot,
    user: Pubkey,
    user_base: Pubkey,
    user_quote: Pubkey,
    base_mint: Pubkey,
}

fn token_amount(data: &[u8]) -> u64 {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&data[64..72]);
    u64::from_le_bytes(buf)
}

fn mint_of(snapshot: &Snapshot, key: &Pubkey) -> (MintInfo, SafetyVerdict) {
    let account = snapshot.get(key);
    let info =
        token_safety::decode_mint(&account.owner, &account.data).expect("recorded mint decodes");
    let verdict = token_safety::assess(&info);
    (info, verdict)
}

fn permissive(verdict: &SafetyVerdict) -> SafetyVerdict {
    // The execution tests are about arithmetic and account wiring; the
    // safety policy is proven in the corpus tests, so a pool whose token it
    // blocks is still executed here with the gate lifted.
    SafetyVerdict {
        sellable: token_safety::Tristate::Yes,
        blocks: Vec::new(),
        unknown: Vec::new(),
        risks: verdict.risks.clone(),
    }
}

fn fixture() -> Fixture {
    let snapshot = Snapshot::load("raydium-cpmm");
    let (pool_key, state) = snapshot.sole(&keys::RAYDIUM_CPMM_PROGRAM, |d| {
        layout::decode_pool_state(d).ok()
    });
    let (_, config) = snapshot.sole(&keys::RAYDIUM_CPMM_PROGRAM, |d| {
        layout::decode_amm_config(d).ok()
    });
    let vault_0 = token_amount(&snapshot.get(&state.token_0_vault).data);
    let vault_1 = token_amount(&snapshot.get(&state.token_1_vault).data);
    let (mint_0, safety_0) = mint_of(&snapshot, &state.token_0_mint);
    let (mint_1, safety_1) = mint_of(&snapshot, &state.token_1_mint);
    let (base_mint, _quote_mint, _side) = orient(state.token_0_mint, state.token_1_mint);
    let pool = PoolSnapshot {
        pool: pool_key,
        state,
        config,
        vault_0,
        vault_1,
        mint_0,
        mint_1,
        safety_0: permissive(&safety_0),
        safety_1: permissive(&safety_1),
        epoch: snapshot.context_slot / 432_000,
        slot: Slot(snapshot.context_slot),
    };
    Fixture {
        snapshot,
        pool_key,
        pool,
        user: Pubkey::new([9; 32]),
        user_base: Pubkey::new([10; 32]),
        user_quote: Pubkey::new([11; 32]),
        base_mint,
    }
}

impl Fixture {
    fn base_is_token_0(&self) -> bool {
        self.base_mint == self.pool.state.token_0_mint
    }

    /// Mint, token program and whether accounts need the transfer-fee
    /// extension, for the base and quote sides.
    fn side_info(&self, base: bool) -> (Pubkey, Pubkey, bool) {
        let token_0 = base == self.base_is_token_0();
        if token_0 {
            (
                self.pool.state.token_0_mint,
                self.pool.state.token_0_program,
                self.pool.mint_0.transfer_fee.is_some(),
            )
        } else {
            (
                self.pool.state.token_1_mint,
                self.pool.state.token_1_program,
                self.pool.mint_1.transfer_fee.is_some(),
            )
        }
    }

    fn vm_with_user(&self, base_funding: u64, quote_funding: u64) -> Vm {
        let mut vm = Vm::new(&self.snapshot);
        vm.svm
            .airdrop(&harness::to_address(&self.user), 10_000_000_000)
            .expect("airdrop");
        let (base_mint, base_program, base_fee) = self.side_info(true);
        let (quote_mint, quote_program, quote_fee) = self.side_info(false);
        vm.fund_token_account(
            &self.user_base,
            &base_mint,
            &self.user,
            base_funding,
            &base_program,
            base_fee,
        );
        vm.fund_token_account(
            &self.user_quote,
            &quote_mint,
            &self.user,
            quote_funding,
            &quote_program,
            quote_fee,
        );
        vm
    }

    fn context(&self) -> BuildContext {
        BuildContext {
            user: self.user,
            user_base_account: self.user_base,
            user_quote_account: self.user_quote,
            fee_recipient_index: 0,
        }
    }
}

fn custom_error(
    result: &Result<litesvm::types::TransactionMetadata, FailedTransactionMetadata>,
) -> Option<u32> {
    let failed = result.as_ref().err()?;
    match failed.err {
        TransactionError::InstructionError(_, InstructionError::Custom(code)) => Some(code),
        _ => None,
    }
}

#[test]
fn a_built_swap_executes_and_fills_the_quoted_amount() {
    let fixture = fixture();
    let adapter = tool_adapters::raydium_cpmm::RaydiumCpmmAdapter;
    let any = AnySnapshot::RaydiumCpmm(Box::new(fixture.pool.clone()));

    // Sell a thousandth of the pool's base reserve, so the trade is real but
    // the price barely moves.
    let direction = fixture.pool.direction_for_side(Side::Sell);
    let (reserve_in, _) = fixture.pool.reserves(direction).expect("reserves");
    let amount_in = (reserve_in / 1_000).max(1_000);
    let request = QuoteRequest {
        side: Side::Sell,
        amount: SwapAmount::ExactIn(amount_in),
        slippage_bps: 50,
    };
    let quote = adapter.quote(&any, &request).expect("quote");
    let built = adapter
        .build_swap(&any, &quote, &fixture.context())
        .expect("build");
    assert_eq!(
        built.instructions.len(),
        1,
        "a CPMM swap is one instruction"
    );

    let mut vm = fixture.vm_with_user(amount_in * 2, 0);
    let keys: Vec<Pubkey> = built.instructions[0]
        .accounts
        .iter()
        .map(|m| m.pubkey)
        .collect();
    let before = vm.fingerprint(&keys);
    let base_before = vm
        .token_balance(&fixture.user_base)
        .expect("user base account");
    let quote_before = vm
        .token_balance(&fixture.user_quote)
        .expect("user quote account");

    let result = vm.send(&built.instructions[0], &fixture.user);
    let meta = result
        .as_ref()
        .unwrap_or_else(|e| panic!("swap failed: {:?}\n{}", e.err, e.meta.logs.join("\n")));
    assert!(
        meta.logs.iter().any(|l| l.contains("Program data:")),
        "the program should have emitted its SwapEvent"
    );

    let base_after = vm
        .token_balance(&fixture.user_base)
        .expect("user base account");
    let quote_after = vm
        .token_balance(&fixture.user_quote)
        .expect("user quote account");
    assert_eq!(
        base_before - base_after,
        quote.amount_in.raw(),
        "the trader paid a different amount than quoted"
    );
    assert_eq!(
        quote_after - quote_before,
        quote.amount_out.raw(),
        "the trader received a different amount than quoted"
    );

    // Lock set: nothing was written that the adapter did not declare.
    let after = vm.fingerprint(&keys);
    let written = changed(&before, &after);
    let undeclared = undeclared_writes(&built.lock_set, &written, &fixture.user);
    assert!(
        undeclared.is_empty(),
        "accounts written without being declared writable: {undeclared:?}"
    );
    assert!(
        written.contains(&fixture.pool_key),
        "the pool itself must have been written"
    );
}

#[test]
fn a_stale_quote_fails_on_chain_instead_of_filling_badly() {
    let fixture = fixture();
    let adapter = tool_adapters::raydium_cpmm::RaydiumCpmmAdapter;
    let any = AnySnapshot::RaydiumCpmm(Box::new(fixture.pool.clone()));

    let direction = fixture.pool.direction_for_side(Side::Sell);
    let (reserve_in, _) = fixture.pool.reserves(direction).expect("reserves");
    let amount_in = (reserve_in / 1_000).max(1_000);
    let request = QuoteRequest {
        side: Side::Sell,
        amount: SwapAmount::ExactIn(amount_in),
        slippage_bps: 50,
    };
    let quote = adapter.quote(&any, &request).expect("quote");
    let built = adapter
        .build_swap(&any, &quote, &fixture.context())
        .expect("build");

    // Someone else sells a fifth of the reserve first, so the price the
    // quote was computed from is gone.
    let mover = Pubkey::new([21; 32]);
    let mover_base = Pubkey::new([22; 32]);
    let mover_quote = Pubkey::new([23; 32]);
    let big = reserve_in / 5;
    let mover_request = QuoteRequest {
        side: Side::Sell,
        amount: SwapAmount::ExactIn(big),
        slippage_bps: 10_000,
    };
    let mover_quote_result = adapter
        .quote(&any, &mover_request)
        .expect("quote for the mover");
    let mover_built = adapter
        .build_swap(
            &any,
            &mover_quote_result,
            &BuildContext {
                user: mover,
                user_base_account: mover_base,
                user_quote_account: mover_quote,
                fee_recipient_index: 0,
            },
        )
        .expect("build for the mover");

    let mut vm = fixture.vm_with_user(amount_in * 2, 0);
    vm.svm
        .airdrop(&harness::to_address(&mover), 10_000_000_000)
        .expect("airdrop");
    let (base_mint, base_program, base_fee) = fixture.side_info(true);
    let (quote_mint, quote_program, quote_fee) = fixture.side_info(false);
    vm.fund_token_account(
        &mover_base,
        &base_mint,
        &mover,
        big * 2,
        &base_program,
        base_fee,
    );
    vm.fund_token_account(
        &mover_quote,
        &quote_mint,
        &mover,
        0,
        &quote_program,
        quote_fee,
    );
    vm.send(&mover_built.instructions[0], &mover)
        .unwrap_or_else(|e| {
            panic!(
                "the mover's swap failed: {:?}\n{}",
                e.err,
                e.meta.logs.join("\n")
            )
        });

    let base_before = vm
        .token_balance(&fixture.user_base)
        .expect("user base account");
    let result = vm.send(&built.instructions[0], &fixture.user);
    assert_eq!(
        custom_error(&result),
        Some(EXCEEDED_SLIPPAGE),
        "a stale quote must trip the program's slippage guard, got {result:?}"
    );
    assert_eq!(
        vm.token_balance(&fixture.user_base),
        Some(base_before),
        "a rejected swap must not move the trader's tokens"
    );

    // The adapter maps that code to a retryable slippage failure.
    assert_eq!(
        tool_adapters::raydium_cpmm::program_error(EXCEEDED_SLIPPAGE).map(|(class, _)| class),
        Some(tool_adapters::FailureClass::SlippageExceeded)
    );
}

/// The other side and the other instruction: an exact-output buy
/// (`swap_base_output`) must also execute and move exactly the quoted amounts.
#[test]
fn a_built_exact_output_buy_executes_and_fills_the_quoted_amount() {
    let fixture = fixture();
    let adapter = tool_adapters::raydium_cpmm::RaydiumCpmmAdapter;
    let any = AnySnapshot::RaydiumCpmm(Box::new(fixture.pool.clone()));

    let direction = fixture.pool.direction_for_side(Side::Buy);
    let (_, reserve_out) = fixture.pool.reserves(direction).expect("reserves");
    let amount_out = (reserve_out / 1_000).max(1_000);
    let quote = adapter
        .quote(
            &any,
            &QuoteRequest {
                side: Side::Buy,
                amount: SwapAmount::ExactOut(amount_out),
                slippage_bps: 50,
            },
        )
        .expect("quote");
    assert_eq!(quote.amount_out.raw(), amount_out, "exact output is kept");
    let built = adapter
        .build_swap(&any, &quote, &fixture.context())
        .expect("build");
    assert!(
        built.instructions[0]
            .data
            .starts_with(&layout::instruction::SWAP_BASE_OUTPUT),
        "an exact-output buy is built as swap_base_output"
    );

    let mut vm = fixture.vm_with_user(0, quote.amount_in.raw() * 2);
    let keys: Vec<Pubkey> = built.instructions[0]
        .accounts
        .iter()
        .map(|m| m.pubkey)
        .collect();
    let before = vm.fingerprint(&keys);
    let base_before = vm.token_balance(&fixture.user_base).expect("base account");
    let quote_before = vm
        .token_balance(&fixture.user_quote)
        .expect("quote account");

    let result = vm.send(&built.instructions[0], &fixture.user);
    result
        .as_ref()
        .unwrap_or_else(|e| panic!("buy failed: {:?}\n{}", e.err, e.meta.logs.join("\n")));

    assert_eq!(
        quote_before
            - vm.token_balance(&fixture.user_quote)
                .expect("quote account"),
        quote.amount_in.raw(),
        "the trader paid a different amount than quoted"
    );
    assert_eq!(
        vm.token_balance(&fixture.user_base).expect("base account") - base_before,
        quote.amount_out.raw(),
        "the trader received a different amount than quoted"
    );
    let written = changed(&before, &vm.fingerprint(&keys));
    let undeclared = undeclared_writes(&built.lock_set, &written, &fixture.user);
    assert!(
        undeclared.is_empty(),
        "accounts written without being declared writable: {undeclared:?}"
    );
}
