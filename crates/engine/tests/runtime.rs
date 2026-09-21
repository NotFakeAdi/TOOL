//! The engine process path: configuration → start (leases, journal) → a
//! recorded session replayed through the event loop, with status published
//! and a command answered over the bus.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde_json::Value;
use tool_bus::{Bus, InProcBus};
use tool_engine::run::{self, CommandEnvelope, CommandResult};
use tool_ingest::{AccountUpdate, IngestEvent, Recorder, Recording, ReplaySource};
use tool_types::{
    Certainty, EventKey, EventKind, EventProvenance, MarketEvent, MarketPayload, ProtocolId,
    Signature, Slot, SourceId,
};

const MINT: &str = "4UpLwvdFvmNyEpZDPHuUfDkwckMqvHa92YHABQLapump";
const WSOL: &str = "So11111111111111111111111111111111111111112";

fn key(s: &str) -> tool_types::Pubkey {
    tool_chain_tx::pubkey_from_base58(s).unwrap()
}

fn recording(dir: &Path) -> (std::path::PathBuf, u64) {
    let doc: Value = serde_json::from_slice(
        &fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/mainnet/pump/litesvm/snapshot-sol.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let slot = doc["context_slot"].as_u64().unwrap();
    let path = dir.join("session.jsonl");
    let mut rec = Recorder::create(&path).unwrap();
    for a in doc["accounts"].as_array().unwrap() {
        if !a["exists"].as_bool().unwrap_or(false) {
            continue;
        }
        rec.push(&IngestEvent::Account(AccountUpdate {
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
        }))
        .unwrap();
    }
    rec.push(&IngestEvent::Slot { slot: Slot(slot) }).unwrap();
    for s in 1..=6 {
        rec.push(&IngestEvent::Slot {
            slot: Slot(slot + s),
        })
        .unwrap();
    }
    rec.finish().unwrap();
    (path, slot)
}

/// The launch arrives already decoded (recordings hold source data only, so
/// it is inserted into the replayed event list after the first slot).
fn launch(slot: u64) -> IngestEvent {
    let mint = key(MINT);
    IngestEvent::Market(MarketEvent {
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
            pool: tool_market::pump_curve_address(&mint),
            base_mint: mint,
            quote_mint: key(WSOL),
            creator: None,
        },
    })
}

fn config(dir: &Path, recording: &Path) -> String {
    format!(
        r#"
allow_live_trading = false

[[wallets]]
id = 1
label = "paper-1"
role = "trading"
key = {{ store_path = "unused", entry_id = "paper-1" }}
max_mode = "paper"
address = "Ax8spz2XgK1gG7PTF45dFZj4BmefmhEt1LSTN84xU9fs"

[risk]
max_notional_per_tx = 50_000_000
max_exposure_per_wallet = 250_000_000
max_total_exposure = 500_000_000
max_fee_per_tx = 500_000
max_tip_per_tx = 2_000_000
daily_loss_stop = 100_000_000
sol_balance_floor = 50_000_000
max_open_positions = 5
max_exposure_per_mint = 100_000_000
max_exposure_per_strategy = 250_000_000
max_open_reservations = 5
daily_fee_tip_cap = 50_000_000
max_trades_per_window = 6
rate_window_slots = 150
max_cost_bps = 500

[[strategies]]
id = "sniper"
mode = "paper"
wallets = [1]

[strategies.params]
kind = "sniper"
protocols = ["pump"]
quote_mints = ["{WSOL}"]
spend = 10_000_000
daily_spend = 100_000_000
min_liquidity = 1
require_no_mint_authority = true
require_no_freeze_authority = true
max_transfer_fee_bps = 0
cooldown_slots = 0
max_event_age_slots = 10
max_stream_lag_slots = 5
max_pending_slots = 5
exec = {{ slippage_bps = 500, fee_cap = 100_000, tip_cap = 0 }}
exit = {{ time_stop_slots = 3 }}

[execution]
policy = "default-v1"

[engine]
id = "replay-test"
data_dir = "{data}"
keystore_passphrase_env = "UNUSED_IN_PAPER"
max_attempts = 1
queue_ttl_slots = 50
stuck_slots = 1500
reconcile_every_slots = 150
paper_balance = 1_000_000_000
execution_units = 300_000
typical_priority_fee = 10_000

[cluster]
rpc_url = "http://127.0.0.1:1"
expected_genesis = "offline"

[source]
kind = "replay"
path = "{rec}"

[bus]
kind = "none"
"#,
        data = dir.join("data").display(),
        rec = recording.display()
    )
}

#[tokio::test]
async fn a_recorded_session_replays_through_the_process_loop_with_bus_control() {
    let dir = std::env::temp_dir().join(format!("tool-runtime-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let (path, slot) = recording(&dir);
    let cfg = tool_config::Config::load_str(&config(&dir, &path)).unwrap();
    let mut started = run::start(&cfg, true).unwrap();
    assert_eq!(started.leases.len(), 1);
    // A second engine on the same host cannot take the same wallet.
    let second = run::start(&cfg, true);
    assert!(
        matches!(second, Err(run::RunError::Lease(_))),
        "exclusive wallet ownership"
    );

    let bus = Arc::new(InProcBus::new(64));
    let (status, command, result) = run::subjects("replay-test");
    let mut statuses = bus.subscribe(&status).unwrap();
    let mut results = bus.subscribe(&result).unwrap();
    let envelope = CommandEnvelope {
        id: "c1".into(),
        actor: "operator@test".into(),
        command: serde_json::from_str(r#"{"command":"reduce_limits","max_notional_per_tx":40000000,"max_total_exposure":null,"max_fee_per_tx":null,"max_tip_per_tx":null,"daily_loss_stop":null,"max_open_positions":null}"#).unwrap(),
    };
    let bus_dyn: Arc<dyn Bus> = bus.clone();
    // The command is queued before the loop starts; the loop drains it.
    let mut commands_rx = bus.subscribe(&command).unwrap();
    bus.publish(&command, serde_json::to_vec(&envelope).unwrap())
        .unwrap();
    assert!(commands_rx.try_recv().is_ok());
    let mut events = Recording::load(&path).unwrap().events;
    let first_slot = events
        .iter()
        .position(|e| matches!(e, IngestEvent::Slot { .. }))
        .unwrap();
    events.insert(first_slot + 1, launch(slot));
    let mut source = ReplaySource::from_events(events);
    let sender = bus.clone();
    let cmd_subject = command.clone();
    let payload = serde_json::to_vec(&envelope).unwrap();
    let stop = async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        sender.publish(&cmd_subject, payload).unwrap();
        tokio::time::sleep(Duration::from_millis(1_500)).await;
    };
    let events = run::run(&mut started, &mut source, Some(bus_dyn), 0, stop)
        .await
        .unwrap();
    assert!(events > 5);

    let status_json: Value = serde_json::from_slice(&statuses.recv().await.unwrap()).unwrap();
    assert_eq!(status_json["engine_id"], "replay-test");
    let result: CommandResult = serde_json::from_slice(&results.recv().await.unwrap()).unwrap();
    assert_eq!((result.id.as_str(), result.ok), ("c1", true), "{result:?}");

    let s = started.engine.status();
    assert!(
        s.attempts
            .iter()
            .any(|a| a.mode == "paper" && a.outcome == "paper_complete"),
        "events {events} pools {} slot {} lag {:?} decode {:?} {:?}",
        s.pools,
        s.slot,
        s.stream_lag_slots,
        s.decode,
        s.log
    );
    assert!(
        s.limits
            .iter()
            .any(|(k, v)| k == "max_notional_per_tx" && v == "40000000"),
        "limit lowered via the bus: {:?}",
        s.limits
    );
    assert!(s.audit.iter().any(|a| a.actor == "operator@test"));
    assert_eq!(s.launches.len(), 1, "the launch is in the feed");
    assert!(s.config.iter().any(|(k, _)| k == "strategy.sniper"));
    assert!(
        !format!("{:?}", s.config).contains("unused"),
        "no key locations in the summary"
    );
    let query = tool_engine::run::handle_query(
        &started.engine,
        br#"{"id":"q","kind":"token","key":"4UpLwvdFvmNyEpZDPHuUfDkwckMqvHa92YHABQLapump"}"#,
    );
    assert_eq!(query.error, None);
    assert_eq!(query.data.unwrap()["pools"].as_array().unwrap().len(), 1);
    if let Ok(out) = std::env::var("TOOL_STATUS_OUT") {
        fs::write(out, serde_json::to_vec_pretty(&s).unwrap()).unwrap();
    }
    let metrics = started.metrics.render_prometheus();
    assert!(metrics.contains("tool_events_total{kind=\"paper_fills\"}"));
}

#[test]
fn the_backtest_command_replays_a_recording_and_prints_the_report() {
    let dir = std::env::temp_dir().join(format!("tool-cli-backtest-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let (rec, _) = recording(&dir);
    let config_path = dir.join("engine.toml");
    fs::write(&config_path, config(&dir, &rec)).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_engine"))
        .args(["backtest", "--config"])
        .arg(&config_path)
        .arg("--recording")
        .arg(&rec)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("Backtest: slots"), "{stdout}");
    assert!(stdout.contains("fidelity DecisionsAndCosts"), "{stdout}");
    assert!(stdout.contains("Caveats:"), "{stdout}");
    // The live data directory is never touched by a backtest.
    assert!(!dir.join("data").join("journal.bin").exists());
}
