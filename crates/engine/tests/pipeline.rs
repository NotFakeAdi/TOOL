//! The whole pipeline over real pump.fun curve state recorded from mainnet.
//!
//! - paper: a launch event → sniper → opportunity/risk → wallet actor →
//!   builder → journal → paper fill with estimated costs → exit by rule;
//! - live, against a scripted cluster: gate, signer revalidation, durable
//!   journal before submission, identical-bytes rebroadcast, expiry, and a
//!   new signature only for a new attempt after expiry;
//! - operator commands cannot raise limits or modes.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use serde_json::Value;
use tool_chain_state::AccountRecord;
use tool_chain_tx::ChainTransaction;
use tool_engine::control::{Command, KillScope, ModeArg};
use tool_engine::gate::{Cluster as ClusterId, LiveGate};
use tool_engine::wallets::WalletSpec;
use tool_engine::{Cluster, Engine, EngineConfig, EngineParts, StrategySlot};
use tool_execution::lifecycle::{ChainView, Router, SignedMember};
use tool_execution::{DefaultV1Submission, RouteId};
use tool_fees::{Congestion, TieredFeePolicy, Urgency};
use tool_journal::{FileJournal, FileSyncer, RecordKind};
use tool_ledger::Holdings;
use tool_market::state::{MarketState, PoolEntry};
use tool_metrics::Metrics;
use tool_risk::RiskLimits;
use tool_rpc::RpcError;
use tool_rpc::solana::{Commitment, SignatureStatus, Simulation};
use tool_signer::{LocalSigner, RateLimit, SigningKey};
use tool_strategy::common::{ExitPolicy, ExitRule};
use tool_strategy::sniper::{Sniper, SniperConfig};
use tool_txfmt::V0Format;
use tool_types::{
    Certainty, EventKey, EventKind, EventProvenance, Lamports, MarketEvent, MarketPayload, Mode,
    ProtocolId, Pubkey, Signature, Slot, SourceId, StrategyId, WalletId,
};
use tool_wallet_graph::GraphConfig;

const WSOL: &str = "So11111111111111111111111111111111111111112";
const MINT: &str = "4UpLwvdFvmNyEpZDPHuUfDkwckMqvHa92YHABQLapump";

fn key(s: &str) -> Pubkey {
    tool_chain_tx::pubkey_from_base58(s).unwrap()
}

fn temp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("tool-engine-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn state() -> (MarketState, u64) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/mainnet/pump/litesvm/snapshot-sol.json");
    let doc: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let slot = doc["context_slot"].as_u64().unwrap();
    let mut s = MarketState::new(
        GraphConfig {
            funding_link_lamports: 1_000_000_000,
            co_trade_link: 3,
            snipe_window_slots: 5,
            scalp_hold_slots: 150,
            hold_slots: 216_000,
            min_closed_to_classify: 2,
        },
        vec![key(WSOL)],
    );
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
    let mint = key(MINT);
    s.register_pool(
        tool_market::pump_curve_address(&mint),
        PoolEntry {
            protocol: ProtocolId::PumpFun,
            base_mint: mint,
            quote_mint: key(WSOL),
            first_seen: Slot(slot),
        },
    );
    s.observe_cluster_slot(Slot(slot));
    (s, slot)
}

fn sniper(mode: Mode, tip: u64) -> Sniper {
    Sniper::new(sniper_config(mode, tip))
}

fn sniper_config(mode: Mode, tip: u64) -> SniperConfig {
    SniperConfig {
        id: StrategyId("sniper".into()),
        mode,
        wallets: vec![WalletId(1)],
        protocols: vec![ProtocolId::PumpFun],
        quote_mints: vec![key(WSOL)],
        spend: 10_000_000,
        daily_spend: 100_000_000,
        min_liquidity: 1,
        max_liquidity: None,
        min_market_cap: None,
        max_market_cap: None,
        min_holders: None,
        creator_denylist: vec![],
        creator_allowlist: None,
        max_creator_prior_launches: None,
        require_no_mint_authority: true,
        require_no_freeze_authority: true,
        max_transfer_fee_bps: 0,
        allow_token_2022: true,
        max_top_holders_bps: None,
        max_creator_bps: None,
        min_token_age_slots: None,
        max_token_age_slots: None,
        max_open_positions: None,
        multi_wallet_bundle: false,
        slippage_bps: 500,
        fee_cap: Lamports::new(100_000),
        tip_cap: Lamports::new(tip),
        cooldown_slots: 0,
        max_event_age_slots: 10,
        max_stream_lag_slots: 5,
        max_pending_slots: 5,
        exit: ExitPolicy::new(vec![ExitRule::TimeStop { slots: 3 }]),
    }
}

fn launch(slot: u64) -> MarketEvent {
    let mint = key(MINT);
    MarketEvent {
        key: EventKey {
            kind: EventKind::PoolCreated,
            signature: Signature::new([7; 64]),
            index: 0,
        },
        provenance: EventProvenance {
            source_id: SourceId::Fixture,
            certainty: Certainty::Confirmed,
            slot: Slot(slot),
            write_version: None,
            recv_millis: 0,
        },
        payload: MarketPayload::PoolCreated {
            protocol: ProtocolId::PumpFun,
            pool: tool_market::pump_curve_address(&mint),
            base_mint: mint,
            quote_mint: key(WSOL),
            creator: None,
        },
    }
}

fn engine(
    dir: &Path,
    mode: Mode,
    allow_live: bool,
    signer: Option<LocalSigner>,
    wallet: Pubkey,
) -> (Engine<FileSyncer>, u64) {
    engine_with(dir, mode, allow_live, signer, wallet, 0)
}

fn engine_with(
    dir: &Path,
    mode: Mode,
    allow_live: bool,
    signer: Option<LocalSigner>,
    wallet: Pubkey,
    tip: u64,
) -> (Engine<FileSyncer>, u64) {
    engine_of(
        dir,
        mode,
        allow_live,
        signer,
        vec![spec(1, wallet)],
        sniper(mode, tip),
    )
}

fn spec(id: u32, pubkey: Pubkey) -> WalletSpec {
    WalletSpec {
        id: WalletId(id),
        pubkey,
        label: format!("w{id}"),
        max_mode: Mode::Live,
        max_queue: 4,
    }
}

fn engine_of(
    dir: &Path,
    mode: Mode,
    allow_live: bool,
    signer: Option<LocalSigner>,
    wallets: Vec<WalletSpec>,
    strategy: Sniper,
) -> (Engine<FileSyncer>, u64) {
    let (state, slot) = state();
    let parts = EngineParts {
        config: EngineConfig {
            engine_id: "test".into(),
            max_attempts: 2,
            queue_ttl_slots: 50,
            stuck_slots: 1_000,
            fee: tool_engine::builder::FeeInputs {
                urgency: Urgency::Normal,
                congestion: Congestion {
                    typical_priority_fee: Lamports::new(5_000),
                },
                execution_units: 200_000,
            },
            tip_accounts: (100..108).map(|b| Pubkey::new([b; 32])).collect(),
            paper_balance: 1_000_000_000,
            reconcile_every_slots: 1_000_000,
            alert_thresholds: tool_alerts::Thresholds::default(),
            alert_log: Some(dir.join("alerts.jsonl")),
            audit_log: Some(dir.join("audit.jsonl")),
            ledger_path: Some(dir.join("ledger.bin")),
        },
        state,
        strategies: vec![StrategySlot {
            strategy: Box::new(strategy),
            configured: mode,
        }],
        limits: RiskLimits::canary(),
        priorities: BTreeMap::new(),
        wallets,
        journal: FileJournal::open(dir.join("journal.bin"), FileSyncer).unwrap(),
        signer,
        format: Box::new(V0Format),
        fees: Box::new(TieredFeePolicy::default()),
        submission: Box::new(DefaultV1Submission),
        gate: LiveGate::new(allow_live, ClusterId::Devnet, dir.join("arm")),
        metrics: Arc::new(Metrics::new()),
    };
    (Engine::new(parts), slot)
}

#[test]
fn paper_round_trip_on_recorded_curve_state() {
    let dir = temp("paper");
    let (mut e, slot) = engine(&dir, Mode::Paper, false, None, Pubkey::new([9; 32]));
    e.on_market_event(&launch(slot));
    e.tick(Slot(slot + 1), None);
    let status = e.status();
    assert_eq!(status.attempts.len(), 1, "{:?}", status.log);
    let buy = &status.attempts[0];
    assert_eq!(
        (buy.mode.as_str(), buy.outcome.as_str()),
        ("paper", "paper_complete")
    );
    assert!(buy.fee >= 5_000, "estimated fee charged: {}", buy.fee);
    assert_eq!(
        status.live_pnl.unpriced.len(),
        0,
        "the live book is untouched"
    );
    assert_eq!(
        status.paper_pnl.unpriced.len(),
        1,
        "one paper position, unpriced (no marks)"
    );
    let sol_after_buy = status.wallets[0].paper_sol.unwrap();
    assert!(sol_after_buy <= 1_000_000_000 - 10_000_000);

    // Time stop after 3 slots: the exit is sized from the paper position.
    e.on_slot(Slot(slot + 5));
    e.tick(Slot(slot + 5), None);
    let status = e.status();
    assert_eq!(status.attempts.len(), 2, "{:?}", status.log);
    assert!(status.paper_pnl.unpriced.is_empty(), "position closed");
    assert_eq!(
        status.paper_pnl.rent_deposited, "2039280",
        "one token account's rent, not one per fill"
    );
    assert_ne!(status.paper_pnl.realized, "0");

    // Journal: planned then terminal for both attempts, nothing signed.
    let recovery = FileJournal::<FileSyncer>::scan(dir.join("journal.bin")).unwrap();
    let kinds: Vec<RecordKind> = recovery.records.iter().map(|r| r.kind).collect();
    assert_eq!(
        kinds,
        vec![
            RecordKind::Planned,
            RecordKind::Terminal,
            RecordKind::Planned,
            RecordKind::Terminal
        ]
    );
    assert_eq!(status.open_reservations, 0);
}

struct Scripted {
    height: Cell<u64>,
    sent: RefCell<Vec<Vec<u8>>>,
    routes: RefCell<Vec<RouteId>>,
}

impl ChainView for Scripted {
    fn block_height(&self, _: Commitment) -> Result<u64, RpcError> {
        Ok(self.height.get())
    }
    fn statuses(&self, s: &[Signature]) -> Result<Vec<Option<SignatureStatus>>, RpcError> {
        Ok(vec![None; s.len()])
    }
}

impl Router for Scripted {
    fn submit(&self, route: RouteId, members: &[SignedMember]) -> Result<Option<String>, RpcError> {
        self.routes.borrow_mut().push(route);
        for m in members {
            self.sent.borrow_mut().push(m.bytes.clone());
        }
        Ok(None)
    }
}

impl Cluster for Scripted {
    fn latest_blockhash(&self) -> Result<([u8; 32], u64), RpcError> {
        let h = self.height.get();
        let mut hash = [0u8; 32];
        hash[..8].copy_from_slice(&h.to_le_bytes());
        Ok((hash, h + 10))
    }
    fn block_height(&self) -> Result<u64, RpcError> {
        Ok(self.height.get())
    }
    fn simulate(&self, _: &[u8]) -> Result<Simulation, RpcError> {
        Err(RpcError::Transport {
            method: "simulateTransaction".into(),
            reason: "not scripted".into(),
        })
    }
    fn transaction(&self, _: &Signature) -> Result<Option<ChainTransaction>, RpcError> {
        Ok(None)
    }
    fn holdings(&self, _: &Pubkey) -> Result<Holdings, RpcError> {
        Ok(Holdings {
            sol: 5_000_000_000,
            tokens: BTreeMap::new(),
        })
    }
    fn chain(&self) -> &dyn ChainView {
        self
    }
    fn router(&self) -> &dyn Router {
        self
    }
}

fn signer() -> LocalSigner {
    LocalSigner::new(
        vec![SigningKey::from_seed(&[42; 32])],
        RateLimit {
            max_signatures: 10,
            window_slots: 100,
        },
        None,
    )
}

#[test]
fn live_path_journals_before_sending_rebroadcasts_identical_bytes_and_resigns_only_a_new_attempt() {
    let dir = temp("live");
    let key = SigningKey::from_seed(&[42; 32]);
    let wallet = key.pubkey();
    let cluster = Scripted {
        height: Cell::new(1_000),
        sent: RefCell::new(Vec::new()),
        routes: RefCell::new(Vec::new()),
    };

    // Not armed: refused before anything is journaled.
    let (mut e, slot) = engine(&dir, Mode::Live, true, Some(signer()), wallet);
    e.open_live_wallet(WalletId(1), &cluster).unwrap();
    e.on_market_event(&launch(slot));
    e.tick(Slot(slot + 1), Some(&cluster));
    assert!(cluster.sent.borrow().is_empty());
    assert!(
        e.status()
            .log
            .iter()
            .any(|l| l.message.contains("live gate")),
        "{:?}",
        e.status().log
    );

    // Armed for devnet.
    let dir = temp("live-armed");
    let (mut e, slot) = engine(&dir, Mode::Live, true, Some(signer()), wallet);
    LiveGate::new(true, ClusterId::Devnet, dir.join("arm"))
        .arm(now(), 600)
        .unwrap();
    e.open_live_wallet(WalletId(1), &cluster).unwrap();
    e.on_market_event(&launch(slot));
    e.tick(Slot(slot + 1), Some(&cluster));
    let first = cluster.sent.borrow().clone();
    assert_eq!(first.len(), 1, "{:?}", e.status().log);
    let decoded = tool_chain_tx::wire::decode(&first[0]).unwrap();
    assert!(tool_signer::verify(
        &wallet,
        &tool_chain_tx::wire::message_bytes(&decoded).unwrap(),
        &decoded.signatures[0]
    ));

    // Pending, far from expiry: the same bytes again, never new ones.
    cluster.height.set(1_002);
    e.tick(Slot(slot + 2), Some(&cluster));
    {
        let sent = cluster.sent.borrow();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1], sent[0], "rebroadcast must be byte-identical");
    }

    // Past last valid height at finalized: expired, reservation released,
    // a new attempt is a new decision with a new blockhash and signature.
    cluster.height.set(1_011);
    e.tick(Slot(slot + 3), Some(&cluster));
    e.on_slot(Slot(slot + 4));
    e.tick(Slot(slot + 4), Some(&cluster));
    let status = e.status();
    assert!(
        status.attempts.iter().any(|a| a.outcome == "expired"),
        "{:?}",
        status.log
    );
    let sent = cluster.sent.borrow();
    let first_sig = tool_chain_tx::wire::decode(&sent[0]).unwrap().signatures[0];
    let last_sig = tool_chain_tx::wire::decode(sent.last().unwrap())
        .unwrap()
        .signatures[0];
    assert_ne!(
        last_sig, first_sig,
        "the new attempt is signed anew, over a new blockhash"
    );
    let recovery = FileJournal::<FileSyncer>::scan(dir.join("journal.bin")).unwrap();
    let kinds: Vec<(u32, RecordKind)> = recovery
        .records
        .iter()
        .map(|r| (r.attempt, r.kind))
        .collect();
    // Planned and Signed precede the first Submitted of each attempt.
    for attempt in 0..=1 {
        let of: Vec<RecordKind> = kinds
            .iter()
            .filter(|(a, _)| *a == attempt)
            .map(|(_, k)| *k)
            .collect();
        assert_eq!(
            &of[..3],
            &[
                RecordKind::Planned,
                RecordKind::Signed,
                RecordKind::Submitted
            ],
            "attempt {attempt}: {of:?}"
        );
    }
    assert_eq!(
        kinds
            .iter()
            .filter(|(a, k)| *a == 0 && *k == RecordKind::Terminal)
            .count(),
        1
    );
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[test]
fn a_wallet_caps_the_mode_and_operators_move_only_below_the_configured_one() {
    // OFF < PAPER < SIMULATE < LIVE. A live strategy on a paper-capped
    // wallet trades on paper.
    let dir = temp("ladder");
    let mut capped = spec(1, Pubkey::new([9; 32]));
    capped.max_mode = Mode::Paper;
    let (mut e, slot) = engine_of(
        &dir,
        Mode::Live,
        false,
        None,
        vec![capped],
        sniper(Mode::Live, 0),
    );
    e.on_market_event(&launch(slot));
    e.tick(Slot(slot + 1), None);
    let status = e.status();
    assert_eq!(status.attempts.len(), 1, "{:?}", status.log);
    assert_eq!(
        status.attempts[0].mode, "paper",
        "the wallet's ceiling wins"
    );

    // A paper-configured strategy: simulate and live are raises, refused;
    // off and back to paper are allowed.
    let dir = temp("ladder-paper");
    let (mut e, _) = engine(&dir, Mode::Paper, false, None, Pubkey::new([9; 32]));
    let id = StrategyId("sniper".into());
    for (to, allowed, now) in [
        (ModeArg::Simulate, false, Mode::Paper),
        (ModeArg::Live, false, Mode::Paper),
        (ModeArg::Off, true, Mode::Off),
        (ModeArg::Paper, true, Mode::Paper),
    ] {
        let r = e.command(
            Command::SetMode {
                strategy: "sniper".into(),
                mode: to,
            },
            "op",
        );
        assert_eq!(r.is_ok(), allowed, "{to:?}: {r:?}");
        assert_eq!(e.mode(&id), now);
    }
}

#[test]
fn commands_lower_but_never_raise() {
    let dir = temp("commands");
    let (mut e, _) = engine(&dir, Mode::Paper, false, None, Pubkey::new([9; 32]));
    assert!(
        e.command(
            Command::SetMode {
                strategy: "sniper".into(),
                mode: ModeArg::Live
            },
            "op"
        )
        .is_err()
    );
    assert!(
        e.command(
            Command::SetMode {
                strategy: "sniper".into(),
                mode: ModeArg::Off
            },
            "op"
        )
        .is_ok()
    );
    assert_eq!(e.mode(&StrategyId("sniper".into())), Mode::Off);
    assert!(
        e.command(
            Command::ReduceLimits {
                max_notional_per_tx: Some(u64::MAX),
                max_total_exposure: None,
                max_fee_per_tx: None,
                max_tip_per_tx: None,
                daily_loss_stop: None,
                max_open_positions: None
            },
            "op"
        )
        .is_err()
    );
    assert!(
        e.command(
            Command::ReduceLimits {
                max_notional_per_tx: Some(1),
                max_total_exposure: None,
                max_fee_per_tx: None,
                max_tip_per_tx: None,
                daily_loss_stop: None,
                max_open_positions: None
            },
            "op"
        )
        .is_ok()
    );
    assert!(
        e.command(
            Command::Kill {
                scope: KillScope::Global
            },
            "op"
        )
        .is_ok()
    );
    assert!(
        e.command(Command::Resume {}, "op").is_err(),
        "an engaged kill switch is not cleared remotely"
    );
    assert!(e.command(Command::Pause {}, "op").is_err());
    let audit = fs::read_to_string(dir.join("audit.jsonl")).unwrap();
    assert_eq!(audit.lines().count(), 7);
    assert!(audit.contains("\"actor\":\"op\""));
}

#[test]
fn a_tipped_trade_goes_to_the_block_engine_with_its_tip_in_the_signed_transaction() {
    let key = SigningKey::from_seed(&[42; 32]);
    let wallet = key.pubkey();
    let cluster = Scripted {
        height: Cell::new(1_000),
        sent: RefCell::new(Vec::new()),
        routes: RefCell::new(Vec::new()),
    };
    let dir = temp("bundle");
    let (mut e, slot) = engine_with(&dir, Mode::Live, true, Some(signer()), wallet, 5_000);
    LiveGate::new(true, ClusterId::Devnet, dir.join("arm"))
        .arm(now(), 600)
        .unwrap();
    e.open_live_wallet(WalletId(1), &cluster).unwrap();
    e.on_market_event(&launch(slot));
    e.tick(Slot(slot + 1), Some(&cluster));
    assert_eq!(
        cluster.routes.borrow().as_slice(),
        &[RouteId::JitoBundle],
        "{:?}",
        e.status().log
    );
    let sent = cluster.sent.borrow();
    let tx = tool_chain_tx::wire::decode(&sent[0]).unwrap();
    assert!(tool_signer::verify(
        &wallet,
        &tool_chain_tx::wire::message_bytes(&tx).unwrap(),
        &tx.signatures[0]
    ));
    // The tip is a system transfer to one of the published tip accounts.
    let tip_accounts: Vec<Pubkey> = (100..108).map(|b| Pubkey::new([b; 32])).collect();
    let tip = tx.instructions.iter().find_map(|ix| {
        let program = tx.static_keys[usize::from(ix.program_id_index)];
        let accounts = ix
            .accounts
            .iter()
            .map(|i| tool_types::tx::AccountMeta::readonly(tx.static_keys[usize::from(*i)]))
            .collect();
        tool_types::programs::decode_system_transfer(&tool_types::tx::Instruction {
            program_id: program,
            accounts,
            data: ix.data.clone(),
        })
        .filter(|(_, to, _)| tip_accounts.contains(to))
    });
    assert_eq!(
        tip.map(|(from, _, lamports)| (from, lamports)),
        Some((wallet, 5_000))
    );
    let recovery = FileJournal::<FileSyncer>::scan(dir.join("journal.bin")).unwrap();
    let planned: Value = serde_json::from_slice(&recovery.records[0].payload).unwrap();
    assert_eq!(planned["route"], "jito_bundle");
    assert!(
        planned["policies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "bundler-v1")
    );
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

/// The unsigned messages a paper attempt journaled for its route.
fn paper_messages(dir: &Path) -> (Value, Vec<Vec<u8>>) {
    let recovery = FileJournal::<FileSyncer>::scan(dir.join("journal.bin")).unwrap();
    let planned: Value = serde_json::from_slice(&recovery.records[0].payload).unwrap();
    let messages = planned["summary"]["unsigned_messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| unhex(m.as_str().unwrap()))
        .collect();
    (planned, messages)
}

/// Instructions resolved to (program, accounts, data), dropping transfers to
/// the tip accounts.
fn resolved_without_tip(
    tx: &tool_chain_tx::WireTransaction,
) -> Vec<(Pubkey, Vec<Pubkey>, Vec<u8>)> {
    let tip_accounts: Vec<Pubkey> = (100..108).map(|b| Pubkey::new([b; 32])).collect();
    tx.instructions
        .iter()
        .map(|ix| {
            (
                tx.static_keys[usize::from(ix.program_id_index)],
                ix.accounts
                    .iter()
                    .map(|i| tx.static_keys[usize::from(*i)])
                    .collect::<Vec<_>>(),
                ix.data.clone(),
            )
        })
        .filter(|(program, accounts, data)| {
            tool_types::programs::decode_system_transfer(&tool_types::tx::Instruction {
                program_id: *program,
                accounts: accounts
                    .iter()
                    .map(|a| tool_types::tx::AccountMeta::readonly(*a))
                    .collect(),
                data: data.clone(),
            })
            .is_none_or(|(_, to, _)| !tip_accounts.contains(&to))
        })
        .collect()
}

/// Decode an unsigned message by giving it an all-zero signature.
fn unsigned(message: &[u8]) -> tool_chain_tx::WireTransaction {
    let mut bytes = vec![1u8];
    bytes.extend_from_slice(&[0u8; 64]);
    bytes.extend_from_slice(message);
    tool_chain_tx::wire::decode(&bytes).unwrap()
}

#[test]
fn paper_journals_the_exact_unsigned_message_live_signs_apart_from_the_blockhash() {
    let key = SigningKey::from_seed(&[42; 32]);
    let wallet = key.pubkey();

    let paper_dir = temp("identity-paper");
    let (mut p, slot) = engine(&paper_dir, Mode::Paper, false, None, wallet);
    p.on_market_event(&launch(slot));
    p.tick(Slot(slot + 1), None);
    let (planned, messages) = paper_messages(&paper_dir);
    assert_eq!(planned["route"], "rpc");
    assert_eq!(messages.len(), 1, "{planned}");

    let cluster = Scripted {
        height: Cell::new(1_000),
        sent: RefCell::new(Vec::new()),
        routes: RefCell::new(Vec::new()),
    };
    let live_dir = temp("identity-live");
    let (mut l, _) = engine(&live_dir, Mode::Live, true, Some(signer()), wallet);
    LiveGate::new(true, ClusterId::Devnet, live_dir.join("arm"))
        .arm(now(), 600)
        .unwrap();
    l.open_live_wallet(WalletId(1), &cluster).unwrap();
    l.on_market_event(&launch(slot));
    l.tick(Slot(slot + 1), Some(&cluster));
    let sent = cluster.sent.borrow();
    assert_eq!(sent.len(), 1, "{:?}", l.status().log);
    let mut live = tool_chain_tx::wire::decode(&sent[0]).unwrap();
    assert_ne!(live.recent_blockhash, [0; 32]);
    live.recent_blockhash = [0; 32];
    assert_eq!(
        tool_chain_tx::wire::message_bytes(&live).unwrap(),
        messages[0],
        "paper built, byte for byte, the message live signed (blockhash aside)"
    );
}

#[test]
fn paper_charges_the_tip_and_journals_the_legs_live_bundles_apart_from_the_tip() {
    let key = SigningKey::from_seed(&[42; 32]);
    let wallet = key.pubkey();

    let paper_dir = temp("identity-paper-tip");
    let (mut p, slot) = engine_with(&paper_dir, Mode::Paper, false, None, wallet, 5_000);
    p.on_market_event(&launch(slot));
    p.tick(Slot(slot + 1), None);
    let (planned, messages) = paper_messages(&paper_dir);
    assert_eq!(planned["route"], "jito_bundle");
    assert_eq!(planned["summary"]["tip"], 5_000);
    let status = p.status();
    assert_eq!(status.attempts[0].tip, 5_000, "the tip is a paper cost");
    assert_eq!(status.paper_pnl.tips, "5000");

    let cluster = Scripted {
        height: Cell::new(1_000),
        sent: RefCell::new(Vec::new()),
        routes: RefCell::new(Vec::new()),
    };
    let live_dir = temp("identity-live-tip");
    let (mut l, _) = engine_with(&live_dir, Mode::Live, true, Some(signer()), wallet, 5_000);
    LiveGate::new(true, ClusterId::Devnet, live_dir.join("arm"))
        .arm(now(), 600)
        .unwrap();
    l.open_live_wallet(WalletId(1), &cluster).unwrap();
    l.on_market_event(&launch(slot));
    l.tick(Slot(slot + 1), Some(&cluster));
    let sent = cluster.sent.borrow();
    assert_eq!(sent.len(), messages.len(), "{:?}", l.status().log);
    for (live_bytes, paper_message) in sent.iter().zip(&messages) {
        let live = tool_chain_tx::wire::decode(live_bytes).unwrap();
        assert_eq!(
            resolved_without_tip(&live),
            resolved_without_tip(&unsigned(paper_message)),
            "same instructions, accounts and data once the tip transfer is set aside"
        );
    }
}

#[test]
fn a_two_wallet_bundle_is_built_charged_and_booked_per_wallet_in_paper_as_live_signs_it() {
    let (w1, w2) = (
        SigningKey::from_seed(&[42; 32]).pubkey(),
        SigningKey::from_seed(&[43; 32]).pubkey(),
    );
    let bundle = |mode| {
        let mut c = sniper_config(mode, 5_000);
        c.wallets = vec![WalletId(1), WalletId(2)];
        c.multi_wallet_bundle = true;
        Sniper::new(c)
    };

    let paper_dir = temp("two-wallet-paper");
    let (mut p, slot) = engine_of(
        &paper_dir,
        Mode::Paper,
        false,
        None,
        vec![spec(1, w1), spec(2, w2)],
        bundle(Mode::Paper),
    );
    p.on_market_event(&launch(slot));
    p.tick(Slot(slot + 1), None);
    let (planned, messages) = paper_messages(&paper_dir);
    assert_eq!(planned["route"], "jito_bundle", "{:?}", p.status().log);
    assert_eq!(messages.len(), 2, "one transaction per wallet");
    let payers: Vec<Pubkey> = messages
        .iter()
        .map(|m| unsigned(m).static_keys[0])
        .collect();
    assert_eq!(payers, vec![w1, w2], "each leg paid by its own wallet");
    let status = p.status();
    let sol = |id: u32| {
        status
            .wallets
            .iter()
            .find(|w| w.id == id)
            .and_then(|w| w.paper_sol)
            .unwrap()
    };
    assert!(
        sol(1) <= 1_000_000_000 - 10_000_000,
        "wallet 1 paid its buy"
    );
    assert!(
        sol(2) <= 1_000_000_000 - 10_000_000 - 5_000,
        "wallet 2 paid its buy and the tip"
    );
    assert_eq!(status.paper_pnl.tips, "5000", "one tip for the bundle");
    assert_eq!(status.paper_pnl.unpriced.len(), 2, "a position per wallet");

    // Live signs the same two transactions (tip aside), each with its own
    // wallet's key, as one bundle.
    let cluster = Scripted {
        height: Cell::new(1_000),
        sent: RefCell::new(Vec::new()),
        routes: RefCell::new(Vec::new()),
    };
    let live_dir = temp("two-wallet-live");
    let signer = LocalSigner::new(
        vec![
            SigningKey::from_seed(&[42; 32]),
            SigningKey::from_seed(&[43; 32]),
        ],
        RateLimit {
            max_signatures: 10,
            window_slots: 100,
        },
        None,
    );
    let (mut l, _) = engine_of(
        &live_dir,
        Mode::Live,
        true,
        Some(signer),
        vec![spec(1, w1), spec(2, w2)],
        bundle(Mode::Live),
    );
    LiveGate::new(true, ClusterId::Devnet, live_dir.join("arm"))
        .arm(now(), 600)
        .unwrap();
    l.open_live_wallet(WalletId(1), &cluster).unwrap();
    l.open_live_wallet(WalletId(2), &cluster).unwrap();
    l.on_market_event(&launch(slot));
    l.tick(Slot(slot + 1), Some(&cluster));
    let sent = cluster.sent.borrow();
    assert_eq!(sent.len(), 2, "{:?}", l.status().log);
    assert_eq!(*cluster.routes.borrow(), vec![RouteId::JitoBundle]);
    for ((live_bytes, paper_message), wallet) in sent.iter().zip(&messages).zip([w1, w2]) {
        let live = tool_chain_tx::wire::decode(live_bytes).unwrap();
        assert!(
            tool_signer::verify(
                &wallet,
                &tool_chain_tx::wire::message_bytes(&live).unwrap(),
                &live.signatures[0]
            ),
            "signed by its own wallet"
        );
        assert_eq!(
            resolved_without_tip(&live),
            resolved_without_tip(&unsigned(paper_message)),
            "paper built what live signed"
        );
    }
}

#[test]
fn flatten_exits_every_paper_position_through_the_pipeline_once_and_is_audited() {
    let dir = temp("flatten");
    let (mut e, slot) = engine(&dir, Mode::Paper, false, None, Pubkey::new([9; 32]));
    assert!(
        e.command(Command::Flatten { wallet: Some(7) }, "operator")
            .is_err(),
        "an unknown wallet is refused"
    );
    e.on_market_event(&launch(slot));
    e.tick(Slot(slot + 1), None);
    assert_eq!(e.status().paper_pnl.unpriced.len(), 1);

    let result = e
        .command(Command::Flatten { wallet: None }, "operator")
        .unwrap();
    assert!(result.starts_with("1 exit intents"), "{result}");
    let again = e
        .command(Command::Flatten { wallet: Some(1) }, "operator")
        .unwrap();
    assert!(
        again.starts_with("0 exit intents"),
        "an exit already pending is not stacked: {again}"
    );
    e.tick(Slot(slot + 2), None);
    let status = e.status();
    assert!(
        status.paper_pnl.unpriced.is_empty(),
        "position closed: {:?}",
        status.log
    );
    let exit = &status.attempts[0];
    assert_eq!(
        (exit.strategy.as_str(), exit.outcome.as_str()),
        ("operator-flatten", "paper_complete")
    );
    assert_eq!(status.attempts.len(), 2, "one buy, one exit");
    assert_eq!(status.audit.len(), 3, "refusal and both requests audited");
    assert_eq!(
        status
            .audit
            .iter()
            .filter(|a| a.result.starts_with("refused"))
            .count(),
        1
    );
    assert!(
        status
            .metrics
            .contains("tool_events_total{kind=\"flatten_requests\"} 2"),
        "{}",
        status.metrics
    );
    // Nothing left to flatten.
    let none = e
        .command(Command::Flatten { wallet: None }, "operator")
        .unwrap();
    assert!(none.starts_with("0 exit intents"), "{none}");
}

#[test]
fn a_stream_blockhash_serves_new_attempts_without_an_rpc_round_trip() {
    let key = SigningKey::from_seed(&[42; 32]);
    let wallet = key.pubkey();
    let cluster = Scripted {
        height: Cell::new(1_000),
        sent: RefCell::new(Vec::new()),
        routes: RefCell::new(Vec::new()),
    };
    let dir = temp("stream-blockhash");

    let (mut e, slot) = engine(&dir, Mode::Live, true, Some(signer()), wallet);
    LiveGate::new(true, ClusterId::Devnet, dir.join("arm"))
        .arm(now(), 600)
        .unwrap();
    e.open_live_wallet(WalletId(1), &cluster).unwrap();
    // Block meta from the stream: a blockhash at block height 1 000.
    e.on_block_meta(Slot(slot), 1_000, [9; 32]);
    e.on_market_event(&launch(slot));
    e.tick(Slot(slot + 1), Some(&cluster));
    {
        let sent = cluster.sent.borrow();
        assert_eq!(sent.len(), 1, "{:?}", e.status().log);
        let tx = tool_chain_tx::wire::decode(&sent[0]).unwrap();
        assert_eq!(
            tx.recent_blockhash, [9; 32],
            "the stream's blockhash, not the cluster's"
        );
    }

    // Block meta stopped while slots kept coming: the stream blockhash is
    // too old to trust, so the cluster is asked instead.
    let dir = temp("stream-blockhash-stale");
    let (mut e, slot) = engine(&dir, Mode::Live, true, Some(signer()), wallet);
    LiveGate::new(true, ClusterId::Devnet, dir.join("arm"))
        .arm(now(), 600)
        .unwrap();
    e.open_live_wallet(WalletId(1), &cluster).unwrap();
    e.on_block_meta(Slot(slot), 1_000, [9; 32]);
    e.on_slot(Slot(slot + 40));
    // Ingest keeps up (an unrelated account update), so only block meta lags.
    e.on_account(AccountRecord {
        pubkey: Pubkey::new([5; 32]),
        owner: Pubkey::new([6; 32]),
        lamports: 1,
        data: vec![].into(),
        slot: Slot(slot + 40),
        write_version: 1,
        executable: false,
    });
    e.on_market_event(&launch(slot + 40));
    e.tick(Slot(slot + 41), Some(&cluster));
    let sent = cluster.sent.borrow();
    assert_eq!(sent.len(), 2, "{:?}", e.status().log);
    let tx = tool_chain_tx::wire::decode(sent.last().unwrap()).unwrap();
    assert_ne!(
        tx.recent_blockhash, [9; 32],
        "a stale stream blockhash is not used"
    );
    assert_eq!(
        tx.recent_blockhash[..8],
        1_000u64.to_le_bytes(),
        "the cluster's blockhash"
    );
}
