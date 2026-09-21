//! The engine process: startup, the event loop, the control plane and the
//! metrics endpoint.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use tool_bus::Bus;
use tool_chain_state::AccountRecord;
use tool_config::Config;

use tool_fees::{Congestion, TieredFeePolicy, Urgency};
use tool_ingest::{DataSource, IngestEvent};
use tool_journal::{FileJournal, FileSyncer, Syncer};
use tool_market::state::MarketState;
use tool_metrics::{Metrics, Stage};
use tool_rpc::{Commitment, HttpTransport, SolanaRpc};
use tool_signer::{Keystore, LocalSigner, RateLimit};
use tool_txfmt::V0Format;
use tool_types::{Lamports, Mode, Pubkey, Slot};
use tool_wallet_graph::GraphConfig;

use crate::assemble::{self, AssembleError};
use crate::engine::{Cluster, Engine, EngineConfig, EngineParts};
use crate::gate::{Cluster as ClusterId, LiveGate};
use crate::rpc_cluster::RpcCluster;
use crate::wallets::{FileLease, LeaseGuard, partition};

/// Why the engine cannot start or stopped.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// Configuration.
    #[error("configuration: {0}")]
    Config(String),
    /// Assembly.
    #[error(transparent)]
    Assemble(#[from] AssembleError),
    /// The cluster is not the configured one.
    #[error("cluster genesis {found} does not match expected {expected}")]
    WrongCluster {
        /// Reported.
        found: String,
        /// Configured.
        expected: String,
    },
    /// Keys.
    #[error("keys: {0}")]
    Keys(String),
    /// Leases.
    #[error("lease: {0}")]
    Lease(String),
    /// Journal.
    #[error("journal: {0}")]
    Journal(String),
    /// Network.
    #[error("rpc: {0}")]
    Rpc(String),
    /// Source.
    #[error("source: {0}")]
    Source(String),
}

pub use tool_protocol::bus::{
    CommandEnvelope, CommandResult, QueryEnvelope, QueryResult, query_subjects, subjects,
};

/// A started engine and what it holds.
pub struct Started {
    /// The engine.
    pub engine: Engine<FileSyncer>,
    /// The cluster, unless offline.
    pub cluster: Option<RpcCluster>,
    /// Wallet leases, held for the process lifetime.
    pub leases: Vec<LeaseGuard>,
    /// Metrics.
    pub metrics: Arc<Metrics>,
    /// Data directory.
    pub data_dir: PathBuf,
    /// Recovered (resumed, abandoned) attempts.
    pub recovered: (usize, usize),
}

/// Build the engine from configuration: cluster identity, leases, keys,
/// journal recovery. `offline` skips the cluster and permits paper only.
///
/// # Errors
/// [`RunError`].
#[allow(clippy::too_many_lines, reason = "startup is one ordered checklist")]
pub fn start(config: &Config, offline: bool) -> Result<Started, RunError> {
    let plan = assemble::plan(config)?;
    let data_dir = PathBuf::from(&config.engine.data_dir);
    std::fs::create_dir_all(&data_dir).map_err(|e| RunError::Config(e.to_string()))?;
    // Local preflight before any network or key: configuration, funded-mainnet
    // safety, providers (online only), directories and keystores, free disk.
    let checks = crate::preflight::startup(config, offline);
    if crate::preflight::failed(&checks) {
        let failures: Vec<String> = checks
            .iter()
            .filter(|c| c.level == crate::preflight::Level::Fail)
            .map(|c| format!("{}: {}", c.name, c.detail))
            .collect();
        return Err(RunError::Config(format!(
            "preflight failed: {}",
            failures.join("; ")
        )));
    }
    let metrics = Arc::new(Metrics::new());

    let (cluster, cluster_id) = if offline {
        if plan.strategies.iter().any(|s| s.configured > Mode::Paper) {
            return Err(RunError::Config(
                "offline runs permit paper strategies only".into(),
            ));
        }
        (None, ClusterId::Other("offline".into()))
    } else {
        let rpc = SolanaRpc::new(
            Arc::new(HttpTransport::new(Duration::from_secs(20))),
            &endpoint("cluster.rpc_url", &config.cluster.rpc_url)?,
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
        let jito = match &config.cluster.jito_url {
            Some(value) => {
                let url = endpoint("cluster.jito_url", value)?;
                Some(tool_rpc::JitoClient::new(
                    Arc::new(HttpTransport::new(Duration::from_secs(20))),
                    &url,
                    format!("{url}/api/v1/bundles/tip_floor"),
                ))
            }
            None => None,
        };
        (
            Some(RpcCluster { rpc, jito }),
            ClusterId::from_genesis(&genesis),
        )
    };

    // Published tip accounts, when a block engine is configured; bundles
    // are refused without them.
    let tip_accounts = match cluster.as_ref().and_then(|c| c.jito.as_ref()) {
        Some(jito) => jito
            .tip_accounts()
            .map_err(|e| RunError::Rpc(format!("block engine tip accounts: {e}")))?,
        None => Vec::new(),
    };
    // Ownership: this engine's partition, each wallet leased exclusively.
    let lease = FileLease::new(data_dir.join("leases"));
    let mut leases = Vec::new();
    let mut specs = Vec::new();
    let needs_keys = plan.strategies.iter().any(|s| s.configured == Mode::Live);
    let passphrase = std::env::var(&config.engine.keystore_passphrase_env).ok();
    let mut keys = Vec::new();
    for (mut spec, store, label) in plan.wallets {
        if !config.engine.fleet.is_empty() {
            let mine = config
                .engine
                .fleet
                .iter()
                .position(|e| *e == config.engine.id);
            if partition(&spec.pubkey, &config.engine.fleet) != mine {
                continue;
            }
        }
        if needs_keys && spec.max_mode == Mode::Live {
            let passphrase = passphrase.as_deref().ok_or_else(|| {
                RunError::Keys(format!(
                    "{} is not set",
                    config.engine.keystore_passphrase_env
                ))
            })?;
            let store = Keystore::open(&store).map_err(|e| RunError::Keys(e.to_string()))?;
            let mut unlocked = store
                .unlock(passphrase, &[label.as_str()])
                .map_err(|e| RunError::Keys(e.to_string()))?;
            let key = unlocked.remove(0);
            if spec.pubkey != Pubkey::default() && spec.pubkey != key.pubkey() {
                return Err(RunError::Keys(format!(
                    "wallet {} address does not match keystore entry {label}",
                    spec.id.0
                )));
            }
            spec.pubkey = key.pubkey();
            keys.push(key);
        } else if spec.pubkey == Pubkey::default() {
            return Err(RunError::Config(format!(
                "wallet {} needs an address (it loads no key)",
                spec.id.0
            )));
        }
        leases.push(
            lease
                .acquire(&spec.pubkey, &config.engine.id)
                .map_err(|e| RunError::Lease(e.to_string()))?,
        );
        specs.push(spec);
    }

    let journal_path = data_dir.join("journal.bin");
    let recovery = if journal_path.exists() {
        Some(
            FileJournal::<FileSyncer>::scan(&journal_path)
                .map_err(|e| RunError::Journal(e.to_string()))?,
        )
    } else {
        None
    };
    let journal = FileJournal::open(&journal_path, FileSyncer)
        .map_err(|e| RunError::Journal(e.to_string()))?;
    let signer = (!keys.is_empty()).then(|| {
        LocalSigner::new(
            keys,
            RateLimit {
                max_signatures: 20,
                window_slots: 150,
            },
            Some(data_dir.join("KILL")),
        )
    });

    let state = MarketState::new(
        GraphConfig {
            funding_link_lamports: 1_000_000_000,
            co_trade_link: 3,
            snipe_window_slots: 5,
            scalp_hold_slots: 150,
            hold_slots: 216_000,
            min_closed_to_classify: 5,
        },
        vec![tool_adapters::keys::WSOL_MINT],
    );
    let submission =
        tool_execution::submission_policy(&config.execution.policy).ok_or_else(|| {
            RunError::Config(format!(
                "unknown execution policy '{}' (expected default-v1 or fallback-v1)",
                config.execution.policy
            ))
        })?;
    let mut engine = Engine::new(EngineParts {
        config: EngineConfig {
            engine_id: config.engine.id.clone(),
            max_attempts: config.engine.max_attempts,
            queue_ttl_slots: config.engine.queue_ttl_slots,
            stuck_slots: config.engine.stuck_slots,
            fee: crate::builder::FeeInputs {
                urgency: Urgency::Normal,
                congestion: Congestion {
                    typical_priority_fee: Lamports::new(config.engine.typical_priority_fee),
                },
                execution_units: config.engine.execution_units,
            },
            tip_accounts,
            paper_balance: config.engine.paper_balance,
            reconcile_every_slots: config.engine.reconcile_every_slots,
            alert_thresholds: tool_alerts::Thresholds::default(),
            alert_log: Some(data_dir.join("alerts.jsonl")),
            audit_log: Some(data_dir.join("audit.jsonl")),
            ledger_path: Some(data_dir.join("ledger.bin")),
        },
        state,
        strategies: plan.strategies,
        limits: plan.limits,
        priorities: plan.priorities,
        wallets: specs.clone(),
        journal,
        signer,
        format: Box::new(V0Format),
        fees: Box::new(TieredFeePolicy::default()),
        submission,
        gate: LiveGate::new(config.allow_live_trading, cluster_id, data_dir.join("ARM")),
        metrics: metrics.clone(),
    });
    engine.set_config_summary(config_summary(config));
    let recovered = match recovery {
        Some(r) => engine.recover(&r.records).map_err(RunError::Journal)?,
        None => (0, 0),
    };
    // Backfilled history rebuilds intelligence (never strategies) first.
    let history = data_dir.join("backfill");
    if history.join("history.jsonl").exists() {
        let (_, stored) = crate::backfill::BackfillStore::open(&history)
            .map_err(|e| RunError::Config(e.to_string()))?;
        engine.replay_backfill(&stored);
    }
    if let Some(c) = &cluster {
        for spec in &specs {
            engine
                .open_live_wallet(spec.id, c)
                .map_err(|e| RunError::Rpc(e.to_string()))?;
        }
    }
    Ok(Started {
        engine,
        cluster,
        leases,
        metrics,
        data_dir,
        recovered,
    })
}

/// Apply one ingest event.
pub fn apply<S: Syncer>(engine: &mut Engine<S>, event: IngestEvent) -> Option<Slot> {
    match event {
        IngestEvent::Account(u) => {
            engine.on_account(AccountRecord {
                pubkey: u.pubkey,
                owner: u.owner,
                lamports: u.lamports,
                data: u.data,
                slot: u.slot,
                write_version: u.write_version,
                executable: u.executable,
            });
            None
        }
        IngestEvent::Transaction(view) => {
            if let Some(tx) = view.transaction {
                engine.on_transaction(&tx, view.certainty, 0);
            }
            None
        }
        IngestEvent::Slot { slot } => {
            engine.on_slot(slot);
            Some(slot)
        }
        IngestEvent::BlockMeta {
            slot,
            block_height,
            blockhash,
        } => {
            engine.on_block_meta(slot, block_height, blockhash);
            Some(slot)
        }
        IngestEvent::Market(event) => {
            engine.on_market_event(&event);
            None
        }
    }
}

/// Refresh subscribed accounts over RPC (pool state for pools discovered
/// after the stream subscription was made).
pub fn refresh_accounts<S: Syncer>(engine: &mut Engine<S>, cluster: &RpcCluster) -> usize {
    let keys: Vec<Pubkey> = engine.state.subscriptions().into_iter().collect();
    let mut applied = 0;
    for chunk in keys.chunks(100) {
        let Ok((slot, accounts)) = cluster.rpc.multiple_accounts(chunk, Commitment::Confirmed)
        else {
            continue;
        };
        for (k, a) in chunk.iter().zip(accounts) {
            if let Some(a) = a {
                engine.on_account(AccountRecord {
                    pubkey: *k,
                    owner: a.owner,
                    lamports: a.lamports,
                    data: a.data.into(),
                    slot,
                    write_version: u64::MAX,
                    executable: a.executable,
                });
                applied += 1;
            }
        }
        engine.on_slot(slot);
    }
    applied
}

/// Answer one intelligence query.
pub fn handle_query<S: Syncer>(engine: &Engine<S>, payload: &[u8]) -> QueryResult {
    let q = match serde_json::from_slice::<QueryEnvelope>(payload) {
        Ok(q) => q,
        Err(e) => {
            return QueryResult {
                id: String::new(),
                error: Some(format!("malformed query: {e}")),
                data: None,
            };
        }
    };
    let Ok(key) = tool_chain_tx::pubkey_from_base58(&q.key) else {
        return QueryResult {
            id: q.id,
            error: Some("key is not a base58 address".into()),
            data: None,
        };
    };
    let data = match q.kind.as_str() {
        "token" => serde_json::to_value(engine.token_view(&key)).ok(),
        "wallet" => engine
            .wallet_view(&key)
            .and_then(|v| serde_json::to_value(v).ok()),
        other => {
            return QueryResult {
                id: q.id,
                error: Some(format!("unknown query kind '{other}'")),
                data: None,
            };
        }
    };
    QueryResult {
        id: q.id,
        error: None,
        data,
    }
}

/// A provider endpoint from configuration: the value itself or, written
/// `env:NAME`, the environment variable `NAME`, so a URL that carries an API
/// key never sits in a config file. An unset variable stops startup rather
/// than defaulting to something else.
///
/// # Errors
/// [`RunError::Config`] naming the field and the variable, never a value.
pub fn endpoint(field: &str, value: &str) -> Result<String, RunError> {
    match value.strip_prefix("env:") {
        Some(name) => match std::env::var(name) {
            Ok(v) if !v.trim().is_empty() => Ok(v),
            _ => Err(RunError::Config(format!(
                "{field}: environment variable {name} is not set"
            ))),
        },
        None => Ok(value.to_owned()),
    }
}

/// A provider token named by an `*_env` setting. A named variable that is
/// unset stops startup: a provider would otherwise see an anonymous client.
///
/// # Errors
/// [`RunError::Config`] naming the field and the variable.
pub fn token(field: &str, env: Option<&str>) -> Result<Option<String>, RunError> {
    env.map(|name| match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => Ok(v),
        _ => Err(RunError::Config(format!(
            "{field}: environment variable {name} is not set"
        ))),
    })
    .transpose()
}

/// Where each provider setting comes from (a literal or an environment
/// variable), after checking that every named variable is set. Never a
/// value: URLs may carry API keys.
///
/// # Errors
/// The first provider setting that does not resolve.
pub fn provider_summary(config: &Config) -> Result<Vec<String>, RunError> {
    let origin = |field: &str, value: &str| -> Result<String, RunError> {
        endpoint(field, value)?;
        Ok(match value.strip_prefix("env:") {
            Some(name) => format!("{field}: from environment variable {name} (set)"),
            None => format!("{field}: literal in the configuration file"),
        })
    };
    let mut out = vec![origin("cluster.rpc_url", &config.cluster.rpc_url)?];
    match &config.cluster.jito_url {
        Some(v) => out.push(origin("cluster.jito_url", v)?),
        None => out.push("cluster.jito_url: not configured (no bundles)".to_owned()),
    }
    match &config.source {
        tool_config::SourceSection::Replay { .. } => {
            out.push("source: replay recording".to_owned());
        }
        tool_config::SourceSection::Yellowstone {
            endpoint: e,
            x_token_env,
            ..
        } => {
            out.push(origin("source.endpoint", e)?);
            out.push(match token("source.x_token_env", x_token_env.as_deref())? {
                Some(_) => format!(
                    "source.x_token_env: environment variable {} (set)",
                    x_token_env.as_deref().unwrap_or_default()
                ),
                None => "source.x_token_env: none (unauthenticated endpoint)".to_owned(),
            });
        }
    }
    Ok(out)
}

/// Configuration summary shown to operators: no secrets, no key locations.
#[must_use]
pub fn config_summary(config: &Config) -> Vec<(String, String)> {
    let mut out = vec![
        ("engine.id".to_owned(), config.engine.id.clone()),
        (
            "allow_live_trading".to_owned(),
            config.allow_live_trading.to_string(),
        ),
        (
            "cluster.expected_genesis".to_owned(),
            config.cluster.expected_genesis.clone(),
        ),
        (
            "cluster.block_engine".to_owned(),
            config.cluster.jito_url.is_some().to_string(),
        ),
        (
            "engine.max_attempts".to_owned(),
            config.engine.max_attempts.to_string(),
        ),
        ("engine.fleet".to_owned(), config.engine.fleet.join(",")),
    ];
    for s in &config.strategies {
        out.push((
            format!("strategy.{}", s.id),
            format!(
                "{:?} wallets {:?} priority {}",
                s.mode, s.wallets, s.priority
            ),
        ));
    }
    for w in &config.wallets {
        out.push((
            format!("wallet.{}", w.id),
            format!("{} {:?} max_mode {:?}", w.label, w.role, w.max_mode),
        ));
    }
    let r = &config.risk;
    out.push(("risk".to_owned(), format!("{r:?}")));
    out
}

/// Handle one command envelope.
pub fn handle_command<S: Syncer>(engine: &mut Engine<S>, payload: &[u8]) -> CommandResult {
    match serde_json::from_slice::<CommandEnvelope>(payload) {
        Ok(env) => match engine.command(env.command, &env.actor) {
            Ok(message) => CommandResult {
                id: env.id,
                ok: true,
                message,
            },
            Err(e) => CommandResult {
                id: env.id,
                ok: false,
                message: e.to_string(),
            },
        },
        Err(e) => CommandResult {
            id: String::new(),
            ok: false,
            message: format!("malformed command: {e}"),
        },
    }
}

/// Share of a filesystem in use, in bps. `None` for an empty filesystem.
fn used_bps(space: tool_storage_guard::DiskSpace) -> Option<u16> {
    if space.size == 0 {
        return None;
    }
    let used = space.size.saturating_sub(space.available);
    u16::try_from(u128::from(used) * 10_000 / u128::from(space.size)).ok()
}

/// Measures the data volume off the event loop (one `df` per interval) and
/// keeps the last reading for the engine's health; stops when dropped.
struct DiskWatch {
    used_bps: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
}

/// Stored while nothing could be measured.
const DISK_UNMEASURED: u32 = u32::MAX;
/// Seconds between measurements.
const DISK_EVERY_SECS: u32 = 30;

impl DiskWatch {
    fn start(dir: PathBuf) -> Self {
        let used = Arc::new(AtomicU32::new(DISK_UNMEASURED));
        let stop = Arc::new(AtomicBool::new(false));
        let (reading, stopped) = (used.clone(), stop.clone());
        let spawned = std::thread::Builder::new()
            .name("disk-watch".into())
            .spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    let bps = tool_storage_guard::disk_space(&dir)
                        .ok()
                        .and_then(used_bps)
                        .map_or(DISK_UNMEASURED, u32::from);
                    reading.store(bps, Ordering::Relaxed);
                    // Short sleeps, so a stop is noticed within a second.
                    for _ in 0..DISK_EVERY_SECS {
                        if stopped.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
            });
        if spawned.is_err() {
            // Unmeasured, which the engine reports as such.
            stop.store(true, Ordering::Relaxed);
        }
        Self {
            used_bps: used,
            stop,
        }
    }

    fn reading(&self) -> Option<u16> {
        u16::try_from(self.used_bps.load(Ordering::Relaxed)).ok()
    }
}

impl Drop for DiskWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Run until the source ends or `stop` resolves.
///
/// # Errors
/// [`RunError::Source`].
pub async fn run<D: DataSource>(
    started: &mut Started,
    source: &mut D,
    bus: Option<Arc<dyn Bus>>,
    refresh_every_slots: u64,
    stop: impl std::future::Future<Output = ()>,
) -> Result<u64, RunError> {
    let engine_id = started.engine.status().engine_id;
    let (status_subject, command_subject, result_subject) = subjects(&engine_id);
    let (query_subject, answer_subject) = query_subjects(&engine_id);
    let mut queries = match &bus {
        Some(b) => Some(
            b.subscribe(&query_subject)
                .map_err(|e| RunError::Source(e.to_string()))?,
        ),
        None => None,
    };
    let mut commands = match &bus {
        Some(b) => Some(
            b.subscribe(&command_subject)
                .map_err(|e| RunError::Source(e.to_string()))?,
        ),
        None => None,
    };
    let disk = DiskWatch::start(started.data_dir.clone());
    let mut status_timer = tokio::time::interval(Duration::from_millis(1_000));
    let mut tick_timer = tokio::time::interval(Duration::from_millis(400));
    tokio::pin!(stop);
    let mut events = 0u64;
    let mut last_tick = Slot(0);
    let mut last_refresh = Slot(0);
    let mut source_done = false;
    loop {
        tokio::select! {
            () = &mut stop => break,
            next = source.next(), if !source_done => {
                match next {
                    Ok(Some(event)) => {
                        events += 1;
                        let handed = Instant::now();
                        let applied = apply(&mut started.engine, event);
                        started.metrics.record(
                            Stage::Dispatch,
                            u64::try_from(handed.elapsed().as_nanos()).unwrap_or(u64::MAX),
                        );
                        if let Some(slot) = applied
                            && slot > last_tick
                        {
                            last_tick = slot;
                            started.engine.tick(slot, started.cluster.as_ref().map(|c| c as &dyn Cluster));
                        }
                    }
                    // A finished source leaves the control plane running until stopped.
                    Ok(None) => source_done = true,
                    Err(e) => return Err(RunError::Source(e.to_string())),
                }
            }
            _ = tick_timer.tick() => {
                let slot = started.engine.state.slot();
                if let Some(c) = &started.cluster
                    && refresh_every_slots > 0
                    && slot.0.saturating_sub(last_refresh.0) >= refresh_every_slots
                {
                    refresh_accounts(&mut started.engine, c);
                    last_refresh = slot;
                }
                started.engine.tick(started.engine.state.slot(), started.cluster.as_ref().map(|c| c as &dyn Cluster));
            }
            _ = status_timer.tick() => {
                started.engine.set_disk_used_bps(disk.reading());
                if let Some(b) = &bus
                    && let Ok(json) = serde_json::to_vec(&started.engine.status())
                {
                    let _ = b.publish(&status_subject, json);
                }
            }
            query = async {
                match queries.as_mut() {
                    Some(rx) => rx.recv().await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                if let Some(payload) = query {
                    let answer = handle_query(&started.engine, &payload);
                    if let (Some(b), Ok(json)) = (&bus, serde_json::to_vec(&answer)) {
                        let _ = b.publish(&answer_subject, json);
                    }
                }
            }
            cmd = async {
                match commands.as_mut() {
                    Some(rx) => rx.recv().await.ok(),
                    None => std::future::pending().await,
                }
            } => {
                if let Some(payload) = cmd {
                    let result = handle_command(&mut started.engine, &payload);
                    if let (Some(b), Ok(json)) = (&bus, serde_json::to_vec(&result)) {
                        let _ = b.publish(&result_subject, json);
                    }
                }
            }
        }
    }
    // Final status for observers.
    if let Some(b) = &bus
        && let Ok(json) = serde_json::to_vec(&started.engine.status())
    {
        let _ = b.publish(&status_subject, json);
    }
    Ok(events)
}

/// Serve `GET /metrics` on `listen` from a background thread.
///
/// # Errors
/// I/O when the address cannot be bound.
pub fn serve_metrics(listen: &str, metrics: Arc<Metrics>) -> std::io::Result<std::net::SocketAddr> {
    let listener = TcpListener::bind(listen)?;
    let addr = listener.local_addr()?;
    std::thread::Builder::new().name("metrics".into()).spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]);
            let (status, body) = if request.starts_with("GET /metrics ") {
                ("200 OK", metrics.render_prometheus())
            } else {
                ("404 Not Found", String::new())
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: text/plain; version=0.0.4\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    })?;
    Ok(addr)
}

/// Load configuration from a file.
///
/// # Errors
/// [`RunError::Config`].
pub fn load_config(path: &Path) -> Result<Config, RunError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| RunError::Config(format!("{}: {e}", path.display())))?;
    Config::load_str(&text).map_err(|e| RunError::Config(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_storage_guard::DiskSpace;

    #[test]
    fn used_share_is_taken_from_available_and_size() {
        let at = |available, size| used_bps(DiskSpace { available, size });
        assert_eq!(at(25, 100), Some(7_500));
        assert_eq!(at(0, 100), Some(10_000));
        assert_eq!(at(100, 100), Some(0));
        assert_eq!(at(100, 0), None, "nothing to measure against");
    }

    #[test]
    fn the_disk_watch_measures_the_data_volume_off_the_event_loop() {
        let watch = DiskWatch::start(std::env::temp_dir());
        let deadline = Instant::now() + Duration::from_secs(10);
        while watch.reading().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let bps = watch.reading().expect("measured with df");
        assert!(bps <= 10_000);
        let missing = DiskWatch::start(PathBuf::from("/nonexistent/tool-data"));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(missing.reading(), None, "unmeasured stays unmeasured");
    }

    #[test]
    fn provider_endpoints_come_from_the_file_or_a_named_variable_never_a_default() {
        assert_eq!(
            endpoint("cluster.rpc_url", "https://rpc.example").unwrap(),
            "https://rpc.example"
        );
        // PATH is set wherever tests run; its value stands in for a URL.
        assert_eq!(
            endpoint("cluster.rpc_url", "env:PATH").unwrap(),
            std::env::var("PATH").unwrap()
        );
        let missing = endpoint("cluster.rpc_url", "env:TOOL_TEST_SURELY_UNSET_9F3A")
            .unwrap_err()
            .to_string();
        assert!(
            missing.contains("cluster.rpc_url")
                && missing.contains("TOOL_TEST_SURELY_UNSET_9F3A is not set"),
            "{missing}"
        );
        assert_eq!(token("source.x_token_env", None).unwrap(), None);
        assert!(token("source.x_token_env", Some("PATH")).unwrap().is_some());
        assert!(
            token("source.x_token_env", Some("TOOL_TEST_SURELY_UNSET_9F3A")).is_err(),
            "a named token that is unset stops startup"
        );
    }
}
