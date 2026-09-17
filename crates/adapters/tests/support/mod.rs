//! Fixture corpus loading with provenance checks.
//!
//! Every transaction file must be listed in its directory's `manifest.json`
//! with a blake3 hash that matches the bytes on disk, so a test cannot run
//! against a fixture that was edited after recording.

#![allow(dead_code, reason = "each integration test uses a different subset")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use tool_chain_tx::ChainTransaction;

pub fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}

/// One recorded transaction and where it came from.
pub struct Recorded {
    pub corpus: String,
    pub signature: String,
    pub tx: ChainTransaction,
}

/// Load every corpus under `fixtures/mainnet/<protocol>/`, verifying hashes.
///
/// # Panics
/// On a missing manifest, an unlisted file, a hash mismatch or a document
/// that does not convert — each is a broken fixture, not a skipped one.
pub fn load_protocol(protocol: &str) -> Vec<Recorded> {
    let dir = fixtures_root().join("mainnet").join(protocol);
    let mut corpora: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("fixture directory {} unreadable: {e}", dir.display()))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.join("manifest.json").is_file())
        .collect();
    corpora.sort();
    assert!(!corpora.is_empty(), "no corpora under {}", dir.display());

    let mut out = Vec::new();
    let mut seen = BTreeMap::new();
    for corpus in corpora {
        let name = corpus.file_name().unwrap().to_string_lossy().into_owned();
        let manifest: Value =
            serde_json::from_slice(&fs::read(corpus.join("manifest.json")).unwrap()).unwrap();
        let entries = manifest["entries"].as_array().expect("manifest entries");
        let listed: Vec<String> = entries
            .iter()
            .map(|e| e["file"].as_str().unwrap().to_owned())
            .collect();
        let on_disk: Vec<String> = fs::read_dir(corpus.join("tx"))
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .map(|e| format!("tx/{}", e.file_name().to_string_lossy()))
                    .collect()
            })
            .unwrap_or_default();
        for file in &on_disk {
            assert!(
                listed.contains(file),
                "{name}/{file} is not in the manifest"
            );
        }
        for entry in entries {
            let file = entry["file"].as_str().unwrap();
            let signature = entry["signature"].as_str().unwrap().to_owned();
            let bytes =
                fs::read(corpus.join(file)).unwrap_or_else(|e| panic!("{name}/{file}: {e}"));
            let hash = blake3::hash(&bytes).to_hex().to_string();
            assert_eq!(
                Some(hash.as_str()),
                entry["blake3"].as_str(),
                "{name}/{file} does not match its recorded hash"
            );
            let doc: Value = serde_json::from_slice(&bytes).unwrap();
            let tx = tool_chain_tx::rpc::from_get_transaction(&signature, &doc)
                .unwrap_or_else(|e| panic!("{name}/{file} does not convert: {e}"));
            // The same transaction may appear in two corpora; count it once.
            if seen.insert(signature.clone(), name.clone()).is_none() {
                out.push(Recorded {
                    corpus: name.clone(),
                    signature,
                    tx,
                });
            }
        }
    }
    out
}

/// One recorded account.
pub struct RecordedAccount {
    pub pubkey: tool_types::Pubkey,
    pub owner: tool_types::Pubkey,
    pub lamports: u64,
    pub data: Vec<u8>,
}

/// Load every `accounts/*.json` fixture of a protocol, by address.
///
/// # Panics
/// On a missing file, a hash mismatch, or an address that does not parse.
pub fn load_accounts(protocol: &str) -> BTreeMap<tool_types::Pubkey, RecordedAccount> {
    use base64::Engine as _;
    let dir = fixtures_root()
        .join("mainnet")
        .join(protocol)
        .join("accounts");
    let mut out = BTreeMap::new();
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("account fixtures {} unreadable: {e}", dir.display()))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    for file in files {
        let doc: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        for account in doc["accounts"].as_array().expect("accounts array") {
            if !account["exists"].as_bool().unwrap_or(false) {
                continue;
            }
            let pubkey =
                tool_chain_tx::pubkey_from_base58(account["pubkey"].as_str().unwrap()).unwrap();
            let data = base64::engine::general_purpose::STANDARD
                .decode(account["data_base64"].as_str().unwrap())
                .unwrap();
            assert_eq!(
                blake3::hash(&data).to_hex().to_string().as_str(),
                account["data_blake3"].as_str().unwrap(),
                "{} does not match its recorded hash",
                account["pubkey"]
            );
            out.insert(
                pubkey,
                RecordedAccount {
                    pubkey,
                    owner: tool_chain_tx::pubkey_from_base58(account["owner"].as_str().unwrap())
                        .unwrap(),
                    lamports: account["lamports"].as_u64().unwrap_or_default(),
                    data,
                },
            );
        }
    }
    assert!(!out.is_empty(), "no accounts recorded for {protocol}");
    out
}

/// Signed lamport change of an account, if present.
pub fn lamport_delta(tx: &ChainTransaction, key: &tool_types::Pubkey) -> Option<i128> {
    tx.lamports(key)
        .map(|(pre, post)| i128::from(post) - i128::from(pre))
}

/// Signed token change of a token account, if present.
pub fn token_delta(tx: &ChainTransaction, key: &tool_types::Pubkey) -> Option<i128> {
    tx.token_change(key)
        .map(|c| i128::from(c.post) - i128::from(c.pre))
}
