//! pump.fun against recorded mainnet transactions.
//!
//! For every trade in the corpus this reconstructs the curve immediately
//! before the trade, quotes the trader's own request with the adapter, and
//! requires **base-unit equality** with what the chain did:
//!
//! - with the program's `TradeEvent` (tokens, pre-fee quote, protocol fee,
//!   buyback share, creator fee), and
//! - independently of the event, with the transaction's balance changes:
//!   the curve's lamports and token account, the fee recipient, the buyback
//!   recipient and the creator vault.
//!
//! A mismatch fails the test with every detail printed. It is never skipped:
//! if one appears, the evidence decides whether the adapter or the
//! expectation is wrong.

mod support;

use std::collections::BTreeMap;

use tool_adapters::pump::curve::{CurveFees, CurveSnapshot};
use tool_adapters::pump::layout::{BondingCurve, TradeInstruction};
use tool_adapters::pump::{self, DecodedTrade};
use tool_adapters::token_safety::{SafetyVerdict, Tristate};
use tool_adapters::{Observed, ProtocolAdapter, keys};
use tool_chain_tx::pubkey_to_base58;
use tool_types::{Pubkey, Slot};

use support::{Recorded, lamport_delta, load_protocol, token_delta};

fn snapshot_before(trade: &DecodedTrade, tx_slot: Slot) -> CurveSnapshot {
    let (vt, vq, rt, rq) = trade.pre_trade_reserves().expect("pre-trade reserves");
    let e = &trade.event;
    CurveSnapshot {
        curve: trade.accounts.curve,
        base_mint: trade.accounts.mint,
        quote_mint: trade.quote_mint(),
        base_decimals: trade.base_decimals,
        quote_decimals: trade.quote_decimals,
        state: BondingCurve {
            virtual_token_reserves: vt,
            virtual_quote_reserves: vq,
            real_token_reserves: rt,
            real_quote_reserves: rq,
            token_total_supply: 0,
            complete: false,
            creator: e.creator,
            is_mayhem_mode: e.mayhem_mode,
            is_cashback_coin: false,
            quote_mint: e.quote_mint,
            creator_fee_bps: 0,
            can_edit_creator_fee: false,
            is_holder_reward: false,
        },
        // The rates the program says it charged; tier selection from the
        // fee accounts is tested separately against real accounts.
        fees: CurveFees {
            protocol_bps: e.fee_basis_points,
            creator_bps: e.creator_fee_basis_points,
            buyback_share_bps: e.buyback_fee_basis_points,
        },
        base_safety: SafetyVerdict {
            sellable: Tristate::Yes,
            blocks: Vec::new(),
            unknown: Vec::new(),
            risks: Vec::new(),
        },
        base_token_program: keys::TOKEN_2022_PROGRAM,
        quote_token_program: keys::TOKEN_PROGRAM,
        slot: tx_slot,
        fee_recipients: Vec::new(),
        buyback_fee_recipients: Vec::new(),
    }
}

#[derive(Default, Debug)]
struct Tally {
    transactions: usize,
    succeeded: usize,
    failed: usize,
    trades: usize,
    exact_event: usize,
    exact_chain_deltas: usize,
    chain_delta_not_isolated: usize,
    by_instruction: BTreeMap<&'static str, usize>,
    /// Fee-free trades executed through the Mayhem program (the protocol's
    /// privileged agent). Decoded and balance-checked, not quotable.
    privileged_mayhem_agent: usize,
    /// Rent-exempt top-ups paid into creator vaults that did not exist.
    creator_vault_rent_top_ups: Vec<i128>,
    mismatches: Vec<String>,
    failures_pump: BTreeMap<String, usize>,
    failures_elsewhere: usize,
}

fn instruction_name(ix: &TradeInstruction) -> &'static str {
    match ix {
        TradeInstruction::Buy { .. } => "buy",
        TradeInstruction::BuyExactSolIn { .. } => "buy_exact_sol_in",
        TradeInstruction::Sell { .. } => "sell",
        TradeInstruction::BuyV2 { .. } => "buy_v2",
        TradeInstruction::SellV2 { .. } => "sell_v2",
        TradeInstruction::BuyExactQuoteInV2 { .. } => "buy_exact_quote_in_v2",
    }
}

/// The Mayhem agent's trades: invoked by the Mayhem program, fee-free, on
/// mayhem-mode curves. In the recorded corpus all 14 such trades come from
/// one address through `MAyhSm…` and none follows the public curve formula
/// on the reported reserves, while every public trade on the same mayhem
/// coins does. No published source documents the agent's pricing, so these
/// are decoded (their amounts are chain facts, checked against balances
/// below) but not quoted.
fn is_privileged_mayhem_trade(trade: &DecodedTrade) -> bool {
    trade.caller == Some(keys::PUMP_MAYHEM_PROGRAM)
        && trade.event.mayhem_mode
        && trade.event.fee_basis_points == 0
}

fn check_decoded_amounts_against_balances(rec: &Recorded, trade: &DecodedTrade, tally: &mut Tally) {
    let e = &trade.event;
    let sign = if e.is_buy { 1 } else { -1 };
    let curve = lamport_delta(&rec.tx, &trade.accounts.curve);
    let tokens = token_delta(&rec.tx, &trade.accounts.curve_base_account);
    if curve != Some(sign * i128::from(e.quote_amount))
        || tokens != Some(-sign * i128::from(e.token_amount))
    {
        tally.mismatches.push(format!(
            "{} privileged trade: decoded amounts disagree with balances (curve lamports {curve:?}, tokens {tokens:?})",
            rec.signature
        ));
    }
}

fn check_trade(rec: &Recorded, trade: &DecodedTrade, isolated: bool, tally: &mut Tally) {
    let snapshot = snapshot_before(trade, rec.tx.slot);
    let e = &trade.event;
    let name = instruction_name(&trade.instruction);
    *tally.by_instruction.entry(name).or_default() += 1;

    if is_privileged_mayhem_trade(trade) {
        tally.privileged_mayhem_agent += 1;
        if isolated {
            check_decoded_amounts_against_balances(rec, trade, tally);
        }
        return;
    }

    let fill = match trade.instruction {
        TradeInstruction::Buy { amount, .. } | TradeInstruction::BuyV2 { amount, .. } => {
            snapshot.buy_exact_tokens(amount)
        }
        TradeInstruction::Sell { amount, .. } | TradeInstruction::SellV2 { amount, .. } => {
            snapshot.sell_exact_tokens(amount)
        }
        TradeInstruction::BuyExactSolIn { spendable, .. }
        | TradeInstruction::BuyExactQuoteInV2 { spendable, .. } => {
            snapshot.buy_exact_quote(spendable)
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

    let got = (
        fill.tokens,
        fill.quote,
        fill.protocol_fee,
        fill.buyback_fee,
        fill.creator_fee,
    );
    let want = (
        e.token_amount,
        e.quote_amount,
        e.fee,
        e.buyback_fee,
        e.creator_fee,
    );
    if got == want {
        tally.exact_event += 1;
    } else {
        tally.mismatches.push(format!(
            "{} {name} {:?}: quote (tokens, quote, protocol, buyback, creator) = {got:?}, event = {want:?}; pre-state vt={} vq={} rt={} bps=({}, {}, {})",
            rec.signature,
            trade.instruction,
            snapshot.state.virtual_token_reserves,
            snapshot.state.virtual_quote_reserves,
            snapshot.state.real_token_reserves,
            snapshot.fees.protocol_bps,
            snapshot.fees.creator_bps,
            snapshot.fees.buyback_share_bps,
        ));
        return;
    }

    // Guards the trader set must hold for a trade that executed.
    let paid_or_received = if e.is_buy {
        u128::from(fill.quote) + u128::from(fill.total_fee())
    } else {
        u128::from(fill.quote) - u128::from(fill.total_fee())
    };
    let guard_ok = match trade.instruction {
        TradeInstruction::Buy { max_quote, .. } | TradeInstruction::BuyV2 { max_quote, .. } => {
            paid_or_received <= u128::from(max_quote)
        }
        TradeInstruction::Sell { min_quote, .. } | TradeInstruction::SellV2 { min_quote, .. } => {
            paid_or_received >= u128::from(min_quote)
        }
        TradeInstruction::BuyExactSolIn {
            spendable,
            min_tokens,
        }
        | TradeInstruction::BuyExactQuoteInV2 {
            spendable,
            min_tokens,
        } => fill.tokens >= min_tokens && paid_or_received <= u128::from(spendable),
    };
    if !guard_ok {
        tally.mismatches.push(format!(
            "{} {name}: executed trade violates its own guard",
            rec.signature
        ));
    }

    // Independent of the event: what the balances did.
    if !isolated {
        tally.chain_delta_not_isolated += 1;
        return;
    }
    let tx = &rec.tx;
    let q = i128::from(fill.quote);
    let t = i128::from(fill.tokens);
    let sign = if e.is_buy { 1 } else { -1 };
    let mut failures = Vec::new();
    let mut expect = |what: &str, got: Option<i128>, want: i128| {
        if got != Some(want) {
            failures.push(format!("{what}: chain {got:?}, quote {want}"));
        }
    };
    if trade.is_sol_quoted() {
        expect(
            "curve lamports",
            lamport_delta(tx, &trade.accounts.curve),
            sign * q,
        );
    } else if let Some(quote_account) = trade.accounts.curve_quote_account {
        expect(
            "curve quote tokens",
            token_delta(tx, &quote_account),
            sign * q,
        );
    }
    expect(
        "curve base tokens",
        token_delta(tx, &trade.accounts.curve_base_account),
        -sign * t,
    );
    if trade.is_sol_quoted() {
        let protocol_net = i128::from(fill.protocol_fee - fill.buyback_fee);
        let buyback = i128::from(fill.buyback_fee);
        match trade.accounts.buyback_fee_recipient {
            Some(bb) if bb != trade.accounts.fee_recipient => {
                expect(
                    "fee recipient lamports",
                    lamport_delta(tx, &trade.accounts.fee_recipient),
                    protocol_net,
                );
                expect(
                    "buyback recipient lamports",
                    lamport_delta(tx, &bb),
                    buyback,
                );
            }
            _ => expect(
                "fee recipient lamports",
                lamport_delta(tx, &trade.accounts.fee_recipient),
                protocol_net + buyback,
            ),
        }
        // A creator vault that did not exist is first topped up to the
        // rent-exempt minimum, paid by the trader, then receives the fee
        // (`docs/instructions/BUY.md`: "Rent-exempt top-up if needed").
        // The minimum is not hard-coded: every top-up must be the same
        // constant, reported in the tally.
        let vault = tx.lamports(&trade.accounts.creator_vault);
        let delta = lamport_delta(tx, &trade.accounts.creator_vault);
        match (vault, delta) {
            (Some((0, _)), Some(delta)) if fill.creator_fee > 0 || delta > 0 => {
                let top_up = delta - i128::from(fill.creator_fee);
                if top_up <= 0 {
                    failures.push(format!(
                        "new creator vault received {delta}, no rent top-up above the fee"
                    ));
                } else {
                    tally.creator_vault_rent_top_ups.push(top_up);
                }
            }
            _ => expect(
                "creator vault lamports",
                delta,
                i128::from(fill.creator_fee),
            ),
        }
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

/// Criterion 1 asks for a migration among the decoded transactions. A
/// migration moves a completed curve's liquidity to PumpSwap, so the same
/// transaction must yield a pump `Migration` and a PumpSwap `PoolCreated`,
/// naming the same mint and pool.
#[test]
fn recorded_migrations_decode_on_both_sides() {
    let corpus = load_protocol("pump");
    let pump_adapter = pump::PumpAdapter;
    let amm_adapter = tool_adapters::pumpswap::PumpSwapAdapter;
    let mut migrations = 0;
    for rec in &corpus {
        if rec.tx.failed() {
            continue;
        }
        let observed = pump_adapter.decode_transaction(&rec.tx).unwrap();
        let Some(Observed::Migration {
            base_mint,
            pool,
            to,
            from,
            ..
        }) = observed
            .iter()
            .find(|o| matches!(o, Observed::Migration { .. }))
        else {
            continue;
        };
        migrations += 1;
        assert_eq!(*from, tool_types::ProtocolId::PumpFun);
        assert_eq!(*to, tool_types::ProtocolId::PumpSwap);
        let created = amm_adapter.decode_transaction(&rec.tx).unwrap();
        let pool_created = created
            .iter()
            .find_map(|o| match o {
                Observed::PoolCreated {
                    pool, base_mint, ..
                } => Some((*pool, *base_mint)),
                _ => None,
            })
            .unwrap_or_else(|| {
                panic!(
                    "{}: migration without a PumpSwap pool creation",
                    rec.signature
                )
            });
        assert_eq!(
            Some(pool_created.0),
            *pool,
            "{}: pool differs",
            rec.signature
        );
        assert_eq!(
            pool_created.1, *base_mint,
            "{}: mint differs",
            rec.signature
        );
    }
    println!("pump migrations decoded on both sides: {migrations}");
    assert!(migrations > 0, "the corpus contains no migration");
}

#[test]
fn every_recorded_pump_trade_reconstructs_to_the_base_unit() {
    let corpus = load_protocol("pump");
    let adapter = pump::PumpAdapter;
    let mut tally = Tally::default();

    for rec in &corpus {
        tally.transactions += 1;
        if rec.tx.failed() {
            tally.failed += 1;
            match adapter.classify_failure(&rec.tx) {
                Some(f) => {
                    *tally
                        .failures_pump
                        .entry(format!(
                            "{} {:?} -> {:?}",
                            pubkey_to_base58(&f.program),
                            f.name,
                            f.class
                        ))
                        .or_default() += 1;
                    // Every error pump itself raised must be a code the
                    // adapter knows by name. Its class may legitimately be
                    // `Unknown` (e.g. `Overflow`: never auto-retried).
                    if f.program == keys::PUMP_PROGRAM {
                        assert!(
                            f.name.is_some(),
                            "{}: pump's own error {:?} is not in the adapter's table",
                            rec.signature,
                            f.error
                        );
                    }
                }
                None => tally.failures_elsewhere += 1,
            }
            assert!(
                adapter.decode_transaction(&rec.tx).unwrap().is_empty(),
                "a failed transaction produced market events"
            );
            continue;
        }
        tally.succeeded += 1;
        let trades =
            pump::decode_trades(&rec.tx).unwrap_or_else(|e| panic!("{}: {e}", rec.signature));
        // Balance changes can only be attributed to one trade when no other
        // trade in the transaction touches the same curve.
        let mut per_curve: BTreeMap<Pubkey, usize> = BTreeMap::new();
        for trade in &trades {
            *per_curve.entry(trade.accounts.curve).or_default() += 1;
        }
        for trade in &trades {
            tally.trades += 1;
            check_trade(
                rec,
                trade,
                per_curve[&trade.accounts.curve] == 1,
                &mut tally,
            );
        }
        // The adapter's normalized output agrees with the detailed decode.
        let observed = adapter.decode_transaction(&rec.tx).unwrap();
        let swaps = observed
            .iter()
            .filter(|o| matches!(o, Observed::Swap(_)))
            .count();
        assert_eq!(
            swaps,
            trades.len(),
            "{}: normalized swaps differ from decoded trades",
            rec.signature
        );
    }

    println!("pump corpus: {tally:#?}");
    let mut top_ups = tally.creator_vault_rent_top_ups.clone();
    top_ups.sort_unstable();
    top_ups.dedup();
    assert!(
        top_ups.len() <= 1,
        "creator vault rent top-ups differ: {top_ups:?}"
    );
    assert!(
        tally.mismatches.is_empty(),
        "{} mismatches:\n{}",
        tally.mismatches.len(),
        tally.mismatches.join("\n")
    );
    assert!(
        tally.exact_event >= 50,
        "only {} exact trades; acceptance needs at least 50",
        tally.exact_event
    );
}
