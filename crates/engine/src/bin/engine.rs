//! `engine`: run the trading engine, check configuration, manage keystore
//! entries, and arm or disarm live trading.
//!
//! ```text
//! engine check  --config <file>
//! engine run    --config <file> [--offline]
//! engine arm    --config <file> --minutes <n>
//! engine disarm --config <file>
//! engine keys new  --keystore <file> --label <label> [--fee-payer]
//! engine keys list --keystore <file>
//! engine backfill --config <file> --address <base58>... [--max <n>] [--rps <n>]
//! engine backtest --config <file> --recording <file> [--latency <slots>]
//! engine inspect  --data-dir <dir>
//! ```
//!
//! Key commands print public keys only. The passphrase comes from the
//! environment variable `TOOL_KEYSTORE_PASSPHRASE` (or the one the config
//! names), never from arguments, so it does not land in shell history.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use tool_bus::Bus;
use tool_bus::nats::NatsBus;
use tool_config::{BusSection, SourceSection};
use tool_engine::gate::{Cluster as ClusterId, LiveGate};
use tool_engine::run::{self, RunError};
use tool_ingest::{Recording, ReplaySource, YellowstoneConfig, YellowstoneSource};
use tool_signer::{KdfParams, KeyRole, Keystore};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: engine <check|preflight|run|arm|disarm|keys|backfill|backtest|inspect> ... (see the crate documentation)"
    );
    ExitCode::from(2)
}

/// Every value given for a repeatable option.
fn args_of(args: &[String], name: &str) -> Vec<String> {
    args.windows(2)
        .filter(|w| w[0] == name)
        .map(|w| w[1].clone())
        .collect()
}

/// `engine backfill --config c.toml --address <base58>... [--max N] [--rps R]`:
/// fetch recent history of the addresses into `<data_dir>/backfill`, rate
/// limited and resumable. The engine rebuilds intelligence from it at start.
fn backfill(config: &tool_config::Config, args: &[String]) -> ExitCode {
    use tool_engine::backfill::{self, BackfillLimits, BackfillStore, RateLimiter, SystemPacer};
    let addresses: Result<Vec<_>, _> = args_of(args, "--address")
        .iter()
        .map(|a| tool_chain_tx::pubkey_from_base58(a))
        .collect();
    let addresses = match addresses {
        Ok(a) if !a.is_empty() => a,
        Ok(_) => return usage(),
        Err(e) => return fail(e),
    };
    let max = arg(args, "--max")
        .and_then(|m| m.parse().ok())
        .unwrap_or(1_000);
    let rps = arg(args, "--rps").and_then(|m| m.parse().ok()).unwrap_or(5);
    let url = match run::endpoint("cluster.rpc_url", &config.cluster.rpc_url) {
        Ok(u) => u,
        Err(e) => return fail(e),
    };
    let rpc = tool_rpc::SolanaRpc::new(
        Arc::new(tool_rpc::HttpTransport::new(
            std::time::Duration::from_secs(20),
        )),
        &url,
    );
    match rpc.genesis_hash() {
        Ok(g) if g == config.cluster.expected_genesis => {}
        Ok(g) => return fail(format!("wrong cluster: genesis {g}")),
        Err(e) => return fail(e),
    }
    let dir = PathBuf::from(&config.engine.data_dir).join("backfill");
    let (mut store, _) = match BackfillStore::open(&dir) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let result = backfill::run(
        &rpc,
        &mut store,
        &addresses,
        BackfillLimits {
            page: 100,
            max_per_address: max,
        },
        &mut RateLimiter::new(rps, 1),
        &SystemPacer::default(),
        &mut |_| {},
    );
    match result {
        Ok(stats) => {
            println!(
                "backfill: {} pages, {} fetched, {} already stored, {} missing; {} stored in {}",
                stats.pages,
                stats.fetched,
                stats.skipped,
                stats.missing,
                store.len(),
                dir.display()
            );
            ExitCode::SUCCESS
        }
        // Progress up to the failure is stored; running again resumes.
        Err(e) => fail(format!("{e} (progress kept; run again to resume)")),
    }
}

/// `engine backtest --config c.toml --recording session.jsonl [--latency N]`:
/// replay a recording through the engine's paper path with every strategy in
/// paper mode, in a scratch data directory, and print the go/no-go report.
fn backtest(config: &tool_config::Config, args: &[String]) -> ExitCode {
    use tool_engine::backtest::{ReplayConfig, replay};
    let Some(path) = arg(args, "--recording") else {
        return usage();
    };
    let latency = arg(args, "--latency")
        .and_then(|m| m.parse().ok())
        .unwrap_or(2);
    let mut paper = config.clone();
    paper.allow_live_trading = false;
    for s in &mut paper.strategies {
        if s.mode != tool_config::Mode::Off {
            s.mode = tool_config::Mode::Paper;
        }
    }
    let scratch = std::env::temp_dir().join(format!("tool-backtest-{}", std::process::id()));
    paper.engine.data_dir = scratch.display().to_string();
    let recording = match Recording::load(&path) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    let mut started = match run::start(&paper, true) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let report = replay(
        &mut started.engine,
        recording.events,
        ReplayConfig {
            latency_slots: latency,
            ..ReplayConfig::default()
        },
    );
    println!("{}", report.render());
    let _ = std::fs::remove_dir_all(&scratch);
    ExitCode::SUCCESS
}

fn fail(e: impl std::fmt::Display) -> ExitCode {
    eprintln!("error: {e}");
    ExitCode::FAILURE
}

/// `engine inspect --data-dir <dir>`: a read-only summary of a data
/// directory's durable state, for restore drills and incident review. It
/// opens nothing for writing, so it never trims a torn tail.
fn inspect(dir: &std::path::Path) -> ExitCode {
    use std::collections::BTreeMap;
    use tool_journal::{FileJournal, FileSyncer, RecordKind};

    let journal = dir.join("journal.bin");
    match FileJournal::<FileSyncer>::scan(&journal) {
        Ok(r) => {
            let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
            let mut state: BTreeMap<([u8; 32], u32), bool> = BTreeMap::new();
            for rec in &r.records {
                let kind = match rec.kind {
                    RecordKind::Planned => "planned",
                    RecordKind::Signed => "signed",
                    RecordKind::Submitted => "submitted",
                    RecordKind::Terminal => "terminal",
                };
                *kinds.entry(kind).or_default() += 1;
                let terminal = state
                    .entry((*rec.intent_id.as_bytes(), rec.attempt))
                    .or_default();
                *terminal |= rec.kind == RecordKind::Terminal;
            }
            let open = state.values().filter(|t| !**t).count();
            println!(
                "journal: {} records {kinds:?}; {} attempts, {open} not terminal; torn tail {} bytes",
                r.records.len(),
                state.len(),
                r.torn_tail_bytes
            );
        }
        Err(e) => return fail(format!("journal {}: {e}", journal.display())),
    }
    let ledger = dir.join("ledger.bin");
    match tool_ledger::LedgerStore::scan(&ledger) {
        Ok(l) => {
            let report =
                tool_ledger::store::replay(&l.records).report(&std::collections::BTreeMap::new());
            println!(
                "ledger: {} settlements; realized {} fees {} tips {} rent {} net {}; {} open positions; torn tail {} bytes",
                l.records.len(),
                report.realized,
                report.fees,
                report.tips,
                report.rent_deposited,
                report.net_realized,
                report.unpriced.len() + report.positions.len(),
                l.torn_tail_bytes
            );
        }
        Err(e) => return fail(format!("ledger {}: {e}", ledger.display())),
    }
    let history = dir.join("backfill").join("history.jsonl");
    if history.exists() {
        match Recording::load(&history) {
            Ok(r) => println!(
                "backfill: {} stored transactions; torn tail {}",
                r.events.len(),
                r.partial_tail
            ),
            Err(e) => return fail(format!("backfill {}: {e}", history.display())),
        }
    }
    for log in ["audit.jsonl", "alerts.jsonl"] {
        if let Ok(text) = std::fs::read_to_string(dir.join(log)) {
            println!("{log}: {} lines", text.lines().count());
        }
    }
    ExitCode::SUCCESS
}

fn keys(args: &[String]) -> ExitCode {
    let Some(path) = arg(args, "--keystore").map(PathBuf::from) else {
        return usage();
    };
    match args.get(1).map(String::as_str) {
        Some("list") => match Keystore::open(&path) {
            Ok(store) => {
                for k in store.list() {
                    println!(
                        "{}\t{:?}\t{}",
                        k.label,
                        k.role,
                        tool_chain_tx::pubkey_to_base58(&k.pubkey)
                    );
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        Some("new") => {
            let Some(label) = arg(args, "--label") else {
                return usage();
            };
            let Ok(passphrase) = std::env::var("TOOL_KEYSTORE_PASSPHRASE") else {
                return fail("TOOL_KEYSTORE_PASSPHRASE is not set");
            };
            let store = if path.exists() {
                Keystore::open(&path)
            } else {
                Keystore::create(&path, KdfParams::RECOMMENDED)
            };
            let role = if flag(args, "--fee-payer") {
                KeyRole::FeePayer
            } else {
                KeyRole::Trading
            };
            match store.and_then(|mut s| s.add(&passphrase, &label, role, None)) {
                Ok(pubkey) => {
                    println!("{label}\t{}", tool_chain_tx::pubkey_to_base58(&pubkey));
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        _ => usage(),
    }
}

fn gate(config: &tool_config::Config) -> Result<LiveGate, RunError> {
    let rpc = tool_rpc::SolanaRpc::new(
        Arc::new(tool_rpc::HttpTransport::new(
            std::time::Duration::from_secs(20),
        )),
        &run::endpoint("cluster.rpc_url", &config.cluster.rpc_url)?,
    );
    let genesis = rpc
        .genesis_hash()
        .map_err(|e| RunError::Rpc(e.to_string()))?;
    if genesis != config.cluster.expected_genesis {
        return Err(RunError::WrongCluster {
            found: genesis,
            expected: config.cluster.expected_genesis.clone(),
        });
    }
    Ok(LiveGate::new(
        config.allow_live_trading,
        ClusterId::from_genesis(&genesis),
        PathBuf::from(&config.engine.data_dir).join("ARM"),
    ))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().cloned() else {
        return usage();
    };
    if command == "keys" {
        return keys(&args);
    }
    if command == "inspect" {
        return match arg(&args, "--data-dir") {
            Some(dir) => inspect(&PathBuf::from(dir)),
            None => usage(),
        };
    }
    let Some(config_path) = arg(&args, "--config").map(PathBuf::from) else {
        return usage();
    };
    let config = match run::load_config(&config_path) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    match command.as_str() {
        "backfill" => backfill(&config, &args),
        "backtest" => backtest(&config, &args),
        "check" => match tool_engine::assemble::plan(&config) {
            Ok(plan) => {
                let providers = match run::provider_summary(&config) {
                    Ok(p) => p,
                    Err(e) => return fail(e),
                };
                println!(
                    "configuration ok: {} strategies, {} wallets, live acknowledged: {}",
                    plan.strategies.len(),
                    plan.wallets.len(),
                    config.allow_live_trading
                );
                for line in providers {
                    println!("  {line}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        // `engine preflight --config c.toml [--offline]`: every production
        // check, secrets never printed; exit 1 on any FAIL.
        "preflight" => {
            let checks = tool_engine::preflight::run(&config, !flag(&args, "--offline"));
            println!("{}", tool_engine::preflight::render(&checks));
            if tool_engine::preflight::failed(&checks) {
                eprintln!("preflight: FAILED");
                ExitCode::FAILURE
            } else {
                println!("preflight: ok");
                ExitCode::SUCCESS
            }
        }
        "arm" => {
            let Some(minutes) = arg(&args, "--minutes").and_then(|m| m.parse::<u64>().ok()) else {
                return usage();
            };
            match gate(&config).and_then(|g| {
                g.arm(now(), minutes * 60)
                    .map_err(|e| RunError::Config(e.to_string()))
                    .map(|()| g)
            }) {
                Ok(g) => {
                    println!(
                        "armed {} for {minutes} minutes; check: {:?}",
                        g.cluster().name(),
                        g.check(now())
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "disarm" => {
            match std::fs::remove_file(PathBuf::from(&config.engine.data_dir).join("ARM")) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => ExitCode::SUCCESS,
                Err(e) => fail(e),
            }
        }
        "run" => {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => return fail(e),
            };
            runtime.block_on(async move {
                let mut started = match run::start(&config, flag(&args, "--offline")) {
                    Ok(s) => s,
                    Err(e) => return fail(e),
                };
                eprintln!(
                    "engine {} started: {} wallets leased, recovered {:?}",
                    config.engine.id,
                    started.leases.len(),
                    started.recovered
                );
                if let Some(m) = &config.metrics {
                    match run::serve_metrics(&m.listen, started.metrics.clone()) {
                        Ok(addr) => eprintln!("metrics on http://{addr}/metrics"),
                        Err(e) => return fail(e),
                    }
                }
                let bus: Option<Arc<dyn Bus>> = match &config.bus {
                    BusSection::None => None,
                    BusSection::Nats { url } => match NatsBus::connect(url, 4_096).await {
                        Ok(b) => Some(Arc::new(b)),
                        Err(e) => return fail(e),
                    },
                };
                let stop = async {
                    let _ = tokio::signal::ctrl_c().await;
                };
                let result = match &config.source {
                    SourceSection::Replay { path } => match Recording::load(path) {
                        Ok(recording) => {
                            let mut source = ReplaySource::from_recording(recording);
                            run::run(&mut started, &mut source, bus, 0, stop).await
                        }
                        Err(e) => Err(RunError::Source(e.to_string())),
                    },
                    SourceSection::Yellowstone {
                        endpoint,
                        x_token_env,
                        accounts,
                    } => {
                        let tracked = accounts
                            .iter()
                            .filter_map(|a| tool_chain_tx::pubkey_from_base58(a).ok())
                            .collect();
                        let (endpoint, x_token) = match run::endpoint("source.endpoint", endpoint)
                            .and_then(|e| {
                                run::token("source.x_token_env", x_token_env.as_deref())
                                    .map(|t| (e, t))
                            }) {
                            Ok(v) => v,
                            Err(e) => return fail(e),
                        };
                        let yellowstone = YellowstoneConfig {
                            endpoint: endpoint.clone(),
                            x_token,
                            market_programs: tool_market::adapters()
                                .iter()
                                .flat_map(|a| a.program_ids().iter().copied())
                                .collect(),
                            own_wallets: started
                                .engine
                                .status()
                                .wallets
                                .iter()
                                .filter_map(|w| tool_chain_tx::pubkey_from_base58(&w.address).ok())
                                .collect(),
                            tracked_accounts: tracked,
                            ..YellowstoneConfig::default()
                        };
                        let connector = tool_ingest::yellowstone::GrpcConnector::new(
                            endpoint.clone(),
                            yellowstone.x_token.clone(),
                        );
                        let mut source =
                            YellowstoneSource::new(yellowstone, connector, started.metrics.clone());
                        run::run(&mut started, &mut source, bus, 150, stop).await
                    }
                };
                match result {
                    Ok(events) => {
                        eprintln!("engine stopped after {events} events");
                        ExitCode::SUCCESS
                    }
                    Err(e) => fail(e),
                }
            })
        }
        _ => usage(),
    }
}
