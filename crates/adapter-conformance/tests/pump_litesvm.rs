//! pump.fun: adapter-built v2 swaps executed against the dumped program.
//!
//! Two recorded snapshots, each the account list of one successful mainnet
//! `buy_v2` plus every fee, reserved-fee and buyback recipient wallet named
//! by `Global`, fetched in one `getMultipleAccounts` call:
//!
//! - `snapshot-sol.json`: a SOL-quoted curve (the common case), where the
//!   program moves native lamports;
//! - `snapshot.json`: a curve quoted in an SPL token, where it moves tokens.
//!
//! Per snapshot: account order equals the recorded instruction; `buy_v2`,
//! `buy_exact_quote_in_v2` and `sell_v2` execute and move exactly the quoted
//! amounts; every write is declared in the lock set; a stale quote trips the
//! program's slippage guard.
//!
//! One account is completed rather than recorded: on token-quoted curves the
//! buyback recipient's quote-token account. The program does not create it
//! (its inner instructions create only the fee recipient's and the volume
//! accumulator's), it exists on mainnet for the recipient the recorded trade
//! used, and recipients rotate, so the one this build picks is created empty
//! with the owner its address is derived from.

mod harness;

use std::collections::BTreeSet;

use harness::{Recorded, Snapshot, Vm, changed, undeclared_writes};
use litesvm::types::{FailedTransactionMetadata, TransactionMetadata};
use solana_instruction::error::InstructionError;
use solana_transaction_error::TransactionError;
use tool_adapters::pda::associated_token_account;
use tool_adapters::pump::curve::CurveSnapshot;
use tool_adapters::pump::{self, layout};
use tool_adapters::token_safety::{self, SafetyVerdict, Tristate};
use tool_adapters::{
    BuildContext, FailureClass, PoolSnapshot as AnySnapshot, ProtocolAdapter, Quote, QuoteRequest,
    SwapAmount, SwapInstructions, keys,
};
use tool_types::{Pubkey, Side, Slot};

const SOL: &str = "snapshot-sol.json";
const TOKEN: &str = "snapshot.json";

/// LiteSVM's fee per signature; every transaction here has one.
const TX_FEE: u64 = 5_000;

/// `TooMuchSolRequired`: a buy's maximum input was exceeded.
const TOO_MUCH_SOL_REQUIRED: u32 = 6002;

/// `NotEnoughTokensToBuy`: more tokens asked for than the curve holds.
const NOT_ENOUGH_TOKENS_TO_BUY: u32 = 6021;

/// Positions in the v2 buy instruction the fee-recipient choice decides.
const FEE_RECIPIENT: usize = 6;
const FEE_RECIPIENT_ATA: usize = 7;
const BUYBACK: usize = 8;
const BUYBACK_ATA: usize = 9;
const USER: usize = 13;

/// The recorded instruction's accounts, in order.
fn recorded_instruction_accounts(file: &str) -> Vec<Pubkey> {
    let list = match file {
        SOL => "snapshot-sol-accounts.txt",
        TOKEN => "snapshot-accounts.txt",
        other => panic!("unknown snapshot {other}"),
    };
    let path = harness::fixtures_root().join("mainnet/pump").join(list);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .lines()
        .map(|l| tool_chain_tx::pubkey_from_base58(l.trim()).expect("address"))
        .collect()
}

fn allow_all() -> SafetyVerdict {
    // Execution tests are about arithmetic and wiring; the safety policy is
    // proven by the token-safety and corpus tests.
    SafetyVerdict {
        sellable: Tristate::Yes,
        blocks: Vec::new(),
        unknown: Vec::new(),
        risks: Vec::new(),
    }
}

struct Fixture {
    file: &'static str,
    snapshot: Snapshot,
    curve: CurveSnapshot,
    user: Pubkey,
}

fn fixture(file: &'static str) -> Fixture {
    let snapshot = Snapshot::load_file("pump", file);
    let (curve_key, state) = snapshot.sole(&keys::PUMP_PROGRAM, |d| {
        layout::decode_bonding_curve(d).ok()
    });
    let (_, global) = snapshot.sole(&keys::PUMP_PROGRAM, |d| layout::decode_global(d).ok());
    let (_, fee_config) = snapshot.sole(&keys::PUMP_FEES_PROGRAM, |d| {
        layout::decode_fee_config(d).ok()
    });
    let recorded = recorded_instruction_accounts(file);
    let base_mint = recorded[1];
    let base: &Recorded = snapshot.get(&base_mint);
    let base_info = token_safety::decode_mint(&base.owner, &base.data).expect("base mint");
    let quote_mint = if state.quote_mint == Pubkey::default() {
        keys::WSOL_MINT
    } else {
        state.quote_mint
    };
    assert_eq!(
        recorded[2], quote_mint,
        "the recorded instruction's quote mint is the curve's"
    );
    let quote: &Recorded = snapshot.get(&quote_mint);
    let quote_info = token_safety::decode_mint(&quote.owner, &quote.data).expect("quote mint");
    let fees = pump::curve::resolve_fees(&global, Some(&fee_config), &state, base_info.supply)
        .expect("fees resolve");
    assert!(
        !state.is_mayhem_mode,
        "the recorded curves are not in mayhem mode"
    );
    Fixture {
        file,
        curve: CurveSnapshot {
            curve: curve_key,
            base_mint,
            quote_mint,
            base_decimals: base_info.decimals,
            quote_decimals: quote_info.decimals,
            state,
            fees,
            base_safety: allow_all(),
            base_token_program: base.owner,
            quote_token_program: quote.owner,
            slot: Slot(snapshot.context_slot),
            fee_recipients: global.fee_recipients,
            buyback_fee_recipients: global.buyback_fee_recipients,
        },
        snapshot,
        user: Pubkey::new([9; 32]),
    }
}

/// What a swap moved for the trader, measured from the VM.
#[derive(Debug, PartialEq, Eq)]
struct Moved {
    /// Quote units that left the trader (SOL: lamports net of the
    /// transaction fee and of rent for accounts the swap created).
    quote_out: i128,
    /// Base units that reached the trader.
    base_in: i128,
}

impl Fixture {
    fn is_sol(&self) -> bool {
        self.curve.quote_mint == keys::WSOL_MINT
    }

    fn context_for(&self, user: Pubkey) -> BuildContext {
        BuildContext {
            user,
            user_base_account: associated_token_account(
                &user,
                &self.curve.base_mint,
                &self.curve.base_token_program,
            )
            .expect("user base account"),
            user_quote_account: associated_token_account(
                &user,
                &self.curve.quote_mint,
                &self.curve.quote_token_program,
            )
            .expect("user quote account"),
            fee_recipient_index: 0,
        }
    }

    fn quote(&self, side: Side, amount: SwapAmount, slippage_bps: u16) -> Quote {
        pump::PumpAdapter
            .quote(
                &AnySnapshot::PumpCurve(self.curve.clone()),
                &QuoteRequest {
                    side,
                    amount,
                    slippage_bps,
                },
            )
            .expect("quote")
    }

    fn build(&self, quote: &Quote, ctx: &BuildContext) -> SwapInstructions {
        pump::PumpAdapter
            .build_swap(&AnySnapshot::PumpCurve(self.curve.clone()), quote, ctx)
            .expect("build")
    }

    /// Give `user` SOL, `base` tokens and `quote` quote tokens, and complete
    /// the buyback recipient's quote account on token-quoted curves.
    fn fund(&self, vm: &mut Vm, user: &Pubkey, base: u64, quote: u64) {
        let ctx = self.context_for(*user);
        vm.svm
            .airdrop(&harness::to_address(user), 10_000_000_000)
            .expect("airdrop");
        vm.fund_token_account(
            &ctx.user_base_account,
            &self.curve.base_mint,
            user,
            base,
            &self.curve.base_token_program,
            false,
        );
        if self.is_sol() {
            return;
        }
        vm.fund_token_account(
            &ctx.user_quote_account,
            &self.curve.quote_mint,
            user,
            quote,
            &self.curve.quote_token_program,
            false,
        );
        let buyback = self.curve.buyback_fee_recipients[0];
        let ata = associated_token_account(
            &buyback,
            &self.curve.quote_mint,
            &self.curve.quote_token_program,
        )
        .expect("buyback quote account");
        if vm.svm.get_account(&harness::to_address(&ata)).is_none() {
            vm.fund_token_account(
                &ata,
                &self.curve.quote_mint,
                &buyback,
                0,
                &self.curve.quote_token_program,
                false,
            );
        }
    }

    fn vm(&self, base: u64, quote: u64) -> Vm {
        let mut vm = Vm::new(&self.snapshot);
        self.fund(&mut vm, &self.user, base, quote);
        vm
    }

    /// Execute `built` for the fixture's user and measure what it moved,
    /// checking the lock set on the way.
    fn execute(
        &self,
        vm: &mut Vm,
        built: &SwapInstructions,
    ) -> Result<Moved, Box<FailedTransactionMetadata>> {
        let ctx = self.context_for(self.user);
        let keys: Vec<Pubkey> = built.instructions[0]
            .accounts
            .iter()
            .map(|m| m.pubkey)
            .collect();
        let existed: BTreeSet<Pubkey> = keys
            .iter()
            .filter(|k| {
                vm.svm
                    .get_account(&harness::to_address(k))
                    .is_some_and(|a| a.lamports > 0)
            })
            .copied()
            .collect();
        let before = vm.fingerprint(&keys);
        let lamports_before = vm.lamports(&self.user);
        let base_before = vm
            .token_balance(&ctx.user_base_account)
            .expect("base account");
        let quote_before = vm.token_balance(&ctx.user_quote_account);

        let meta: TransactionMetadata = vm
            .send(&built.instructions[0], &self.user)
            .map_err(Box::new)?;
        assert!(
            meta.logs.iter().any(|l| l.contains("Instruction: BuyV2")
                || l.contains("Instruction: SellV2")
                || l.contains("Instruction: BuyExactQuoteInV2")),
            "{}: the program ran a v2 trade path",
            self.file
        );

        let written = changed(&before, &vm.fingerprint(&keys));
        let undeclared = undeclared_writes(&built.lock_set, &written, &self.user);
        assert!(
            undeclared.is_empty(),
            "{}: accounts written without being declared writable: {undeclared:?}",
            self.file
        );
        assert!(
            written.contains(&self.curve.curve),
            "{}: the curve must have been written",
            self.file
        );

        let quote_out = if self.is_sol() {
            // Accounts the swap created were paid for by the trader.
            let created_rent: u64 = keys
                .iter()
                .filter(|k| !existed.contains(k))
                .map(|k| vm.lamports(k))
                .sum();
            i128::from(lamports_before)
                - i128::from(vm.lamports(&self.user))
                - i128::from(TX_FEE)
                - i128::from(created_rent)
        } else {
            i128::from(quote_before.expect("quote account"))
                - i128::from(
                    vm.token_balance(&ctx.user_quote_account)
                        .expect("quote account"),
                )
        };
        let base_in = i128::from(
            vm.token_balance(&ctx.user_base_account)
                .expect("base account"),
        ) - i128::from(base_before);
        Ok(Moved { quote_out, base_in })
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
    let user = recorded[USER];
    let ctx = fixture.context_for(user);
    let tokens = fixture.curve.state.real_token_reserves / 1_000;
    let built = fixture.build(
        &fixture.quote(Side::Buy, SwapAmount::ExactOut(tokens), 50),
        &ctx,
    );
    let ours: Vec<Pubkey> = built.instructions[0]
        .accounts
        .iter()
        .map(|m| m.pubkey)
        .collect();
    assert_eq!(ours.len(), recorded.len(), "{file}: account count");
    for (i, (a, b)) in ours.iter().zip(&recorded).enumerate() {
        if matches!(i, FEE_RECIPIENT | FEE_RECIPIENT_ATA | BUYBACK | BUYBACK_ATA) {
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
    // Recipients rotate: the recorded ones must be permitted ones, with
    // their accounts derived the way the builder derives them.
    let quote_ata = |owner: &Pubkey| {
        associated_token_account(
            owner,
            &fixture.curve.quote_mint,
            &fixture.curve.quote_token_program,
        )
        .expect("ata")
    };
    assert!(
        fixture
            .curve
            .fee_recipients
            .contains(&recorded[FEE_RECIPIENT]),
        "{file}: recorded fee recipient"
    );
    assert_eq!(
        recorded[FEE_RECIPIENT_ATA],
        quote_ata(&recorded[FEE_RECIPIENT]),
        "{file}: fee recipient account"
    );
    assert!(
        fixture
            .curve
            .buyback_fee_recipients
            .contains(&recorded[BUYBACK]),
        "{file}: recorded buyback recipient"
    );
    assert_eq!(
        recorded[BUYBACK_ATA],
        quote_ata(&recorded[BUYBACK]),
        "{file}: buyback account"
    );
    assert_eq!(ours[FEE_RECIPIENT_ATA], quote_ata(&ours[FEE_RECIPIENT]));
    assert_eq!(ours[BUYBACK_ATA], quote_ata(&ours[BUYBACK]));
}

fn buys_and_sells_fill_the_quoted_amounts(file: &'static str) {
    let fixture = fixture(file);
    let tokens = fixture.curve.state.real_token_reserves / 1_000;

    // buy_v2: exact tokens out, quote in bounded.
    let quote = fixture.quote(Side::Buy, SwapAmount::ExactOut(tokens), 50);
    let built = fixture.build(&quote, &fixture.context_for(fixture.user));
    let mut vm = fixture.vm(0, quote.amount_in.raw() * 2);
    let moved = fixture.execute(&mut vm, &built).unwrap_or_else(|e| {
        panic!(
            "{file}: buy_v2 failed: {:?}\n{}",
            e.err,
            e.meta.logs.join("\n")
        )
    });
    assert_eq!(
        moved,
        Moved {
            quote_out: i128::from(quote.amount_in.raw()),
            base_in: i128::from(quote.amount_out.raw()),
        },
        "{file}: buy_v2 moved a different amount than quoted"
    );

    // buy_exact_quote_in_v2: exact spend, tokens out bounded.
    let spend = quote.amount_in.raw();
    let quote = fixture.quote(Side::Buy, SwapAmount::ExactIn(spend), 50);
    let built = fixture.build(&quote, &fixture.context_for(fixture.user));
    let mut vm = fixture.vm(0, spend * 2);
    let moved = fixture.execute(&mut vm, &built).unwrap_or_else(|e| {
        panic!(
            "{file}: buy_exact_quote_in_v2 failed: {:?}\n{}",
            e.err,
            e.meta.logs.join("\n")
        )
    });
    assert_eq!(
        moved,
        Moved {
            quote_out: i128::from(quote.amount_in.raw()),
            base_in: i128::from(quote.amount_out.raw()),
        },
        "{file}: buy_exact_quote_in_v2 moved a different amount than quoted"
    );

    // sell_v2: exact tokens in, quote out bounded. Sold back into the VM
    // the last buy left behind, quoted from the curve state read from it:
    // a curve can hold too little real quote to buy back tokens that were
    // never sold into it (the token-quoted snapshot holds 66 units).
    let mut fixture = fixture;
    let curve_account = vm
        .svm
        .get_account(&harness::to_address(&fixture.curve.curve))
        .expect("curve");
    fixture.curve.state =
        layout::decode_bonding_curve(&curve_account.data).expect("curve after the buy");
    let sell_tokens = moved
        .base_in
        .try_into()
        .map(|t: u64| t / 2)
        .expect("tokens bought");
    let quote = fixture.quote(Side::Sell, SwapAmount::ExactIn(sell_tokens), 50);
    let built = fixture.build(&quote, &fixture.context_for(fixture.user));
    let moved = fixture.execute(&mut vm, &built).unwrap_or_else(|e| {
        panic!(
            "{file}: sell_v2 failed: {:?}\n{}",
            e.err,
            e.meta.logs.join("\n")
        )
    });
    assert_eq!(
        moved,
        Moved {
            quote_out: -i128::from(quote.amount_out.raw()),
            base_in: -i128::from(quote.amount_in.raw()),
        },
        "{file}: sell_v2 moved a different amount than quoted"
    );
}

fn a_stale_quote_fails_on_chain(file: &'static str) {
    let fixture = fixture(file);
    let tokens = fixture.curve.state.real_token_reserves / 1_000;
    let quote = fixture.quote(Side::Buy, SwapAmount::ExactOut(tokens), 50);
    let built = fixture.build(&quote, &fixture.context_for(fixture.user));

    // Another trader buys a large amount first, moving the price.
    let mover = Pubkey::new([21; 32]);
    let big = fixture.curve.state.real_token_reserves / 5;
    let mover_quote = fixture.quote(Side::Buy, SwapAmount::ExactOut(big), 10_000);
    let mover_built = fixture.build(&mover_quote, &fixture.context_for(mover));

    let mut vm = fixture.vm(0, quote.amount_in.raw() * 2);
    fixture.fund(&mut vm, &mover, 0, mover_quote.amount_in.raw() * 2);
    if fixture.is_sol() {
        vm.svm
            .airdrop(
                &harness::to_address(&mover),
                mover_quote.amount_in.raw() * 2,
            )
            .expect("airdrop");
    }
    vm.send(&mover_built.instructions[0], &mover)
        .unwrap_or_else(|e| {
            panic!(
                "{file}: the mover's buy failed: {:?}\n{}",
                e.err,
                e.meta.logs.join("\n")
            )
        });

    let ctx = fixture.context_for(fixture.user);
    let base_before = vm.token_balance(&ctx.user_base_account);
    let result = vm.send(&built.instructions[0], &fixture.user);
    assert_eq!(
        custom_error(&result),
        Some(TOO_MUCH_SOL_REQUIRED),
        "{file}: a stale quote must trip the program's slippage guard, got {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
    assert_eq!(
        vm.token_balance(&ctx.user_base_account),
        base_before,
        "{file}: a rejected swap must not move the trader's tokens"
    );
    assert_eq!(
        pump::program_error(TOO_MUCH_SOL_REQUIRED).map(|(class, _)| class),
        Some(FailureClass::SlippageExceeded)
    );
}

#[test]
fn sol_curve_account_order_matches_the_recorded_instruction() {
    account_order_matches_the_recorded_instruction(SOL);
}

#[test]
fn token_curve_account_order_matches_the_recorded_instruction() {
    account_order_matches_the_recorded_instruction(TOKEN);
}

#[test]
fn sol_curve_buys_and_sells_fill_the_quoted_amounts() {
    buys_and_sells_fill_the_quoted_amounts(SOL);
}

#[test]
fn token_curve_buys_and_sells_fill_the_quoted_amounts() {
    buys_and_sells_fill_the_quoted_amounts(TOKEN);
}

#[test]
fn sol_curve_stale_quote_fails_on_chain() {
    a_stale_quote_fails_on_chain(SOL);
}

#[test]
fn token_curve_stale_quote_fails_on_chain() {
    a_stale_quote_fails_on_chain(TOKEN);
}

/// Buying the curve's last real tokens. The adapter refuses more than the
/// curve holds; this is the program's evidence for that choice: exactly the
/// real reserves fill at exactly the quoted cost (completing the curve),
/// while the same instruction for more fails with `NotEnoughTokensToBuy`.
fn buying_past_the_real_reserves_is_refused_like_the_program(file: &'static str) {
    let fixture = fixture(file);
    let real = fixture.curve.state.real_token_reserves;
    let over = real + 1_000_000;
    let refused = pump::PumpAdapter.quote(
        &AnySnapshot::PumpCurve(fixture.curve.clone()),
        &QuoteRequest {
            side: Side::Buy,
            amount: SwapAmount::ExactOut(over),
            slippage_bps: 50,
        },
    );
    assert!(
        matches!(
            refused,
            Err(tool_adapters::QuoteError::InsufficientLiquidity(_))
        ),
        "{file}: the adapter must refuse more tokens than the curve holds, got {refused:?}"
    );

    let quote = fixture.quote(Side::Buy, SwapAmount::ExactOut(real), 50);
    let built = fixture.build(&quote, &fixture.context_for(fixture.user));
    let funding = quote.amount_in.raw() * 2;
    let mut vm = fixture.vm(0, funding);
    if fixture.is_sol() {
        vm.svm
            .airdrop(&harness::to_address(&fixture.user), funding)
            .expect("airdrop");
    }
    let moved = fixture.execute(&mut vm, &built).unwrap_or_else(|e| {
        panic!(
            "{file}: buying the last real tokens failed: {:?}\n{}",
            e.err,
            e.meta.logs.join("\n")
        )
    });
    assert_eq!(
        moved,
        Moved {
            quote_out: i128::from(quote.amount_in.raw()),
            base_in: i128::from(real),
        },
        "{file}: buying the last real tokens moved a different amount than quoted"
    );

    // The same instruction asking for more, with an unbounded maximum so
    // only the token check can stop it, on a fresh VM.
    let mut over_ix = built.instructions[0].clone();
    over_ix.data[8..16].copy_from_slice(&over.to_le_bytes());
    over_ix.data[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
    let mut vm = fixture.vm(0, funding);
    if fixture.is_sol() {
        vm.svm
            .airdrop(&harness::to_address(&fixture.user), funding)
            .expect("airdrop");
    }
    let result = vm.send(&over_ix, &fixture.user);
    assert_eq!(
        custom_error(&result),
        Some(NOT_ENOUGH_TOKENS_TO_BUY),
        "{file}: the program must refuse more tokens than the curve holds, got {:?}",
        result.as_ref().err().map(|e| &e.err)
    );
}

#[test]
fn sol_curve_buying_past_the_real_reserves_is_refused_like_the_program() {
    buying_past_the_real_reserves_is_refused_like_the_program(SOL);
}

#[test]
fn token_curve_buying_past_the_real_reserves_is_refused_like_the_program() {
    buying_past_the_real_reserves_is_refused_like_the_program(TOKEN);
}
