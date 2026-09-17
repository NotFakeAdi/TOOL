//! Read-only checks against real endpoints. Ignored by default; run with
//! `cargo test -p tool-rpc --test live -- --ignored`. They read public data
//! only: no transaction is sent and no key exists here.

use std::sync::Arc;
use std::time::Duration;

use tool_rpc::{Commitment, HttpTransport, JitoClient, SolanaRpc};

fn transport() -> Arc<HttpTransport> {
    Arc::new(HttpTransport::new(Duration::from_secs(20)))
}

#[test]
#[ignore = "network: public devnet RPC"]
fn devnet_rpc_answers_the_methods_the_engine_uses() {
    let rpc = SolanaRpc::new(transport(), "https://api.devnet.solana.com");
    // Devnet genesis hash, from the Solana cluster documentation.
    assert_eq!(
        rpc.genesis_hash().unwrap(),
        "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG"
    );
    let (_, last_valid, slot) = rpc.latest_blockhash(Commitment::Confirmed).unwrap();
    let height = rpc.block_height(Commitment::Confirmed).unwrap();
    assert!(
        last_valid > height && last_valid - height <= 300,
        "window {} blocks",
        last_valid - height
    );
    assert!(slot.0 > 0);
    assert!(rpc.minimum_balance_for_rent_exemption(0).unwrap() > 0);
}

#[test]
#[ignore = "network: Jito mainnet block engine (read-only)"]
fn jito_mainnet_serves_tip_accounts_and_the_tip_floor() {
    let jito = JitoClient::new(
        transport(),
        "https://mainnet.block-engine.jito.wtf",
        "https://bundles.jito.wtf/api/v1/bundles/tip_floor",
    );
    let accounts = jito.tip_accounts().unwrap();
    assert_eq!(accounts.len(), 8, "Jito documents eight tip accounts");
    let floor = jito.tip_floor().unwrap();
    assert!(
        floor.p25 <= floor.p50 && floor.p50 <= floor.p99,
        "{floor:?}"
    );
    println!("tip floor lamports: {floor:?}");
}
