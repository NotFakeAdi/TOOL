//! The normalized transaction layer against every recorded mainnet
//! transaction: wire encoding is the exact inverse of decoding, and the RPC
//! rendering round-trips to an identical `ChainTransaction`.

use std::fs;
use std::path::Path;

use base64::Engine as _;
use serde_json::Value;
use tool_chain_tx::{rpc, wire};

fn fixtures() -> Vec<(String, Value)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mainnet");
    let mut out = Vec::new();
    for protocol in fs::read_dir(&root).expect("fixtures") {
        for corpus in fs::read_dir(protocol.unwrap().path()).unwrap() {
            let tx_dir = corpus.unwrap().path().join("tx");
            let Ok(entries) = fs::read_dir(&tx_dir) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                let signature = path.file_stem().unwrap().to_string_lossy().into_owned();
                let doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                out.push((signature, doc));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

#[test]
fn every_recorded_transaction_re_encodes_byte_for_byte_and_round_trips() {
    let all = fixtures();
    let mut versions = [0usize; 3];
    for (signature, doc) in &all {
        let payload = doc["transaction"][0].as_str().expect("base64 payload");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .unwrap();
        let decoded = wire::decode(&bytes).unwrap_or_else(|e| panic!("{signature}: {e}"));
        versions[decoded.version as usize] += 1;
        assert_eq!(
            wire::encode(&decoded).unwrap(),
            bytes,
            "{signature}: re-encoding differs"
        );
        let message = wire::message_bytes(&decoded).unwrap();
        let signed_part_present = bytes
            .windows(message.len())
            .any(|w| w == message.as_slice());
        assert!(
            signed_part_present,
            "{signature}: message bytes are not a slice of the transaction"
        );

        let tx = rpc::from_get_transaction(signature, doc)
            .unwrap_or_else(|e| panic!("{signature}: {e}"));
        let rendered = rpc::to_get_transaction(&tx).unwrap();
        let again = rpc::from_get_transaction(signature, &rendered)
            .unwrap_or_else(|e| panic!("{signature}: {e}"));
        assert_eq!(again, tx, "{signature}: RPC rendering does not round-trip");
    }
    println!(
        "transactions: {} (legacy, v0, v1) = {versions:?}",
        all.len()
    );
    assert!(all.len() > 1_500, "corpus unexpectedly small");
    assert!(
        versions.iter().all(|&n| n > 0),
        "every format must be exercised: {versions:?}"
    );
}
