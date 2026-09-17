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
    eprintln!("usage: engine <check|run|arm|disarm|keys> ... (see the crate documentation)");
    ExitCode::from(2)
}

fn fail(e: impl std::fmt::Display) -> ExitCode {
    eprintln!("error: {e}");
    ExitCode::FAILURE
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
        &config.cluster.rpc_url,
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
    let Some(config_path) = arg(&args, "--config").map(PathBuf::from) else {
        return usage();
    };
    let config = match run::load_config(&config_path) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    match command.as_str() {
        "check" => match tool_engine::assemble::plan(&config) {
            Ok(plan) => {
                println!(
                    "configuration ok: {} strategies, {} wallets, live acknowledged: {}",
                    plan.strategies.len(),
                    plan.wallets.len(),
                    config.allow_live_trading
                );
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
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
                        let yellowstone = YellowstoneConfig {
                            endpoint: endpoint.clone(),
                            x_token: x_token_env.as_ref().and_then(|v| std::env::var(v).ok()),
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
