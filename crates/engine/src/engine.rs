//! The pipeline.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use serde_json::json;
use tool_alerts::{Alerts, Health, JsonLines, Thresholds};
use tool_chain_state::AccountRecord;
use tool_chain_tx::ChainTransaction;
use tool_exec_analytics::{Analytics, AttemptRecord, Outcome as AOutcome};
use tool_execution::lifecycle::{ChainView, Outcome, Router, SignedMember, Step, TrackedAttempt};
use tool_execution::records::{self, TerminalRecord};
use tool_execution::{RouteId, SubmissionPolicy};
use tool_fees::FeePolicy;
use tool_journal::{FileJournal, JournalRecord, RecordKind, Syncer};
use tool_ledger::{Holdings, LedgerStore, SettlementRecord, wallet_effects};
use tool_market::state::MarketState;
use tool_metrics::{Counter, Metrics, Stage};
use tool_opportunity::{Approved, Candidate, OpportunityEngine, RiskInputs};
use tool_risk::{
    Direction, KillState, LimitEngine, RiskEngine, RiskLimits, RiskRequest, Settlement,
};
use tool_rpc::RpcError;
use tool_rpc::solana::Simulation;
use tool_signer::{ApprovedPlan, JournalCheck, LocalSigner, SignRequest};
use tool_strategy::common::SLOTS_PER_DAY;
use tool_strategy::{MarketView, Signal, Strategy, StrategyOutput, StrategySpec};
use tool_txfmt::TransactionFormat;
use tool_types::{
    Amount, Certainty, Fill, IntentId, Lamports, MarketEvent, Mode, Pubkey, Side, Signature, Slot,
    StrategyId, SwapIntent, Tristate, WalletId,
};

use crate::book::{Book, BookKind, Positions};
use crate::builder::{self, BuildFailure, FeeInputs, SPL_TOKEN_ACCOUNT_RENT};
use crate::gate::LiveGate;
use crate::wallets::{WalletSpec, Wallets};
use tool_protocol::control::{AuditEntry, Command, CommandError, KillScope, ModeArg};
use tool_protocol::status::{
    AttemptView, DecodeView, EngineStatus, FeedEntry, LogEntry, PnlView, PoolRow, StrategyView,
    TokenView, WalletIntelView, WalletView,
};

/// Everything the engine needs from the cluster for execution.
pub trait Cluster {
    /// Latest blockhash and its last valid block height.
    ///
    /// # Errors
    /// [`RpcError`].
    fn latest_blockhash(&self) -> Result<([u8; 32], u64), RpcError>;
    /// Current block height (confirmed).
    ///
    /// # Errors
    /// [`RpcError`].
    fn block_height(&self) -> Result<u64, RpcError>;
    /// Simulate unsigned bytes.
    ///
    /// # Errors
    /// [`RpcError`].
    fn simulate(&self, bytes: &[u8]) -> Result<Simulation, RpcError>;
    /// A landed transaction.
    ///
    /// # Errors
    /// [`RpcError`].
    fn transaction(&self, signature: &Signature) -> Result<Option<ChainTransaction>, RpcError>;
    /// A wallet's holdings: native SOL and token balances by mint.
    ///
    /// # Errors
    /// [`RpcError`].
    fn holdings(&self, wallet: &Pubkey) -> Result<Holdings, RpcError>;
    /// Holdings with the slot they reflect, when the source reports it. A
    /// transaction that landed at or before that slot is already in them.
    ///
    /// # Errors
    /// [`RpcError`].
    fn holdings_at(&self, wallet: &Pubkey) -> Result<(Holdings, Option<Slot>), RpcError> {
        Ok((self.holdings(wallet)?, None))
    }
    /// Confirmation reads.
    fn chain(&self) -> &dyn ChainView;
    /// Submission.
    fn router(&self) -> &dyn Router;
}

/// A strategy and its configured mode (the ceiling for operator changes).
pub struct StrategySlot {
    /// The strategy.
    pub strategy: Box<dyn Strategy + Send>,
    /// Configured mode.
    pub configured: Mode,
}

/// Engine configuration.
#[derive(Clone, Debug)]
pub struct EngineConfig {
    /// Engine id (lease owner, audit).
    pub engine_id: String,
    /// Attempts per intent (1 = never re-plan after expiry).
    pub max_attempts: u32,
    /// Queue entries older than this are released unexecuted.
    pub queue_ttl_slots: u64,
    /// Reservations older than this are reported stuck.
    pub stuck_slots: u64,
    /// Fee inputs.
    pub fee: FeeInputs,
    /// Published tip accounts (ledger attribution; bundles).
    pub tip_accounts: Vec<Pubkey>,
    /// Paper wallets start with this many lamports.
    pub paper_balance: u64,
    /// Slots between reconciliation reads per live wallet.
    pub reconcile_every_slots: u64,
    /// Rate limit on signatures per wallet window, enforced by the signer.
    pub alert_thresholds: Thresholds,
    /// Where alert transitions are appended (JSON lines).
    pub alert_log: Option<std::path::PathBuf>,
    /// Where commands are audited (JSON lines).
    pub audit_log: Option<std::path::PathBuf>,
    /// The durable ledger of settled transactions (lots and PnL survive
    /// restarts). `None` keeps positions in memory only.
    pub ledger_path: Option<std::path::PathBuf>,
}

/// One unit of wallet work: the legs of one attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Work {
    /// Legs, in order (one unless an atomic group).
    pub legs: Vec<Approved>,
    /// Mode it executes in.
    pub mode: Mode,
    /// Attempt number.
    pub attempt: u32,
}

/// What settlement needs of one leg; rebuilt from the plan record after a
/// restart, when the reservation-bearing work is gone.
#[derive(Clone, Copy, Debug)]
struct SettleLeg {
    mint: Pubkey,
    side: Side,
    intent: IntentId,
    wallet: WalletId,
}

impl SettleLeg {
    fn of(work: &Work) -> Vec<Self> {
        work.legs
            .iter()
            .map(|l| Self {
                mint: l.intent.base_mint,
                side: l.intent.side,
                intent: l.intent.intent_id,
                wallet: l.intent.wallet,
            })
            .collect()
    }

    /// Legs from a plan record's summary.
    fn from_plan(payload: &[u8]) -> Option<Vec<Self>> {
        let doc: serde_json::Value = serde_json::from_slice(payload).ok()?;
        doc["summary"]["legs"]
            .as_array()?
            .iter()
            .map(|l| {
                Some(Self {
                    mint: tool_chain_tx::pubkey_from_base58(l["mint"].as_str()?).ok()?,
                    side: match l["side"].as_str()? {
                        "Buy" => Side::Buy,
                        "Sell" => Side::Sell,
                        _ => return None,
                    },
                    intent: IntentId::from_hex(l["intent"].as_str()?)?,
                    wallet: WalletId(u32::try_from(l["wallet"].as_u64()?).ok()?),
                })
            })
            .collect()
    }
}

struct Tracked {
    settle_legs: Vec<SettleLeg>,
    attempt: TrackedAttempt,
    work: Work,
    wallet: WalletId,
    submitted_slot: Slot,
    started: Instant,
    tip: u64,
    awaiting_tx_rounds: u32,
    outcome: Option<Outcome>,
    /// The first landed status was seen (and its latency recorded).
    landed_seen: bool,
}

struct JournalView<'a, S: Syncer> {
    journal: &'a FileJournal<S>,
    /// The journaled head of a bundle, and the legs it covers.
    group: Option<(IntentId, Vec<IntentId>)>,
}

impl<S: Syncer> JournalCheck for JournalView<'_, S> {
    fn is_journaled(&self, intent: &IntentId, attempt: u32) -> bool {
        match &self.group {
            // Bundle legs are signed under their own intent ids; the plan is
            // journaled once, under the head, before any leg is signed.
            Some((head, legs)) if legs.contains(intent) => {
                self.journal.progress(head, attempt).planned
            }
            _ => self.journal.progress(intent, attempt).planned,
        }
    }
}

/// Parts the engine is assembled from.
pub struct EngineParts<S: Syncer> {
    /// Configuration.
    pub config: EngineConfig,
    /// Market state.
    pub state: MarketState,
    /// Strategies.
    pub strategies: Vec<StrategySlot>,
    /// Risk limits.
    pub limits: RiskLimits,
    /// Strategy priorities for ranking.
    pub priorities: BTreeMap<StrategyId, u32>,
    /// Wallets this engine owns (leases already taken).
    pub wallets: Vec<WalletSpec>,
    /// The journal.
    pub journal: FileJournal<S>,
    /// The signer; `None` for engines that never go live.
    pub signer: Option<LocalSigner>,
    /// Message format.
    pub format: Box<dyn TransactionFormat + Send>,
    /// Fee policy.
    pub fees: Box<dyn FeePolicy + Send>,
    /// Rebroadcast policy.
    pub submission: Box<dyn SubmissionPolicy + Send>,
    /// Live gate.
    pub gate: LiveGate,
    /// Metrics.
    pub metrics: Arc<Metrics>,
}

/// The engine.
pub struct Engine<S: Syncer> {
    config: EngineConfig,
    /// Market state.
    pub state: MarketState,
    strategies: Vec<StrategySlot>,
    modes: BTreeMap<StrategyId, Mode>,
    specs: Vec<StrategySpec>,
    risk: LimitEngine,
    opportunity: OpportunityEngine,
    wallets: Wallets<Work>,
    addresses: BTreeMap<WalletId, Pubkey>,
    journal: FileJournal<S>,
    signer: Option<LocalSigner>,
    format: Box<dyn TransactionFormat + Send>,
    fees: Box<dyn FeePolicy + Send>,
    submission: Box<dyn SubmissionPolicy + Send>,
    gate: LiveGate,
    metrics: Arc<Metrics>,
    pending: Vec<Candidate>,
    tracked: BTreeMap<(IntentId, u32), Tracked>,
    live: Book,
    ledger: Option<LedgerStore>,
    paper: Book,
    analytics: Analytics,
    alerts: Alerts,
    alert_sink: JsonLines<Box<dyn std::io::Write + Send>>,
    log: VecDeque<LogEntry>,
    audit: VecDeque<AuditEntry>,
    recent_attempts: VecDeque<AttemptView>,
    drift_seen: BTreeMap<WalletId, u32>,
    /// Slot each live wallet's holdings were read from chain at, when known.
    holdings_slot: BTreeMap<WalletId, Slot>,
    last_reconcile: BTreeMap<WalletId, Slot>,
    transport_errors: VecDeque<Slot>,
    journal_ok: bool,
    disk_used_bps: Option<u16>,
    /// Next attempt number for intents re-planned after expiry.
    next_attempt: BTreeMap<IntentId, u32>,
    bundler: tool_execution::bundle::Bundler,
    paper_accounts: std::collections::BTreeSet<Pubkey>,
    feed: VecDeque<FeedEntry>,
    launches: VecDeque<FeedEntry>,
    scanner: tool_scanner::Scanner,
    config_summary: Vec<(String, String)>,
    /// Which strategy emitted each in-flight intent (outcome attribution).
    intent_owner: BTreeMap<IntentId, String>,
    /// Intent outcomes for the paper evaluator; bounded, drained by replay.
    outcomes: VecDeque<tool_backtest::Outcome>,
    /// Recent blockhashes from the stream (block meta), so new attempts need
    /// no RPC round trip for one.
    blockhash: tool_blockhash::BlockhashService,
}

/// Outcomes kept for the evaluator when nobody drains them.
const MAX_OUTCOMES: usize = 10_000;
/// A safety bound on in-flight intent attribution.
const MAX_TRACKED_OWNERS: usize = 100_000;
/// Blocks of validity a stream blockhash must still have to be used.
const BLOCKHASH_MARGIN_BLOCKS: u64 = 20;
/// Strategy id the operator's flatten exits carry.
pub const FLATTEN_STRATEGY: &str = "operator-flatten";
/// Guard slippage for flatten exits: getting out matters more than price.
const FLATTEN_SLIPPAGE_BPS: u16 = 1_000;
/// Slots after which a stream blockhash is no longer trusted without newer
/// block meta (about 13 s).
const BLOCKHASH_MAX_AGE_SLOTS: u64 = 32;

/// Risk evaluation timed as its own stage (it runs inside the opportunity
/// engine's batch).
struct TimedRisk<'a> {
    inner: &'a mut LimitEngine,
    metrics: &'a Metrics,
}

impl RiskEngine for TimedRisk<'_> {
    fn evaluate(&mut self, request: &RiskRequest) -> tool_risk::RiskDecision {
        let start = Instant::now();
        let decision = self.inner.evaluate(request);
        self.metrics.record(Stage::Risk, elapsed(start));
        decision
    }

    fn release(&mut self, id: tool_risk::ReservationId, settled: Settlement) -> bool {
        self.inner.release(id, settled)
    }
}

/// Lower-case hex.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

const fn mode_of(m: ModeArg) -> Mode {
    match m {
        ModeArg::Off => Mode::Off,
        ModeArg::Paper => Mode::Paper,
        ModeArg::Simulate => Mode::Simulate,
        ModeArg::Live => Mode::Live,
    }
}

fn pnl_view(r: &tool_ledger::PnlReport) -> PnlView {
    PnlView {
        realized: r.realized.to_string(),
        fees: r.fees.to_string(),
        tips: r.tips.to_string(),
        transfer_fees: r.transfer_fees.to_string(),
        rent_deposited: r.rent_deposited.to_string(),
        net_realized: r.net_realized.to_string(),
        unpriced: r
            .unpriced
            .iter()
            .map(|u| {
                (
                    tool_chain_tx::pubkey_to_base58(&u.mint),
                    u.units.to_string(),
                    u.cost.to_string(),
                )
            })
            .collect(),
    }
}

/// Tip-account choice needs unpredictability, not cryptographic strength:
/// splitmix64 seeded from the clock.
struct SeedRng(u64);

impl SeedRng {
    fn from_time() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        Self(u64::try_from(nanos & u128::from(u64::MAX)).unwrap_or(0))
    }
}

impl tool_types::Rng for SeedRng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn positions<'a>(
    live: &'a Book,
    paper: &'a Book,
    state: &'a MarketState,
    wallets: &'a BTreeMap<WalletId, Pubkey>,
) -> (Positions<'a>, Positions<'a>) {
    (
        Positions {
            book: live,
            state,
            wallets,
        },
        Positions {
            book: paper,
            state,
            wallets,
        },
    )
}

fn elapsed(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Assemble a group's bundle with the tip in its last leg: the one bundle
/// rule for paper and live alike.
fn assemble_bundle(
    bundler: &mut tool_execution::bundle::Bundler,
    format: &dyn tool_txfmt::TransactionFormat,
    request: tool_execution::bundle::BundleRequest,
    tip: u64,
    tip_cap: u64,
    accounts: &[Pubkey],
) -> Result<tool_execution::bundle::AssembledBundle, tool_execution::bundle::BundleError> {
    let policy = tool_execution::bundle::TipInLastLeg {
        source: tool_execution::TipSource::Fixed(Lamports::new(tip)),
    };
    let mut rng = SeedRng::from_time();
    bundler.assemble(
        request,
        format,
        &tool_execution::bundle::TipInputs {
            policy: &policy,
            conditions: tool_execution::TipConditions {
                floor: Lamports::new(tool_execution::MIN_TIP_LAMPORTS),
                expected_profit: None,
            },
            limits: tool_execution::TipLimits {
                max_tip: Lamports::new(tip_cap),
            },
            accounts,
        },
        &mut rng,
    )
}

struct Inputs<'a> {
    state: &'a MarketState,
    live: &'a Book,
    paper: &'a Book,
    config: &'a EngineConfig,
}

impl RiskInputs for Inputs<'_> {
    fn request(&self, i: &SwapIntent, mode: Mode) -> Result<RiskRequest, String> {
        let book = if mode == Mode::Paper {
            self.paper
        } else {
            self.live
        };
        let balance = book
            .holdings(i.wallet)
            .map(|h| u64::try_from(h.sol.max(0)).unwrap_or(u64::MAX))
            .ok_or_else(|| format!("wallet {} balance unknown", i.wallet.0))?;
        let (_, facts) = self
            .state
            .resolve(&i.pool)
            .map_err(|e| format!("pool unresolved: {e}"))?;
        let worst = match i.side {
            Side::Buy => i.size.raw(),
            Side::Sell => match i.guard {
                tool_types::Guard::MinOut(a) | tool_types::Guard::MaxIn(a) => a.raw(),
            },
        };
        let _ = self.config;
        Ok(RiskRequest {
            intent_id: i.intent_id,
            strategy: i.strategy.clone(),
            mode,
            wallet: i.wallet,
            mint: i.base_mint,
            direction: match i.side {
                Side::Buy => Direction::Entry,
                Side::Sell => Direction::Exit,
            },
            worst_case: Lamports::new(worst),
            max_fee: i.fee_cap,
            tip: i.tip_cap,
            transfer_fees: Lamports::ZERO,
            safety_blocked: i.side == Side::Buy && facts.sellable != Tristate::Yes,
            wallet_balance: Lamports::new(balance),
            slot: self.state.slot(),
            day: u32::try_from(self.state.slot().0 / SLOTS_PER_DAY).unwrap_or(u32::MAX),
        })
    }
}

impl<S: Syncer> Engine<S> {
    /// Assemble an engine.
    pub fn new(parts: EngineParts<S>) -> Self {
        let specs: Vec<StrategySpec> = parts.strategies.iter().map(|s| s.strategy.spec()).collect();
        let modes = specs
            .iter()
            .zip(&parts.strategies)
            .map(|(spec, slot)| (spec.id.clone(), slot.configured))
            .collect();
        let addresses = parts.wallets.iter().map(|w| (w.id, w.pubkey)).collect();
        let addresses_for_bundler: Vec<Pubkey> = parts.wallets.iter().map(|w| w.pubkey).collect();
        let mut paper = Book::new(BookKind::Paper);
        for w in &parts.wallets {
            paper.open_wallet(
                w.id,
                Holdings {
                    sol: i128::from(parts.config.paper_balance),
                    tokens: BTreeMap::new(),
                },
            );
        }
        let sink: Box<dyn std::io::Write + Send> = match &parts.config.alert_log {
            Some(path) => match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                Ok(f) => Box::new(f),
                Err(_) => Box::new(std::io::sink()),
            },
            None => Box::new(std::io::sink()),
        };
        // The durable ledger: lots, cost basis and realized PnL survive a
        // restart. A ledger that cannot be read halts trading, fail-closed.
        let mut startup_notes: Vec<(&'static str, String)> = Vec::new();
        let mut live = Book::new(BookKind::Live);
        let mut ledger_ok = true;
        let ledger =
            parts
                .config
                .ledger_path
                .as_ref()
                .and_then(|path| match LedgerStore::open(path) {
                    Ok((store, loaded)) => {
                        let unique = store.len() as u64;
                        live.restore_positions(tool_ledger::store::replay(&loaded.records), unique);
                        startup_notes.push((
                            "info",
                            format!(
                                "ledger restored {unique} settlements from {}",
                                path.display()
                            ),
                        ));
                        if loaded.torn_tail_bytes > 0 {
                            startup_notes.push((
                                "warning",
                                format!(
                                    "ledger: cut off a torn tail of {} bytes (crash mid-append)",
                                    loaded.torn_tail_bytes
                                ),
                            ));
                        }
                        Some(store)
                    }
                    Err(e) => {
                        ledger_ok = false;
                        startup_notes.push((
                            "critical",
                            format!("ledger unreadable; global kill engaged: {e}"),
                        ));
                        None
                    }
                });
        if parts.journal.discarded_tail_bytes() > 0 {
            startup_notes.push((
                "warning",
                format!(
                    "journal: cut off a torn tail of {} bytes (crash mid-append)",
                    parts.journal.discarded_tail_bytes()
                ),
            ));
        }
        let mut engine = Self {
            alerts: Alerts::new(parts.config.alert_thresholds),
            alert_sink: JsonLines::new(sink),
            opportunity: OpportunityEngine::new(parts.priorities),
            risk: LimitEngine::new(parts.limits),
            wallets: Wallets::new(parts.wallets, 3),
            addresses,
            config: parts.config,
            state: parts.state,
            strategies: parts.strategies,
            modes,
            specs,
            journal: parts.journal,
            signer: parts.signer,
            format: parts.format,
            fees: parts.fees,
            submission: parts.submission,
            gate: parts.gate,
            metrics: parts.metrics,
            pending: Vec::new(),
            tracked: BTreeMap::new(),
            live,
            ledger,
            paper,
            analytics: Analytics::default(),
            log: VecDeque::new(),
            audit: VecDeque::new(),
            recent_attempts: VecDeque::new(),
            drift_seen: BTreeMap::new(),
            holdings_slot: BTreeMap::new(),
            last_reconcile: BTreeMap::new(),
            transport_errors: VecDeque::new(),
            journal_ok: true,
            disk_used_bps: None,
            next_attempt: BTreeMap::new(),
            bundler: tool_execution::bundle::Bundler::new(addresses_for_bundler),
            paper_accounts: std::collections::BTreeSet::new(),
            feed: VecDeque::new(),
            launches: VecDeque::new(),
            scanner: tool_scanner::Scanner::new(150),
            config_summary: Vec::new(),
            intent_owner: BTreeMap::new(),
            outcomes: VecDeque::new(),
            blockhash: tool_blockhash::BlockhashService::new(BLOCKHASH_MARGIN_BLOCKS),
        };
        if !ledger_ok {
            engine.journal_ok = false;
            engine.risk.set_global_kill(KillState::Engaged);
        }
        for (level, message) in startup_notes {
            engine.note(level, message);
        }
        engine
    }

    fn note(&mut self, level: &'static str, message: String) {
        if self.log.len() == 2_000 {
            self.log.pop_front();
        }
        self.log.push_back(LogEntry {
            slot: self.state.slot().0,
            level: level.to_owned(),
            message,
        });
    }

    /// Open a live wallet's book from chain holdings.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn open_live_wallet(
        &mut self,
        wallet: WalletId,
        cluster: &dyn Cluster,
    ) -> Result<(), RpcError> {
        let address = self.addresses.get(&wallet).copied().unwrap_or_default();
        let (holdings, read_at) = cluster.holdings_at(&address)?;
        if let Some(slot) = read_at {
            self.holdings_slot.insert(wallet, slot);
        }
        self.live.open_wallet(wallet, holdings);
        Ok(())
    }

    /// Record the data volume's usage for health.
    pub const fn set_disk_used_bps(&mut self, bps: Option<u16>) {
        self.disk_used_bps = bps;
    }

    /// Effective mode of a strategy.
    #[must_use]
    pub fn mode(&self, strategy: &StrategyId) -> Mode {
        self.modes.get(strategy).copied().unwrap_or(Mode::Off)
    }

    // ---------------------------------------------------------------- ingest

    /// An account update.
    pub fn on_account(&mut self, record: AccountRecord) {
        let start = Instant::now();
        if !self.state.apply_account(record) {
            self.metrics.incr(Counter::StaleAccountUpdates);
        }
        self.metrics.record(Stage::StateApply, elapsed(start));
    }

    /// A cluster slot notification.
    pub fn on_slot(&mut self, slot: Slot) {
        self.state.observe_cluster_slot(slot);
    }

    /// Block meta from the stream: the slot, and a blockhash with its block
    /// height for new attempts.
    pub fn on_block_meta(&mut self, slot: Slot, block_height: u64, blockhash: [u8; 32]) {
        self.on_slot(slot);
        self.blockhash.observe(slot, block_height, blockhash);
    }

    /// A blockhash for a new attempt, with its last valid block height and
    /// the current block height: from the stream-fed service when it holds
    /// one with enough validity left (no network round trip), else from the
    /// cluster. The service's block height only advances with block meta, so
    /// a stream blockhash is also refused once the engine's slot has moved
    /// more than [`BLOCKHASH_MAX_AGE_SLOTS`] past it (block meta stalled while
    /// slots did not).
    fn blockhash_for(&mut self, cluster: &dyn Cluster) -> Result<([u8; 32], u64, u64), RpcError> {
        let now = self.state.slot();
        if let Ok(lease) = self.blockhash.lease_for_submission()
            && now.0.saturating_sub(lease.observed_slot.0) <= BLOCKHASH_MAX_AGE_SLOTS
        {
            self.metrics.incr(Counter::BlockhashFromStream);
            return Ok((
                lease.blockhash,
                lease.last_valid_block_height,
                self.blockhash.current_block_height(),
            ));
        }
        let (hash, last_valid) = cluster.latest_blockhash()?;
        self.metrics.incr(Counter::BlockhashFromRpc);
        let height = cluster.block_height().unwrap_or(0);
        Ok((hash, last_valid, height))
    }

    /// A transaction: decoded, fed to intelligence, dispatched to strategies.
    pub fn on_transaction(
        &mut self,
        tx: &ChainTransaction,
        certainty: Certainty,
        recv_millis: u64,
    ) {
        let start = Instant::now();
        let failures = self.state.stats().failures;
        let events = self.state.apply_transaction(
            tx,
            tool_market::state::provenance(
                tool_types::SourceId::Yellowstone,
                certainty,
                tx.slot,
                recv_millis,
            ),
        );
        if self.state.stats().failures > failures {
            self.metrics.incr(Counter::DecodeFailures);
        }
        self.metrics.record(Stage::Decode, elapsed(start));
        for e in events {
            self.on_market_event(&e);
        }
    }

    /// A historical transaction from the backfill: pools, token facts and the
    /// wallet graph learn from it; strategies never see it, so history can
    /// never trigger a trade.
    pub fn on_backfill_transaction(&mut self, tx: &ChainTransaction) {
        let _events = self.state.apply_transaction(
            tx,
            tool_market::state::provenance(
                tool_types::SourceId::Replay,
                Certainty::Finalized,
                tx.slot,
                0,
            ),
        );
    }

    /// Rebuild intelligence from stored backfill history.
    pub fn replay_backfill(&mut self, stored: &[Arc<ChainTransaction>]) {
        for tx in stored {
            self.on_backfill_transaction(tx);
        }
        self.note(
            "info",
            format!(
                "backfill: rebuilt intelligence from {} transactions",
                stored.len()
            ),
        );
    }

    /// Set the configuration summary shown to operators (no secrets).
    pub fn set_config_summary(&mut self, summary: Vec<(String, String)>) {
        self.config_summary = summary;
    }

    fn record_feed(&mut self, event: &MarketEvent) {
        let b58 = |k: &Pubkey| tool_chain_tx::pubkey_to_base58(k);
        let entry = match &event.payload {
            tool_types::MarketPayload::PoolCreated {
                protocol,
                pool,
                base_mint,
                creator,
                ..
            } => FeedEntry {
                slot: event.provenance.slot.0,
                kind: "pool_created".into(),
                protocol: format!("{protocol:?}"),
                pool: Some(b58(pool)),
                mint: Some(b58(base_mint)),
                actor: creator.as_ref().map(b58),
                side: None,
                base: None,
                quote: None,
                signature: tool_chain_tx::signature_to_base58(&event.key.signature),
            },
            tool_types::MarketPayload::Swap {
                protocol,
                pool,
                trader,
                base_in,
                quote_in,
                base_is_input,
            } => FeedEntry {
                slot: event.provenance.slot.0,
                kind: "swap".into(),
                protocol: format!("{protocol:?}"),
                pool: Some(b58(pool)),
                mint: self.state.pools().get(pool).map(|e| b58(&e.base_mint)),
                actor: Some(b58(trader)),
                side: Some(if *base_is_input { "sell" } else { "buy" }.into()),
                base: Some(base_in.raw()),
                quote: Some(quote_in.raw()),
                signature: tool_chain_tx::signature_to_base58(&event.key.signature),
            },
            tool_types::MarketPayload::Migration {
                from,
                to,
                base_mint,
                pool,
            } => FeedEntry {
                slot: event.provenance.slot.0,
                kind: "migration".into(),
                protocol: format!("{from:?}->{to:?}"),
                pool: pool.as_ref().map(b58),
                mint: Some(b58(base_mint)),
                actor: None,
                side: None,
                base: None,
                quote: None,
                signature: tool_chain_tx::signature_to_base58(&event.key.signature),
            },
            _ => return,
        };
        if entry.kind == "pool_created" {
            if self.launches.len() == 200 {
                self.launches.pop_back();
            }
            self.launches.push_front(entry.clone());
        }
        if self.feed.len() == 500 {
            self.feed.pop_back();
        }
        self.feed.push_front(entry);
        self.scanner.observe(event);
    }

    fn pool_row(&self, facts: &tool_types::PoolFacts, swaps: u32, volume: u128) -> PoolRow {
        PoolRow {
            pool: tool_chain_tx::pubkey_to_base58(&facts.pool),
            protocol: format!("{:?}", facts.protocol),
            base_mint: tool_chain_tx::pubkey_to_base58(&facts.base_mint),
            quote_reserve: facts.quote_reserve,
            base_reserve: facts.base_reserve,
            market_cap: facts.market_cap_quote.map(|m| m.to_string()),
            swaps,
            volume: volume.to_string(),
            tradable: facts.tradable,
            sellable: format!("{:?}", facts.sellable),
            transfer_fee_bps: facts.transfer_fee_bps,
            token_2022: facts.base_token_2022,
        }
    }

    /// Token intelligence view.
    #[must_use]
    pub fn token_view(&self, mint: &Pubkey) -> TokenView {
        let f = self.state.intel.facts(mint);
        let b58 = |k: &Pubkey| tool_chain_tx::pubkey_to_base58(k);
        let resolved: Vec<tool_types::PoolFacts> = self
            .state
            .pools()
            .iter()
            .filter(|(_, e)| e.base_mint == *mint)
            .filter_map(|(p, _)| self.state.resolve(p).ok().map(|(_, f)| f))
            .collect();
        let supply = resolved.first().map(|p| p.base_supply).filter(|s| *s > 0);
        let of_supply = |units: Option<u64>| -> Option<u16> {
            let bps = u128::from(units?) * 10_000 / u128::from(supply?);
            Some(u16::try_from(bps.min(10_000)).unwrap_or(10_000))
        };
        TokenView {
            mint: b58(mint),
            creator: f.creator.as_ref().map(b58),
            launched_slot: f.launched_slot.map(|s| s.0),
            observed_holders: f.observed_holders,
            creator_prior_launches: f.creator_prior_launches,
            creator_prior_migrations: f.creator_prior_migrations,
            buys: f.buys,
            sells: f.sells,
            top_holders: self
                .state
                .intel
                .top_holders(mint, 10)
                .map(|(h, share)| (h.iter().map(|(k, a)| (b58(k), *a)).collect(), share)),
            top_holders_supply_bps: of_supply(f.top_holders_units),
            creator_supply_bps: of_supply(f.creator_units),
            pools: resolved.iter().map(|p| self.pool_row(p, 0, 0)).collect(),
        }
    }

    /// Wallet intelligence view; `None` when the wallet was never observed.
    #[must_use]
    pub fn wallet_view(&self, wallet: &Pubkey) -> Option<WalletIntelView> {
        let r = self.state.graph.report(wallet)?;
        let b58 = |k: &Pubkey| tool_chain_tx::pubkey_to_base58(k);
        Some(WalletIntelView {
            wallet: b58(wallet),
            trades: r.facts.trades,
            closed: r.facts.closed,
            wins: r.facts.wins,
            realized_pnl_lamports: r.facts.realized_pnl_lamports.map(|p| p.to_string()),
            win_rate_bps: r.win_rate_bps,
            roi_bps: r.roi_bps,
            mean_hold_slots: r.facts.mean_hold_slots,
            last_trade_slot: r.facts.last_trade_slot.map(|s| s.0),
            class: format!("{:?}", r.facts.class),
            protocols: r
                .protocols
                .iter()
                .map(|(p, n)| (format!("{p:?}"), *n))
                .collect(),
            median_entry_market_cap: r.median_entry_market_cap.map(|m| m.to_string()),
            funded_by: r
                .funded_by
                .iter()
                .map(|e| (b58(&e.from), e.lamports, e.slot.0))
                .collect(),
            cluster: r.cluster.map(|c| c.0),
        })
    }

    /// A normalized event.
    pub fn on_market_event(&mut self, event: &MarketEvent) {
        let start = Instant::now();
        self.record_feed(event);
        // Events delivered already decoded (recordings, other sources) still
        // teach the state which pool trades which mint.
        if let tool_types::MarketPayload::PoolCreated {
            protocol,
            pool,
            base_mint,
            quote_mint,
            ..
        } = &event.payload
        {
            self.state.register_pool(
                *pool,
                tool_market::state::PoolEntry {
                    protocol: *protocol,
                    base_mint: *base_mint,
                    quote_mint: *quote_mint,
                    first_seen: event.provenance.slot,
                },
            );
            self.state.intel.observe(event);
        }
        let mut signals = Vec::new();
        let modes: Vec<Mode> = self.specs.iter().map(|s| self.mode(&s.id)).collect();
        let outputs: Vec<(usize, StrategyOutput)> = {
            let (live, paper) = positions(&self.live, &self.paper, &self.state, &self.addresses);
            let (live, paper) = (self.state.view(&live), self.state.view(&paper));
            self.strategies
                .iter_mut()
                .enumerate()
                .filter(|(i, _)| event.certainty() >= self.specs[*i].min_certainty)
                .map(|(i, s)| {
                    let view = if modes[i] == Mode::Paper {
                        &paper
                    } else {
                        &live
                    };
                    (i, s.strategy.on_event(event, view))
                })
                .collect()
        };
        for (i, out) in outputs {
            signals.extend(self.accept(i, out));
        }
        self.route_signals(signals);
        self.metrics.record(Stage::Strategy, elapsed(start));
    }

    fn accept(&mut self, index: usize, out: StrategyOutput) -> Vec<Signal> {
        let mut spec = self.specs[index].clone();
        spec.mode = self.mode(&spec.id);
        if let Err(v) = out.validate(&spec) {
            self.metrics.incr(Counter::RoleViolations);
            self.note("error", format!("dropped output: {v}"));
            return Vec::new();
        }
        for intent in out.intents {
            self.metrics.incr(Counter::IntentsEmitted);
            self.pending.push(Candidate {
                intent,
                mode: spec.mode,
            });
        }
        out.signals
    }

    fn route_signals(&mut self, mut signals: Vec<Signal>) {
        // Signals reach every other strategy; signals emitted in response are
        // routed once more, then dropped (no unbounded chains).
        for _round in 0..2 {
            if signals.is_empty() {
                return;
            }
            let mut next = Vec::new();
            for signal in std::mem::take(&mut signals) {
                let modes: Vec<Mode> = self.specs.iter().map(|s| self.mode(&s.id)).collect();
                let outputs: Vec<(usize, StrategyOutput)> = {
                    let (live, paper) =
                        positions(&self.live, &self.paper, &self.state, &self.addresses);
                    let (live, paper) = (self.state.view(&live), self.state.view(&paper));
                    self.strategies
                        .iter_mut()
                        .enumerate()
                        .filter(|(i, _)| self.specs[*i].id != signal.source)
                        .map(|(i, s)| {
                            let view = if modes[i] == Mode::Paper {
                                &paper
                            } else {
                                &live
                            };
                            (i, s.strategy.on_signal(&signal, view))
                        })
                        .collect()
                };
                for (i, out) in outputs {
                    next.extend(self.accept(i, out));
                }
            }
            signals = next;
        }
    }

    // ------------------------------------------------------------------ tick

    /// One slot boundary: strategy ticks, opportunity and risk, execution,
    /// confirmation, reconciliation and alerts.
    pub fn tick(&mut self, slot: Slot, cluster: Option<&dyn Cluster>) {
        let start = Instant::now();
        let mut signals = Vec::new();
        let modes: Vec<Mode> = self.specs.iter().map(|s| self.mode(&s.id)).collect();
        let outputs: Vec<(usize, StrategyOutput)> = {
            let (live, paper) = positions(&self.live, &self.paper, &self.state, &self.addresses);
            let (live, paper) = (self.state.view(&live), self.state.view(&paper));
            self.strategies
                .iter_mut()
                .enumerate()
                .map(|(i, s)| {
                    let view = if modes[i] == Mode::Paper {
                        &paper
                    } else {
                        &live
                    };
                    (i, s.strategy.on_tick(slot, view))
                })
                .collect()
        };
        for (i, out) in outputs {
            signals.extend(self.accept(i, out));
        }
        self.route_signals(signals);
        self.metrics.record(Stage::Strategy, elapsed(start));

        self.approve(slot);
        self.execute_ready(slot, cluster);
        if let Some(c) = cluster {
            self.track(slot, c);
            self.reconcile(slot, c);
        }
        self.health(slot);
    }

    fn approve(&mut self, slot: Slot) {
        if self.pending.is_empty() {
            return;
        }
        let start = Instant::now();
        let mut candidates = std::mem::take(&mut self.pending);
        // A wallet's ceiling applies before risk, so an intent is judged
        // against the book it will trade: a live strategy on a paper-capped
        // wallet makes a paper trade, sized on paper balances. Only lowers.
        for c in &mut candidates {
            if let Some(a) = self.wallets.get(c.intent.wallet) {
                c.mode = c.mode.min(a.spec.max_mode);
            }
        }
        let batch = {
            let inputs = Inputs {
                state: &self.state,
                live: &self.live,
                paper: &self.paper,
                config: &self.config,
            };
            let mut timed = TimedRisk {
                inner: &mut self.risk,
                metrics: &self.metrics,
            };
            self.opportunity
                .process(candidates.clone(), &inputs, &mut timed)
        };
        self.metrics.record(Stage::Opportunity, elapsed(start));
        for c in &candidates {
            if self.intent_owner.len() >= MAX_TRACKED_OWNERS {
                self.intent_owner.clear();
            }
            self.intent_owner
                .insert(c.intent.intent_id, c.intent.strategy.0.clone());
        }
        let modes: BTreeMap<IntentId, Mode> = candidates
            .iter()
            .map(|c| (c.intent.intent_id, c.mode))
            .collect();
        for (id, reason) in batch.rejected {
            self.metrics.incr(Counter::IntentsRejected);
            self.reject(&id, &format!("{reason:?}"));
        }
        let mut groups: BTreeMap<IntentId, Vec<Approved>> = BTreeMap::new();
        let mut order = Vec::new();
        for a in batch.approved {
            let key = a.intent.group.map_or(a.intent.intent_id, |g| g.group);
            if !groups.contains_key(&key) {
                order.push(key);
            }
            groups.entry(key).or_default().push(a);
        }
        for key in order {
            let legs = groups.remove(&key).unwrap_or_default();
            let wallet = legs[0].intent.wallet;
            let mode = modes
                .get(&legs[0].intent.intent_id)
                .copied()
                .unwrap_or(Mode::Off);
            let attempt = self
                .next_attempt
                .remove(&legs[0].intent.intent_id)
                .unwrap_or(0);
            let work = Work {
                legs,
                mode,
                attempt,
            };
            if let Err(refusal) = self.wallets.enqueue(wallet, work.clone(), slot) {
                self.abandon(&work, &format!("wallet refused: {refusal}"));
            }
        }
    }

    fn reject(&mut self, id: &IntentId, reason: &str) {
        for s in &mut self.strategies {
            s.strategy.on_rejected(id, reason);
        }
        self.note("info", format!("intent {} rejected: {reason}", id.to_hex()));
        if let Some(strategy) = self.intent_owner.remove(id) {
            let slot = self.state.slot();
            self.push_outcome(tool_backtest::Outcome::Rejected {
                strategy,
                intent: *id,
                slot,
                reason: reason.to_owned(),
            });
        }
    }

    fn push_outcome(&mut self, outcome: tool_backtest::Outcome) {
        if self.outcomes.len() == MAX_OUTCOMES {
            self.outcomes.pop_front();
        }
        self.outcomes.push_back(outcome);
    }

    /// Take the intent outcomes recorded since the last call (paper fills
    /// with their costs, and rejections with their reasons), for the
    /// evaluator. Bounded: an undrained engine keeps only the latest.
    pub fn drain_outcomes(&mut self) -> Vec<tool_backtest::Outcome> {
        self.outcomes.drain(..).collect()
    }

    fn release(&mut self, work: &Work, settlement: Settlement) {
        for leg in &work.legs {
            self.risk.release(leg.reservation.id, settlement);
        }
        self.opportunity
            .forget(work.legs.iter().map(|l| l.intent.intent_id));
    }

    fn abandon(&mut self, work: &Work, reason: &str) {
        self.release(work, Settlement::default());
        for leg in &work.legs {
            self.reject(&leg.intent.intent_id, reason);
        }
    }

    fn day(&self) -> u32 {
        u32::try_from(self.state.slot().0 / SLOTS_PER_DAY).unwrap_or(u32::MAX)
    }

    /// The bundle a group's per-leg transactions form, with the account
    /// overlaps that are intended: each wallet and the token accounts its
    /// legs create, and the accounts of a pool several legs trade in turn
    /// (the strategy priced each leg after the legs before it).
    fn bundle_request(
        work: &Work,
        built: &[builder::BuiltTrade],
        addresses: &[Pubkey],
    ) -> tool_execution::bundle::BundleRequest {
        let mut intended: Vec<Pubkey> = addresses.to_vec();
        for b in built {
            intended.extend(b.creates.iter().copied());
        }
        for (i, a) in work.legs.iter().enumerate() {
            for (j, b) in work.legs.iter().enumerate().skip(i + 1) {
                if a.intent.pool == b.intent.pool {
                    let first = tool_execution::bundle::write_set(&built[i].draft);
                    let second = tool_execution::bundle::write_set(&built[j].draft);
                    intended.extend(first.intersection(&second).copied());
                }
            }
        }
        tool_execution::bundle::BundleRequest {
            legs: work
                .legs
                .iter()
                .zip(built)
                .map(|(l, b)| tool_execution::bundle::BundleLeg {
                    intent_id: l.intent.intent_id,
                    draft: b.draft.clone(),
                })
                .collect(),
            atomic: true,
            intended_conflicts: intended,
            expected_profit: None,
        }
    }

    /// Wallets a work item uses besides its primary (first leg's) wallet.
    fn co_wallets(work: &Work) -> Vec<WalletId> {
        let primary = work.legs.first().map(|l| l.intent.wallet);
        let mut out: Vec<WalletId> = work
            .legs
            .iter()
            .map(|l| l.intent.wallet)
            .filter(|w| Some(*w) != primary)
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    fn execute_ready(&mut self, slot: Slot, cluster: Option<&dyn Cluster>) {
        let batch = self.wallets.ready();
        // Wallets given work this round. A multi-wallet group takes every one
        // of its wallets: it starts only if none was taken earlier in the
        // round and each co-wallet is idle and healthy; work met later for a
        // wallet already taken waits, at the head of its queue, for the next
        // round. Earlier entries win, so two groups over the same wallets
        // never wait on each other forever.
        let mut taken: std::collections::BTreeSet<WalletId> = std::collections::BTreeSet::new();
        for (wallet, queued) in batch {
            if slot.0.saturating_sub(queued.approved_slot.0) > self.config.queue_ttl_slots {
                self.abandon(&queued.work, "queued past its time to live");
                continue;
            }
            let co = Self::co_wallets(&queued.work);
            if taken.contains(&wallet)
                || co
                    .iter()
                    .any(|c| taken.contains(c) || !self.wallets.available(*c))
            {
                self.wallets.requeue_front(wallet, queued);
                continue;
            }
            taken.insert(wallet);
            taken.extend(co.iter().copied());
            let work = queued.work;
            let mut mode = work.mode;
            for w in std::iter::once(wallet).chain(co.iter().copied()) {
                if let Some(a) = self.wallets.get(w) {
                    mode = mode.min(a.spec.max_mode);
                }
            }
            match mode {
                Mode::Off => self.abandon(&work, "mode off"),
                Mode::Paper => self.paper_fill(wallet, &work, slot),
                Mode::Simulate | Mode::Live => match cluster {
                    None => self.abandon(&work, "no cluster connection for simulate/live"),
                    Some(c) if mode == Mode::Simulate => self.simulate(wallet, &work, slot, c),
                    Some(c) => self.live(wallet, work, slot, c),
                },
            }
        }
    }

    fn intent_summary(work: &Work) -> serde_json::Value {
        json!(
            work.legs
                .iter()
                .map(|l| json!({
                    "intent": l.intent.intent_id.to_hex(),
                    "strategy": l.intent.strategy.0,
                    "wallet": l.intent.wallet.0,
                    "mint": tool_chain_tx::pubkey_to_base58(&l.intent.base_mint),
                    "pool": tool_chain_tx::pubkey_to_base58(&l.intent.pool),
                    "side": format!("{:?}", l.intent.side),
                    "size": l.intent.size.raw(),
                    "reservation": l.reservation.id.0,
                }))
                .collect::<Vec<_>>()
        )
    }

    fn build(
        &self,
        wallet: WalletId,
        work: &Work,
        blockhash: [u8; 32],
    ) -> Result<builder::BuiltTrade, BuildFailure> {
        let address = self.addresses.get(&wallet).copied().unwrap_or_default();
        let legs: Vec<&SwapIntent> = work.legs.iter().map(|l| &l.intent).collect();
        builder::build(
            &legs,
            address,
            &self.state,
            blockhash,
            self.format.as_ref(),
            self.fees.as_ref(),
            self.config.fee,
        )
    }

    fn journal_append(
        &mut self,
        id: IntentId,
        attempt: u32,
        kind: RecordKind,
        payload: &[u8],
    ) -> bool {
        let start = Instant::now();
        let ok = self.journal.append(id, attempt, kind, payload).is_ok();
        self.metrics.record(Stage::Journal, elapsed(start));
        if !ok {
            self.journal_ok = false;
            self.risk.set_global_kill(KillState::Engaged);
            self.note(
                "critical",
                "journal append failed; global kill engaged".into(),
            );
        }
        ok
    }

    /// Paper execution: the live path's route decision, tip rule and
    /// per-transaction fees, stopping before the blockhash and the signer.
    /// The unsigned messages the live path would sign are journaled, so
    /// paper and live can be compared byte for byte. A multi-wallet group is
    /// always bundled, and each leg is built, charged and booked to its own
    /// wallet.
    #[allow(clippy::too_many_lines, reason = "one ordered paper execution")]
    fn paper_fill(&mut self, wallet: WalletId, work: &Work, slot: Slot) {
        let start = Instant::now();
        let multi_wallet = !Self::co_wallets(work).is_empty();
        // A group spanning wallets is one transaction per wallet, built
        // below; anything else is first built as the one transaction RPC
        // would carry.
        let combined = if multi_wallet {
            None
        } else {
            match self.build(wallet, work, [0; 32]) {
                Ok(b) => Some(b),
                Err(e) => return self.abandon(work, &format!("build: {e}")),
            }
        };
        self.metrics.record(Stage::Build, elapsed(start));
        let tip_wanted = work
            .legs
            .iter()
            .map(|l| l.intent.tip_cap.get())
            .max()
            .unwrap_or(0);
        let too_large = combined.as_ref().is_some_and(|b| {
            matches!(
                self.format.compile(&b.draft),
                Err(tool_txfmt::CompileError::TooLarge { .. })
            )
        });
        let bundled = tip_wanted > 0 || multi_wallet || (too_large && work.legs.len() > 1);
        // The transactions the live route would sign: one, or one per leg,
        // each built for its own wallet.
        let per_leg: Vec<builder::BuiltTrade> = if bundled {
            if self.config.tip_accounts.is_empty() {
                return self.abandon(
                    work,
                    "bundle route needs published tip accounts; none are configured",
                );
            }
            let mut out = Vec::with_capacity(work.legs.len());
            for leg in &work.legs {
                let single = Work {
                    legs: vec![leg.clone()],
                    mode: work.mode,
                    attempt: work.attempt,
                };
                match self.build(leg.intent.wallet, &single, [0; 32]) {
                    Ok(b) => out.push(b),
                    Err(e) => return self.abandon(work, &format!("build: {e}")),
                }
            }
            out
        } else {
            Vec::new()
        };
        // A tip is paid only as far as the intents authorized (and risk
        // reserved) one: a bundle below the block engine's minimum is not
        // topped up on the strategy's behalf.
        if bundled && tip_wanted < tool_execution::MIN_TIP_LAMPORTS {
            return self.abandon(
                work,
                &format!(
                    "bundle route needs a tip of at least {} lamports; the intents allow {tip_wanted}",
                    tool_execution::MIN_TIP_LAMPORTS
                ),
            );
        }
        let tip = if bundled { tip_wanted } else { 0 };
        let tip_cap = self.risk.limits().max_tip_per_tx.get();
        if tip > tip_cap {
            return self.abandon(
                work,
                &format!("bundle tip {tip} exceeds the risk cap {tip_cap}"),
            );
        }
        // The bundle the live route would assemble passes the same checks
        // (leg count, signers, account locks, tip placement).
        if bundled {
            let addresses: Vec<Pubkey> = work
                .legs
                .iter()
                .map(|l| {
                    self.addresses
                        .get(&l.intent.wallet)
                        .copied()
                        .unwrap_or_default()
                })
                .collect();
            let request = Self::bundle_request(work, &per_leg, &addresses);
            let mut check = tool_execution::bundle::Bundler::new(addresses);
            if let Err(e) = assemble_bundle(
                &mut check,
                self.format.as_ref(),
                request,
                tip,
                tip_cap,
                &self.config.tip_accounts,
            ) {
                return self.abandon(work, &format!("bundle: {e}"));
            }
        }
        let drafts: Vec<&tool_txfmt::MessageDraft> = match &combined {
            Some(b) if !bundled => vec![&b.draft],
            _ => per_leg.iter().map(|b| &b.draft).collect(),
        };
        let mut messages = Vec::with_capacity(drafts.len());
        let mut tx_fees = Vec::with_capacity(drafts.len());
        for draft in &drafts {
            match self.format.compile(draft) {
                Ok(compiled) => messages.push(hex(&compiled.message)),
                Err(e) => return self.abandon(work, &format!("compile: {e}")),
            }
            tx_fees.push(self.format.fee_of(draft).map_or(0, |f| f.get()));
        }
        let fee: u64 = tx_fees.iter().sum();
        let id = work.legs[0].intent.intent_id;
        let planned = records::planned(
            if bundled {
                RouteId::JitoBundle
            } else {
                RouteId::Rpc
            },
            0,
            &["paper-v2"],
            json!({
                "mode": "paper",
                "legs": Self::intent_summary(work),
                "tip": tip,
                "unsigned_messages": messages,
            }),
        );
        if !self.journal_append(id, work.attempt, RecordKind::Planned, &planned) {
            return self.abandon(work, "journal");
        }
        // Per leg: the wallet that pays, its quote, and the transaction costs
        // attributed to it (a bundle leg pays its own fee and rent; the tip
        // rides in the last leg; one transaction's costs go to its first leg).
        let last = work.legs.len().saturating_sub(1);

        let mut realized = 0i128;
        let mut delta = 0i8;
        for (i, leg) in work.legs.iter().enumerate() {
            let payer = if bundled { leg.intent.wallet } else { wallet };
            let (quote, creates) = match &combined {
                Some(b) if !bundled => (
                    b.quotes[i],
                    if i == 0 {
                        b.creates.clone()
                    } else {
                        Vec::new()
                    },
                ),
                _ => (per_leg[i].quotes[0], per_leg[i].creates.clone()),
            };
            // Rent is charged once per token account: accounts that exist on
            // chain or that an earlier paper fill created are not paid again.
            let new_accounts: Vec<Pubkey> = creates
                .iter()
                .filter(|a| self.state.account(a).is_none() && !self.paper_accounts.contains(*a))
                .copied()
                .collect();
            let rent = new_accounts.len() as u64 * SPL_TOKEN_ACCOUNT_RENT;
            self.paper_accounts.extend(new_accounts);

            let leg_fee = if bundled {
                tx_fees[i]
            } else if i == 0 {
                fee
            } else {
                0
            };
            let leg_tip = if bundled && i == last { tip } else { 0 };
            self.paper.paper_costs(leg_fee, leg_tip, rent);
            let (units, lamports) = match leg.intent.side {
                Side::Buy => (
                    i128::from(quote.amount_out.raw()),
                    -i128::from(quote.amount_in.raw()),
                ),
                Side::Sell => (
                    -i128::from(quote.amount_in.raw()),
                    i128::from(quote.amount_out.raw()),
                ),
            };
            let (r, d) = self.paper.record_trade(
                payer,
                leg.intent.base_mint,
                leg.intent.side,
                units,
                lamports,
                slot,
            );
            if let Some(h) = self.paper.holdings_mut(payer) {
                h.sol += lamports - i128::from(leg_fee) - i128::from(leg_tip) - i128::from(rent);
            }
            realized += r;
            delta += d;
            let strategy = self
                .intent_owner
                .remove(&leg.intent.intent_id)
                .unwrap_or_else(|| leg.intent.strategy.0.clone());
            self.push_outcome(tool_backtest::Outcome::Filled(tool_backtest::PaperFill {
                strategy,
                intent: leg.intent.intent_id,
                wallet: payer,
                mint: leg.intent.base_mint,
                pool: leg.intent.pool,
                side: leg.intent.side,
                slot,
                units,
                lamports,
                amount_in: quote.amount_in.raw(),
                min_out: match leg.intent.guard {
                    tool_types::Guard::MinOut(a) => Some(a.raw()),
                    tool_types::Guard::MaxIn(_) => None,
                },
                fee: leg_fee,
                tip: leg_tip,
                rent,
            }));
            let fill = Fill {
                intent_id: leg.intent.intent_id,
                slot,
                base_delta: Amount::new(
                    u64::try_from(units.unsigned_abs()).unwrap_or(u64::MAX),
                    quote.amount_out.decimals(),
                ),
                quote_delta: Amount::new(
                    u64::try_from(lamports.unsigned_abs()).unwrap_or(u64::MAX),
                    9,
                ),
            };
            for s in &mut self.strategies {
                s.strategy.on_fill(&fill);
            }
        }

        self.paper.fills += 1;
        self.journal_append(
            id,
            work.attempt,
            RecordKind::Terminal,
            &records::terminal(&TerminalRecord::PaperComplete),
        );
        self.release(
            work,
            Settlement {
                spend: Lamports::new(fee.saturating_add(tip)),
                realized_pnl: realized,
                position_delta: delta,
                day: self.day(),
            },
        );
        self.metrics.incr(Counter::PaperFills);
        let route = if bundled { "jito_bundle" } else { "none" };
        self.push_attempt(work, "paper", route, "paper_complete", fee, tip, slot, None);
    }

    fn simulate(&mut self, wallet: WalletId, work: &Work, slot: Slot, cluster: &dyn Cluster) {
        let Ok((blockhash, last_valid, _)) = self.blockhash_for(cluster) else {
            self.transport_errors.push_back(slot);
            return self.abandon(work, "blockhash unavailable");
        };
        let start = Instant::now();
        let built = match self.build(wallet, work, blockhash) {
            Ok(b) => b,
            Err(e) => return self.abandon(work, &format!("build: {e}")),
        };
        self.metrics.record(Stage::Build, elapsed(start));
        let id = work.legs[0].intent.intent_id;
        let planned = records::planned(
            RouteId::Rpc,
            last_valid,
            &["simulate-v1"],
            json!({"mode": "simulate", "legs": Self::intent_summary(work)}),
        );
        if !self.journal_append(id, work.attempt, RecordKind::Planned, &planned) {
            return self.abandon(work, "journal");
        }
        let compiled = match self.format.compile(&built.draft) {
            Ok(c) => c,
            Err(e) => {
                let rec = TerminalRecord::Rejected(format!("compile: {e}"));
                self.journal_append(
                    id,
                    work.attempt,
                    RecordKind::Terminal,
                    &records::terminal(&rec),
                );
                return self.abandon(work, &format!("compile: {e}"));
            }
        };
        let unsigned =
            match compiled.with_signatures(&vec![Signature::default(); compiled.signers.len()]) {
                Ok(bytes) => bytes,
                Err(e) => {
                    let rec = TerminalRecord::Rejected(format!("encode: {e}"));
                    self.journal_append(
                        id,
                        work.attempt,
                        RecordKind::Terminal,
                        &records::terminal(&rec),
                    );
                    return self.abandon(work, &format!("encode: {e}"));
                }
            };
        self.metrics.incr(Counter::Simulations);
        let simulated_at = Instant::now();
        let simulation = cluster.simulate(&unsigned);
        self.metrics.record(Stage::Simulate, elapsed(simulated_at));
        let (ok, detail) = match simulation {
            Ok(sim) => (
                sim.failure.is_none(),
                sim.failure.map_or_else(
                    || format!("ok; units {:?}", sim.units_consumed),
                    |f| format!("failed: {f:?}"),
                ),
            ),
            Err(e) => {
                self.transport_errors.push_back(slot);
                (false, format!("simulation unavailable: {e}"))
            }
        };
        self.journal_append(
            id,
            work.attempt,
            RecordKind::Terminal,
            &records::terminal(&TerminalRecord::Simulated {
                ok,
                detail: detail.clone(),
            }),
        );
        self.release(work, Settlement::default());
        // A simulation ends the intent: strategies learn it did not execute.
        for leg in &work.legs {
            self.intent_owner.remove(&leg.intent.intent_id);
            for s in &mut self.strategies {
                s.strategy
                    .on_rejected(&leg.intent.intent_id, &format!("simulated: {detail}"));
            }
        }
        self.note(
            if ok { "info" } else { "warn" },
            format!("intent {} simulated: {detail}", id.to_hex()),
        );
        self.push_attempt(
            work,
            "simulate",
            "none",
            if ok {
                "simulated_ok"
            } else {
                "simulated_failed"
            },
            0,
            0,
            slot,
            None,
        );
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the live path reads top to bottom in stage order"
    )]
    fn live(&mut self, wallet: WalletId, work: Work, slot: Slot, cluster: &dyn Cluster) {
        if let Err(refusal) = self.gate.check(now_unix()) {
            return self.abandon(&work, &format!("live gate: {refusal}"));
        }
        if self.signer.is_none() {
            return self.abandon(&work, "no signer loaded");
        }
        if self.live.holdings(wallet).is_none() {
            return self.abandon(&work, "live wallet book not opened from chain");
        }
        let (blockhash, last_valid, height) = match self.blockhash_for(cluster) {
            Ok(b) => b,
            Err(e) => {
                self.transport_errors.push_back(slot);
                return self.abandon(&work, &format!("blockhash: {e}"));
            }
        };
        let tip = work
            .legs
            .iter()
            .map(|l| l.intent.tip_cap.get())
            .max()
            .unwrap_or(0);
        // A group spanning wallets is one transaction per wallet: only a
        // bundle executes it atomically, tipped or not.
        if !Self::co_wallets(&work).is_empty() {
            return self.live_bundle(
                wallet,
                work,
                slot,
                cluster,
                (blockhash, last_valid, height),
                tip,
            );
        }
        let start = Instant::now();
        let built = match self.build(wallet, &work, blockhash) {
            Ok(b) => b,
            Err(e) => return self.abandon(&work, &format!("build: {e}")),
        };
        self.metrics.record(Stage::Build, elapsed(start));
        let too_large = matches!(
            self.format.compile(&built.draft),
            Err(tool_txfmt::CompileError::TooLarge { .. })
        );
        if tip > 0 || (too_large && work.legs.len() > 1) {
            return self.live_bundle(
                wallet,
                work,
                slot,
                cluster,
                (blockhash, last_valid, height),
                tip,
            );
        }
        let id = work.legs[0].intent.intent_id;
        let address = self.addresses.get(&wallet).copied().unwrap_or_default();
        let max_fee = work
            .legs
            .iter()
            .map(|l| l.intent.fee_cap)
            .max()
            .unwrap_or(Lamports::ZERO);
        let plan = ApprovedPlan {
            intent_id: id,
            attempt: work.attempt,
            allowed_signers: vec![address],
            program_allowlist: built.programs.clone(),
            approved: built.approved.clone(),
            max_fee: max_fee.min(self.risk.limits().max_fee_per_tx),
            max_tip: Lamports::ZERO,
            tip_accounts: Vec::new(),
            max_system_outflow: built.max_system_outflow,
        };
        let planned = records::planned(
            RouteId::Rpc,
            last_valid,
            &["tiered-fee-v1", "rpc-v1"],
            json!({"mode": "live", "legs": Self::intent_summary(&work)}),
        );
        if !self.journal_append(id, work.attempt, RecordKind::Planned, &planned) {
            return self.abandon(&work, "journal");
        }
        let start = Instant::now();
        let signed = {
            let journal = JournalView {
                journal: &self.journal,
                group: None,
            };
            let signer = self.signer.as_mut().expect("checked above");
            signer.sign(
                &SignRequest {
                    plan: &plan,
                    draft: &built.draft,
                    format: self.format.as_ref(),
                    slot,
                    block_height: height,
                    last_valid_block_height: last_valid,
                },
                &journal,
            )
        };
        self.metrics.record(Stage::Sign, elapsed(start));
        let signed = match signed {
            Ok(s) => s,
            Err(rejection) => {
                let rec = TerminalRecord::Rejected(format!("signer: {rejection}"));
                self.journal_append(
                    id,
                    work.attempt,
                    RecordKind::Terminal,
                    &records::terminal(&rec),
                );
                return self.abandon(&work, &format!("signer refused: {rejection}"));
            }
        };
        let members = vec![SignedMember {
            signature: signed.signature(),
            bytes: signed.bytes.clone(),
        }];
        if !self.journal_append(
            id,
            work.attempt,
            RecordKind::Signed,
            &records::signed(&members),
        ) {
            // Signed bytes not durable: never submit them.
            return self.abandon(&work, "journal");
        }
        let mut attempt = TrackedAttempt {
            intent_id: id,
            attempt: work.attempt,
            members,
            last_valid_block_height: last_valid,
            route: RouteId::Rpc,
            bundle_id: None,
            sends: 0,
            send_errors: 0,
        };
        let start = Instant::now();
        let sent = attempt.submit(cluster.router());
        self.metrics.record(Stage::Submit, elapsed(start));
        let error = sent.as_ref().err().map(ToString::to_string);
        if error.is_some() {
            self.transport_errors.push_back(slot);
            self.metrics.incr(Counter::TransportErrors);
        }
        self.journal_append(
            id,
            work.attempt,
            RecordKind::Submitted,
            &records::submitted(None, error.as_deref()),
        );
        self.wallets.started(wallet, (id, work.attempt));
        self.note(
            "info",
            format!("attempt {} #{} submitted", id.to_hex(), work.attempt),
        );
        self.tracked.insert(
            (id, work.attempt),
            Tracked {
                settle_legs: SettleLeg::of(&work),
                attempt,
                work,
                wallet,
                submitted_slot: slot,
                started: Instant::now(),
                tip: 0,
                awaiting_tx_rounds: 0,
                outcome: None,
                landed_seen: false,
            },
        );
    }

    #[allow(
        clippy::too_many_lines,
        reason = "the bundle path reads top to bottom in stage order"
    )]
    fn live_bundle(
        &mut self,
        wallet: WalletId,
        work: Work,
        slot: Slot,
        cluster: &dyn Cluster,
        (blockhash, last_valid, height): ([u8; 32], u64, u64),
        tip: u64,
    ) {
        if self.config.tip_accounts.is_empty() {
            return self.abandon(
                &work,
                "bundle route needs published tip accounts; none are configured",
            );
        }
        // A tip is paid only as far as the intents authorized (and risk
        // reserved) one: a bundle below the block engine's minimum is not
        // topped up on the strategy's behalf.
        if tip < tool_execution::MIN_TIP_LAMPORTS {
            return self.abandon(
                &work,
                &format!(
                    "bundle route needs a tip of at least {} lamports; the intents allow {tip}",
                    tool_execution::MIN_TIP_LAMPORTS
                ),
            );
        }
        let tip_cap = self.risk.limits().max_tip_per_tx.get();
        if tip > tip_cap {
            return self.abandon(
                &work,
                &format!("bundle tip {tip} exceeds the risk cap {tip_cap}"),
            );
        }
        // Each leg is its own transaction, signed and paid by its own wallet
        // (one wallet, or several in a multi-wallet bundle).
        if let Some(leg) = work
            .legs
            .iter()
            .find(|l| self.live.holdings(l.intent.wallet).is_none())
        {
            return self.abandon(
                &work,
                &format!(
                    "wallet {} of the bundle has no live book opened from chain",
                    leg.intent.wallet.0
                ),
            );
        }
        let leg_addresses: Vec<Pubkey> = work
            .legs
            .iter()
            .map(|l| {
                self.addresses
                    .get(&l.intent.wallet)
                    .copied()
                    .unwrap_or_default()
            })
            .collect();
        let start = Instant::now();
        let mut built_legs = Vec::with_capacity(work.legs.len());
        for (leg, address) in work.legs.iter().zip(&leg_addresses) {
            let built = match builder::build(
                &[&leg.intent],
                *address,
                &self.state,
                blockhash,
                self.format.as_ref(),
                self.fees.as_ref(),
                self.config.fee,
            ) {
                Ok(b) => b,
                Err(e) => return self.abandon(&work, &format!("build: {e}")),
            };
            built_legs.push(built);
        }
        self.metrics.record(Stage::Build, elapsed(start));
        let request = Self::bundle_request(&work, &built_legs, &leg_addresses);
        let assembled = match assemble_bundle(
            &mut self.bundler,
            self.format.as_ref(),
            request,
            tip,
            tip_cap,
            &self.config.tip_accounts,
        ) {
            Ok(a) => a,
            Err(e) => return self.abandon(&work, &format!("bundle: {e}")),
        };
        let head = work.legs[0].intent.intent_id;
        let planned = records::planned(
            RouteId::JitoBundle,
            last_valid,
            &assembled.policy_ids,
            json!({"mode": "live", "bundle": assembled.bundle_id.to_hex(), "legs": Self::intent_summary(&work)}),
        );
        if !self.journal_append(head, work.attempt, RecordKind::Planned, &planned) {
            return self.abandon(&work, "journal");
        }
        let group: Vec<IntentId> = work.legs.iter().map(|l| l.intent.intent_id).collect();
        let max_fee = work
            .legs
            .iter()
            .map(|l| l.intent.fee_cap)
            .max()
            .unwrap_or(Lamports::ZERO)
            .min(self.risk.limits().max_fee_per_tx);
        let mut members = Vec::with_capacity(assembled.legs.len());
        let start = Instant::now();
        for (i, (leg, built)) in assembled.legs.iter().zip(&built_legs).enumerate() {
            let tipped = assembled.tip.filter(|(index, _, _)| *index == i);
            let approved = built.approved.clone();
            let plan = ApprovedPlan {
                intent_id: leg.intent_id,
                attempt: work.attempt,
                allowed_signers: vec![leg_addresses[i]],
                program_allowlist: built.programs.clone(),
                approved,
                max_fee,
                max_tip: tipped.map_or(Lamports::ZERO, |(_, _, amount)| amount),
                tip_accounts: tipped
                    .map(|(_, account, _)| vec![account])
                    .unwrap_or_default(),
                max_system_outflow: Lamports::new(
                    built
                        .max_system_outflow
                        .get()
                        .saturating_add(tipped.map_or(0, |(_, _, a)| a.get())),
                ),
            };
            let signed = {
                let journal = JournalView {
                    journal: &self.journal,
                    group: Some((head, group.clone())),
                };
                let signer = self.signer.as_mut().expect("checked by the live path");
                signer.sign(
                    &SignRequest {
                        plan: &plan,
                        draft: &leg.draft,
                        format: self.format.as_ref(),
                        slot,
                        block_height: height,
                        last_valid_block_height: last_valid,
                    },
                    &journal,
                )
            };
            match signed {
                Ok(s) => members.push(SignedMember {
                    signature: s.signature(),
                    bytes: s.bytes,
                }),
                Err(rejection) => {
                    let rec =
                        TerminalRecord::Rejected(format!("signer, bundle leg {i}: {rejection}"));
                    self.journal_append(
                        head,
                        work.attempt,
                        RecordKind::Terminal,
                        &records::terminal(&rec),
                    );
                    return self.abandon(
                        &work,
                        &format!("signer refused bundle leg {i}: {rejection}"),
                    );
                }
            }
        }
        self.metrics.record(Stage::Sign, elapsed(start));
        if !self.journal_append(
            head,
            work.attempt,
            RecordKind::Signed,
            &records::signed(&members),
        ) {
            return self.abandon(&work, "journal");
        }
        let mut attempt = TrackedAttempt {
            intent_id: head,
            attempt: work.attempt,
            members,
            last_valid_block_height: last_valid,
            route: RouteId::JitoBundle,
            bundle_id: None,
            sends: 0,
            send_errors: 0,
        };
        let start = Instant::now();
        let sent = attempt.submit(cluster.router());
        self.metrics.record(Stage::Submit, elapsed(start));
        let error = sent.as_ref().err().map(ToString::to_string);
        if error.is_some() {
            self.transport_errors.push_back(slot);
            self.metrics.incr(Counter::TransportErrors);
        }
        self.journal_append(
            head,
            work.attempt,
            RecordKind::Submitted,
            &records::submitted(attempt.bundle_id.as_deref(), error.as_deref()),
        );
        // Every wallet of the group stays busy until the attempt is terminal.
        self.wallets.started(wallet, (head, work.attempt));
        for co in Self::co_wallets(&work) {
            self.wallets.started(co, (head, work.attempt));
        }
        self.note(
            "info",
            format!(
                "bundle {} ({} legs, tip {tip}) submitted",
                assembled.bundle_id.to_hex(),
                work.legs.len()
            ),
        );
        self.tracked.insert(
            (head, work.attempt),
            Tracked {
                settle_legs: SettleLeg::of(&work),
                attempt,
                work,
                wallet,
                submitted_slot: slot,
                started: Instant::now(),
                tip,
                awaiting_tx_rounds: 0,
                outcome: None,
                landed_seen: false,
            },
        );
    }

    fn track(&mut self, slot: Slot, cluster: &dyn Cluster) {
        let keys: Vec<(IntentId, u32)> = self.tracked.keys().copied().collect();
        for key in keys {
            let Some(t) = self.tracked.get_mut(&key) else {
                continue;
            };
            // The first send happened this slot; statuses cannot exist yet
            // and a resend now would only duplicate the request.
            if t.outcome.is_none() && t.submitted_slot == slot {
                continue;
            }
            if t.outcome.is_none() {
                match t
                    .attempt
                    .step(cluster.chain(), cluster.router(), self.submission.as_ref())
                {
                    Step::Terminal(outcome) => {
                        if !t.landed_seen && !matches!(outcome, Outcome::Expired) {
                            t.landed_seen = true;
                            self.metrics.record(Stage::Land, elapsed(t.started));
                        }
                        self.metrics.record(Stage::Confirm, elapsed(t.started));
                        let payload = records::terminal(&TerminalRecord::Outcome(outcome.clone()));
                        t.outcome = Some(outcome);
                        let (id, attempt) = key;
                        self.journal_append(id, attempt, RecordKind::Terminal, &payload);
                    }
                    Step::Continue { reason, .. } => {
                        match reason {
                            tool_execution::lifecycle::Stalled::ChainUnavailable(_) => {
                                self.transport_errors.push_back(slot);
                                self.metrics.incr(Counter::TransportErrors);
                            }
                            tool_execution::lifecycle::Stalled::AwaitingCommitment
                                if !t.landed_seen =>
                            {
                                t.landed_seen = true;
                                self.metrics.record(Stage::Land, elapsed(t.started));
                            }
                            _ => {}
                        }
                        continue;
                    }
                }
            }
            self.settle(key, slot, cluster);
        }
    }

    fn settle(&mut self, key: (IntentId, u32), slot: Slot, cluster: &dyn Cluster) {
        let Some(t) = self.tracked.get_mut(&key) else {
            return;
        };
        let outcome = t.outcome.clone().expect("settled only once terminal");
        let (landed_slot, success) = match &outcome {
            Outcome::LandedOk { slot } => (Some(*slot), true),
            Outcome::LandedFailed { slot, .. } => (Some(*slot), false),
            Outcome::Expired => (None, false),
        };
        let mut spend = 0u64;
        let mut realized = 0i128;
        let mut delta = 0i8;
        let mut tip_paid = 0u64;
        if landed_slot.is_some() {
            let signatures: Vec<Signature> =
                t.attempt.members.iter().map(|m| m.signature).collect();
            let mut txs = Vec::with_capacity(signatures.len());
            for signature in &signatures {
                match cluster.transaction(signature) {
                    Ok(Some(tx)) => txs.push(tx),
                    Ok(None) | Err(_) => {
                        t.awaiting_tx_rounds += 1;
                        if t.awaiting_tx_rounds < 30 {
                            return;
                        }
                        let wallet = t.wallet;
                        self.note(
                            "critical",
                            format!(
                                "landed transaction {} unreadable; wallet isolated",
                                tool_chain_tx::signature_to_base58(signature)
                            ),
                        );
                        self.wallets.isolate(
                            wallet,
                            "landed transaction could not be read for settlement".into(),
                        );
                        self.risk.set_wallet_kill(wallet, KillState::Engaged);
                        return;
                    }
                }
            }
            let t = self.tracked.get(&key).expect("present");
            let attempt_wallet = t.wallet;
            let settle_legs = t.settle_legs.clone();
            let legs: Vec<(Pubkey, Side, IntentId)> = settle_legs
                .iter()
                .map(|l| (l.mint, l.side, l.intent))
                .collect();
            // A bundle carries one leg per transaction; a single transaction
            // may carry several legs.
            let per_member = txs.len() > 1 && txs.len() == legs.len();
            for (i, tx) in txs.iter().enumerate() {
                // A bundle member is its own leg's transaction, signed and
                // paid by that leg's wallet (multi-wallet bundles).
                let wallet = if per_member {
                    settle_legs[i].wallet
                } else {
                    attempt_wallet
                };
                let address = self.addresses.get(&wallet).copied().unwrap_or_default();
                let effects = match wallet_effects(tx, &address, &self.config.tip_accounts) {
                    Ok(e) => e,
                    Err(e) => {
                        self.note(
                            "critical",
                            format!("ledger could not account for landed tx: {e}"),
                        );
                        self.wallets.isolate(wallet, format!("settlement: {e}"));
                        self.risk.set_wallet_kill(wallet, KillState::Engaged);
                        continue;
                    }
                };
                spend += effects.fee + effects.tips;
                tip_paid += effects.tips;
                let covered: Vec<(Pubkey, Side, IntentId)> = if per_member {
                    legs.get(i).copied().into_iter().collect()
                } else {
                    legs.clone()
                };
                let quote_delta = Amount::new(
                    u64::try_from(effects.trade_sol_including_wsol().unsigned_abs())
                        .unwrap_or(u64::MAX),
                    9,
                );
                // Durable before the book changes; a settlement already in
                // the ledger (re-tracked after a restart) is not applied twice.
                // Several legs in one transaction realize the net SOL flow and
                // hold token residuals at zero cost (SettlementRecord::apply).
                let record = SettlementRecord {
                    wallet,
                    legs: covered.iter().map(|(m, s, _)| (*m, *s)).collect(),
                    effects: effects.clone(),
                };
                let fresh = match self.ledger.as_mut().map(|l| l.append(&record)) {
                    None | Some(Ok(true)) => true,
                    Some(Ok(false)) => false,
                    Some(Err(e)) => {
                        self.journal_ok = false;
                        self.risk.set_global_kill(KillState::Engaged);
                        self.note(
                            "critical",
                            format!("ledger append failed; global kill engaged: {e}"),
                        );
                        true
                    }
                };
                if fresh {
                    // Holdings read from chain after this transaction landed
                    // (a restart between landing and settlement) already hold
                    // its balance changes: only lots and costs are applied.
                    let reflected = self
                        .holdings_slot
                        .get(&wallet)
                        .is_some_and(|read_at| effects.slot <= *read_at);
                    let (r, d) = if reflected {
                        self.live.settle_positions_only(&record)
                    } else {
                        self.live.settle(&record)
                    };
                    realized += r;
                    delta += d;
                }
                if success {
                    for (mint, _, intent_id) in &covered {
                        let units = effects.tokens.get(mint).copied().unwrap_or(0);
                        let fill = Fill {
                            intent_id: *intent_id,
                            slot: effects.slot,
                            base_delta: Amount::new(
                                u64::try_from(units.unsigned_abs()).unwrap_or(u64::MAX),
                                0,
                            ),
                            quote_delta,
                        };
                        for s in &mut self.strategies {
                            s.strategy.on_fill(&fill);
                        }
                    }
                }
            }
        }
        let t = self.tracked.remove(&key).expect("present");
        for leg in &t.work.legs {
            self.intent_owner.remove(&leg.intent.intent_id);
        }
        self.metrics.incr(match outcome {
            Outcome::LandedOk { .. } => Counter::AttemptsLanded,
            Outcome::LandedFailed { .. } => Counter::AttemptsFailed,
            Outcome::Expired => Counter::AttemptsExpired,
        });
        self.metrics.add(Counter::SpendLamports, spend);
        self.release(
            &t.work,
            Settlement {
                spend: Lamports::new(spend),
                realized_pnl: realized,
                position_delta: delta,
                day: self.day(),
            },
        );
        let mut isolated = Vec::new();
        if self
            .wallets
            .finished(t.wallet, success, &format!("{outcome:?}"))
        {
            isolated.push(t.wallet);
        }
        let mut co: Vec<WalletId> = t
            .settle_legs
            .iter()
            .map(|l| l.wallet)
            .filter(|w| *w != t.wallet)
            .collect();
        co.sort_unstable();
        co.dedup();
        for w in co {
            if self.wallets.finished(w, success, &format!("{outcome:?}")) {
                isolated.push(w);
            }
        }
        for w in isolated {
            self.note(
                "critical",
                format!("wallet {} isolated: repeated failed attempts", w.0),
            );
        }
        if t.work.legs.is_empty() {
            self.note(
                "warn",
                format!("recovered attempt {} terminal: {outcome:?}", key.0.to_hex()),
            );
            return;
        }
        self.analytics.record(AttemptRecord {
            strategy: t.work.legs[0].intent.strategy.0.clone(),
            route: match t.attempt.route {
                RouteId::Rpc => "rpc".into(),
                RouteId::JitoBundle => "jito-bundle".into(),
            },
            policies: if t.attempt.route == RouteId::JitoBundle {
                vec![
                    "tiered-fee-v1".into(),
                    "tip-in-last-leg-v1".into(),
                    "bundler-v1".into(),
                ]
            } else {
                vec!["tiered-fee-v1".into(), "rpc-v1".into()]
            },
            outcome: match outcome {
                Outcome::LandedOk { .. } => AOutcome::LandedOk,
                Outcome::LandedFailed { .. } => AOutcome::LandedFailed,
                Outcome::Expired => AOutcome::Expired,
            },
            fee: Lamports::new(spend.saturating_sub(tip_paid)),
            tip: Lamports::new(tip_paid),
            tip_offered: Lamports::new(t.tip),
            submitted: t.submitted_slot,
            landed: landed_slot,
            sends: t.attempt.sends,
        });
        let label = match &outcome {
            Outcome::LandedOk { .. } => "landed_ok",
            Outcome::LandedFailed { .. } => "landed_failed",
            Outcome::Expired => "expired",
        };
        self.push_attempt(
            &t.work,
            "live",
            if t.attempt.route == RouteId::JitoBundle {
                "jito-bundle"
            } else {
                "rpc"
            },
            label,
            spend.saturating_sub(tip_paid),
            tip_paid,
            slot,
            Some(t.attempt.members[0].signature),
        );
        self.metrics.add(Counter::TipLamports, tip_paid);
        let retry =
            matches!(outcome, Outcome::Expired) && t.work.attempt + 1 < self.config.max_attempts;
        // An intent is rejected once no attempt of it is left: a retried
        // expiry is still the strategy's pending intent, and the retry's fill
        // must find the strategy expecting it.
        if !success && !retry {
            for leg in &t.work.legs {
                self.reject(&leg.intent.intent_id, label);
            }
        }
        if retry {
            // A new attempt is a new decision: new blockhash, fresh quote,
            // new reservation through risk.
            for leg in &t.work.legs {
                let mut intent = leg.intent.clone();
                intent.trigger_slot = slot;
                self.pending.push(Candidate {
                    intent,
                    mode: t.work.mode,
                });
            }
            self.opportunity
                .forget(t.work.legs.iter().map(|l| l.intent.intent_id));
            self.next_attempt
                .insert(t.work.legs[0].intent.intent_id, t.work.attempt + 1);
        }
    }

    fn reconcile(&mut self, slot: Slot, cluster: &dyn Cluster) {
        let wallets: Vec<WalletId> = self.addresses.keys().copied().collect();
        for wallet in wallets {
            if self.live.holdings(wallet).is_none() {
                continue;
            }
            let busy = self
                .wallets
                .get(wallet)
                .is_some_and(|a| a.inflight.is_some());
            let due = self
                .last_reconcile
                .get(&wallet)
                .is_none_or(|l| slot.0.saturating_sub(l.0) >= self.config.reconcile_every_slots);
            if busy || !due {
                continue;
            }
            self.last_reconcile.insert(wallet, slot);
            let address = self.addresses[&wallet];
            let Ok(chain) = cluster.holdings(&address) else {
                self.transport_errors.push_back(slot);
                continue;
            };
            let drift = self.live.drift(wallet, &chain);
            if let Some(max) = drift
                .iter()
                .map(|d| (d.ledger - d.chain).unsigned_abs())
                .max()
            {
                self.metrics.gauge(
                    &format!("tool_wallet_drift{{wallet=\"{}\"}}", wallet.0),
                    i128::try_from(max).unwrap_or(i128::MAX),
                );
                let seen = self.drift_seen.entry(wallet).or_default();
                *seen += 1;
                // Two consecutive reads apart by the reconcile interval: a
                // single read can predate a landed transaction.
                if *seen >= 2 {
                    self.wallets
                        .isolate(wallet, format!("ledger drift {drift:?}"));
                    self.risk.set_wallet_kill(wallet, KillState::Engaged);
                    self.metrics.incr(Counter::DriftHalts);
                    self.note(
                        "critical",
                        format!("wallet {} halted: drift {drift:?}", wallet.0),
                    );
                }
            } else {
                self.drift_seen.remove(&wallet);
                self.metrics
                    .gauge(&format!("tool_wallet_drift{{wallet=\"{}\"}}", wallet.0), 0);
                self.metrics.gauge(
                    &format!("tool_wallet_balance_lamports{{wallet=\"{}\"}}", wallet.0),
                    chain.sol,
                );
            }
        }
    }

    fn health(&mut self, slot: Slot) {
        while self
            .transport_errors
            .front()
            .is_some_and(|s| slot.0.saturating_sub(s.0) > 150)
        {
            self.transport_errors.pop_front();
        }
        let stats = self.state.stats();
        let land = self
            .analytics
            .land(&tool_exec_analytics::Query::default())
            .ok();
        let (loss, _) = self.risk.day_totals(self.day());
        let stop = self.risk.limits().daily_loss_stop.get();
        let health = Health {
            slot,
            stream_lag_slots: self.state.lag(),
            decode_failure_bps: (stats.transactions > 0).then(|| {
                u32::try_from(stats.failures * 10_000 / stats.transactions).unwrap_or(u32::MAX)
            }),
            drift: self
                .drift_seen
                .iter()
                .filter(|(_, n)| **n >= 2)
                .map(|(w, n)| (w.0, u128::from(*n)))
                .collect(),
            stuck_reservations: u32::try_from(self.risk.stuck(slot, self.config.stuck_slots).len())
                .unwrap_or(u32::MAX),
            daily_loss: loss,
            daily_loss_stop: stop,
            below_floor: self
                .addresses
                .keys()
                .filter_map(|w| {
                    let bal = u64::try_from(self.live.holdings(*w)?.sol.max(0)).ok()?;
                    let floor = self.risk.limits().sol_balance_floor.get();
                    (bal < floor).then_some((w.0, bal, floor))
                })
                .collect(),
            disk_used_bps: self.disk_used_bps,
            kill_switch: self.global_kill() == KillState::Engaged,
            land_rate: land.map(|l| {
                (
                    l.land_rate_bps,
                    u32::try_from(l.attempts).unwrap_or(u32::MAX),
                )
            }),
            transport_errors: u32::try_from(self.transport_errors.len()).unwrap_or(u32::MAX),
            journal_ok: self.journal_ok,
        };
        let changes = self.alerts.evaluate(&health, &mut self.alert_sink);
        for a in changes {
            self.note(
                if a.firing { "alert" } else { "resolved" },
                format!("{}: {}", a.key, a.summary),
            );
        }
        self.metrics.gauge(
            "tool_stream_lag_slots",
            health.stream_lag_slots.map_or(-1, i128::from),
        );
        self.metrics
            .gauge("tool_reservations_open", i128::from(self.risk.open_count()));
        self.metrics
            .gauge("tool_kill_switch_engaged", i128::from(health.kill_switch));
        self.metrics
            .gauge("tool_journal_ok", i128::from(self.journal_ok));
        self.metrics.gauge(
            "tool_alerts_firing",
            i128::try_from(self.alerts.firing().count()).unwrap_or(0),
        );
        // The same health inputs, exported for Prometheus rules
        // (deploy/prometheus/alerts.yml). Unmeasured values export as -1.
        let (_, spend) = self.risk.day_totals(self.day());
        self.metrics
            .gauge("tool_daily_loss_lamports", i128::from(health.daily_loss));
        self.metrics.gauge(
            "tool_daily_loss_stop_lamports",
            i128::from(health.daily_loss_stop),
        );
        self.metrics
            .gauge("tool_daily_spend_lamports", i128::from(spend));
        self.metrics.gauge(
            "tool_decode_failure_bps",
            health.decode_failure_bps.map_or(-1, i128::from),
        );
        self.metrics.gauge(
            "tool_disk_used_bps",
            health.disk_used_bps.map_or(-1, i128::from),
        );
        self.metrics.gauge(
            "tool_transport_errors_window",
            i128::from(health.transport_errors),
        );
        self.metrics.gauge(
            "tool_stuck_reservations",
            i128::from(health.stuck_reservations),
        );
        self.metrics.gauge(
            "tool_land_rate_bps",
            health.land_rate.map_or(-1, |(bps, _)| i128::from(bps)),
        );
        // Per wallet actor: healthy (1) or isolated/killed (0), an attempt
        // in flight, and queued work.
        for a in self.wallets.iter() {
            let label = format!("{{wallet=\"{}\"}}", a.spec.id.0);
            self.metrics.gauge(
                &format!("tool_wallet_healthy{label}"),
                i128::from(a.health == crate::wallets::WalletHealth::Healthy),
            );
            self.metrics.gauge(
                &format!("tool_wallet_inflight{label}"),
                i128::from(a.inflight.is_some()),
            );
            self.metrics.gauge(
                &format!("tool_wallet_queued{label}"),
                i128::try_from(a.queued()).unwrap_or(i128::MAX),
            );
        }
    }

    fn global_kill(&self) -> KillState {
        self.risk.global_kill()
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "an attempt view is assembled from its parts in one place"
    )]
    fn push_attempt(
        &mut self,
        work: &Work,
        mode: &str,
        route: &str,
        outcome: &str,
        fee: u64,
        tip: u64,
        slot: Slot,
        signature: Option<Signature>,
    ) {
        if self.recent_attempts.len() == 500 {
            self.recent_attempts.pop_front();
        }
        self.recent_attempts.push_back(AttemptView {
            intent: work.legs[0].intent.intent_id.to_hex(),
            attempt: work.attempt,
            strategy: work.legs[0].intent.strategy.0.clone(),
            wallet: work.legs[0].intent.wallet.0,
            legs: work.legs.len(),
            mode: mode.to_owned(),
            route: route.to_owned(),
            outcome: outcome.to_owned(),
            fee,
            tip,
            slot: slot.0,
            signature: signature.map(|s| tool_chain_tx::signature_to_base58(&s)),
        });
    }

    // --------------------------------------------------------------- restart

    /// Restore from journal records: resume signed attempts with their exact
    /// bytes, close planned-unsigned ones, and report what was found.
    ///
    /// # Errors
    /// A description of a record the pipeline did not write.
    pub fn recover(&mut self, found: &[JournalRecord]) -> Result<(usize, usize), String> {
        let recovered = records::recover(found).map_err(|e| format!("{e:?}"))?;
        let owners: BTreeMap<(IntentId, u32), WalletId> = found
            .iter()
            .filter(|r| r.kind == RecordKind::Planned)
            .filter_map(|r| {
                let doc: serde_json::Value = serde_json::from_slice(&r.payload).ok()?;
                let w = doc["summary"]["legs"][0]["wallet"].as_u64()?;
                Some(((r.intent_id, r.attempt), WalletId(u32::try_from(w).ok()?)))
            })
            .collect();
        // What settlement needs of each leg, from the plan records: the
        // reservation-bearing work died with the old process.
        let plans: BTreeMap<(IntentId, u32), Vec<SettleLeg>> = found
            .iter()
            .filter(|r| r.kind == RecordKind::Planned)
            .filter_map(|r| Some(((r.intent_id, r.attempt), SettleLeg::from_plan(&r.payload)?)))
            .collect();
        let resumed = recovered.resume.len();
        let abandoned = recovered.abandon.len();
        for (id, attempt) in recovered.abandon {
            self.journal_append(
                id,
                attempt,
                RecordKind::Terminal,
                &records::terminal(&TerminalRecord::AbandonedBeforeSigning),
            );
        }
        for attempt in recovered.resume {
            // The wallet stays busy (no new trades) until the attempt is
            // terminal, and settlement runs from chain truth.
            let key = (attempt.intent_id, attempt.attempt);
            let Some(wallet) = owners.get(&key).copied() else {
                return Err(format!(
                    "attempt {} has no wallet in its plan",
                    attempt.intent_id.to_hex()
                ));
            };
            self.note(
                "warn",
                format!(
                    "resuming attempt {} #{} after restart",
                    attempt.intent_id.to_hex(),
                    attempt.attempt
                ),
            );
            self.wallets.started(wallet, key);
            for leg in plans.get(&key).into_iter().flatten() {
                if leg.wallet != wallet {
                    self.wallets.started(leg.wallet, key);
                }
            }
            self.tracked.insert(
                key,
                Tracked {
                    settle_legs: plans.get(&key).cloned().unwrap_or_default(),
                    work: Work {
                        legs: Vec::new(),
                        mode: Mode::Live,
                        attempt: attempt.attempt,
                    },
                    attempt,
                    wallet,
                    submitted_slot: self.state.slot(),
                    started: Instant::now(),
                    tip: 0,
                    awaiting_tx_rounds: 0,
                    outcome: None,
                    landed_seen: false,
                },
            );
        }
        // Landed and journaled terminal, but not in the ledger: the process
        // died between the terminal record and settlement. Settle them now
        // (holdings read after the restart already hold their balances).
        if let Some(ledger) = &self.ledger {
            let mut unsettled = Vec::new();
            for (attempt, outcome) in recovered.landed {
                let key = (attempt.intent_id, attempt.attempt);
                let Some(wallet) = owners.get(&key).copied() else {
                    continue;
                };
                let legs = plans.get(&key).cloned().unwrap_or_default();
                let per_member = attempt.members.len() > 1 && attempt.members.len() == legs.len();
                let missing = attempt.members.iter().enumerate().any(|(i, m)| {
                    let w = if per_member { legs[i].wallet } else { wallet };
                    !ledger.contains(&(m.signature, w))
                });
                if missing {
                    unsettled.push((key, wallet, legs, attempt, outcome));
                }
            }
            for (key, wallet, settle_legs, attempt, outcome) in unsettled {
                self.note(
                    "warn",
                    format!(
                        "attempt {} #{} landed but was not settled before the restart; settling",
                        key.0.to_hex(),
                        key.1
                    ),
                );
                self.wallets.started(wallet, key);
                for leg in plans.get(&key).into_iter().flatten() {
                    if leg.wallet != wallet {
                        self.wallets.started(leg.wallet, key);
                    }
                }
                self.tracked.insert(
                    key,
                    Tracked {
                        settle_legs,
                        work: Work {
                            legs: Vec::new(),
                            mode: Mode::Live,
                            attempt: attempt.attempt,
                        },
                        attempt,
                        wallet,
                        submitted_slot: self.state.slot(),
                        started: Instant::now(),
                        tip: 0,
                        awaiting_tx_rounds: 0,
                        outcome: Some(outcome),
                        landed_seen: true,
                    },
                );
            }
        }
        Ok((resumed, abandoned))
    }

    // --------------------------------------------------------------- control

    /// Apply an operator command. Every command is audited; none can sign or
    /// submit an arbitrary transaction.
    ///
    /// # Errors
    /// [`CommandError`].
    pub fn command(&mut self, command: Command, actor: &str) -> Result<String, CommandError> {
        let result = self.apply(&command);
        let entry = AuditEntry {
            unix: now_unix(),
            actor: actor.to_owned(),
            command: command.clone(),
            result: match &result {
                Ok(s) => format!("ok: {s}"),
                Err(e) => format!("refused: {e}"),
            },
        };
        if let Some(path) = &self.config.audit_log
            && let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            && let Ok(line) = serde_json::to_string(&entry)
        {
            use std::io::Write;
            let _ = writeln!(f, "{line}");
        }
        if self.audit.len() == 1_000 {
            self.audit.pop_front();
        }
        self.audit.push_back(entry);
        result
    }

    fn apply(&mut self, command: &Command) -> Result<String, CommandError> {
        match command {
            Command::Pause {} => {
                if self.global_kill() == KillState::Engaged {
                    return Err(CommandError::Refused(
                        "kill switch engaged; pause cannot soften it".into(),
                    ));
                }
                self.risk.set_global_kill(KillState::ExitOnly);
                Ok("entries paused; exits allowed".into())
            }
            Command::Resume {} => match self.global_kill() {
                KillState::ExitOnly => {
                    self.risk.set_global_kill(KillState::Armed);
                    Ok("resumed".into())
                }
                KillState::Engaged => Err(CommandError::Refused(
                    "an engaged kill switch is cleared only by restart with local configuration"
                        .into(),
                )),
                KillState::Armed => Ok("already running".into()),
            },
            Command::Kill { scope } => {
                match scope {
                    KillScope::Global => {
                        self.risk.set_global_kill(KillState::Engaged);
                        if let Some(s) = &mut self.signer {
                            s.engage_kill_switch();
                        }
                    }
                    KillScope::Strategy { id } => self
                        .risk
                        .set_strategy_kill(StrategyId(id.clone()), KillState::Engaged),
                    KillScope::Wallet { id } => {
                        self.risk.set_wallet_kill(WalletId(*id), KillState::Engaged);
                        self.wallets.kill(WalletId(*id));
                        for q in self.wallets.drain(WalletId(*id)) {
                            self.abandon(&q.work, "wallet killed");
                        }
                    }
                }
                Ok(format!("kill engaged: {scope:?}"))
            }
            Command::SetMode { strategy, mode } => {
                let mode = &mode_of(*mode);
                let id = StrategyId(strategy.clone());
                let index = self
                    .specs
                    .iter()
                    .position(|s| s.id == id)
                    .ok_or_else(|| CommandError::Unknown(strategy.clone()))?;
                let ceiling = self.strategies[index].configured;
                if *mode > ceiling {
                    return Err(CommandError::Refused(format!(
                        "{mode:?} exceeds the configured {ceiling:?}; raising modes is local configuration"
                    )));
                }
                self.modes.insert(id, *mode);
                Ok(format!("{strategy} now {mode:?}"))
            }
            Command::ReduceLimits {
                max_notional_per_tx,
                max_total_exposure,
                max_fee_per_tx,
                max_tip_per_tx,
                daily_loss_stop,
                max_open_positions,
            } => {
                let mut l = *self.risk.limits();
                let lower =
                    |current: &mut Lamports, new: Option<u64>| -> Result<(), CommandError> {
                        if let Some(v) = new {
                            if v > current.get() {
                                return Err(CommandError::Refused(
                                    "limits can only be lowered remotely".into(),
                                ));
                            }
                            *current = Lamports::new(v);
                        }
                        Ok(())
                    };
                lower(&mut l.max_notional_per_tx, *max_notional_per_tx)?;
                lower(&mut l.max_total_exposure, *max_total_exposure)?;
                lower(&mut l.max_fee_per_tx, *max_fee_per_tx)?;
                lower(&mut l.max_tip_per_tx, *max_tip_per_tx)?;
                lower(&mut l.daily_loss_stop, *daily_loss_stop)?;
                if let Some(v) = max_open_positions {
                    if *v > l.max_open_positions {
                        return Err(CommandError::Refused(
                            "limits can only be lowered remotely".into(),
                        ));
                    }
                    l.max_open_positions = *v;
                }
                self.risk.set_limits(l);
                Ok("limits lowered".into())
            }
            Command::Flatten { wallet } => {
                if let Some(x) = wallet
                    && !self.addresses.contains_key(&WalletId(*x))
                {
                    return Err(CommandError::Unknown(format!("wallet {x}")));
                }
                self.metrics.incr(Counter::Flattens);
                Ok(self.flatten(*wallet))
            }
        }
    }

    /// Exit every open position (of one wallet, or all), live and paper,
    /// through the normal pipeline: opportunity, risk, journal and signer
    /// treat these sells like any other. Queued entries of the wallets are
    /// dropped, so nothing already approved is bought behind the flatten; a
    /// position whose exit is already queued or in flight is left to it.
    fn flatten(&mut self, wallet: Option<u32>) -> String {
        let slot = self.state.slot();
        let targeted = |w: WalletId| wallet.is_none_or(|x| x == w.0);
        let mut exiting: std::collections::BTreeSet<(WalletId, Pubkey)> =
            std::collections::BTreeSet::new();
        let mut dropped = 0usize;
        let ids: Vec<WalletId> = self
            .addresses
            .keys()
            .copied()
            .filter(|w| targeted(*w))
            .collect();
        for w in ids {
            let mut keep = Vec::new();
            for q in self.wallets.drain(w) {
                if q.work.legs.iter().any(|l| l.intent.side == Side::Buy) {
                    self.abandon(&q.work, "flattened by the operator");
                    dropped += 1;
                } else {
                    exiting.extend(
                        q.work
                            .legs
                            .iter()
                            .map(|l| (l.intent.wallet, l.intent.base_mint)),
                    );
                    keep.push(q);
                }
            }
            for q in keep.into_iter().rev() {
                self.wallets.requeue_front(w, q);
            }
        }
        for t in self.tracked.values() {
            exiting.extend(
                t.work
                    .legs
                    .iter()
                    .filter(|l| l.intent.side == Side::Sell)
                    .map(|l| (l.intent.wallet, l.intent.base_mint)),
            );
        }
        exiting.extend(
            self.pending
                .iter()
                .filter(|c| c.intent.side == Side::Sell)
                .map(|c| (c.intent.wallet, c.intent.base_mint)),
        );

        let id = StrategyId(FLATTEN_STRATEGY.into());
        let caps = tool_strategy::common::ExecutionCaps {
            fee_cap: self.risk.limits().max_fee_per_tx,
            tip_cap: Lamports::ZERO,
            slippage_bps: FLATTEN_SLIPPAGE_BPS,
        };
        let mut out = Vec::new();
        let mut notes = Vec::new();
        for (mode, book) in [(Mode::Live, &self.live), (Mode::Paper, &self.paper)] {
            let positions = Positions {
                book,
                state: &self.state,
                wallets: &self.addresses,
            };
            let view = self.state.view(&positions);
            for &(w, mint) in book.positions.open() {
                if !targeted(w) || exiting.contains(&(w, mint)) {
                    continue;
                }
                let Some(units) = book
                    .positions
                    .position(w, &mint)
                    .and_then(|(units, _, _)| u64::try_from(units).ok())
                    .filter(|u| *u > 0)
                else {
                    continue;
                };
                let b58 = tool_chain_tx::pubkey_to_base58(&mint);
                let Some(pool) = view.pools_for_mint(&mint).into_iter().find(|p| p.tradable) else {
                    notes.push(format!("flatten: no tradable pool for {b58}"));
                    continue;
                };
                let Some(quote) = view.quote(&pool.pool, Side::Sell, units, FLATTEN_SLIPPAGE_BPS)
                else {
                    notes.push(format!("flatten: no quote for {b58}"));
                    continue;
                };
                // Wallet and book are part of the trigger: every position is
                // its own intent.
                let mut key = mint.as_bytes().to_vec();
                key.extend_from_slice(&w.0.to_le_bytes());
                key.extend_from_slice(&slot.0.to_le_bytes());
                key.push(u8::from(mode == Mode::Live));
                let intent = tool_strategy::common::swap_intent(
                    &id,
                    w,
                    mint,
                    &quote,
                    (pool.base_decimals, pool.quote_decimals),
                    caps,
                    tool_strategy::common::Trigger { key: &key, slot },
                );
                out.push(Candidate { intent, mode });
            }
        }
        let emitted = out.len();
        self.pending.extend(out);
        for n in notes {
            self.note("warn", n);
        }
        format!("{emitted} exit intents queued through risk; {dropped} queued entries dropped")
    }

    // ---------------------------------------------------------------- status

    /// A snapshot for the API. Contains no key material.
    #[must_use]
    pub fn status(&self) -> EngineStatus {
        let marks = BTreeMap::new();
        EngineStatus {
            engine_id: self.config.engine_id.clone(),
            slot: self.state.slot().0,
            stream_lag_slots: self.state.lag(),
            cluster: self.gate.cluster().name(),
            live_gate: self.gate.check(now_unix()).err().map(|e| e.to_string()),
            kill: format!("{:?}", self.global_kill()),
            decode: {
                let d = self.state.stats();
                DecodeView {
                    transactions: d.transactions,
                    failures: d.failures,
                    events: d.events,
                }
            },
            pools: self.state.pools().len(),
            strategies: self
                .specs
                .iter()
                .zip(&self.strategies)
                .map(|(s, slot)| StrategyView {
                    id: s.id.0.clone(),
                    kind: format!("{:?}", s.kind),
                    configured: format!("{:?}", slot.configured),
                    effective: format!("{:?}", self.mode(&s.id)),
                    wallets: s.wallets.iter().map(|w| w.0).collect(),
                    diagnostics: slot.strategy.diagnostics(),
                })
                .collect(),
            wallets: self
                .wallets
                .iter()
                .map(|a| WalletView {
                    id: a.spec.id.0,
                    label: a.spec.label.clone(),
                    address: tool_chain_tx::pubkey_to_base58(&a.spec.pubkey),
                    health: format!("{:?}", a.health),
                    inflight: a.inflight.map(|(i, n)| format!("{}#{n}", i.to_hex())),
                    queued: a.queued(),
                    live_sol: self.live.holdings(a.spec.id).map(|h| h.sol),
                    paper_sol: self.paper.holdings(a.spec.id).map(|h| h.sol),
                    exposure: self.risk.wallet_exposure(a.spec.id).get(),
                })
                .collect(),
            attempts: self
                .recent_attempts
                .iter()
                .rev()
                .take(100)
                .cloned()
                .collect(),
            live_pnl: pnl_view(&self.live.report(&marks)),
            paper_pnl: pnl_view(&self.paper.report(&marks)),
            limits: {
                let l = self.risk.limits();
                vec![
                    (
                        "max_notional_per_tx".into(),
                        l.max_notional_per_tx.get().to_string(),
                    ),
                    (
                        "max_exposure_per_wallet".into(),
                        l.max_exposure_per_wallet.get().to_string(),
                    ),
                    (
                        "max_exposure_per_mint".into(),
                        l.max_exposure_per_mint.get().to_string(),
                    ),
                    (
                        "max_exposure_per_strategy".into(),
                        l.max_exposure_per_strategy.get().to_string(),
                    ),
                    (
                        "max_total_exposure".into(),
                        l.max_total_exposure.get().to_string(),
                    ),
                    ("max_fee_per_tx".into(), l.max_fee_per_tx.get().to_string()),
                    ("max_tip_per_tx".into(), l.max_tip_per_tx.get().to_string()),
                    (
                        "max_open_reservations".into(),
                        l.max_open_reservations.to_string(),
                    ),
                    (
                        "max_open_positions".into(),
                        l.max_open_positions.to_string(),
                    ),
                    (
                        "daily_loss_stop".into(),
                        l.daily_loss_stop.get().to_string(),
                    ),
                    (
                        "daily_fee_tip_cap".into(),
                        l.daily_fee_tip_cap.get().to_string(),
                    ),
                    (
                        "max_trades_per_window".into(),
                        l.max_trades_per_window.to_string(),
                    ),
                    ("rate_window_slots".into(), l.rate_window_slots.to_string()),
                    (
                        "sol_balance_floor".into(),
                        l.sol_balance_floor.get().to_string(),
                    ),
                    ("max_cost_bps".into(), l.max_cost_bps.to_string()),
                ]
            },
            open_reservations: self.risk.open_count(),
            total_exposure: self.risk.total_exposure().get(),
            alerts_firing: self
                .alerts
                .firing()
                .map(|a| format!("{:?} {}: {}", a.severity, a.key, a.summary))
                .collect(),
            alerts_history: self
                .alerts
                .history()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .take(100)
                .map(|a| {
                    format!(
                        "slot {} {} {}: {}",
                        a.slot.0,
                        if a.firing { "FIRING" } else { "resolved" },
                        a.key,
                        a.summary
                    )
                })
                .collect(),
            log: self.log.iter().rev().take(200).cloned().collect(),
            audit: self.audit.iter().rev().take(100).cloned().collect(),
            analytics: self
                .analytics
                .routes()
                .into_iter()
                .filter_map(|route| {
                    let q = tool_exec_analytics::Query {
                        route: Some(route.clone()),
                        ..tool_exec_analytics::Query::default()
                    };
                    let l = self.analytics.land(&q).ok()?;
                    let c = self.analytics.costs(&q).ok()?;
                    Some(tool_protocol::status::RouteAnalytics {
                        route,
                        attempts: l.attempts,
                        landed: l.landed,
                        succeeded: l.succeeded,
                        expired: l.expired,
                        land_rate_bps: l.land_rate_bps,
                        slots_to_land: l.slots_to_land,
                        sends_per_attempt_x100: l.sends_per_attempt_x100,
                        fees_succeeded: c.fees_succeeded.to_string(),
                        tips_succeeded: c.tips_succeeded.to_string(),
                        wasted_on_failures: c.wasted_on_failures.to_string(),
                    })
                })
                .collect(),
            metrics: self.metrics.render_prometheus(),
            feed: self.feed.iter().take(200).cloned().collect(),
            launches: self.launches.iter().take(100).cloned().collect(),
            top_pools: {
                let mut scanner = self.scanner.clone();
                let result = scanner.scan(
                    &tool_scanner::ScanCriteria {
                        min_liquidity: None,
                        max_age_slots: None,
                        min_volume: None,
                        quote_mints: vec![],
                        tradable_only: false,
                        limit: 50,
                    },
                    self.state.slot(),
                    &|p| self.state.resolve(p).ok().map(|(_, f)| f),
                );
                result
                    .hits
                    .iter()
                    .map(|h| self.pool_row(&h.facts, h.swaps, h.volume))
                    .collect()
            },
            unresolved_pools: {
                let mut scanner = self.scanner.clone();
                scanner
                    .scan(
                        &tool_scanner::ScanCriteria {
                            min_liquidity: None,
                            max_age_slots: None,
                            min_volume: None,
                            quote_mints: vec![],
                            tradable_only: false,
                            limit: 0,
                        },
                        self.state.slot(),
                        &|p| self.state.resolve(p).ok().map(|(_, f)| f),
                    )
                    .unresolved
                    .len()
            },
            config: self.config_summary.clone(),
        }
    }

    /// Token intelligence for a mint.
    #[must_use]
    pub fn token(&self, mint: &Pubkey) -> tool_types::TokenFacts {
        self.state.intel.facts(mint)
    }

    /// Wallet intelligence for an external wallet.
    #[must_use]
    pub fn wallet_intel(&self, wallet: &Pubkey) -> Option<tool_wallet_graph::WalletReport> {
        self.state.graph.report(wallet)
    }
}
