//! Raydium AMM v4: adapter-built swaps executed against the dumped program.
//!
//! Same three criteria as the CPMM test: execution fills the quoted amount,
//! a stale quote fails with the program's slippage error, and every write is
//! declared in the lock set.

mod harness;

use harness::{Snapshot, Vm, changed, undeclared_writes, unnecessary_writes};
use litesvm::types::{FailedTransactionMetadata, TransactionMetadata};
use solana_instruction::error::InstructionError;
use solana_transaction_error::TransactionError;
use tool_adapters::raydium_amm_v4::layout;
use tool_adapters::raydium_amm_v4::pool::PoolSnapshot;
use tool_adapters::token_safety::{SafetyVerdict, Tristate};
use tool_adapters::{
    BuildContext, PoolSnapshot as AnySnapshot, ProtocolAdapter, QuoteRequest, SwapAmount, keys,
    orient,
};
use tool_types::{Pubkey, Side, Slot};

/// `AmmError::ExceededSlippage`.
const EXCEEDED_SLIPPAGE: u32 = 30;

fn token_amount(data: &[u8]) -> u64 {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&data[64..72]);
    u64::from_le_bytes(buf)
}

fn allow_all() -> SafetyVerdict {
    // AMM v4 only works with the legacy SPL Token program, so there are no
    // Token-2022 extensions to weigh here; the safety policy is proven in
    // the corpus tests.
    SafetyVerdict {
        sellable: Tristate::Yes,
        blocks: Vec::new(),
        unknown: Vec::new(),
        risks: Vec::new(),
    }
}

struct Fixture {
    snapshot: Snapshot,
    amm_key: Pubkey,
    pool: PoolSnapshot,
    user: Pubkey,
    user_base: Pubkey,
    user_quote: Pubkey,
    base_mint: Pubkey,
}

fn fixture() -> Fixture {
    let snapshot = Snapshot::load("raydium-amm-v4");
    let (amm_key, state) = snapshot.sole(&keys::RAYDIUM_AMM_V4_PROGRAM, |d| {
        layout::decode_amm_info(d).ok()
    });
    let coin_vault_amount = token_amount(&snapshot.get(&state.coin_vault).data);
    let pc_vault_amount = token_amount(&snapshot.get(&state.pc_vault).data);
    let (base_mint, _quote_mint, _side) = orient(state.coin_mint, state.pc_mint);
    Fixture {
        snapshot,
        amm_key,
        pool: PoolSnapshot {
            amm: amm_key,
            state,
            coin_vault_amount,
            pc_vault_amount,
            coin_safety: allow_all(),
            pc_safety: allow_all(),
            slot: Slot(0),
        },
        user: Pubkey::new([9; 32]),
        user_base: Pubkey::new([10; 32]),
        user_quote: Pubkey::new([11; 32]),
        base_mint,
    }
}

impl Fixture {
    fn with_slot(mut self) -> Self {
        self.pool.slot = Slot(self.snapshot.context_slot);
        self
    }

    fn base_mint_key(&self) -> Pubkey {
        self.base_mint
    }

    fn quote_mint_key(&self) -> Pubkey {
        if self.base_mint == self.pool.state.coin_mint {
            self.pool.state.pc_mint
        } else {
            self.pool.state.coin_mint
        }
    }

    fn vm_with_user(&self, base_funding: u64) -> Vm {
        let mut vm = Vm::new(&self.snapshot);
        vm.svm
            .airdrop(&harness::to_address(&self.user), 10_000_000_000)
            .expect("airdrop");
        // AMM v4 transfers with the legacy token program only.
        vm.fund_token_account(
            &self.user_base,
            &self.base_mint_key(),
            &self.user,
            base_funding,
            &keys::TOKEN_PROGRAM,
            false,
        );
        vm.fund_token_account(
            &self.user_quote,
            &self.quote_mint_key(),
            &self.user,
            0,
            &keys::TOKEN_PROGRAM,
            false,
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

fn custom_error(result: &Result<TransactionMetadata, FailedTransactionMetadata>) -> Option<u32> {
    match result.as_ref().err()?.err {
        TransactionError::InstructionError(_, InstructionError::Custom(code)) => Some(code),
        _ => None,
    }
}

#[test]
fn a_built_swap_executes_and_fills_the_quoted_amount() {
    let fixture = fixture().with_slot();
    let adapter = tool_adapters::raydium_amm_v4::RaydiumAmmV4Adapter;
    let any = AnySnapshot::RaydiumAmmV4(fixture.pool.clone());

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
        built.instructions[0].accounts.len(),
        8,
        "the v2 swap takes eight accounts"
    );

    let mut vm = fixture.vm_with_user(amount_in * 2);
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

    let pre = vm.clone();
    let result = vm.send(&built.instructions[0], &fixture.user);
    let meta = result
        .as_ref()
        .unwrap_or_else(|e| panic!("swap failed: {:?}\n{}", e.err, e.meta.logs.join("\n")));
    assert!(
        meta.logs.iter().any(|l| l.contains("ray_log")),
        "the program should have written its ray_log line"
    );

    assert_eq!(
        base_before - vm.token_balance(&fixture.user_base).expect("base account"),
        quote.amount_in.raw(),
        "the trader paid a different amount than quoted"
    );
    assert_eq!(
        vm.token_balance(&fixture.user_quote)
            .expect("quote account")
            - quote_before,
        quote.amount_out.raw(),
        "the trader received a different amount than quoted"
    );

    let written = changed(&before, &vm.fingerprint(&keys));
    let undeclared = undeclared_writes(&built.lock_set, &written, &fixture.user);
    assert!(
        undeclared.is_empty(),
        "accounts written without being declared writable: {undeclared:?}"
    );
    let unnecessary = unnecessary_writes(&pre, &built.instructions[0], &fixture.user, &written);
    // The AMM account is kept writable although this execution did not
    // write it: its state has fields the program updates conditionally, and
    // every recorded mainnet swap (193 of 193) locks it writable
    // (`amm_account_lock_usage_on_mainnet`). Everything else must be needed.
    let unnecessary: Vec<Pubkey> = unnecessary
        .into_iter()
        .filter(|k| *k != fixture.amm_key)
        .collect();
    assert!(
        unnecessary.is_empty(),
        "accounts declared writable that the program does not need writable: {unnecessary:?}"
    );
    // The v2 swap path writes only `recent_epoch` back to the AMM account,
    // which is unchanged inside one epoch, so that account can be
    // byte-identical afterwards. The state that moves is in the vaults.
    let (in_vault, out_vault) = match direction {
        layout::SwapDirection::CoinToPc => {
            (fixture.pool.state.coin_vault, fixture.pool.state.pc_vault)
        }
        layout::SwapDirection::PcToCoin => {
            (fixture.pool.state.pc_vault, fixture.pool.state.coin_vault)
        }
    };
    assert!(
        written.contains(&in_vault),
        "the input vault must have been written"
    );
    assert!(
        written.contains(&out_vault),
        "the output vault must have been written"
    );
    let _ = fixture.amm_key;
}

#[test]
fn a_stale_quote_fails_on_chain_instead_of_filling_badly() {
    let fixture = fixture().with_slot();
    let adapter = tool_adapters::raydium_amm_v4::RaydiumAmmV4Adapter;
    let any = AnySnapshot::RaydiumAmmV4(fixture.pool.clone());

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

    let mover = Pubkey::new([21; 32]);
    let mover_base = Pubkey::new([22; 32]);
    let mover_quote = Pubkey::new([23; 32]);
    let big = reserve_in / 5;
    let mover_built = adapter
        .build_swap(
            &any,
            &adapter
                .quote(
                    &any,
                    &QuoteRequest {
                        side: Side::Sell,
                        amount: SwapAmount::ExactIn(big),
                        slippage_bps: 10_000,
                    },
                )
                .expect("quote for the mover"),
            &BuildContext {
                user: mover,
                user_base_account: mover_base,
                user_quote_account: mover_quote,
                fee_recipient_index: 0,
            },
        )
        .expect("build for the mover");

    let mut vm = fixture.vm_with_user(amount_in * 2);
    vm.svm
        .airdrop(&harness::to_address(&mover), 10_000_000_000)
        .expect("airdrop");
    vm.fund_token_account(
        &mover_base,
        &fixture.base_mint_key(),
        &mover,
        big * 2,
        &keys::TOKEN_PROGRAM,
        false,
    );
    vm.fund_token_account(
        &mover_quote,
        &fixture.quote_mint_key(),
        &mover,
        0,
        &keys::TOKEN_PROGRAM,
        false,
    );
    vm.send(&mover_built.instructions[0], &mover)
        .unwrap_or_else(|e| {
            panic!(
                "the mover's swap failed: {:?}\n{}",
                e.err,
                e.meta.logs.join("\n")
            )
        });

    let base_before = vm.token_balance(&fixture.user_base).expect("base account");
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
    assert_eq!(
        tool_adapters::raydium_amm_v4::program_error(EXCEEDED_SLIPPAGE).map(|(class, _)| class),
        Some(tool_adapters::FailureClass::SlippageExceeded)
    );
}

/// The other side and the other instruction: an exact-output buy
/// (`swap_base_out` v2) must also execute and move exactly the quoted amounts.
#[test]
fn a_built_exact_output_buy_executes_and_fills_the_quoted_amount() {
    let fixture = fixture().with_slot();
    let adapter = tool_adapters::raydium_amm_v4::RaydiumAmmV4Adapter;
    let any = AnySnapshot::RaydiumAmmV4(fixture.pool.clone());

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
    assert_eq!(
        built.instructions[0].data.first(),
        Some(&layout::tag::SWAP_BASE_OUT_V2),
        "an exact-output buy is built as swap_base_out v2"
    );

    let mut vm = fixture.vm_with_user(0);
    // Fund the quote side for the buy.
    vm.fund_token_account(
        &fixture.user_quote,
        &fixture.quote_mint_key(),
        &fixture.user,
        quote.amount_in.raw() * 2,
        &keys::TOKEN_PROGRAM,
        false,
    );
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

    let pre = vm.clone();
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
    let unnecessary = unnecessary_writes(&pre, &built.instructions[0], &fixture.user, &written);
    // The AMM account is kept writable although this execution did not
    // write it: its state has fields the program updates conditionally, and
    // every recorded mainnet swap (193 of 193) locks it writable
    // (`amm_account_lock_usage_on_mainnet`). Everything else must be needed.
    let unnecessary: Vec<Pubkey> = unnecessary
        .into_iter()
        .filter(|k| *k != fixture.amm_key)
        .collect();
    assert!(
        unnecessary.is_empty(),
        "accounts declared writable that the program does not need writable: {unnecessary:?}"
    );
}
