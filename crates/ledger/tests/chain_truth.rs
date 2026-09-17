//! Wallet effects against recorded mainnet transactions.
//!
//! For pump.fun trades on SOL curves and PumpSwap trades on wSOL-quoted
//! pools, the trade value the ledger decodes from balances and system
//! instructions must equal what the program's own trade event says the
//! trader paid or received — two independent readings of one transaction.
//!
//! Selection is by structure, not by outcome: successful transactions whose
//! only top-level programs are compute budget, system transfers to Jito tip
//! accounts, token and ATA programs and pump itself, with a single trade
//! whose trader pays the fee. Accounts the trade creates for others
//! (volume accumulators, creator vaults) are funded by the trader; their new
//! balances, read from the snapshots, are part of what the trade cost.

use std::fs;
use std::path::Path;

use serde_json::Value;
use tool_chain_tx::{ChainTransaction, rpc};
use tool_ledger::{Holdings, WSOL_MINT, reconcile, wallet_effects};
use tool_types::Pubkey;

fn key(text: &str) -> Pubkey {
    tool_chain_tx::pubkey_from_base58(text).unwrap()
}

fn jito_tip_accounts() -> Vec<Pubkey> {
    // getTipAccounts from the Jito mainnet block engine, 2026-09-17.
    [
        "HFqU5x63VTqvQss8hp11i4wVV8bD44PvwucfZ2bU7gRe",
        "Cw8CFyM9FkoMi7K7Crf6HNQqf4uEMzpKw6QNghXLvLkY",
        "DfXygSm4jCyNCybVYYK6DwvWqjKee8pbDmJGcLWNDXjh",
        "ADuUkR4vqLUMWXxW9gh6D6L8pMSawimctcNZ5pGwDcEt",
        "96gYZGLnJYVFmbjzopPSU6QiEV5fGqZNyN9nmNhvrZU5",
        "3AVi9Tg9Uo68tJfuvoKvqKNWKkC5wPdSSdeBnizKZ6jT",
        "ADaUMid9yfUytqMBgopwjb2DTLSokTSzL1zt6iGPaS49",
        "DttWaMuVvTiduZRnguLF7jNxTgiMBZ1hyAumKUiL2KRL",
    ]
    .iter()
    .map(|k| key(k))
    .collect()
}

fn pump_transactions() -> Vec<ChainTransaction> {
    transactions("pump")
}

fn transactions(protocol: &str) -> Vec<ChainTransaction> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/mainnet")
        .join(protocol);
    let mut out: Vec<(String, ChainTransaction)> = Vec::new();
    for corpus in fs::read_dir(root).unwrap() {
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
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    out.into_iter().map(|(_, t)| t).collect()
}

/// One trade to check: trader, the trader's SOL side (negative when paying)
/// and token side, per the program's own event.
struct EventTrade {
    user: Pubkey,
    sol_side: i128,
    token_side: i128,
}

fn isolated(tx: &ChainTransaction, program: Pubkey, tips: &[Pubkey], user: Pubkey) -> bool {
    let allowed_top_level = [
        program,
        tool_adapters::keys::SYSTEM_PROGRAM,
        tool_adapters::keys::TOKEN_PROGRAM,
        tool_adapters::keys::TOKEN_2022_PROGRAM,
        tool_adapters::keys::ASSOCIATED_TOKEN_PROGRAM,
        key("ComputeBudget111111111111111111111111111111"),
    ];
    let top_ok = tx.wire.instructions.iter().all(|ix| {
        let p = tx.account_keys[usize::from(ix.program_id_index)];
        allowed_top_level.contains(&p)
            // Top-level system instructions may only be tips or the trader
            // wrapping SOL into their own wSOL account.
            && (p != tool_adapters::keys::SYSTEM_PROGRAM
                || ix.accounts.get(1).is_some_and(|i| {
                    let to = tx.account_keys[usize::from(*i)];
                    tips.contains(&to)
                        || tx.meta.post_token_balances.iter().any(|b| {
                            tx.account_keys[usize::from(b.account_index)] == to && b.owner == Some(user) && b.mint == WSOL_MINT
                        })
                }))
    });
    !tx.failed() && top_ok && tx.account_keys.first() == Some(&user)
}

fn funded_elsewhere(tx: &ChainTransaction, user: Pubkey) -> i128 {
    // Accounts created here that are not the trader's token accounts
    // (volume accumulators, creator vaults) were funded by the trader as part
    // of the trade; their new balances come from the snapshots alone.
    tx.account_keys
        .iter()
        .enumerate()
        .filter(|(i, k)| {
            tx.meta.pre_balances[*i] == 0
                && tx.meta.post_balances[*i] > 0
                && **k != user
                && !tx
                    .meta
                    .post_token_balances
                    .iter()
                    .any(|b| usize::from(b.account_index) == *i && b.owner == Some(user))
        })
        .map(|(i, _)| i128::from(tx.meta.post_balances[i]))
        .sum()
}

#[test]
fn decoded_trade_value_equals_the_programs_trade_events() {
    let tips = jito_tip_accounts();
    let mut checked = [0usize; 2];
    let mut mismatches = Vec::new();
    let mut check = |tx: &ChainTransaction, trade: EventTrade, which: usize| {
        checked[which] += 1;
        let effects = wallet_effects(tx, &trade.user, &tips).unwrap();
        let want = trade.sol_side - funded_elsewhere(tx, trade.user);
        let got = effects.trade_sol_including_wsol();
        let token = effects
            .tokens
            .iter()
            .find(|(m, _)| **m != WSOL_MINT)
            .map(|(_, d)| *d)
            .unwrap_or(0);
        if got != want || token != trade.token_side {
            mismatches.push(format!(
                "{:?}: trade SOL {got} vs event {want}; tokens {token} vs {}; {effects:?}",
                tx.signature, trade.token_side
            ));
        }
    };

    for tx in transactions("pump") {
        let Ok(trades) = tool_adapters::pump::decode_trades(&tx) else {
            continue;
        };
        let [trade] = trades.as_slice() else { continue };
        if !trade.is_sol_quoted()
            || !isolated(
                &tx,
                tool_adapters::keys::PUMP_PROGRAM,
                &tips,
                trade.accounts.user,
            )
        {
            continue;
        }
        let e = &trade.event;
        let fees = i128::from(e.fee) + i128::from(e.creator_fee);
        let (sol_side, token_side) = if e.is_buy {
            (
                -(i128::from(e.sol_amount) + fees),
                i128::from(e.token_amount),
            )
        } else {
            (i128::from(e.sol_amount) - fees, -i128::from(e.token_amount))
        };
        check(
            &tx,
            EventTrade {
                user: trade.accounts.user,
                sol_side,
                token_side,
            },
            0,
        );
    }

    for tx in transactions("pumpswap") {
        let Ok(trades) = tool_adapters::pumpswap::decode_trades(&tx) else {
            continue;
        };
        let [trade] = trades.as_slice() else { continue };
        let a = &trade.accounts;
        if a.quote_mint != WSOL_MINT
            || a.base_mint == WSOL_MINT
            || !isolated(&tx, tool_adapters::keys::PUMP_AMM_PROGRAM, &tips, a.user)
        {
            continue;
        }
        let e = &trade.event;
        // The trader's quote side: `user_quote_amount` for buy/sell, but
        // `quote_amount` for buy_exact_quote_in (field meanings swap there,
        // established in the PumpSwap corpus).
        let trader_quote = match trade.instruction {
            tool_adapters::pumpswap::layout::TradeInstruction::BuyExactQuoteIn { .. } => {
                e.quote_amount
            }
            _ => e.user_quote_amount,
        };
        let (sol_side, token_side) = if e.is_buy {
            (-i128::from(trader_quote), i128::from(e.base_amount))
        } else {
            (i128::from(trader_quote), -i128::from(e.base_amount))
        };
        check(
            &tx,
            EventTrade {
                user: a.user,
                sol_side,
                token_side,
            },
            1,
        );
    }

    println!("isolated trades checked (pump, pumpswap) = {checked:?}");
    assert!(
        mismatches.is_empty(),
        "{} mismatches:
{}",
        mismatches.len(),
        mismatches.join(
            "
"
        )
    );
    assert!(
        checked.iter().sum::<usize>() >= 20,
        "only {checked:?} isolated trades; selection too narrow to be evidence"
    );
}

#[test]
fn a_failed_transaction_costs_exactly_its_fee() {
    let tips = jito_tip_accounts();
    let mut seen = 0;
    for tx in pump_transactions()
        .into_iter()
        .filter(ChainTransaction::failed)
    {
        let payer = tx.account_keys[0];
        let effects = wallet_effects(&tx, &payer, &tips).unwrap();
        assert_eq!(
            effects.sol_delta,
            -i128::from(tx.meta.fee),
            "{:?}",
            tx.signature
        );
        assert_eq!(
            (effects.trade_sol, effects.tips, effects.rent_deposits),
            (0, 0, 0)
        );
        assert!(effects.tokens.is_empty());
        seen += 1;
    }
    assert!(seen > 100);
}

#[test]
fn drift_is_reported_per_asset() {
    let mint = Pubkey::new([3; 32]);
    let mut ledger = Holdings::default();
    ledger.sol = 1_000;
    ledger.tokens.insert(mint, 50);
    let mut chain = ledger.clone();
    assert!(reconcile(&ledger, &chain).is_empty());
    chain.tokens.insert(mint, 49);
    chain.sol = 999;
    let drift = reconcile(&ledger, &chain);
    assert_eq!(drift.len(), 2);
    assert_eq!(drift[1].asset, Some(mint));
}
