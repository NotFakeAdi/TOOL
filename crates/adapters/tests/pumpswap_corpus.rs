//! PumpSwap against recorded mainnet transactions.
//!
//! The events carry pre-trade pool reserves, so each trade is quoted from the
//! state the program itself priced against, and the result must equal what
//! the chain did to the base unit — both against the event's own numbers and,
//! independently, against the transaction's balance changes: the pool's two
//! vaults, the protocol fee recipient, the buyback recipient and the
//! coin-creator vault.

mod support;

use std::collections::BTreeMap;

use tool_adapters::pumpswap::layout::TradeInstruction;
use tool_adapters::pumpswap::pool::{PoolFees, PoolSnapshot};
use tool_adapters::pumpswap::{self, DecodedTrade};
use tool_adapters::token_safety::{SafetyVerdict, Tristate};
use tool_adapters::{Observed, ProtocolAdapter, keys};
use tool_chain_tx::pubkey_to_base58;
use tool_types::{Pubkey, Slot};

use support::{Recorded, load_protocol, token_delta};

fn snapshot_before(trade: &DecodedTrade, slot: Slot) -> PoolSnapshot {
    let e = &trade.event;
    let mut state = tool_adapters::pumpswap::layout::Pool {
        index: 0,
        creator: Pubkey::default(),
        base_mint: trade.accounts.base_mint,
        quote_mint: trade.accounts.quote_mint,
        base_token_account: trade.accounts.pool_base_account,
        quote_token_account: trade.accounts.pool_quote_account,
        lp_supply: 0,
        coin_creator: e.coin_creator,
        is_mayhem_mode: false,
        is_cashback_coin: false,
        virtual_quote_reserves: e.virtual_quote_reserves,
        creator_fee_bps: 0,
        can_edit_creator_fee: false,
        is_holder_reward: false,
    };
    state.base_mint = trade.accounts.base_mint;
    PoolSnapshot {
        pool: trade.accounts.pool,
        state,
        base_reserve: e.pool_base_reserves,
        quote_reserve: e.pool_quote_reserves,
        base_decimals: trade.base_decimals,
        quote_decimals: trade.quote_decimals,
        // The rates the program says it charged; resolution from the fee
        // accounts is tested separately against real accounts.
        fees: PoolFees {
            lp_bps: e.lp_fee_basis_points,
            protocol_bps: e.protocol_fee_basis_points,
            creator_bps: e.coin_creator_fee_basis_points,
            buyback_share_bps: e.buyback_fee_basis_points,
        },
        base_safety: SafetyVerdict {
            sellable: Tristate::Yes,
            blocks: Vec::new(),
            unknown: Vec::new(),
            risks: Vec::new(),
        },
        buys_disabled: false,
        sells_disabled: false,
        slot,
        protocol_fee_recipients: Vec::new(),
        buyback_fee_recipients: Vec::new(),
        base_token_program: keys::TOKEN_PROGRAM,
        quote_token_program: keys::TOKEN_PROGRAM,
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
    boosted_pools: usize,
    mismatches: Vec<String>,
    failures_amm: BTreeMap<String, usize>,
    failures_elsewhere: usize,
}

fn instruction_name(ix: &TradeInstruction) -> &'static str {
    match ix {
        TradeInstruction::Buy { .. } => "buy",
        TradeInstruction::BuyExactQuoteIn { .. } => "buy_exact_quote_in",
        TradeInstruction::Sell { .. } => "sell",
    }
}

fn check_trade(rec: &Recorded, trade: &DecodedTrade, isolated: bool, tally: &mut Tally) {
    let snapshot = snapshot_before(trade, rec.tx.slot);
    let e = &trade.event;
    let name = instruction_name(&trade.instruction);
    *tally.by_instruction.entry(name).or_default() += 1;
    if e.virtual_quote_reserves != 0 {
        tally.boosted_pools += 1;
    }

    let fill = match trade.instruction {
        TradeInstruction::Buy { base_out, .. } => snapshot.buy_exact_base(base_out),
        TradeInstruction::Sell { base_in, .. } => snapshot.sell_exact_base(base_in),
        TradeInstruction::BuyExactQuoteIn { spendable, .. } => snapshot.buy_exact_quote(spendable),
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

    // `quote_amount` means different things per instruction, established
    // from the corpus: for `buy` and `sell` it is the curve amount before
    // fees, but for `buy_exact_quote_in` it is the trader's gross spend
    // (net + lp + protocol + creator equals `spendable` exactly in all 71
    // recorded cases).
    let event_quote = match trade.instruction {
        TradeInstruction::BuyExactQuoteIn { .. } => fill.quote_amount + fill.total_fee(),
        _ => fill.quote_amount,
    };
    let got = (
        fill.base_amount,
        event_quote,
        fill.lp_fee,
        fill.protocol_fee,
        fill.buyback_fee,
        fill.creator_fee,
    );
    let want = (
        e.base_amount,
        e.quote_amount,
        e.lp_fee,
        e.protocol_fee,
        e.buyback_fee,
        e.coin_creator_fee,
    );
    if got != want {
        tally.mismatches.push(format!(
            "{} {name} {:?}: quote (base, quote, lp, protocol, buyback, creator) = {got:?}, event = {want:?}; pre-state base={} quote={} boost={} bps=({}, {}, {}, {})",
            rec.signature,
            trade.instruction,
            e.pool_base_reserves,
            e.pool_quote_reserves,
            e.virtual_quote_reserves,
            e.lp_fee_basis_points,
            e.protocol_fee_basis_points,
            e.coin_creator_fee_basis_points,
            e.buyback_fee_basis_points,
        ));
        return;
    }
    tally.exact_event += 1;

    // What the trader paid or received.
    let trader_quote = if e.is_buy {
        fill.quote_amount + fill.total_fee()
    } else {
        fill.quote_amount - fill.total_fee()
    };
    // `user_quote_amount` mirrors `quote_amount`: for `buy` and `sell` it is
    // the trader's gross/net side, while for `buy_exact_quote_in` the two
    // fields are the other way round (`quote_amount` = gross spend,
    // `user_quote_amount` = the net that reached the curve). Both readings
    // are checked, so a change in either field's meaning fails the test.
    let (want_trader_side, want_curve_side) = match trade.instruction {
        TradeInstruction::BuyExactQuoteIn { .. } => (e.quote_amount, e.user_quote_amount),
        _ => (e.user_quote_amount, e.quote_amount),
    };
    if trader_quote != want_trader_side || fill.quote_amount != want_curve_side {
        tally.mismatches.push(format!(
            "{} {name}: trader side {trader_quote} vs event {want_trader_side}, curve side {} vs event {want_curve_side}",
            rec.signature, fill.quote_amount
        ));
    }
    let guard_ok = match trade.instruction {
        TradeInstruction::Buy { max_quote, .. } => trader_quote <= max_quote,
        TradeInstruction::Sell { min_quote, .. } => trader_quote >= min_quote,
        TradeInstruction::BuyExactQuoteIn {
            spendable,
            min_base,
        } => trader_quote <= spendable && fill.base_amount >= min_base,
    };
    if !guard_ok {
        tally.mismatches.push(format!(
            "{} {name}: executed trade violates its own guard",
            rec.signature
        ));
    }

    if !isolated {
        tally.chain_delta_not_isolated += 1;
        return;
    }
    let tx = &rec.tx;
    let sign = if e.is_buy { 1i128 } else { -1 };
    let mut failures = Vec::new();
    fn expect(failures: &mut Vec<String>, what: &str, got: Option<i128>, want: i128) {
        if got != Some(want) {
            failures.push(format!("{what}: chain {got:?}, quote {want}"));
        }
    }
    expect(
        &mut failures,
        "pool base vault",
        token_delta(tx, &trade.accounts.pool_base_account),
        -sign * i128::from(fill.base_amount),
    );
    // The LP fee stays in the pool: the vault moves by raw + lp on a buy and
    // raw - lp on a sell.
    let vault_quote = i128::from(fill.quote_amount) + sign * i128::from(fill.lp_fee);
    expect(
        &mut failures,
        "pool quote vault",
        token_delta(tx, &trade.accounts.pool_quote_account),
        sign * vault_quote,
    );
    // The protocol fee is split: the recipient's own account receives the
    // remainder and the buyback share goes to one of the accounts the
    // instruction passed after the named ones (their order varies, so the
    // test asks "did some passed account receive exactly this", never "the
    // last one did").
    let protocol_net = i128::from(fill.protocol_fee - fill.buyback_fee);
    let recipient_delta = token_delta(tx, &trade.accounts.protocol_fee_recipient_token_account);
    if fill.buyback_fee == 0 {
        expect(
            &mut failures,
            "protocol fee recipient",
            recipient_delta,
            protocol_net,
        );
    } else if recipient_delta == Some(protocol_net + i128::from(fill.buyback_fee)) {
        // One account received both halves.
    } else {
        expect(
            &mut failures,
            "protocol fee recipient",
            recipient_delta,
            protocol_net,
        );
        let buyback = i128::from(fill.buyback_fee);
        let found = trade
            .accounts
            .extra_accounts
            .iter()
            .any(|a| token_delta(tx, a) == Some(buyback));
        if !found {
            failures.push(format!(
                "buyback share {buyback} reached none of the {} extra accounts",
                trade.accounts.extra_accounts.len()
            ));
        }
    }
    if fill.creator_fee > 0 {
        expect(
            &mut failures,
            "coin creator vault",
            token_delta(tx, &trade.accounts.coin_creator_vault_ata),
            i128::from(fill.creator_fee),
        );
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
fn every_recorded_pumpswap_trade_reconstructs_to_the_base_unit() {
    let corpus = load_protocol("pumpswap");
    let adapter = pumpswap::PumpSwapAdapter;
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
                    if f.program == keys::PUMP_AMM_PROGRAM {
                        assert!(
                            f.name.is_some(),
                            "{}: PumpSwap's own error {:?} is not in the adapter's table",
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
            pumpswap::decode_trades(&rec.tx).unwrap_or_else(|e| panic!("{}: {e}", rec.signature));
        let mut per_pool: BTreeMap<Pubkey, usize> = BTreeMap::new();
        for trade in &trades {
            *per_pool.entry(trade.accounts.pool).or_default() += 1;
        }
        for trade in &trades {
            tally.trades += 1;
            check_trade(rec, trade, per_pool[&trade.accounts.pool] == 1, &mut tally);
        }
        let observed = adapter.decode_transaction(&rec.tx).unwrap();
        let swaps = observed
            .iter()
            .filter(|o| matches!(o, Observed::Swap(_)))
            .count();
        // Normalized swaps are the user trades plus boosts, which also move
        // pool reserves; both are reconstructed exactly (boosts in
        // `every_recorded_boost_reconstructs_to_the_base_unit`).
        let boosts =
            pumpswap::decode_boosts(&rec.tx).unwrap_or_else(|e| panic!("{}: {e}", rec.signature));
        assert_eq!(
            swaps,
            trades.len() + boosts.len(),
            "{}: normalized swaps differ from decoded trades and boosts",
            rec.signature
        );
    }

    println!("pumpswap corpus: {tally:#?}");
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

/// The builder's trailer rule (`pool_v2` only when the base mint is not WSOL)
/// must match what succeeded on mainnet: no recorded WSOL-base trade passed
/// `pool_v2`, and recorded trades on other pools did pass it.
#[test]
fn the_pool_v2_trailer_rule_matches_recorded_trades() {
    let corpus = load_protocol("pumpswap");
    // (base is WSOL, pool_v2 passed) -> trades
    let mut seen: BTreeMap<(bool, bool), usize> = BTreeMap::new();
    for rec in corpus.iter().filter(|r| !r.tx.failed()) {
        let trades =
            pumpswap::decode_trades(&rec.tx).unwrap_or_else(|e| panic!("{}: {e}", rec.signature));
        for trade in trades {
            let (pool_v2, _) = tool_adapters::pda::find_program_address(
                &[b"pool-v2", trade.accounts.base_mint.as_bytes()],
                &keys::PUMP_AMM_PROGRAM,
            )
            .expect("pool_v2");
            let passed = trade.accounts.extra_accounts.first() == Some(&pool_v2);
            let wsol_base = trade.accounts.base_mint == keys::WSOL_MINT;
            assert_eq!(
                pumpswap::build::needs_pool_v2(&trade.accounts.base_mint),
                !wsol_base,
                "the rule is keyed on the base mint"
            );
            if wsol_base {
                assert!(
                    !passed,
                    "{}: a WSOL-base trade succeeded with pool_v2, contradicting the builder",
                    rec.signature
                );
            }
            *seen.entry((wsol_base, passed)).or_default() += 1;
        }
    }
    println!("pool_v2 trailer forms (wsol_base, passed): {seen:?}");
    assert!(
        seen.get(&(true, false)).copied().unwrap_or(0) > 0,
        "no WSOL-base trades recorded"
    );
    assert!(
        seen.get(&(false, true)).copied().unwrap_or(0) > 0,
        "no recorded trade passed pool_v2"
    );
}

/// `boost_buy_and_burn` moves pool reserves like a buy, so it must
/// reconstruct exactly too: priced from the event's pre-trade reserves with
/// no fees, and matched against both the event and the pool's vaults.
#[test]
fn every_recorded_boost_reconstructs_to_the_base_unit() {
    let corpus = load_protocol("pumpswap");
    let adapter = pumpswap::PumpSwapAdapter;
    let mut boosts = 0;
    let mut mismatches = Vec::new();
    for rec in corpus.iter().filter(|r| !r.tx.failed()) {
        let decoded =
            pumpswap::decode_boosts(&rec.tx).unwrap_or_else(|e| panic!("{}: {e}", rec.signature));
        for boost in &decoded {
            boosts += 1;
            let e = &boost.event;
            let snapshot = PoolSnapshot {
                pool: boost.pool,
                state: tool_adapters::pumpswap::layout::Pool {
                    index: 0,
                    creator: Pubkey::default(),
                    base_mint: boost.base_mint,
                    quote_mint: boost.quote_mint,
                    base_token_account: boost.pool_base_account,
                    quote_token_account: boost.pool_quote_account,
                    lp_supply: 0,
                    coin_creator: e.coin_creator,
                    is_mayhem_mode: false,
                    is_cashback_coin: false,
                    virtual_quote_reserves: e.virtual_quote_reserves,
                    creator_fee_bps: 0,
                    can_edit_creator_fee: false,
                    is_holder_reward: false,
                },
                base_reserve: e.pool_base_reserves,
                quote_reserve: e.pool_quote_reserves,
                base_decimals: boost.base_decimals,
                quote_decimals: boost.quote_decimals,
                fees: PoolFees {
                    lp_bps: 0,
                    protocol_bps: 0,
                    creator_bps: 0,
                    buyback_share_bps: 0,
                },
                base_safety: SafetyVerdict {
                    sellable: Tristate::Yes,
                    blocks: Vec::new(),
                    unknown: Vec::new(),
                    risks: Vec::new(),
                },
                buys_disabled: false,
                sells_disabled: false,
                slot: rec.tx.slot,
                protocol_fee_recipients: Vec::new(),
                buyback_fee_recipients: Vec::new(),
                base_token_program: keys::TOKEN_PROGRAM,
                quote_token_program: keys::TOKEN_PROGRAM,
            };
            let fill = snapshot
                .buy_exact_quote(boost.quote_amount_in)
                .expect("boost quote");
            let got = (fill.base_amount, fill.quote_amount, fill.total_fee());
            let want = (e.base_amount, e.user_quote_amount, 0);
            if got != want {
                mismatches.push(format!(
                    "{}: (base, quote, fees) quoted {got:?}, event {want:?}",
                    rec.signature
                ));
                continue;
            }
            let base_delta = token_delta(&rec.tx, &boost.pool_base_account);
            let quote_delta = token_delta(&rec.tx, &boost.pool_quote_account);
            if base_delta != Some(-i128::from(e.base_amount))
                || quote_delta != Some(i128::from(e.user_quote_amount))
            {
                mismatches.push(format!(
                    "{}: vault deltas base {base_delta:?} quote {quote_delta:?}, event base {} quote {}",
                    rec.signature, e.base_amount, e.user_quote_amount
                ));
            }
            let observed = adapter.decode_transaction(&rec.tx).expect("decodes");
            let seen = observed.iter().any(|o| matches!(o, Observed::Swap(s) if s.position == boost.position && s.base_amount.raw() == e.base_amount));
            if !seen {
                mismatches.push(format!("{}: boost not observed as a swap", rec.signature));
            }
        }
    }
    println!("pumpswap boosts reconstructed: {boosts}");
    assert!(
        mismatches.is_empty(),
        "{} mismatches:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
    assert!(boosts >= 1, "no recorded boost to reconstruct");
}
