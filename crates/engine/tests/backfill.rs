//! Wallet-history backfill over 120 recorded mainnet pump.fun transactions:
//! rate limits, resumption after interruption without duplicated history,
//! and history that teaches intelligence but never reaches strategies.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tool_chain_tx::ChainTransaction;
use tool_engine::backfill::{
    self, BackfillError, BackfillLimits, BackfillStore, HistorySource, Pacer, RateLimiter,
};
use tool_engine::gate::{Cluster as ClusterId, LiveGate};
use tool_engine::{Engine, EngineConfig, EngineParts};
use tool_execution::DefaultV1Submission;
use tool_fees::{Congestion, TieredFeePolicy, Urgency};
use tool_journal::{FileJournal, FileSyncer};
use tool_market::state::MarketState;
use tool_metrics::Metrics;
use tool_risk::RiskLimits;
use tool_rpc::RpcError;
use tool_txfmt::V0Format;
use tool_types::{Lamports, Pubkey, Signature, Slot};
use tool_wallet_graph::GraphConfig;

const WSOL: &str = "So11111111111111111111111111111111111111112";

fn temp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("tool-backfill-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

/// The recorded pump.fun transactions, newest first.
fn history() -> Vec<ChainTransaction> {
    let dir =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mainnet/pump/successful/tx");
    let mut txs: Vec<ChainTransaction> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| {
            let path = e.unwrap().path();
            let signature = path.file_stem().unwrap().to_str().unwrap().to_owned();
            let doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            tool_chain_tx::rpc::from_get_transaction(&signature, &doc).unwrap()
        })
        .collect();
    txs.sort_by(|a, b| b.slot.cmp(&a.slot).then(a.signature.cmp(&b.signature)));
    txs
}

/// Time that only moves when the limiter sleeps.
#[derive(Default)]
struct FakePacer {
    now: Cell<Duration>,
}

impl Pacer for FakePacer {
    fn now(&self) -> Duration {
        self.now.get()
    }
    fn sleep(&self, duration: Duration) {
        self.now.set(self.now.get() + duration);
    }
}

/// A scripted address history that records when each call arrived and can
/// fail after a number of transaction fetches.
struct Scripted<'a> {
    txs: Vec<ChainTransaction>,
    pacer: &'a FakePacer,
    calls: RefCell<Vec<Duration>>,
    fetched: RefCell<Vec<Signature>>,
    fail_after: Option<usize>,
    fetches: Cell<usize>,
}

impl<'a> Scripted<'a> {
    fn new(txs: Vec<ChainTransaction>, pacer: &'a FakePacer, fail_after: Option<usize>) -> Self {
        Self {
            txs,
            pacer,
            calls: RefCell::new(Vec::new()),
            fetched: RefCell::new(Vec::new()),
            fail_after,
            fetches: Cell::new(0),
        }
    }
}

impl HistorySource for Scripted<'_> {
    fn signatures(
        &self,
        _: &Pubkey,
        before: Option<&Signature>,
        limit: usize,
    ) -> Result<Vec<(Signature, Slot)>, RpcError> {
        self.calls.borrow_mut().push(self.pacer.now());
        let start = before.map_or(0, |b| {
            self.txs.iter().position(|t| t.signature == *b).unwrap() + 1
        });
        Ok(self.txs[start..]
            .iter()
            .take(limit)
            .map(|t| (t.signature, t.slot))
            .collect())
    }

    fn transaction(&self, signature: &Signature) -> Result<Option<ChainTransaction>, RpcError> {
        self.calls.borrow_mut().push(self.pacer.now());
        if self.fail_after == Some(self.fetches.get()) {
            return Err(RpcError::Transport {
                method: "getTransaction".into(),
                reason: "connection reset (scripted)".into(),
            });
        }
        self.fetches.set(self.fetches.get() + 1);
        self.fetched.borrow_mut().push(*signature);
        Ok(self.txs.iter().find(|t| t.signature == *signature).cloned())
    }
}

fn limits() -> BackfillLimits {
    BackfillLimits {
        page: 25,
        max_per_address: 1_000,
    }
}

fn address() -> Pubkey {
    tool_adapters::keys::PUMP_PROGRAM
}

#[test]
fn every_call_waits_for_the_rate_limit() {
    let dir = temp("rate");
    let pacer = FakePacer::default();
    let source = Scripted::new(history(), &pacer, None);
    let (mut store, _) = BackfillStore::open(&dir).unwrap();
    let mut limiter = RateLimiter::new(5, 1);
    let stats = backfill::run(
        &source,
        &mut store,
        &[address()],
        limits(),
        &mut limiter,
        &pacer,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(stats.fetched, 120);
    let calls = source.calls.borrow();
    assert_eq!(calls.len() as u64, stats.fetched + stats.pages);
    // In every one-second window, at most five calls.
    for (i, t) in calls.iter().enumerate() {
        let window = calls[i..]
            .iter()
            .take_while(|u| **u - *t < Duration::from_secs(1))
            .count();
        assert!(window <= 5, "{window} calls within a second from {t:?}");
    }
    // 125 calls at 5 per second, one burst token: about 25 seconds.
    assert!(
        pacer.now() >= Duration::from_millis(24_700),
        "{:?}",
        pacer.now()
    );
}

#[test]
fn an_interrupted_backfill_resumes_without_duplicating_history() {
    let dir = temp("resume");
    let txs = history();
    let pacer = FakePacer::default();

    // First run: the connection drops on the 51st fetch.
    let first = Scripted::new(txs.clone(), &pacer, Some(50));
    let (mut store, _) = BackfillStore::open(&dir).unwrap();
    let mut applied_first = Vec::new();
    let err = backfill::run(
        &first,
        &mut store,
        &[address()],
        limits(),
        &mut RateLimiter::new(1_000, 1_000),
        &pacer,
        &mut |tx| applied_first.push(tx.signature),
    )
    .unwrap_err();
    assert!(matches!(err, BackfillError::Source(_)));
    assert_eq!(store.len(), 50);
    drop(store);

    // Second run, as after a restart: stored history comes back once, and
    // the backfill carries on from the cursor.
    let second = Scripted::new(txs.clone(), &pacer, None);
    let (mut store, stored) = BackfillStore::open(&dir).unwrap();
    assert_eq!(stored.len(), 50);
    let mut applied_second = Vec::new();
    let stats = backfill::run(
        &second,
        &mut store,
        &[address()],
        limits(),
        &mut RateLimiter::new(1_000, 1_000),
        &pacer,
        &mut |tx| applied_second.push(tx.signature),
    )
    .unwrap();
    assert_eq!(stats.fetched, 70);
    assert_eq!(store.len(), 120);
    assert!(store.cursor().addresses.values().all(|c| c.complete));

    let first_set: HashSet<Signature> = applied_first.iter().copied().collect();
    assert!(
        second
            .fetched
            .borrow()
            .iter()
            .all(|s| !first_set.contains(s)),
        "nothing stored in the first run is fetched again"
    );
    let mut all: Vec<Signature> = applied_first;
    all.extend(applied_second);
    let unique: HashSet<Signature> = all.iter().copied().collect();
    assert_eq!(
        (all.len(), unique.len()),
        (120, 120),
        "each applied exactly once"
    );

    // The file itself holds each transaction once.
    let (_, reloaded) = BackfillStore::open(&dir).unwrap();
    assert_eq!(reloaded.len(), 120);
    let lines = fs::read_to_string(dir.join("history.jsonl"))
        .unwrap()
        .lines()
        .count();
    assert_eq!(lines, 120);

    // A third run finds nothing to do.
    let third = Scripted::new(txs, &pacer, None);
    let stats = backfill::run(
        &third,
        &mut store,
        &[address()],
        limits(),
        &mut RateLimiter::new(1_000, 1_000),
        &pacer,
        &mut |_| panic!("nothing new to apply"),
    )
    .unwrap();
    assert_eq!((stats.pages, stats.fetched), (0, 0));
}

#[test]
fn a_torn_history_line_is_cut_off_and_refetched() {
    let dir = temp("torn");
    let txs = history();
    let pacer = FakePacer::default();
    let first = Scripted::new(txs.clone(), &pacer, Some(10));
    let (mut store, _) = BackfillStore::open(&dir).unwrap();
    let _ = backfill::run(
        &first,
        &mut store,
        &[address()],
        limits(),
        &mut RateLimiter::new(1_000, 1_000),
        &pacer,
        &mut |_| {},
    );
    drop(store);
    // A crash mid-append leaves half a line.
    fs::OpenOptions::new()
        .append(true)
        .open(dir.join("history.jsonl"))
        .unwrap()
        .write_all_torn();
    let (mut store, stored) = BackfillStore::open(&dir).unwrap();
    assert_eq!(stored.len(), 10, "the torn fragment is not a record");
    backfill::run(
        &Scripted::new(txs, &pacer, None),
        &mut store,
        &[address()],
        limits(),
        &mut RateLimiter::new(1_000, 1_000),
        &pacer,
        &mut |_| {},
    )
    .unwrap();
    let (_, reloaded) = BackfillStore::open(&dir).unwrap();
    assert_eq!(reloaded.len(), 120);
}

trait TornWrite {
    fn write_all_torn(self);
}

impl TornWrite for fs::File {
    fn write_all_torn(mut self) {
        use std::io::Write;
        self.write_all(br#"{"Transaction":{"signature":"half"#)
            .unwrap();
    }
}

fn engine(dir: &Path) -> Engine<FileSyncer> {
    let wsol = tool_chain_tx::pubkey_from_base58(WSOL).unwrap();
    Engine::new(EngineParts {
        config: EngineConfig {
            engine_id: "backfill".into(),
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
            tip_accounts: vec![],
            paper_balance: 0,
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
            vec![wsol],
        ),
        strategies: vec![],
        limits: RiskLimits::canary(),
        priorities: BTreeMap::new(),
        wallets: vec![],
        journal: FileJournal::open(dir.join("journal.bin"), FileSyncer).unwrap(),
        signer: None,
        format: Box::new(V0Format),
        fees: Box::new(TieredFeePolicy::default()),
        submission: Box::new(DefaultV1Submission),
        gate: LiveGate::new(false, ClusterId::Devnet, dir.join("arm")),
        metrics: Arc::new(Metrics::new()),
    })
}

#[test]
fn history_teaches_intelligence_and_never_reaches_strategies() {
    let dir = temp("intel");
    let txs = history();
    let pacer = FakePacer::default();
    let mut e = engine(&dir);
    let (mut store, _) = BackfillStore::open(dir.join("backfill")).unwrap();
    backfill::run(
        &Scripted::new(txs.clone(), &pacer, None),
        &mut store,
        &[address()],
        limits(),
        &mut RateLimiter::new(1_000, 1_000),
        &pacer,
        &mut |tx| e.on_backfill_transaction(tx),
    )
    .unwrap();
    let traders: HashSet<Pubkey> = txs.iter().map(|t| t.account_keys[0]).collect();
    let known = traders
        .iter()
        .filter(|w| e.wallet_intel(w).is_some())
        .count();
    assert!(known > 0, "the wallet graph learned traders from history");
    let status = e.status();
    assert!(
        status.feed.is_empty() && status.launches.is_empty(),
        "no historical event reached the live feed or a strategy"
    );

    // A restart rebuilds the same intelligence from the store alone.
    let mut restarted = engine(&temp("intel-restart"));
    let (_, stored) = BackfillStore::open(dir.join("backfill")).unwrap();
    restarted.replay_backfill(&stored);
    for w in &traders {
        assert_eq!(
            restarted.wallet_intel(w),
            e.wallet_intel(w),
            "rebuilt intelligence matches"
        );
    }
}
