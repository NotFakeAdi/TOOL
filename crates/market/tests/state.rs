//! Market state over recorded mainnet transactions and account snapshots.

use std::fs;
use std::path::Path;

use base64::Engine;
use serde_json::Value;
use tool_chain_state::AccountRecord;
use tool_chain_tx::{ChainTransaction, rpc};
use tool_market::state::{MarketState, NoPositions, PoolEntry, provenance};
use tool_strategy::MarketView;
use tool_types::{Certainty, ProtocolId, Pubkey, Side, Slot, SourceId, WalletClass};
use tool_wallet_graph::GraphConfig;

const WSOL: &str = "So11111111111111111111111111111111111111112";

fn key(s: &str) -> Pubkey {
    tool_chain_tx::pubkey_from_base58(s).unwrap()
}

fn transactions(protocol: &str) -> Vec<ChainTransaction> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/mainnet")
        .join(protocol);
    let mut out = Vec::new();
    for corpus in fs::read_dir(root).unwrap() {
        let Ok(entries) = fs::read_dir(corpus.unwrap().path().join("tx")) else {
            continue;
        };
        for e in entries {
            let path = e.unwrap().path();
            let sig = path.file_stem().unwrap().to_string_lossy().into_owned();
            let doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            out.push(rpc::from_get_transaction(&sig, &doc).unwrap());
        }
    }
    out.sort_by_key(|t| (t.slot, t.signature));
    out.dedup_by_key(|t| t.signature);
    out
}

fn state() -> MarketState {
    MarketState::new(
        GraphConfig {
            funding_link_lamports: 1_000_000_000,
            co_trade_link: 3,
            snipe_window_slots: 5,
            scalp_hold_slots: 150,
            hold_slots: 216_000,
            min_closed_to_classify: 2,
        },
        vec![key(WSOL)],
    )
}

#[test]
fn recorded_transactions_become_the_same_events_the_adapters_decode() {
    let mut s = state();
    let mut expected = 0usize;
    let mut total = 0usize;
    for protocol in ["pump", "pumpswap", "raydium-cpmm", "raydium-amm-v4"] {
        for tx in transactions(protocol) {
            expected += tool_market::adapters()
                .iter()
                .filter(|a| a.program_ids().iter().any(|p| tx.account_keys.contains(p)))
                .filter_map(|a| a.decode_transaction(&tx).ok())
                .map(|v| v.len())
                .sum::<usize>();
            let events = s.apply_transaction(
                &tx,
                provenance(SourceId::Replay, Certainty::Confirmed, tx.slot, 0),
            );
            total += events.len();
            // Re-delivery is idempotent for intelligence.
            s.apply_transaction(
                &tx,
                provenance(SourceId::Replay, Certainty::Confirmed, tx.slot, 0),
            );
        }
    }
    assert_eq!(total, expected);
    assert!(total > 500, "{total}");
    let stats = s.stats();
    println!("{stats:?}, pools {}", s.pools().len());
    assert!(s.pools().len() > 50);
    let traders = s.graph.wallets().count();
    assert!(traders > 100, "{traders}");
    assert!(
        s.graph
            .wallets()
            .filter_map(|w| s.graph.facts(w))
            .any(|f| f.class != WalletClass::Undetermined || f.trades > 0)
    );
    assert_eq!(
        s.lag(),
        None,
        "no cluster slot observed: lag unknown, not zero"
    );
}

#[test]
fn a_swap_records_the_market_cap_at_its_executed_price_once_the_mint_is_known() {
    let (tx, swap) = transactions("pump")
        .into_iter()
        .find_map(|tx| {
            let swap = tool_market::adapters()
                .iter()
                .filter(|a| a.program_ids().iter().any(|p| tx.account_keys.contains(p)))
                .filter_map(|a| a.decode_transaction(&tx).ok())
                .flatten()
                .find_map(|o| match o {
                    tool_adapters::Observed::Swap(s)
                        if s.side == Side::Buy
                            && s.quote_mint == key(WSOL)
                            && s.base_amount.raw() > 0 =>
                    {
                        Some(s)
                    }
                    _ => None,
                })?;
            Some((tx, swap))
        })
        .expect("a recorded SOL-quoted buy");
    let apply = |s: &mut MarketState| {
        s.apply_transaction(
            &tx,
            provenance(SourceId::Replay, Certainty::Confirmed, tx.slot, 0),
        );
    };

    let mut unknown = state();
    apply(&mut unknown);
    assert_eq!(
        unknown
            .graph
            .report(&swap.trader)
            .unwrap()
            .median_entry_market_cap,
        None,
        "no mint account: unknown, not zero"
    );

    let supply = 1_000_000_000_000_000u64;
    let mut data = vec![0u8; 82];
    data[36..44].copy_from_slice(&supply.to_le_bytes());
    data[44] = 6;
    data[45] = 1;
    let mut known = state();
    known.apply_account(AccountRecord {
        pubkey: swap.base_mint,
        owner: tool_adapters::keys::TOKEN_PROGRAM,
        lamports: 1_461_600,
        data: data.into(),
        slot: tx.slot,
        write_version: 1,
        executable: false,
    });
    assert_eq!(known.mint_supply(&swap.base_mint), Some(supply));
    apply(&mut known);
    assert_eq!(
        known
            .graph
            .report(&swap.trader)
            .unwrap()
            .median_entry_market_cap,
        Some(
            u128::from(swap.quote_amount.raw()) * u128::from(supply)
                / u128::from(swap.base_amount.raw())
        )
    );
}

#[test]
fn a_registered_pool_with_its_accounts_is_quotable_through_the_view() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/mainnet/pump/litesvm/snapshot-sol.json");
    let doc: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let slot = doc["context_slot"].as_u64().unwrap();
    let mut s = state();
    for a in doc["accounts"].as_array().unwrap() {
        if !a["exists"].as_bool().unwrap_or(false) {
            continue;
        }
        s.apply_account(AccountRecord {
            pubkey: key(a["pubkey"].as_str().unwrap()),
            owner: key(a["owner"].as_str().unwrap()),
            lamports: a["lamports"].as_u64().unwrap_or_default(),
            data: base64::engine::general_purpose::STANDARD
                .decode(a["data_base64"].as_str().unwrap())
                .unwrap()
                .into(),
            slot: Slot(slot),
            write_version: 1,
            executable: false,
        });
    }
    let mint = key("4UpLwvdFvmNyEpZDPHuUfDkwckMqvHa92YHABQLapump");
    let curve = tool_market::pump_curve_address(&mint);
    s.observe_cluster_slot(Slot(slot + 2));
    let view_positions = NoPositions;
    {
        let view = s.view(&view_positions);
        assert!(
            view.pool(&curve).is_none(),
            "unregistered pools are not guessed"
        );
    }
    s.register_pool(
        curve,
        PoolEntry {
            protocol: ProtocolId::PumpFun,
            base_mint: mint,
            quote_mint: key(WSOL),
            first_seen: Slot(slot),
        },
    );
    let view = s.view(&view_positions);
    let facts = view.pool(&curve).expect("resolves");
    assert_eq!((facts.base_mint, facts.slot), (mint, Slot(slot)));
    assert_eq!(view.stream_lag_slots(), Some(2));
    let q = view.quote(&curve, Side::Buy, 10_000_000, 100).unwrap();
    assert!(q.amount_out > 0 && q.guard_limit < q.amount_out);
    assert_eq!(view.pools_for_mint(&mint).len(), 1);
    assert!(
        s.subscriptions()
            .contains(&tool_market::pump_global_address())
    );
}
