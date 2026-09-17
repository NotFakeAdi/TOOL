//! PumpSwap: adapter-built swaps executed against the dumped program.
//!
//! Two recorded snapshots, each the account list of one successful mainnet
//! `buy`, re-fetched in one `getMultipleAccounts` call:
//!
//! - `snapshot.json`: a token/WSOL pool, whose swaps pass `pool_v2`;
//! - `snapshot-wsol-base.json`: a pool whose base mint is WSOL, whose swaps
//!   do not (see `pumpswap::build::needs_pool_v2`).
//!
//! Per snapshot: account order equals the recorded instruction; `buy`,
//! `buy_exact_quote_in` and `sell` execute and move exactly the quoted
//! amounts; every write is declared in the lock set; a stale quote trips the
//! program's slippage guard.
//!
//! Fee recipients rotate, so the recipient token accounts this build picks
//! may not be in the snapshot. Missing ones are created empty with the owner
//! their address is derived from; the program's seed constraints still decide
//! whether the addresses are right.

mod harness;

use harness::{Snapshot, Vm, changed, undeclared_writes};
use litesvm::types::{FailedTransactionMetadata, TransactionMetadata};
use solana_instruction::error::InstructionError;
use solana_transaction_error::TransactionError;
use tool_adapters::pumpswap::pool::{PoolFees, PoolSnapshot};
use tool_adapters::pumpswap::{build, layout};
use tool_adapters::token_safety::{self, SafetyVerdict, Tristate};
use tool_adapters::{
    BuildContext, PoolSnapshot as AnySnapshot, ProtocolAdapter, Quote, QuoteRequest, SwapAmount,
    SwapInstructions, keys,
};
use tool_types::{Pubkey, Side, Slot};

const TOKEN_WSOL: &str = "snapshot.json";
const WSOL_BASE: &str = "snapshot-wsol-base.json";

/// PumpSwap's `ExceededSlippage`.
const EXCEEDED_SLIPPAGE: u32 = 6004;

/// Positions in a recorded `buy` that rotate or belong to the recorded
/// trader.
const USER: usize = 1;
const USER_BASE: usize = 5;
const USER_QUOTE: usize = 6;
const PROTOCOL_FEE_RECIPIENT: usize = 9;
const PROTOCOL_FEE_RECIPIENT_ATA: usize = 10;

fn token_amount(data: &[u8]) -> u64 {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&data[64..72]);
    u64::from_le_bytes(buf)
}

fn allow_all() -> SafetyVerdict {
    SafetyVerdict {
        sellable: Tristate::Yes,
        blocks: Vec::new(),
        unknown: Vec::new(),
        risks: Vec::new(),
    }
}

/// The recorded instruction's accounts, in order.
fn recorded_instruction_accounts(file: &str) -> Vec<Pubkey> {
    let list = match file {
        TOKEN_WSOL => "snapshot-accounts.txt",
        WSOL_BASE => "snapshot-wsol-base-accounts.txt",
        other => panic!("unknown snapshot {other}"),
    };
    let path = harness::fixtures_root().join("mainnet/pumpswap").join(list);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .lines()
        .map(|l| tool_chain_tx::pubkey_from_base58(l.trim()).expect("address"))
        .collect()
}

struct Fixture {
    file: &'static str,
    snapshot: Snapshot,
    pool: PoolSnapshot,
    user: Pubkey,
    user_base: Pubkey,
    user_quote: Pubkey,
}

fn fixture(file: &'static str) -> Fixture {
    let snapshot = Snapshot::load_file("pumpswap", file);
    let (pool_key, state) = snapshot.sole(&keys::PUMP_AMM_PROGRAM, |d| layout::decode_pool(d).ok());
    let (_, global) = snapshot.sole(&keys::PUMP_AMM_PROGRAM, |d| {
        layout::decode_global_config(d).ok()
    });
    let base_reserve = token_amount(&snapshot.get(&state.base_token_account).data);
    let quote_reserve = token_amount(&snapshot.get(&state.quote_token_account).data);
    let base_mint_account = snapshot.get(&state.base_mint);
    let quote_mint_account = snapshot.get(&state.quote_mint);
    let base_info = token_safety::decode_mint(&base_mint_account.owner, &base_mint_account.data)
        .expect("base mint");
    let quote_info = token_safety::decode_mint(&quote_mint_account.owner, &quote_mint_account.data)
        .expect("quote mint");
    // The fee config lives with the pump fees program.
    let (_, fee_config) = snapshot.sole(&keys::PUMP_FEES_PROGRAM, |d| {
        tool_adapters::pump::layout::decode_fee_config(d).ok()
    });
    let is_pump_pool = {
        let (authority, _) = tool_adapters::pda::find_program_address(
            &[b"pool-authority", state.base_mint.as_bytes()],
            &keys::PUMP_PROGRAM,
        )
        .expect("pool authority");
        authority == state.creator
    };
    let fees: PoolFees = tool_adapters::pumpswap::pool::resolve_fees(
        &global,
        Some(&fee_config),
        &state,
        base_reserve,
        quote_reserve,
        base_info.supply,
        is_pump_pool,
    )
    .expect("fees resolve");
    Fixture {
        file,
        pool: PoolSnapshot {
            pool: pool_key,
            state,
            base_reserve,
            quote_reserve,
            base_decimals: base_info.decimals,
            quote_decimals: quote_info.decimals,
            fees,
            base_safety: allow_all(),
            buys_disabled: global.buys_disabled(),
            sells_disabled: global.sells_disabled(),
            slot: Slot(snapshot.context_slot),
            protocol_fee_recipients: global.protocol_fee_recipients.clone(),
            buyback_fee_recipients: global.buyback_fee_recipients.clone(),
            base_token_program: base_mint_account.owner,
            quote_token_program: quote_mint_account.owner,
        },
        snapshot,
        user: Pubkey::new([9; 32]),
        user_base: Pubkey::new([10; 32]),
        user_quote: Pubkey::new([11; 32]),
    }
}

impl Fixture {
    fn context(&self) -> BuildContext {
        BuildContext {
            user: self.user,
            user_base_account: self.user_base,
            user_quote_account: self.user_quote,
            fee_recipient_index: 0,
        }
    }

    fn any(&self) -> AnySnapshot {
        AnySnapshot::PumpSwap(self.pool.clone())
    }

    fn quote(&self, side: Side, amount: SwapAmount, slippage_bps: u16) -> Quote {
        tool_adapters::pumpswap::PumpSwapAdapter
            .quote(
                &self.any(),
                &QuoteRequest {
                    side,
                    amount,
                    slippage_bps,
                },
            )
            .unwrap_or_else(|e| panic!("{}: quote {side:?} {amount:?}: {e}", self.file))
    }

    fn build(&self, quote: &Quote) -> SwapInstructions {
        tool_adapters::pumpswap::PumpSwapAdapter
            .build_swap(&self.any(), quote, &self.context())
            .expect("build")
    }

    /// A trade a thousandth the size of the base reserve, at least one unit.
    fn small_base_amount(&self) -> u64 {
        (self.pool.base_reserve / 1_000).max(1)
    }

    /// A VM with the snapshot, a funded user, and the rotating fee-recipient
    /// and creator-vault quote accounts completed where the snapshot lacks
    /// them.
    fn vm(&self, base_funding: u64, quote_funding: u64) -> Vm {
        let mut vm = Vm::new(&self.snapshot);
        vm.svm
            .airdrop(&harness::to_address(&self.user), 10_000_000_000)
            .expect("airdrop");
        vm.fund_token_account(
            &self.user_base,
            &self.pool.state.base_mint,
            &self.user,
            base_funding,
            &self.pool.base_token_program,
            false,
        );
        vm.fund_token_account(
            &self.user_quote,
            &self.pool.state.quote_mint,
            &self.user,
            quote_funding,
            &self.pool.quote_token_program,
            false,
        );
        let quote_mint = self.pool.state.quote_mint;
        let quote_program = self.pool.quote_token_program;
        let (creator_authority, _) = tool_adapters::pda::find_program_address(
            &[b"creator_vault", self.pool.state.coin_creator.as_bytes()],
            &keys::PUMP_AMM_PROGRAM,
        )
        .expect("coin creator vault authority");
        for owner in [
            self.pool.protocol_fee_recipients[0],
            self.pool.buyback_fee_recipients[0],
            creator_authority,
        ] {
            let ata =
                tool_adapters::pda::associated_token_account(&owner, &quote_mint, &quote_program)
                    .expect("associated token account");
            if vm
                .svm
                .get_account(&harness::to_address(&ata))
                .is_some_and(|a| a.data.len() >= 72)
            {
                continue;
            }
            vm.fund_token_account(&ata, &quote_mint, &owner, 0, &quote_program, false);
        }
        vm
    }

    /// Execute `built` for the fixture's user and check the fill and the
    /// lock set.
    fn execute_and_check(&self, quote: &Quote, built: &SwapInstructions, log: &str) {
        let is_buy = quote.request.side == Side::Buy;
        let mut vm = if is_buy {
            self.vm(0, quote.amount_in.raw() * 2)
        } else {
            self.vm(quote.amount_in.raw() * 2, 0)
        };
        let keys: Vec<Pubkey> = built.instructions[0]
            .accounts
            .iter()
            .map(|m| m.pubkey)
            .collect();
        let before = vm.fingerprint(&keys);
        let base_before = vm.token_balance(&self.user_base).expect("base account");
        let quote_before = vm.token_balance(&self.user_quote).expect("quote account");

        let result = vm.send(&built.instructions[0], &self.user);
        let meta = result.as_ref().unwrap_or_else(|e| {
            panic!(
                "{}: {log} failed: {:?}\n{}",
                self.file,
                e.err,
                e.meta.logs.join("\n")
            )
        });
        assert!(
            meta.logs.iter().any(|l| l.ends_with(log)),
            "{}: the program ran {log}",
            self.file
        );

        let base_after = vm.token_balance(&self.user_base).expect("base account");
        let quote_after = vm.token_balance(&self.user_quote).expect("quote account");
        let (paid, received) = if is_buy {
            (quote_before - quote_after, base_after - base_before)
        } else {
            (base_before - base_after, quote_after - quote_before)
        };
        assert_eq!(
            (paid, received),
            (quote.amount_in.raw(), quote.amount_out.raw()),
            "{}: {log} moved (paid, received) differently from the quote",
            self.file
        );

        let written = changed(&before, &vm.fingerprint(&keys));
        let undeclared = undeclared_writes(&built.lock_set, &written, &self.user);
        assert!(
            undeclared.is_empty(),
            "{}: {log}: accounts written without being declared writable: {undeclared:?}",
            self.file
        );
        assert!(
            written.contains(&self.pool.state.base_token_account),
            "{}: {log}: the pool's base vault must have been written",
            self.file
        );
    }
}

fn custom_error(result: &Result<TransactionMetadata, FailedTransactionMetadata>) -> Option<u32> {
    match result.as_ref().err()?.err {
        TransactionError::InstructionError(_, InstructionError::Custom(code)) => Some(code),
        _ => None,
    }
}

fn account_order_matches_the_recorded_instruction(file: &'static str) {
    let fixture = fixture(file);
    let recorded = recorded_instruction_accounts(file);
    let quote = fixture.quote(
        Side::Buy,
        SwapAmount::ExactOut(fixture.small_base_amount()),
        50,
    );
    let built = build::build_swap(
        &fixture.pool,
        &quote,
        &BuildContext {
            user: recorded[USER],
            user_base_account: recorded[USER_BASE],
            user_quote_account: recorded[USER_QUOTE],
            fee_recipient_index: 0,
        },
    )
    .expect("build");
    let ours: Vec<Pubkey> = built.instructions[0]
        .accounts
        .iter()
        .map(|m| m.pubkey)
        .collect();
    assert_eq!(ours.len(), recorded.len(), "{file}: account count");
    let buyback = ours.len() - 2;
    let buyback_ata = ours.len() - 1;
    for (i, (a, b)) in ours.iter().zip(&recorded).enumerate() {
        if matches!(i, PROTOCOL_FEE_RECIPIENT | PROTOCOL_FEE_RECIPIENT_ATA) || i >= buyback {
            continue;
        }
        assert_eq!(
            a,
            b,
            "{file}: account {i} differs: built {}, recorded {}",
            tool_chain_tx::pubkey_to_base58(a),
            tool_chain_tx::pubkey_to_base58(b)
        );
    }
    let quote_ata = |owner: &Pubkey| {
        tool_adapters::pda::associated_token_account(
            owner,
            &fixture.pool.state.quote_mint,
            &fixture.pool.quote_token_program,
        )
        .expect("ata")
    };
    assert!(
        fixture
            .pool
            .protocol_fee_recipients
            .contains(&recorded[PROTOCOL_FEE_RECIPIENT]),
        "{file}: recorded protocol fee recipient is permitted"
    );
    assert_eq!(
        recorded[PROTOCOL_FEE_RECIPIENT_ATA],
        quote_ata(&recorded[PROTOCOL_FEE_RECIPIENT])
    );
    assert!(
        fixture
            .pool
            .buyback_fee_recipients
            .contains(&recorded[buyback]),
        "{file}: recorded buyback recipient is permitted"
    );
    assert_eq!(recorded[buyback_ata], quote_ata(&recorded[buyback]));
    assert_eq!(
        build::needs_pool_v2(&fixture.pool.state.base_mint),
        file == TOKEN_WSOL,
        "{file}: the snapshots cover both trailer forms"
    );
}

fn buys_and_sells_fill_the_quoted_amounts(file: &'static str) {
    let fixture = fixture(file);
    let amount = fixture.small_base_amount();

    let buy = fixture.quote(Side::Buy, SwapAmount::ExactOut(amount), 50);
    let built = fixture.build(&buy);
    assert!(
        built.instructions[0]
            .data
            .starts_with(&layout::instruction::BUY)
    );
    fixture.execute_and_check(&buy, &built, "Instruction: Buy");

    let exact_in = fixture.quote(Side::Buy, SwapAmount::ExactIn(buy.amount_in.raw()), 50);
    let built = fixture.build(&exact_in);
    assert!(
        built.instructions[0]
            .data
            .starts_with(&layout::instruction::BUY_EXACT_QUOTE_IN)
    );
    fixture.execute_and_check(&exact_in, &built, "Instruction: BuyExactQuoteIn");

    let sell = fixture.quote(Side::Sell, SwapAmount::ExactIn(amount), 50);
    let built = fixture.build(&sell);
    assert!(
        built.instructions[0]
            .data
            .starts_with(&layout::instruction::SELL)
    );
    fixture.execute_and_check(&sell, &built, "Instruction: Sell");
}

fn a_stale_quote_fails_on_chain(file: &'static str) {
    let fixture = fixture(file);
    let base_in = fixture.small_base_amount();
    let quote = fixture.quote(Side::Sell, SwapAmount::ExactIn(base_in), 50);
    let built = fixture.build(&quote);

    // Another trader sells a large amount first, moving the price.
    let mover = Pubkey::new([21; 32]);
    let mover_base = Pubkey::new([22; 32]);
    let mover_quote = Pubkey::new([23; 32]);
    let big = (fixture.pool.base_reserve / 5).max(1);
    let mover_quote_result = fixture.quote(Side::Sell, SwapAmount::ExactIn(big), 10_000);
    let mover_built = build::build_swap(
        &fixture.pool,
        &mover_quote_result,
        &BuildContext {
            user: mover,
            user_base_account: mover_base,
            user_quote_account: mover_quote,
            fee_recipient_index: 0,
        },
    )
    .expect("build for the mover");

    let mut vm = fixture.vm(base_in * 2, 0);
    vm.svm
        .airdrop(&harness::to_address(&mover), 10_000_000_000)
        .expect("airdrop");
    vm.fund_token_account(
        &mover_base,
        &fixture.pool.state.base_mint,
        &mover,
        big * 2,
        &fixture.pool.base_token_program,
        false,
    );
    vm.fund_token_account(
        &mover_quote,
        &fixture.pool.state.quote_mint,
        &mover,
        0,
        &fixture.pool.quote_token_program,
        false,
    );
    vm.send(&mover_built.instructions[0], &mover)
        .unwrap_or_else(|e| {
            panic!(
                "{file}: the mover's sell failed: {:?}\n{}",
                e.err,
                e.meta.logs.join("\n")
            )
        });

    let base_before = vm.token_balance(&fixture.user_base).expect("base account");
    let result = vm.send(&built.instructions[0], &fixture.user);
    assert_eq!(
        custom_error(&result),
        Some(EXCEEDED_SLIPPAGE),
        "{file}: a stale quote must trip the program's slippage guard, got {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(
        vm.token_balance(&fixture.user_base),
        Some(base_before),
        "{file}: a rejected swap must not move the trader's tokens"
    );
    assert_eq!(
        tool_adapters::pumpswap::program_error(EXCEEDED_SLIPPAGE).map(|(class, _)| class),
        Some(tool_adapters::FailureClass::SlippageExceeded)
    );
}

#[test]
fn token_wsol_pool_account_order_matches_the_recorded_instruction() {
    account_order_matches_the_recorded_instruction(TOKEN_WSOL);
}

#[test]
fn wsol_base_pool_account_order_matches_the_recorded_instruction() {
    account_order_matches_the_recorded_instruction(WSOL_BASE);
}

#[test]
fn token_wsol_pool_buys_and_sells_fill_the_quoted_amounts() {
    buys_and_sells_fill_the_quoted_amounts(TOKEN_WSOL);
}

#[test]
fn wsol_base_pool_buys_and_sells_fill_the_quoted_amounts() {
    buys_and_sells_fill_the_quoted_amounts(WSOL_BASE);
}

#[test]
fn token_wsol_pool_stale_quote_fails_on_chain() {
    a_stale_quote_fails_on_chain(TOKEN_WSOL);
}

#[test]
fn wsol_base_pool_stale_quote_fails_on_chain() {
    a_stale_quote_fails_on_chain(WSOL_BASE);
}
