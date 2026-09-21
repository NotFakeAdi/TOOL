//! A real Jito bundle on **testnet** (devnet has no block engine): built
//! from our wire encoder, signed, sent through `JitoClient::send_bundle` to
//! the testnet block engine, and confirmed on chain.
//!
//! Ignored by default; run with
//! `TOOL_TESTNET=1 cargo test -p tool-rpc --test testnet_bundle -- --ignored --nocapture`.
//!
//! Funds are worthless testnet SOL from the faucet. The key is a random seed
//! kept at `~/.tool-testnet/seed` (mode 0600, created on first run); the run
//! refuses any cluster but testnet, identified by genesis hash. The engine's
//! own bundle route cannot run here (the pump programs are not on testnet),
//! so this proves the transport half: our encoding, the block engine's
//! acceptance, tip accounting and landing.

use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ed25519_dalek::Signer as _;
use tool_chain_tx::wire::{
    self, CompiledInstruction, MessageHeader, MessageVersion, WireTransaction,
};
use tool_rpc::{Commitment, HttpTransport, JitoClient, SolanaRpc};
use tool_types::{Pubkey, Signature};

const TESTNET_GENESIS: &str = "4uhcVJyU9pJkvQyS88uRDiswHXSCkY3zQawwpjk2NsNY";
const SYSTEM_PROGRAM: Pubkey = Pubkey::new([0; 32]);

fn transport() -> Arc<HttpTransport> {
    Arc::new(HttpTransport::new(Duration::from_secs(20)))
}

fn seed() -> [u8; 32] {
    let dir = std::path::PathBuf::from(std::env::var("HOME").expect("HOME")).join(".tool-testnet");
    let path = dir.join("seed");
    if let Ok(bytes) = std::fs::read(&path) {
        return bytes.try_into().expect("a 32-byte seed");
    }
    std::fs::create_dir_all(&dir).unwrap();
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed).unwrap();
    let mut f = std::fs::File::create(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))
            .unwrap();
    }
    f.write_all(&seed).unwrap();
    seed
}

/// A legacy transfer from `from` to `to`, signed.
fn transfer(
    key: &ed25519_dalek::SigningKey,
    to: Pubkey,
    lamports: u64,
    blockhash: [u8; 32],
) -> (Signature, Vec<u8>) {
    let from = Pubkey::new(key.verifying_key().to_bytes());
    let mut data = 2u32.to_le_bytes().to_vec();
    data.extend_from_slice(&lamports.to_le_bytes());
    let mut tx = WireTransaction {
        version: MessageVersion::Legacy,
        signatures: vec![Signature::new([0; 64])],
        header: MessageHeader {
            num_required_signatures: 1,
            num_readonly_signed: 0,
            num_readonly_unsigned: 1,
        },
        static_keys: vec![from, to, SYSTEM_PROGRAM],
        recent_blockhash: blockhash,
        instructions: vec![CompiledInstruction {
            program_id_index: 2,
            accounts: vec![0, 1],
            data,
        }],
        lookups: vec![],
        v1_config: None,
    };
    let message = wire::message_bytes(&tx).unwrap();
    let signature = Signature::new(key.sign(&message).to_bytes());
    tx.signatures = vec![signature];
    (signature, wire::encode(&tx).unwrap())
}

#[test]
#[ignore = "network: testnet faucet, testnet block engine (worthless funds)"]
fn a_bundle_sent_to_the_testnet_block_engine_lands() {
    assert_eq!(
        std::env::var("TOOL_TESTNET").as_deref(),
        Ok("1"),
        "set TOOL_TESTNET=1"
    );
    let rpc = SolanaRpc::new(transport(), "https://api.testnet.solana.com");
    assert_eq!(rpc.genesis_hash().unwrap(), TESTNET_GENESIS, "testnet only");
    let key = ed25519_dalek::SigningKey::from_bytes(&seed());
    let wallet = Pubkey::new(key.verifying_key().to_bytes());
    println!(
        "testnet wallet {}",
        tool_chain_tx::pubkey_to_base58(&wallet)
    );

    let mut balance = rpc.balance(&wallet, Commitment::Confirmed).unwrap();
    if balance < 10_000_000 {
        let sig = rpc
            .request_airdrop(&wallet, 1_000_000_000)
            .unwrap_or_else(|e| {
                panic!("the testnet faucet refused an airdrop to a wallet holding {balance}: {e}")
            });
        println!("airdrop {}", tool_chain_tx::signature_to_base58(&sig));
        let start = Instant::now();
        while balance < 10_000_000 && start.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_secs(2));
            balance = rpc.balance(&wallet, Commitment::Confirmed).unwrap_or(0);
        }
        assert!(balance >= 10_000_000, "airdrop not confirmed within 60 s");
    }
    println!("balance {balance} lamports");

    let mut last = None;
    for region in [
        "https://ny.testnet.block-engine.jito.wtf",
        "https://dallas.testnet.block-engine.jito.wtf",
    ] {
        let jito = JitoClient::new(transport(), region, "");
        let tips = match jito.tip_accounts() {
            Ok(t) => t,
            Err(e) => {
                last = Some(format!("{region}: getTipAccounts: {e}"));
                continue;
            }
        };
        println!("{region}: {} tip accounts", tips.len());
        let (blockhash, _, _) = rpc.latest_blockhash(Commitment::Confirmed).unwrap();
        // One transaction: the tip itself, at 10x the network minimum.
        let (signature, bytes) = transfer(&key, tips[0], 10_000, blockhash);
        let bundle = match jito.send_bundle(&[bytes]) {
            Ok(id) => id,
            Err(e) => {
                last = Some(format!("{region}: sendBundle: {e}"));
                continue;
            }
        };
        println!(
            "bundle {bundle} signature {}",
            tool_chain_tx::signature_to_base58(&signature)
        );
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(90) {
            std::thread::sleep(Duration::from_secs(3));
            let status = rpc.signature_statuses(&[signature]).unwrap_or_default();
            if let Some(Some(s)) = status.first() {
                assert!(s.failure.is_none(), "landed failed: {:?}", s.failure);
                println!(
                    "landed in slot {} at {:?}; bundle status {:?}",
                    s.slot.0,
                    s.commitment,
                    jito.bundle_statuses(std::slice::from_ref(&bundle)).ok()
                );
                return;
            }
        }
        last = Some(format!(
            "{region}: bundle {bundle} accepted but not seen on chain within 90 s"
        ));
    }
    panic!("no region landed the bundle: {}", last.unwrap_or_default());
}

/// Without funds: the testnet block engine serves its tip accounts and
/// parses our `sendBundle` request. An unfunded tip transfer either comes
/// back as a bundle id (rejected later in the auction) or as the engine's
/// own JSON-RPC error; a transport or malformed-response error would mean
/// our client, not the funds, is wrong.
#[test]
#[ignore = "network: testnet block engine (no funds, nothing lands)"]
fn the_testnet_block_engine_parses_our_bundle_request() {
    let rpc = SolanaRpc::new(transport(), "https://api.testnet.solana.com");
    assert_eq!(rpc.genesis_hash().unwrap(), TESTNET_GENESIS, "testnet only");
    let jito = JitoClient::new(transport(), "https://ny.testnet.block-engine.jito.wtf", "");
    let tips = jito.tip_accounts().unwrap();
    assert_eq!(tips.len(), 8, "Jito documents eight tip accounts");
    let mut seed = [0u8; 32];
    getrandom::getrandom(&mut seed).unwrap();
    let key = ed25519_dalek::SigningKey::from_bytes(&seed);
    let (blockhash, _, _) = rpc.latest_blockhash(Commitment::Confirmed).unwrap();
    let (_, bytes) = transfer(&key, tips[0], 10_000, blockhash);
    match jito.send_bundle(&[bytes]) {
        Ok(id) => println!("accepted for auction as bundle {id} (unfunded: cannot land)"),
        Err(tool_rpc::RpcError::Rpc { code, message, .. }) => {
            println!("block engine refused with its own error {code}: {message}");
        }
        Err(other) => panic!("transport or parsing failure, not a funds problem: {other}"),
    }
}
