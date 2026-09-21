//! Real execution on devnet with worthless funds.
//!
//! Ignored by default; run with
//! `TOOL_DEVNET=1 cargo test -p tool-engine --test devnet -- --ignored --nocapture`.
//!
//! The key lives in an encrypted keystore under `~/.tool-devnet/` (created on
//! first run from OS randomness, mode 0600); its passphrase comes from
//! `TOOL_DEVNET_PASSPHRASE` or a fixed devnet-only default. Nothing here can
//! reach mainnet: the cluster is identified by genesis hash and anything but
//! devnet aborts the run.
//!
//! What runs is the production engine: market state fetched over RPC, a test
//! strategy that emits one buy and then sells its position, opportunity and
//! risk, the wallet actor, the builder, the durable journal, the live gate
//! (armed for devnet), signer revalidation, RPC submission, confirmation,
//! settlement from the landed transaction and reconciliation against chain
//! balances.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tool_adapters::keys;
use tool_chain_state::AccountRecord;
use tool_engine::gate::{Cluster as ClusterId, DEVNET_GENESIS, LiveGate, MAINNET_GENESIS};
use tool_engine::rpc_cluster::RpcCluster;
use tool_engine::wallets::WalletSpec;
use tool_engine::{Cluster, Engine, EngineConfig, EngineParts, StrategySlot};
use tool_execution::DefaultV1Submission;
use tool_fees::{Congestion, TieredFeePolicy, Urgency};
use tool_journal::{FileJournal, FileSyncer};
use tool_market::state::{MarketState, PoolEntry};
use tool_metrics::Metrics;
use tool_risk::RiskLimits;
use tool_rpc::{Commitment, HttpTransport, SolanaRpc};
use tool_signer::{KdfParams, KeyRole, Keystore, LocalSigner, RateLimit};
use tool_strategy::common::{ExecutionCaps, Trigger, swap_intent};
use tool_strategy::{MarketView, Strategy, StrategyKind, StrategyOutput, StrategySpec};
use tool_txfmt::V0Format;
use tool_types::{
    Certainty, Fill, IntentId, Lamports, MarketEvent, Mode, ProtocolId, Pubkey, Side, Slot,
    StrategyId, WalletId,
};
use tool_wallet_graph::GraphConfig;

const URL: &str = "https://api.devnet.solana.com";

fn client() -> SolanaRpc {
    client_for(URL)
}

fn client_for(url: &str) -> SolanaRpc {
    SolanaRpc::new(Arc::new(HttpTransport::new(Duration::from_secs(30))), url)
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").expect("HOME")).join(".tool-devnet")
}

fn passphrase() -> String {
    std::env::var("TOOL_DEVNET_PASSPHRASE").unwrap_or_else(|_| "devnet-only-worthless-funds".into())
}

fn key() -> tool_signer::SigningKey {
    let dir = home();
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("keystore.tks");
    if !path.exists() {
        let mut store = Keystore::create(&path, KdfParams::RECOMMENDED).unwrap();
        store
            .add(&passphrase(), "devnet-1", KeyRole::Trading, None)
            .unwrap();
    }
    Keystore::open(&path)
        .unwrap()
        .unlock(&passphrase(), &["devnet-1"])
        .unwrap()
        .remove(0)
}

/// Buys once, then sells whatever position the ledger reports.
struct RoundTrip {
    pool: Pubkey,
    mint: Pubkey,
    spend: u64,
    bought: Option<IntentId>,
    filled: bool,
    sold: bool,
}

impl Strategy for RoundTrip {
    fn spec(&self) -> StrategySpec {
        StrategySpec {
            id: StrategyId("devnet-round-trip".into()),
            kind: StrategyKind::Momentum,
            mode: Mode::Live,
            min_certainty: Certainty::Confirmed,
            needs_account_updates: true,
            wallets: vec![WalletId(1)],
        }
    }

    fn on_event(&mut self, _: &MarketEvent, _: &dyn MarketView) -> StrategyOutput {
        StrategyOutput::default()
    }

    fn on_tick(&mut self, slot: Slot, view: &dyn MarketView) -> StrategyOutput {
        let mut out = StrategyOutput::default();
        let caps = ExecutionCaps {
            fee_cap: Lamports::new(200_000),
            tip_cap: Lamports::ZERO,
            slippage_bps: 1_500,
        };
        let Some(facts) = view.pool(&self.pool) else {
            return out;
        };
        if self.bought.is_none() {
            let Some(q) = view.quote(&self.pool, Side::Buy, self.spend, caps.slippage_bps) else {
                return out;
            };
            let i = swap_intent(
                &self.spec().id,
                WalletId(1),
                self.mint,
                &q,
                (facts.base_decimals, facts.quote_decimals),
                caps,
                Trigger { key: b"buy", slot },
            );
            self.bought = Some(i.intent_id);
            out.intents.push(i);
        } else if self.filled && !self.sold {
            let Some(p) = view.position(WalletId(1), &self.mint) else {
                return out;
            };
            let Some(q) = view.quote(
                &self.pool,
                Side::Sell,
                u64::try_from(p.units).unwrap(),
                caps.slippage_bps,
            ) else {
                return out;
            };
            out.intents.push(swap_intent(
                &self.spec().id,
                WalletId(1),
                self.mint,
                &q,
                (facts.base_decimals, facts.quote_decimals),
                caps,
                Trigger { key: b"sell", slot },
            ));
            self.sold = true;
        }
        out
    }

    fn on_fill(&mut self, fill: &Fill) {
        if Some(fill.intent_id) == self.bought {
            self.filled = true;
        }
    }

    fn on_rejected(&mut self, id: &IntentId, reason: &str) {
        println!("rejected {}: {reason}", id.to_hex());
    }
}

/// A recently traded, incomplete SOL-quoted curve, its mint and a trader
/// who bought it.
fn discover(rpc: &SolanaRpc) -> (Pubkey, Pubkey, Pubkey) {
    let sigs = rpc
        .signatures_for_address(&keys::PUMP_PROGRAM, 200, Commitment::Confirmed)
        .unwrap();
    let mut why: BTreeMap<String, usize> = BTreeMap::new();
    for (sig, _, ok) in sigs {
        if !ok {
            *why.entry("failed transaction".into()).or_default() += 1;
            continue;
        }
        let tx = match rpc.transaction(&sig, Commitment::Confirmed) {
            Ok(Some(tx)) => tx,
            Ok(None) => {
                *why.entry("transaction not found".into()).or_default() += 1;
                continue;
            }
            Err(e) => {
                *why.entry(format!("rpc: {e}")).or_default() += 1;
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
        };
        // Accounts come from the trade instruction itself: devnet runs an
        // older pump build whose trade event is shorter than mainnet's, so
        // full event decoding is not required to find a curve.
        let Ok(invocations) = tx.invocations() else {
            continue;
        };
        for inv in invocations
            .iter()
            .filter(|i| i.program_id == keys::PUMP_PROGRAM)
        {
            let Ok(Some(ix)) = tool_adapters::pump::layout::decode_trade_instruction(inv.data)
            else {
                continue;
            };
            let v2 = ix.is_v2();
            *why.entry(format!("instruction v2={v2}")).or_default() += 1;
            if let (Some(curve), Some(mint)) = (
                inv.accounts.get(ix.curve_index()),
                inv.accounts.get(ix.mint_index()),
            ) {
                let account = rpc
                    .multiple_accounts(&[*curve], Commitment::Confirmed)
                    .ok()
                    .and_then(|(_, a)| a.into_iter().next().flatten());
                let key = match account
                    .map(|a| tool_adapters::pump::layout::decode_bonding_curve(&a.data))
                {
                    Some(Ok(c)) if !c.complete && c.quote_mint == Pubkey::default() => {
                        return (*curve, *mint, tx.account_keys[0]);
                    }
                    Some(Ok(_)) => "curve complete or token-quoted".to_owned(),
                    Some(Err(e)) => format!("curve: {e}"),
                    None => "curve account unavailable".to_owned(),
                };
                *why.entry(key).or_default() += 1;
            }
        }
        let trades = match tool_adapters::pump::decode_trades(&tx) {
            Ok(t) => t,
            Err(e) => {
                *why.entry(format!("decode: {e}")).or_default() += 1;
                continue;
            }
        };
        if trades.is_empty() {
            *why.entry("no trade".into()).or_default() += 1;
        }
        for t in trades {
            if t.is_sol_quoted() && !t.event.mayhem_mode && t.event.is_buy {
                return (t.accounts.curve, t.accounts.mint, t.accounts.user);
            }
            *why.entry("trade not a SOL-quoted public buy".into())
                .or_default() += 1;
        }
    }
    panic!("no usable SOL-quoted pump buy among recent devnet transactions: {why:#?}");
}

fn load(state: &mut MarketState, rpc: &SolanaRpc, keys: &[Pubkey]) {
    let (slot, accounts) = rpc.multiple_accounts(keys, Commitment::Confirmed).unwrap();
    for (k, a) in keys.iter().zip(accounts) {
        if let Some(a) = a {
            state.apply_account(AccountRecord {
                pubkey: *k,
                owner: a.owner,
                lamports: a.lamports,
                data: a.data.into(),
                slot,
                write_version: 0,
                executable: a.executable,
            });
        }
    }
    state.observe_cluster_slot(slot);
}

#[test]
#[ignore = "network: devnet execution with a devnet keystore and airdropped SOL"]
fn devnet_buy_then_sell_through_the_whole_engine() {
    assert_eq!(
        std::env::var("TOOL_DEVNET").as_deref(),
        Ok("1"),
        "set TOOL_DEVNET=1"
    );
    let rpc = client();
    assert_eq!(
        rpc.genesis_hash().unwrap(),
        DEVNET_GENESIS,
        "not devnet: refusing to run"
    );
    let key = key();
    let wallet = key.pubkey();
    println!("devnet wallet {}", tool_chain_tx::pubkey_to_base58(&wallet));

    let balance = rpc.balance(&wallet, Commitment::Confirmed).unwrap();
    if balance < 300_000_000 {
        let sig = rpc.request_airdrop(&wallet, 1_000_000_000).unwrap_or_else(|e| {
            panic!(
                "wallet {} holds {balance} lamports and the devnet faucet refused an airdrop: {e}. \
                 Fund it with devnet SOL and rerun.",
                tool_chain_tx::pubkey_to_base58(&wallet)
            )
        });
        let start = Instant::now();
        loop {
            let s = rpc.signature_statuses(&[sig]).unwrap();
            if s[0]
                .as_ref()
                .is_some_and(|s| s.commitment.is_some_and(|c| c >= Commitment::Confirmed))
            {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(90),
                "airdrop not confirmed"
            );
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    let (curve, mint, _) = discover(&rpc);
    println!(
        "curve {} mint {}",
        tool_chain_tx::pubkey_to_base58(&curve),
        tool_chain_tx::pubkey_to_base58(&mint)
    );
    let mut state = MarketState::new(
        GraphConfig {
            funding_link_lamports: u64::MAX,
            co_trade_link: u32::MAX,
            snipe_window_slots: 0,
            scalp_hold_slots: 0,
            hold_slots: 0,
            min_closed_to_classify: u32::MAX,
        },
        vec![keys::WSOL_MINT],
    );
    state.register_pool(
        curve,
        PoolEntry {
            protocol: ProtocolId::PumpFun,
            base_mint: mint,
            quote_mint: keys::WSOL_MINT,
            first_seen: Slot(0),
        },
    );
    let deps: Vec<Pubkey> = state.subscriptions().into_iter().collect();
    load(&mut state, &rpc, &deps);
    let deps: Vec<Pubkey> = state.subscriptions().into_iter().collect();
    load(&mut state, &rpc, &deps);
    state
        .resolve(&curve)
        .unwrap_or_else(|e| panic!("devnet curve does not resolve: {e}"));

    let dir = home().join(format!("run-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let gate = LiveGate::new(true, ClusterId::Devnet, dir.join("arm"));
    gate.arm(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        900,
    )
    .unwrap();
    let signer = LocalSigner::new(
        vec![key],
        RateLimit {
            max_signatures: 10,
            window_slots: 1_000,
        },
        None,
    );
    let metrics = Arc::new(Metrics::new());
    let mut engine = Engine::new(EngineParts {
        config: EngineConfig {
            engine_id: "devnet-test".into(),
            max_attempts: 2,
            queue_ttl_slots: 300,
            stuck_slots: 3_000,
            fee: tool_engine::builder::FeeInputs {
                urgency: Urgency::Normal,
                congestion: Congestion {
                    typical_priority_fee: Lamports::new(10_000),
                },
                execution_units: 300_000,
            },
            tip_accounts: vec![],
            paper_balance: 0,
            reconcile_every_slots: 20,
            alert_thresholds: tool_alerts::Thresholds::default(),
            alert_log: Some(dir.join("alerts.jsonl")),
            audit_log: Some(dir.join("audit.jsonl")),
            ledger_path: Some(dir.join("ledger.bin")),
        },
        state,
        strategies: vec![StrategySlot {
            strategy: Box::new(RoundTrip {
                pool: curve,
                mint,
                spend: 10_000_000,
                bought: None,
                filled: false,
                sold: false,
            }),
            configured: Mode::Live,
        }],
        limits: RiskLimits::canary(),
        priorities: BTreeMap::new(),
        wallets: vec![WalletSpec {
            id: WalletId(1),
            pubkey: wallet,
            label: "devnet-1".into(),
            max_mode: Mode::Live,
            max_queue: 2,
        }],
        journal: FileJournal::open(dir.join("journal.bin"), FileSyncer).unwrap(),
        signer: Some(signer),
        format: Box::new(V0Format),
        fees: Box::new(TieredFeePolicy::default()),
        submission: Box::new(DefaultV1Submission),
        gate,
        metrics: metrics.clone(),
    });
    let cluster = RpcCluster {
        rpc: client(),
        jito: None,
    };
    engine.open_live_wallet(WalletId(1), &cluster).unwrap();

    let start = Instant::now();
    let mut done = false;
    while start.elapsed() < Duration::from_secs(240) {
        let deps: Vec<Pubkey> = engine
            .state
            .subscriptions()
            .into_iter()
            .chain([wallet])
            .collect();
        load(&mut engine.state, &rpc, &deps);
        let slot = engine.state.slot();
        engine.tick(slot, Some(&cluster));
        let status = engine.status();
        let landed: Vec<_> = status
            .attempts
            .iter()
            .filter(|a| a.outcome == "landed_ok")
            .collect();
        if landed.len() >= 2 {
            done = true;
            break;
        }
        if status.attempts.iter().any(|a| a.outcome == "landed_failed") {
            break;
        }
        std::thread::sleep(Duration::from_millis(800));
    }
    let status = engine.status();
    println!(
        "{}",
        serde_json::to_string_pretty(&status.attempts).unwrap()
    );
    for l in status.log.iter().rev() {
        println!("[{}] {} {}", l.slot, l.level, l.message);
    }
    println!("{}", metrics.render_prometheus());
    assert!(done, "expected a landed buy and a landed sell");

    // Reconciliation from chain truth: wait a few confirmations, then the
    // ledger's holdings equal the chain's.
    std::thread::sleep(Duration::from_secs(5));
    let chain = cluster.holdings(&wallet).unwrap();
    let wallet_view = &status.wallets[0];
    println!(
        "ledger sol {:?} chain sol {}",
        wallet_view.live_sol, chain.sol
    );
    assert_eq!(
        wallet_view.live_sol,
        Some(chain.sol),
        "ledger SOL equals chain SOL"
    );
    assert_eq!(
        chain.tokens.get(&mint),
        None,
        "the position was sold back to zero"
    );
    assert_eq!(status.open_reservations, 0);
}

fn market(rpc: &SolanaRpc, curve: Pubkey, mint: Pubkey) -> MarketState {
    let mut state = MarketState::new(
        GraphConfig {
            funding_link_lamports: u64::MAX,
            co_trade_link: u32::MAX,
            snipe_window_slots: 0,
            scalp_hold_slots: 0,
            hold_slots: 0,
            min_closed_to_classify: u32::MAX,
        },
        vec![keys::WSOL_MINT],
    );
    state.register_pool(
        curve,
        PoolEntry {
            protocol: ProtocolId::PumpFun,
            base_mint: mint,
            quote_mint: keys::WSOL_MINT,
            first_seen: Slot(0),
        },
    );
    for _ in 0..2 {
        let deps: Vec<Pubkey> = state.subscriptions().into_iter().collect();
        load(&mut state, rpc, &deps);
    }
    state
}

/// Simulate Mode against a live cluster: discover a curve and a real buyer,
/// resolve state over RPC, run the engine's Simulate path (build with the
/// buyer as fee payer, simulate unsigned bytes with signature verification
/// off). Nothing is signed or submitted; no key exists.
fn simulate_on(url: &str, genesis: &str, cluster: ClusterId, label: &str) {
    let rpc = client_for(url);
    assert_eq!(rpc.genesis_hash().unwrap(), genesis, "wrong cluster");
    let (curve, mint, trader) = discover(&rpc);
    println!(
        "{label}: curve {} mint {} payer {}",
        tool_chain_tx::pubkey_to_base58(&curve),
        tool_chain_tx::pubkey_to_base58(&mint),
        tool_chain_tx::pubkey_to_base58(&trader)
    );
    let state = market(&rpc, curve, mint);
    state
        .resolve(&curve)
        .unwrap_or_else(|e| panic!("{label} curve does not resolve: {e}"));
    let dir = home().join(format!("sim-{label}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut engine = Engine::new(EngineParts {
        config: EngineConfig {
            engine_id: format!("{label}-simulate"),
            max_attempts: 1,
            queue_ttl_slots: 300,
            stuck_slots: 3_000,
            fee: tool_engine::builder::FeeInputs {
                urgency: Urgency::Normal,
                congestion: Congestion {
                    typical_priority_fee: Lamports::new(10_000),
                },
                execution_units: 300_000,
            },
            tip_accounts: vec![],
            paper_balance: 0,
            reconcile_every_slots: u64::MAX,
            alert_thresholds: tool_alerts::Thresholds::default(),
            alert_log: None,
            audit_log: None,
            ledger_path: None,
        },
        state,
        strategies: vec![StrategySlot {
            strategy: Box::new(RoundTrip {
                pool: curve,
                mint,
                spend: 20_000_000,
                bought: None,
                filled: false,
                sold: false,
            }),
            configured: Mode::Simulate,
        }],
        // The payer is a live trader borrowed for simulation only: its
        // balance is not ours to protect, and nothing is signed or sent.
        limits: RiskLimits {
            sol_balance_floor: Lamports::ZERO,
            ..RiskLimits::canary()
        },
        priorities: BTreeMap::new(),
        wallets: vec![WalletSpec {
            id: WalletId(1),
            pubkey: trader,
            label: format!("{label}-trader"),
            max_mode: Mode::Simulate,
            max_queue: 2,
        }],
        journal: FileJournal::open(dir.join("journal.bin"), FileSyncer).unwrap(),
        signer: None,
        format: Box::new(V0Format),
        fees: Box::new(TieredFeePolicy::default()),
        submission: Box::new(DefaultV1Submission),
        gate: LiveGate::new(false, cluster, dir.join("arm")),
        metrics: Arc::new(Metrics::new()),
    });
    let cluster = RpcCluster {
        rpc: client_for(url),
        jito: None,
    };
    // Risk needs the payer's balance: read it from chain into the live book.
    engine.open_live_wallet(WalletId(1), &cluster).unwrap();
    let slot = engine.state.slot();
    engine.tick(slot, Some(&cluster));
    let status = engine.status();
    for l in status.log.iter().rev() {
        println!("[{}] {} {}", l.slot, l.level, l.message);
    }
    let attempt = status.attempts.first().expect("an attempt was simulated");
    assert_eq!(attempt.mode, "simulate");
    assert_eq!(attempt.outcome, "simulated_ok", "{:?}", status.log);
}

#[test]
#[ignore = "network: devnet simulation (no funds, no key)"]
fn devnet_simulate_mode_builds_what_the_live_program_accepts() {
    simulate_on(URL, DEVNET_GENESIS, ClusterId::Devnet, "devnet");
}

#[test]
#[ignore = "network: mainnet simulation only (public RPC, no key, nothing signed or sent)"]
fn mainnet_simulate_mode_builds_what_the_live_program_accepts() {
    let url = std::env::var("TOOL_MAINNET_RPC")
        .unwrap_or_else(|_| "https://api.mainnet-beta.solana.com".into());
    simulate_on(&url, MAINNET_GENESIS, ClusterId::Mainnet, "mainnet");
}
