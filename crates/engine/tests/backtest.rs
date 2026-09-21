//! Backtest and shadow evaluation over the recorded pump.fun session: the
//! engine's own paper path, evaluated per strategy with every cost, and a
//! shadow check that catches a pool moving before the trade could land.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use serde_json::Value;
use tool_backtest::{Criteria, Verdict};
use tool_engine::backtest::{ReplayConfig, replay};
use tool_engine::gate::{Cluster as ClusterId, LiveGate};
use tool_engine::wallets::WalletSpec;
use tool_engine::{Engine, EngineConfig, EngineParts, StrategySlot};
use tool_execution::DefaultV1Submission;
use tool_fees::{Congestion, TieredFeePolicy, Urgency};
use tool_ingest::{AccountUpdate, IngestEvent};
use tool_journal::{FileJournal, FileSyncer};
use tool_market::state::MarketState;
use tool_metrics::Metrics;
use tool_risk::RiskLimits;
use tool_strategy::common::{ExitPolicy, ExitRule};
use tool_strategy::sniper::{Sniper, SniperConfig};
use tool_txfmt::V0Format;
use tool_types::{
    Certainty, EventKey, EventKind, EventProvenance, Lamports, MarketEvent, MarketPayload, Mode,
    ProtocolId, Pubkey, Signature, Slot, SourceId, StrategyId, WalletId,
};
use tool_wallet_graph::GraphConfig;

const MINT: &str = "4UpLwvdFvmNyEpZDPHuUfDkwckMqvHa92YHABQLapump";
const WSOL: &str = "So11111111111111111111111111111111111111112";

fn key(s: &str) -> Pubkey {
    tool_chain_tx::pubkey_from_base58(s).unwrap()
}

fn temp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("tool-backtest-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

/// The recorded session: curve accounts, a launch, and slots; optionally the
/// curve repriced (virtual SOL reserves doubled) one slot after the buy.
fn session(moved: bool) -> (Vec<IngestEvent>, u64) {
    let doc: Value = serde_json::from_slice(
        &fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/mainnet/pump/litesvm/snapshot-sol.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let slot = doc["context_slot"].as_u64().unwrap();
    let mint = key(MINT);
    let curve = tool_market::pump_curve_address(&mint);
    let mut events = Vec::new();
    let mut curve_update = None;
    for a in doc["accounts"].as_array().unwrap() {
        if !a["exists"].as_bool().unwrap_or(false) {
            continue;
        }
        let update = AccountUpdate {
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
            certainty: Certainty::Confirmed,
        };
        if update.pubkey == curve {
            curve_update = Some(update.clone());
        }
        events.push(IngestEvent::Account(update));
    }
    events.push(IngestEvent::Slot { slot: Slot(slot) });
    events.push(IngestEvent::Market(MarketEvent {
        key: EventKey {
            kind: EventKind::PoolCreated,
            signature: Signature::new([5; 64]),
            index: 0,
        },
        provenance: EventProvenance {
            source_id: SourceId::Replay,
            certainty: Certainty::Confirmed,
            slot: Slot(slot),
            write_version: None,
            recv_millis: 0,
        },
        payload: MarketPayload::PoolCreated {
            protocol: ProtocolId::PumpFun,
            pool: curve,
            base_mint: mint,
            quote_mint: key(WSOL),
            creator: None,
        },
    }));
    for s in 1..=10 {
        if moved && s == 2 {
            let mut update = curve_update.clone().expect("curve recorded");
            let mut data = update.data.to_vec();
            let virtual_sol = u64::from_le_bytes(data[16..24].try_into().unwrap());
            data[16..24].copy_from_slice(&(virtual_sol * 2).to_le_bytes());
            update.data = data.into();
            update.slot = Slot(slot + 2);
            update.write_version = 2;
            events.push(IngestEvent::Account(update));
        }
        events.push(IngestEvent::Slot {
            slot: Slot(slot + s),
        });
    }
    (events, slot)
}

fn engine(dir: &Path, tip: u64) -> Engine<FileSyncer> {
    let sniper = Sniper::new(SniperConfig {
        id: StrategyId("sniper".into()),
        mode: Mode::Paper,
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
    });
    Engine::new(EngineParts {
        config: EngineConfig {
            engine_id: "backtest".into(),
            max_attempts: 1,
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
            alert_log: None,
            audit_log: None,
            ledger_path: None,
        },
        state: MarketState::new(
            GraphConfig {
                funding_link_lamports: 1_000_000_000,
                co_trade_link: 3,
                snipe_window_slots: 5,
                scalp_hold_slots: 150,
                hold_slots: 216_000,
                min_closed_to_classify: 2,
            },
            vec![key(WSOL)],
        ),
        strategies: vec![StrategySlot {
            strategy: Box::new(sniper),
            configured: Mode::Paper,
        }],
        limits: RiskLimits::canary(),
        priorities: BTreeMap::new(),
        wallets: vec![WalletSpec {
            id: WalletId(1),
            pubkey: Pubkey::new([9; 32]),
            label: "paper".into(),
            max_mode: Mode::Paper,
            max_queue: 4,
        }],
        journal: FileJournal::open(dir.join("journal.bin"), FileSyncer).unwrap(),
        signer: None,
        format: Box::new(V0Format),
        fees: Box::new(TieredFeePolicy::default()),
        submission: Box::new(DefaultV1Submission),
        gate: LiveGate::new(false, ClusterId::Devnet, dir.join("arm")),
        metrics: Arc::new(Metrics::new()),
    })
}

fn config() -> ReplayConfig {
    ReplayConfig {
        latency_slots: 2,
        criteria: Criteria {
            min_fills: 2,
            min_achievable_bps: 8_000,
        },
    }
}

#[test]
fn a_replay_books_fills_costs_and_shadow_checks_per_strategy() {
    let dir = temp("steady");
    let (events, slot) = session(false);
    let count = events.len() as u64;
    let mut e = engine(&dir, 10_000);
    let report = replay(&mut e, events, config());
    assert_eq!(report.events, count);
    assert_eq!(report.from_slot, Some(Slot(slot)));
    assert_eq!(report.strategies.len(), 1, "{}", report.render());
    let s = &report.strategies[0];
    assert_eq!(s.strategy, "sniper");
    assert_eq!(s.fills, 2, "entry and time-stop exit: {}", report.render());
    assert!(s.rejections.is_empty(), "{:?}", s.rejections);
    // Every cost of the live route: a tipped trade pays the tip on paper too.
    assert_eq!(s.tips, 2 * 10_000);
    assert!(s.fees >= 2 * 5_000, "base fee at least: {}", s.fees);
    assert_eq!(s.rent, 2_039_280, "one token account, once");
    assert_eq!(
        s.net_realized,
        s.realized - i128::try_from(s.fees + s.tips).unwrap()
    );
    assert_eq!(s.open_positions, 0);
    assert_eq!(s.net_conservative, Some(s.net_realized - s.rent));
    // The pool did not move: both fills pass their guard after the latency.
    assert_eq!(
        (s.shadow_checked, s.shadow_achievable),
        (2, 2),
        "{}",
        report.render()
    );
    // A round trip against the curve's fee loses money: an honest no-go.
    assert!(
        s.realized < 0,
        "curve fees and spread cost money: {}",
        s.realized
    );
    assert!(matches!(s.verdict, Verdict::NoGo(_)), "{:?}", s.verdict);
    let text = report.render();
    assert!(text.contains("[sniper] NO-GO"), "{text}");
    assert!(text.contains("Caveats:"));
}

#[test]
fn a_pool_that_moves_before_landing_is_reported_as_a_missed_fill() {
    let dir = temp("moved");
    let (events, _) = session(true);
    let mut e = engine(&dir, 0);
    let report = replay(&mut e, events, config());
    let s = &report.strategies[0];
    assert!(s.fills >= 1, "{}", report.render());
    assert!(
        s.shadow_missed >= 1,
        "the buy's guard would have failed after the curve repriced: {}",
        report.render()
    );
    assert!(matches!(s.verdict, Verdict::NoGo(_)), "{:?}", s.verdict);
    assert_eq!(s.tips, 0, "untipped trades pay no tip");
}

#[test]
fn a_strategy_with_too_few_fills_is_insufficient_never_go() {
    let dir = temp("few");
    let (events, _) = session(false);
    let mut e = engine(&dir, 0);
    let report = replay(
        &mut e,
        events,
        ReplayConfig {
            latency_slots: 2,
            criteria: Criteria::default(),
        },
    );
    assert!(
        matches!(report.strategies[0].verdict, Verdict::Insufficient(_)),
        "{:?}",
        report.strategies[0].verdict
    );
}
