//! Resolution from recorded mainnet account snapshots (the same accounts the
//! LiteSVM conformance tests execute swaps against).

use std::fs;
use std::path::Path;

use base64::Engine;
use serde_json::Value;
use tool_adapters::{PoolSnapshot, keys};
use tool_market::{AccountMap, AccountSource, ResolveError, facts, quote_facts, resolve};
use tool_types::{ProtocolId, Pubkey, Side, Slot};

fn load(protocol: &str, file: &str) -> (AccountMap, u64) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/mainnet")
        .join(protocol)
        .join("litesvm")
        .join(file);
    let doc: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let slot = doc["context_slot"].as_u64().unwrap();
    let mut map = AccountMap::default();
    for a in doc["accounts"].as_array().unwrap() {
        if !a["exists"].as_bool().unwrap_or(false) {
            continue;
        }
        map.insert(
            tool_chain_tx::pubkey_from_base58(a["pubkey"].as_str().unwrap()).unwrap(),
            tool_chain_tx::pubkey_from_base58(a["owner"].as_str().unwrap()).unwrap(),
            a["lamports"].as_u64().unwrap_or_default(),
            base64::engine::general_purpose::STANDARD
                .decode(a["data_base64"].as_str().unwrap())
                .unwrap(),
            Slot(slot),
        );
    }
    (map, slot)
}

fn owned_by(map: &AccountMap, program: &Pubkey) -> Vec<Pubkey> {
    map.keys()
        .filter(|k| map.account(k).is_some_and(|v| v.owner == *program))
        .copied()
        .collect()
}

fn base_info(map: &AccountMap, mint: &Pubkey) -> tool_adapters::token_safety::MintInfo {
    let v = map.account(mint).unwrap();
    tool_adapters::token_safety::decode_mint(&v.owner, v.data).unwrap()
}

#[test]
fn pump_curves_resolve_from_their_mint_with_derived_global_and_fee_accounts() {
    for file in ["snapshot.json", "snapshot-sol.json"] {
        let (map, slot) = load("pump", file);
        let curves: Vec<Pubkey> = owned_by(&map, &keys::PUMP_PROGRAM)
            .into_iter()
            .filter(|k| {
                tool_adapters::pump::layout::decode_bonding_curve(map.account(k).unwrap().data)
                    .is_ok()
            })
            .collect();
        assert_eq!(curves.len(), 1, "{file}");
        // Find the mint whose curve PDA is the recorded curve.
        let mint = map
            .keys()
            .find(|k| tool_market::pump_curve_address(k) == curves[0])
            .copied()
            .expect("mint in snapshot");
        let snapshot = resolve(&map, ProtocolId::PumpFun, &curves[0], Some(&mint)).unwrap();
        let PoolSnapshot::PumpCurve(ref curve) = snapshot else {
            panic!()
        };
        assert_eq!(curve.slot, Slot(slot));
        let f = facts(&snapshot, &base_info(&map, &mint));
        assert!(f.tradable);
        assert_eq!(f.base_mint, mint);
        assert!(f.market_cap_quote.is_some_and(|m| m > 0));
        let (_, q) = quote_facts(&snapshot, Side::Buy, 10_000_000, 100).unwrap();
        assert!(q.amount_out > 0 && q.guard_limit <= q.amount_out);
        // The wrong mint is refused, never resolved to some other curve.
        assert!(
            resolve(
                &map,
                ProtocolId::PumpFun,
                &curves[0],
                Some(&Pubkey::new([1; 32]))
            )
            .is_err()
        );
    }
}

#[test]
fn pumpswap_pools_resolve() {
    for file in ["snapshot.json", "snapshot-wsol-base.json"] {
        let (map, _) = load("pumpswap", file);
        let pool = owned_by(&map, &keys::PUMP_AMM_PROGRAM)
            .into_iter()
            .find(|k| {
                tool_adapters::pumpswap::layout::decode_pool(map.account(k).unwrap().data).is_ok()
            })
            .unwrap();
        let snapshot = resolve(&map, ProtocolId::PumpSwap, &pool, None).unwrap();
        let base = tool_market::base_mint(&snapshot).unwrap();
        let f = facts(&snapshot, &base_info(&map, &base));
        assert!(f.base_reserve > 0 && f.quote_reserve > 0, "{file}");
        let deps = tool_market::dependencies(&map, ProtocolId::PumpSwap, &pool, None).unwrap();
        assert!(deps.iter().all(|d| map.account(d).is_some()), "{file}");
    }
}

#[test]
fn raydium_pools_resolve_or_name_the_missing_account() {
    let (map, _) = load("raydium-cpmm", "snapshot.json");
    let pool = owned_by(&map, &keys::RAYDIUM_CPMM_PROGRAM)
        .into_iter()
        .find(|k| {
            tool_adapters::raydium_cpmm::layout::decode_pool_state(map.account(k).unwrap().data)
                .is_ok()
        })
        .unwrap();
    let snapshot = resolve(&map, ProtocolId::RaydiumCpmm, &pool, None).unwrap();
    let base = tool_market::base_mint(&snapshot).unwrap();
    assert!(facts(&snapshot, &base_info(&map, &base)).tradable);

    let (map, _) = load("raydium-amm-v4", "snapshot.json");
    let amm = owned_by(&map, &keys::RAYDIUM_AMM_V4_PROGRAM)
        .into_iter()
        .find(|k| {
            tool_adapters::raydium_amm_v4::layout::decode_amm_info(map.account(k).unwrap().data)
                .is_ok()
        })
        .unwrap();
    match resolve(&map, ProtocolId::RaydiumAmmV4, &amm, None) {
        Ok(snapshot) => {
            let base = tool_market::base_mint(&snapshot).unwrap();
            assert!(facts(&snapshot, &base_info(&map, &base)).base_reserve > 0);
        }
        Err(ResolveError::Missing { what, .. }) => assert_eq!(what, "mint"),
        Err(e) => panic!("{e}"),
    }
}

#[test]
fn a_missing_account_is_an_error_not_a_default() {
    let (full, _) = load("pumpswap", "snapshot.json");
    let pool = owned_by(&full, &keys::PUMP_AMM_PROGRAM)
        .into_iter()
        .find(|k| {
            tool_adapters::pumpswap::layout::decode_pool(full.account(k).unwrap().data).is_ok()
        })
        .unwrap();
    let mut partial = AccountMap::default();
    let v = full.account(&pool).unwrap();
    partial.insert(pool, v.owner, v.lamports, v.data.to_vec(), v.slot);
    assert!(matches!(
        resolve(&partial, ProtocolId::PumpSwap, &pool, None),
        Err(ResolveError::Missing { .. })
    ));
}
