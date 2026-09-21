//! The whole engine against a local chain: LiteSVM runs the dumped pump
//! program on recorded mainnet state and stands in for the cluster.
//!
//! ```text
//! launch event → sniper → opportunity/risk → wallet actor → builder
//!   → journal → signer (plan revalidation, real ed25519) → router
//!   → LiteSVM executes (signature and blockhash checks on)
//!   → confirmation → settlement from the executed transaction's balances
//!   → durable ledger → reconciliation against the VM's accounts
//!   → exit by rule → realized PnL → restart replays the ledger, re-signs nothing
//! ```
//!
//! The chain truth the engine settles from is built from the VM's accounts
//! before and after each transaction (lamports, token accounts, the fee the
//! runtime charged, inner instructions), the way an RPC node builds
//! transaction metadata. Every ledger number is then compared with the VM's
//! own accounts, measured independently.

mod harness;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harness::{Snapshot, Vm, to_address, to_pubkey, to_versioned};
use litesvm::LiteSVM;
use solana_clock::Clock;
use tool_adapters::keys::{TOKEN_2022_PROGRAM, TOKEN_PROGRAM, WSOL_MINT};
use tool_chain_state::AccountRecord;
use tool_chain_tx::wire::{self, CompiledInstruction};
use tool_chain_tx::{
    ChainTransaction, InnerInstruction, InnerInstructions, TokenBalance, TransactionFailure,
    TransactionMeta,
};
use tool_engine::gate::{Cluster as ClusterId, LiveGate};
use tool_engine::wallets::WalletSpec;
use tool_engine::{Cluster, Engine, EngineConfig, EngineParts, StrategySlot};
use tool_execution::lifecycle::{ChainView, Router, SignedMember};
use tool_execution::{DefaultV1Submission, RouteId};
use tool_fees::{Congestion, TieredFeePolicy, Urgency};
use tool_journal::{FileJournal, FileSyncer, RecordKind, Syncer};
use tool_ledger::{Holdings, LedgerStore};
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

const TIP_ACCOUNTS: std::ops::Range<u8> = 100..108;
const START_SOL: u64 = 5_000_000_000;

/// A LiteSVM-backed cluster.
struct Chain {
    vm: RefCell<Vm>,
    height: Cell<u64>,
    landed: RefCell<BTreeMap<Signature, ChainTransaction>>,
    touched: RefCell<BTreeSet<Pubkey>>,
    executions: Cell<u32>,
    submissions: Cell<u32>,
    routes: RefCell<Vec<RouteId>>,
    /// When set, the next submission is accepted and never executed, nor
    /// is any later send of the same signatures: a dropped transaction.
    drop_next: Cell<bool>,
    dropped: RefCell<BTreeSet<Signature>>,
    /// While set, submission, status and transaction reads fail as an
    /// unreachable RPC endpoint does (blockhash reads still work: a partial
    /// outage, the kind that strands a signed transaction).
    down: Cell<bool>,
}

impl Chain {
    fn outage(&self, method: &str) -> Result<(), RpcError> {
        if self.down.get() {
            return Err(RpcError::Transport {
                method: method.into(),
                reason: "injected outage".into(),
            });
        }
        Ok(())
    }
}

impl Chain {
    fn new(snapshot: &Snapshot, wallet: Pubkey) -> Self {
        let mut vm = Vm::new(snapshot);
        // The harness VM runs unsigned messages; this one checks the
        // engine's real signatures and blockhash like a cluster would.
        let svm = std::mem::replace(&mut vm.svm, LiteSVM::new());
        vm.svm = svm.with_sigverify(true).with_blockhash_check(true);
        vm.svm.airdrop(&to_address(&wallet), START_SOL).unwrap();
        // Published tip accounts exist and hold lamports on a real cluster.
        for b in TIP_ACCOUNTS {
            vm.svm
                .airdrop(&to_address(&Pubkey::new([b; 32])), 1_000_000_000)
                .unwrap();
        }
        Self {
            vm: RefCell::new(vm),
            height: Cell::new(1_000),
            landed: RefCell::new(BTreeMap::new()),
            touched: RefCell::new(BTreeSet::from([wallet])),
            executions: Cell::new(0),
            submissions: Cell::new(0),
            routes: RefCell::new(Vec::new()),
            drop_next: Cell::new(false),
            dropped: RefCell::new(BTreeSet::new()),
            down: Cell::new(false),
        }
    }

    /// Another wallet, funded like the first.
    fn fund(&self, wallet: Pubkey) {
        self.vm
            .borrow_mut()
            .svm
            .airdrop(&to_address(&wallet), START_SOL)
            .unwrap();
        self.touched.borrow_mut().insert(wallet);
    }

    fn slot(vm: &Vm) -> Slot {
        Slot(vm.svm.get_sysvar::<Clock>().slot)
    }

    /// Token balances of `keys`, as transaction metadata reports them.
    fn token_balances(vm: &Vm, keys: &[Pubkey]) -> Vec<TokenBalance> {
        keys.iter()
            .enumerate()
            .filter_map(|(i, key)| {
                let a = vm.svm.get_account(&to_address(key))?;
                let program = to_pubkey(&a.owner);
                if (program != TOKEN_PROGRAM && program != TOKEN_2022_PROGRAM) || a.data.len() < 165
                {
                    return None;
                }
                let mint = Pubkey::new(a.data[0..32].try_into().ok()?);
                let owner = Pubkey::new(a.data[32..64].try_into().ok()?);
                let amount = u64::from_le_bytes(a.data[64..72].try_into().ok()?);
                let decimals = vm
                    .svm
                    .get_account(&to_address(&mint))
                    .and_then(|m| m.data.get(44).copied())
                    .unwrap_or(0);
                Some(TokenBalance {
                    account_index: u8::try_from(i).ok()?,
                    mint,
                    owner: Some(owner),
                    program_id: Some(program),
                    amount,
                    decimals,
                })
            })
            .collect()
    }

    fn execute(&self, bytes: &[u8]) -> Result<(), String> {
        let decoded = wire::decode(bytes).map_err(|e| format!("{e:?}"))?;
        assert!(decoded.lookups.is_empty(), "the builder uses static keys");
        let signature = decoded.signatures[0];
        if self.landed.borrow().contains_key(&signature) {
            return Ok(()); // a rebroadcast of identical bytes
        }
        let keys = decoded.static_keys.clone();
        let mut vm = self.vm.borrow_mut();
        // Each transaction lands in a new slot, after any read made before
        // it: the ordering a holdings read's context slot relies on.
        let next = Self::slot(&vm).0 + 1;
        vm.svm.warp_to_slot(next);
        let pre_balances = keys.iter().map(|k| vm.lamports(k)).collect();
        let pre_token_balances = Self::token_balances(&vm, &keys);
        let (meta, failure) = match vm.svm.send_transaction(to_versioned(bytes)) {
            Ok(meta) => (meta, None),
            Err(failed) => (
                failed.meta,
                Some(TransactionFailure::Transaction(format!("{:?}", failed.err))),
            ),
        };
        if failure.is_some() {
            // LiteSVM does not commit a failed transaction; nothing landed.
            return Err(format!("{failure:?}\n{}", meta.logs.join("\n")));
        }
        self.executions.set(self.executions.get() + 1);
        let inner = meta
            .inner_instructions
            .iter()
            .enumerate()
            .filter(|(_, list)| !list.is_empty())
            .map(|(i, list)| InnerInstructions {
                index: u8::try_from(i).unwrap(),
                instructions: list
                    .iter()
                    .map(|ii| InnerInstruction {
                        instruction: CompiledInstruction {
                            program_id_index: ii.instruction.program_id_index,
                            accounts: ii.instruction.accounts.clone(),
                            data: ii.instruction.data.clone(),
                        },
                        stack_height: Some(u32::from(ii.stack_height)),
                    })
                    .collect(),
            })
            .collect();
        let tx = ChainTransaction {
            signature,
            slot: Self::slot(&vm),
            block_time: None,
            meta: TransactionMeta {
                failure,
                fee: meta.fee,
                pre_balances,
                post_balances: keys.iter().map(|k| vm.lamports(k)).collect(),
                pre_token_balances,
                post_token_balances: Self::token_balances(&vm, &keys),
                inner_instructions: Some(inner),
                log_messages: Some(meta.logs),
                loaded_writable: vec![],
                loaded_readonly: vec![],
                compute_units_consumed: Some(meta.compute_units_consumed),
            },
            account_keys: keys.clone(),
            wire: decoded,
        };
        self.touched.borrow_mut().extend(keys);
        self.landed.borrow_mut().insert(signature, tx);
        Ok(())
    }

    /// One block passes.
    fn advance(&self) {
        self.height.set(self.height.get() + 1);
        self.vm.borrow_mut().svm.expire_blockhash();
    }

    fn token_balance_of(&self, wallet: &Pubkey, mint: &Pubkey) -> i128 {
        self.holdings(wallet)
            .unwrap()
            .tokens
            .get(mint)
            .copied()
            .unwrap_or(0)
    }
}

impl ChainView for Chain {
    fn block_height(&self, _: Commitment) -> Result<u64, RpcError> {
        self.outage("getBlockHeight")?;
        Ok(self.height.get())
    }
    fn statuses(&self, s: &[Signature]) -> Result<Vec<Option<SignatureStatus>>, RpcError> {
        self.outage("getSignatureStatuses")?;
        let landed = self.landed.borrow();
        Ok(s.iter()
            .map(|sig| {
                landed.get(sig).map(|tx| SignatureStatus {
                    slot: tx.slot,
                    commitment: Some(Commitment::Finalized),
                    failure: tx.meta.failure.clone(),
                })
            })
            .collect())
    }
}

impl Router for Chain {
    fn submit(&self, route: RouteId, members: &[SignedMember]) -> Result<Option<String>, RpcError> {
        self.outage("litesvm submit")?;
        self.submissions.set(self.submissions.get() + 1);
        self.routes.borrow_mut().push(route);
        if self.drop_next.replace(false) {
            self.dropped
                .borrow_mut()
                .extend(members.iter().map(|m| m.signature));
        }
        for m in members {
            if self.dropped.borrow().contains(&m.signature) {
                continue;
            }
            self.execute(&m.bytes)
                .map_err(|reason| RpcError::Transport {
                    method: "litesvm".into(),
                    reason,
                })?;
        }
        Ok(None)
    }
}

impl Cluster for Chain {
    fn latest_blockhash(&self) -> Result<([u8; 32], u64), RpcError> {
        let hash = self.vm.borrow().svm.latest_blockhash().to_bytes();
        Ok((hash, self.height.get() + 150))
    }
    fn block_height(&self) -> Result<u64, RpcError> {
        Ok(self.height.get())
    }
    fn simulate(&self, bytes: &[u8]) -> Result<Simulation, RpcError> {
        let vm = self.vm.borrow();
        let slot = Self::slot(&vm);
        Ok(match vm.svm.simulate_transaction(to_versioned(bytes)) {
            Ok(info) => Simulation {
                slot,
                failure: None,
                logs: info.meta.logs,
                units_consumed: Some(info.meta.compute_units_consumed),
            },
            Err(f) => Simulation {
                slot,
                failure: Some(TransactionFailure::Transaction(format!("{:?}", f.err))),
                logs: f.meta.logs,
                units_consumed: Some(f.meta.compute_units_consumed),
            },
        })
    }
    fn transaction(&self, s: &Signature) -> Result<Option<ChainTransaction>, RpcError> {
        self.outage("getTransaction")?;
        Ok(self.landed.borrow().get(s).cloned())
    }
    fn holdings_at(&self, wallet: &Pubkey) -> Result<(Holdings, Option<Slot>), RpcError> {
        let slot = Self::slot(&self.vm.borrow());
        Ok((self.holdings(wallet)?, Some(slot)))
    }
    fn holdings(&self, wallet: &Pubkey) -> Result<Holdings, RpcError> {
        let vm = self.vm.borrow();
        let keys: Vec<Pubkey> = self.touched.borrow().iter().copied().collect();
        let mut tokens = BTreeMap::new();
        for b in Self::token_balances(&vm, &keys) {
            if b.owner == Some(*wallet) && b.amount > 0 {
                *tokens.entry(b.mint).or_insert(0i128) += i128::from(b.amount);
            }
        }
        Ok(Holdings {
            sol: i128::from(vm.lamports(wallet)),
            tokens,
        })
    }
    fn chain(&self) -> &dyn ChainView {
        self
    }
    fn router(&self) -> &dyn Router {
        self
    }
}

fn temp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("tool-e2e-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn recorded_mint() -> Pubkey {
    let path = harness::fixtures_root().join("mainnet/pump/snapshot-sol-accounts.txt");
    let list = std::fs::read_to_string(path).unwrap();
    tool_chain_tx::pubkey_from_base58(list.lines().nth(1).unwrap().trim()).unwrap()
}

fn market(snapshot: &Snapshot, mint: Pubkey) -> MarketState {
    let slot = Slot(snapshot.context_slot);
    let mut s = MarketState::new(
        GraphConfig {
            funding_link_lamports: 1_000_000_000,
            co_trade_link: 3,
            snipe_window_slots: 5,
            scalp_hold_slots: 150,
            hold_slots: 216_000,
            min_closed_to_classify: 2,
        },
        vec![WSOL_MINT],
    );
    for a in snapshot.accounts.values() {
        s.apply_account(AccountRecord {
            pubkey: a.pubkey,
            owner: a.owner,
            lamports: a.lamports,
            data: a.data.clone().into(),
            slot,
            write_version: 1,
            executable: false,
        });
    }
    s.register_pool(
        tool_market::pump_curve_address(&mint),
        PoolEntry {
            protocol: ProtocolId::PumpFun,
            base_mint: mint,
            quote_mint: WSOL_MINT,
            first_seen: slot,
        },
    );
    s.observe_cluster_slot(slot);
    s
}

fn sniper_config(tip: u64, exit_slots: u64, bundle: bool) -> SniperConfig {
    SniperConfig {
        id: StrategyId("sniper".into()),
        mode: Mode::Live,
        wallets: if bundle {
            vec![WalletId(1), WalletId(2)]
        } else {
            vec![WalletId(1)]
        },
        protocols: vec![ProtocolId::PumpFun],
        quote_mints: vec![WSOL_MINT],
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
        multi_wallet_bundle: bundle,
        slippage_bps: 500,
        fee_cap: Lamports::new(100_000),
        tip_cap: Lamports::new(tip),
        cooldown_slots: 0,
        max_event_age_slots: 10,
        max_stream_lag_slots: 5,
        max_pending_slots: 5,
        exit: ExitPolicy::new(vec![ExitRule::TimeStop { slots: exit_slots }]),
    }
}

fn launch(slot: u64, mint: Pubkey) -> MarketEvent {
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
            quote_mint: WSOL_MINT,
            creator: None,
        },
    }
}

/// Everything the engine can be assembled with for these tests.
struct Setup<'a> {
    dir: &'a Path,
    snapshot: &'a Snapshot,
    mint: Pubkey,
    wallet: Pubkey,
    tip: u64,
    kill_file: Option<PathBuf>,
    exit_slots: u64,
    metrics: Arc<Metrics>,
    /// A second wallet, and the sniper buying with both in one bundle.
    bundle: bool,
    max_attempts: u32,
    /// Strategies in place of the default sniper.
    strategies: Option<Vec<SniperConfig>>,
}

/// A signing seed that looks like a real one, so a leak scan can find it.
fn seed() -> [u8; 32] {
    *blake3::hash(b"tool e2e wallet seed").as_bytes()
}

/// The second wallet of the multi-wallet tests.
fn seed2() -> [u8; 32] {
    *blake3::hash(b"tool e2e second wallet seed").as_bytes()
}

fn engine(s: Setup<'_>) -> Engine<FileSyncer> {
    engine_with(s, FileSyncer)
}

fn engine_with<S: Syncer>(s: Setup<'_>, syncer: S) -> Engine<S> {
    let Setup {
        dir,
        snapshot,
        mint,
        wallet,
        tip,
        kill_file,
        exit_slots,
        metrics,
        bundle,
        max_attempts,
        strategies,
    } = s;
    let strategies = strategies
        .unwrap_or_else(|| vec![sniper_config(tip, exit_slots, bundle)])
        .into_iter()
        .map(|c| StrategySlot {
            strategy: Box::new(Sniper::new(c)),
            configured: Mode::Live,
        })
        .collect();
    let mut wallets = vec![WalletSpec {
        id: WalletId(1),
        pubkey: wallet,
        label: "w1".into(),
        max_mode: Mode::Live,
        max_queue: 4,
    }];
    let mut keys = vec![SigningKey::from_seed(&seed())];
    if bundle {
        wallets.push(WalletSpec {
            id: WalletId(2),
            pubkey: SigningKey::from_seed(&seed2()).pubkey(),
            label: "w2".into(),
            max_mode: Mode::Live,
            max_queue: 4,
        });
        keys.push(SigningKey::from_seed(&seed2()));
    }
    Engine::new(EngineParts {
        config: EngineConfig {
            engine_id: "e2e".into(),
            max_attempts,
            queue_ttl_slots: 50,
            stuck_slots: 1_000,
            fee: tool_engine::builder::FeeInputs {
                urgency: Urgency::Normal,
                congestion: Congestion {
                    typical_priority_fee: Lamports::new(5_000),
                },
                execution_units: 200_000,
            },
            tip_accounts: TIP_ACCOUNTS.map(|b| Pubkey::new([b; 32])).collect(),
            paper_balance: 1_000_000_000,
            reconcile_every_slots: 1,
            alert_thresholds: tool_alerts::Thresholds::default(),
            alert_log: Some(dir.join("alerts.jsonl")),
            audit_log: Some(dir.join("audit.jsonl")),
            ledger_path: Some(dir.join("ledger.bin")),
        },
        state: market(snapshot, mint),
        strategies,
        limits: RiskLimits::canary(),
        priorities: BTreeMap::new(),
        wallets,
        journal: FileJournal::open(dir.join("journal.bin"), syncer).unwrap(),
        signer: Some(LocalSigner::new(
            keys,
            RateLimit {
                max_signatures: 10,
                window_slots: 1_000,
            },
            kill_file,
        )),
        format: Box::new(V0Format),
        fees: Box::new(TieredFeePolicy::default()),
        submission: Box::new(DefaultV1Submission),
        gate: LiveGate::new(true, ClusterId::Devnet, dir.join("arm")),
        metrics,
    })
}

fn critical<S: Syncer>(e: &Engine<S>) -> Vec<String> {
    e.status()
        .log
        .iter()
        .filter(|l| l.level == "critical" || l.message.contains("drift"))
        .map(|l| l.message.clone())
        .collect()
}

/// A live round trip's aftermath, kept alive for inspection.
struct Done {
    chain: Chain,
    dir: PathBuf,
    mint: Pubkey,
    wallet: Pubkey,
    realized: String,
    engine: Engine<FileSyncer>,
    metrics: Arc<Metrics>,
}

fn setup(name: &str) -> (PathBuf, Snapshot, Pubkey, Pubkey, Chain) {
    let dir = temp(name);
    let snapshot = Snapshot::load_file("pump", "snapshot-sol.json");
    let mint = recorded_mint();
    let wallet = SigningKey::from_seed(&seed()).pubkey();
    let chain = Chain::new(&snapshot, wallet);
    LiveGate::new(true, ClusterId::Devnet, dir.join("arm"))
        .arm(now(), 600)
        .unwrap();
    (dir, snapshot, mint, wallet, chain)
}

/// Enter on a launch and exit by rule, checking every number against the VM.
fn round_trip(tip: u64, name: &str) -> Done {
    let (dir, snapshot, mint, wallet, chain) = setup(name);
    let slot = snapshot.context_slot;
    let metrics = Arc::new(Metrics::new());
    let mut e = engine(Setup {
        dir: &dir,
        snapshot: &snapshot,
        mint,
        wallet,
        tip,
        kill_file: None,
        exit_slots: 3,
        metrics: metrics.clone(),
        bundle: false,
        max_attempts: 1,
        strategies: None,
    });
    e.open_live_wallet(WalletId(1), &chain).unwrap();

    // Entry: decided, journaled, signed, submitted, executed by the VM.
    e.on_market_event(&launch(slot, mint));
    e.tick(Slot(slot + 1), Some(&chain));
    assert_eq!(chain.executions.get(), 1, "{:?}", e.status().log);
    chain.advance();
    e.tick(Slot(slot + 2), Some(&chain));
    let status = e.status();
    assert_eq!(status.attempts[0].outcome, "landed_ok", "{:?}", status.log);
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));

    let loaded = LedgerStore::scan(dir.join("ledger.bin")).unwrap();
    assert_eq!(loaded.records.len(), 1, "the buy is in the durable ledger");
    let buy = loaded.records[0].effects.clone();
    let tokens = chain.token_balance_of(&wallet, &mint);
    assert!(tokens > 0);
    assert_eq!(
        buy.tokens.get(&mint),
        Some(&tokens),
        "ledger units = VM units"
    );
    let sol_now = i128::from(chain.vm.borrow().lamports(&wallet));
    assert_eq!(
        i128::from(START_SOL) + buy.sol_delta,
        sol_now,
        "ledger SOL = VM SOL"
    );
    let landed_fee = chain.landed.borrow().values().next().unwrap().meta.fee;
    assert_eq!(buy.fee, landed_fee, "fee exactly as the runtime charged it");
    assert_eq!(buy.tips, tip, "the tip is its own entry type");
    assert_eq!(
        status.wallets[0].live_sol,
        Some(sol_now),
        "book holdings = chain holdings"
    );
    assert_eq!(
        status.live_pnl.unpriced.len(),
        1,
        "one open position, unpriced"
    );

    // Exit by rule after three slots: sized from the live position.
    e.on_slot(Slot(slot + 5));
    e.tick(Slot(slot + 5), Some(&chain));
    assert_eq!(chain.executions.get(), 2, "{:?}", e.status().log);
    chain.advance();
    e.tick(Slot(slot + 6), Some(&chain));
    e.tick(Slot(slot + 7), Some(&chain));
    let status = e.status();
    assert_eq!(
        status
            .attempts
            .iter()
            .filter(|a| a.outcome == "landed_ok")
            .count(),
        2,
        "{:?}",
        status.log
    );
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));
    assert_eq!(chain.token_balance_of(&wallet, &mint), 0, "sold out");
    assert!(status.live_pnl.unpriced.is_empty(), "position closed");

    let loaded = LedgerStore::scan(dir.join("ledger.bin")).unwrap();
    assert_eq!(loaded.records.len(), 2);
    let sell = &loaded.records[1].effects;
    let sol_end = i128::from(chain.vm.borrow().lamports(&wallet));
    assert_eq!(
        i128::from(START_SOL) + buy.sol_delta + sell.sol_delta,
        sol_end,
        "ledger SOL flow = VM SOL flow, to the lamport"
    );
    let cost = buy.trade_sol_including_wsol().unsigned_abs();
    let proceeds = sell.trade_sol_including_wsol();
    assert_eq!(
        status.live_pnl.realized,
        (proceeds - i128::try_from(cost).unwrap()).to_string(),
        "realized = proceeds − FIFO cost"
    );
    assert_eq!(
        status.live_pnl.fees,
        (buy.fee + sell.fee).to_string(),
        "fees are a separate line"
    );
    assert_eq!(status.live_pnl.tips, (buy.tips + sell.tips).to_string());
    assert_eq!(status.wallets[0].live_sol, Some(sol_end));
    let realized = status.live_pnl.realized.clone();
    Done {
        chain,
        dir,
        mint,
        wallet,
        realized,
        engine: e,
        metrics,
    }
}

#[test]
fn a_launch_is_sniped_executed_settled_reconciled_and_exited_on_a_local_chain() {
    let done = round_trip(0, "rpc");
    assert!(
        done.chain
            .routes
            .borrow()
            .iter()
            .all(|r| *r == RouteId::Rpc),
        "untipped trades go to RPC"
    );
    // A losing round trip reaches the daily-loss figure the alerts and the
    // Prometheus rules watch.
    let realized: i128 = done.realized.parse().unwrap();
    assert!(realized < 0, "the curve's fees make this round trip lose");
    let text = done.metrics.render_prometheus();
    let gauge = |name: &str| -> i128 {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{name} ")))
            .unwrap_or_else(|| panic!("{name} missing:\n{text}"))
            .parse()
            .unwrap()
    };
    assert_eq!(gauge("tool_daily_loss_lamports"), -realized);
    assert!(gauge("tool_daily_loss_stop_lamports") > 0);
}

#[test]
fn a_tipped_round_trip_goes_through_the_bundle_route_and_the_tip_is_accounted_apart() {
    let done = round_trip(10_000, "bundle");
    assert!(
        done.chain
            .routes
            .borrow()
            .iter()
            .all(|r| *r == RouteId::JitoBundle),
        "tipped trades go to the block engine"
    );
    // The hot path's stages are measured, landing and tips included.
    for stage in [
        tool_metrics::Stage::Strategy,
        tool_metrics::Stage::Opportunity,
        tool_metrics::Stage::Risk,
        tool_metrics::Stage::Build,
        tool_metrics::Stage::Journal,
        tool_metrics::Stage::Sign,
        tool_metrics::Stage::Submit,
        tool_metrics::Stage::Land,
        tool_metrics::Stage::Confirm,
    ] {
        let s = done
            .metrics
            .snapshot(stage)
            .unwrap_or_else(|| panic!("{} not measured", stage.name()));
        assert!(s.p50_nanos <= s.p95_nanos && s.p95_nanos <= s.p99_nanos);
    }
    assert_eq!(
        done.metrics.counter(tool_metrics::Counter::TipLamports),
        20_000,
        "two tipped trades, as the ledger records them"
    );
    let text = done.metrics.render_prometheus();
    for line in [
        "tool_wallet_healthy{wallet=\"1\"} 1",
        "tool_wallet_inflight{wallet=\"1\"} 0",
        "quantile=\"0.95\"",
    ] {
        assert!(text.contains(line), "{line} missing:\n{text}");
    }
}

#[test]
fn a_restart_replays_the_ledger_and_re_signs_nothing() {
    let Done {
        chain,
        dir,
        mint,
        wallet,
        realized,
        engine: before,
        ..
    } = round_trip(0, "restart");
    drop(before);
    let snapshot = Snapshot::load_file("pump", "snapshot-sol.json");
    let slot = snapshot.context_slot;
    let submitted = chain.submissions.get();

    let mut e = engine(Setup {
        dir: &dir,
        snapshot: &snapshot,
        mint,
        wallet,
        tip: 0,
        kill_file: None,
        exit_slots: 3,
        metrics: Arc::new(Metrics::new()),
        bundle: false,
        max_attempts: 1,
        strategies: None,
    });
    let journal = FileJournal::<FileSyncer>::scan(dir.join("journal.bin")).unwrap();
    assert_eq!(journal.torn_tail_bytes, 0);
    let (resumed, abandoned) = e.recover(&journal.records).unwrap();
    assert_eq!((resumed, abandoned), (0, 0), "every attempt was terminal");
    e.open_live_wallet(WalletId(1), &chain).unwrap();
    let status = e.status();
    assert_eq!(
        status.live_pnl.realized, realized,
        "realized PnL survives the restart"
    );
    assert!(
        status
            .log
            .iter()
            .any(|l| l.message.contains("ledger restored 2 settlements")),
        "{:?}",
        status.log
    );
    for s in 8..12 {
        chain.advance();
        e.tick(Slot(slot + s), Some(&chain));
    }
    assert_eq!(chain.submissions.get(), submitted, "nothing re-sent");
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));
    let kinds: Vec<RecordKind> = FileJournal::<FileSyncer>::scan(dir.join("journal.bin"))
        .unwrap()
        .records
        .iter()
        .map(|r| r.kind)
        .collect();
    assert_eq!(
        kinds.iter().filter(|k| **k == RecordKind::Signed).count(),
        2,
        "exactly one signature per trade, before and after the restart"
    );
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn no_key_material_appears_in_any_output_of_a_full_live_run() {
    use base64::Engine as _;
    let done = round_trip(10_000, "scrape");
    let secret = seed();
    let key = SigningKey::from_seed(&secret);
    let mut keypair = secret.to_vec();
    keypair.extend_from_slice(done.wallet.as_bytes());

    // Everything the run wrote or can show: every file in its data
    // directory (journal, ledger, alerts, audit, arm), the status the API
    // serves in JSON and Debug form, the metrics endpoint's text, and the
    // key's own Debug output.
    let mut outputs: Vec<(String, Vec<u8>)> = std::fs::read_dir(&done.dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (path.display().to_string(), std::fs::read(&path).unwrap())
        })
        .collect();
    assert!(
        outputs.len() >= 4,
        "{:?}",
        outputs.iter().map(|o| &o.0).collect::<Vec<_>>()
    );
    let status = done.engine.status();
    outputs.push(("status json".into(), serde_json::to_vec(&status).unwrap()));
    outputs.push(("status debug".into(), format!("{status:?}").into_bytes()));
    outputs.push((
        "metrics".into(),
        done.metrics.render_prometheus().into_bytes(),
    ));
    outputs.push(("signing key debug".into(), format!("{key:?}").into_bytes()));

    let keypair_array: [u8; 64] = keypair.clone().try_into().unwrap();
    let needles: Vec<(&str, Vec<u8>)> = vec![
        ("raw seed", secret.to_vec()),
        ("first half of the seed", secret[..16].to_vec()),
        ("hex seed", hex(&secret).into_bytes()),
        (
            "upper-case hex seed",
            hex(&secret).to_uppercase().into_bytes(),
        ),
        (
            "base58 seed",
            tool_chain_tx::pubkey_to_base58(&Pubkey::new(secret)).into_bytes(),
        ),
        (
            "base58 keypair",
            tool_chain_tx::signature_to_base58(&Signature::new(keypair_array)).into_bytes(),
        ),
        (
            "base64 seed",
            base64::engine::general_purpose::STANDARD
                .encode(secret)
                .into_bytes(),
        ),
        (
            "base64 keypair",
            base64::engine::general_purpose::STANDARD
                .encode(&keypair)
                .into_bytes(),
        ),
        (
            "json byte array",
            format!("{:?}", &secret[..8]).into_bytes(),
        ),
        (
            "compact json byte array",
            format!("{:?}", &secret[..8]).replace(' ', "").into_bytes(),
        ),
    ];
    for (source, haystack) in &outputs {
        for (what, needle) in &needles {
            assert!(!contains(haystack, needle), "{what} found in {source}");
        }
    }
    // Control: the scan finds what is there — the public address is shown.
    let address = tool_chain_tx::pubkey_to_base58(&done.wallet);
    assert!(
        outputs.iter().any(|(_, h)| contains(h, address.as_bytes())),
        "the public address is visible, so absence above is meaningful"
    );
}

#[test]
fn the_kill_file_stops_signing_within_one_tick_with_no_bus_or_api() {
    // No bus, no API, no database exist in this process: the flag file on
    // the engine host is the only control.
    let (dir, snapshot, mint, wallet, chain) = setup("kill");
    let slot = snapshot.context_slot;
    let kill = dir.join("KILL");
    let mut e = engine(Setup {
        dir: &dir,
        snapshot: &snapshot,
        mint,
        wallet,
        tip: 0,
        kill_file: Some(kill.clone()),
        exit_slots: 3,
        metrics: Arc::new(Metrics::new()),
        bundle: false,
        max_attempts: 1,
        strategies: None,
    });
    e.open_live_wallet(WalletId(1), &chain).unwrap();
    e.on_market_event(&launch(slot, mint));
    e.tick(Slot(slot + 1), Some(&chain));
    chain.advance();
    e.tick(Slot(slot + 2), Some(&chain));
    assert_eq!(chain.executions.get(), 1, "the entry trades normally");

    // The operator drops the flag; the exit, due now, is never signed.
    std::fs::write(&kill, b"stop").unwrap();
    for s in 5..9 {
        e.on_slot(Slot(slot + s));
        e.tick(Slot(slot + s), Some(&chain));
        chain.advance();
    }
    assert_eq!(chain.executions.get(), 1, "{:?}", e.status().log);
    assert_eq!(
        chain.submissions.get(),
        1,
        "nothing submitted after the flag"
    );
    let signed = FileJournal::<FileSyncer>::scan(dir.join("journal.bin"))
        .unwrap()
        .records
        .iter()
        .filter(|r| r.kind == RecordKind::Signed)
        .count();
    assert_eq!(signed, 1, "exactly one signature: the entry");
    assert!(
        e.status()
            .log
            .iter()
            .any(|l| l.message.to_lowercase().contains("kill")),
        "the refusal names the kill switch: {:?}",
        e.status().log
    );
}

#[test]
fn an_injected_balance_discrepancy_halts_the_wallet() {
    let (dir, snapshot, mint, wallet, chain) = setup("discrepancy");
    let slot = snapshot.context_slot;
    let mut e = engine(Setup {
        dir: &dir,
        snapshot: &snapshot,
        mint,
        wallet,
        tip: 0,
        kill_file: None,
        exit_slots: 20,
        metrics: Arc::new(Metrics::new()),
        bundle: false,
        max_attempts: 1,
        strategies: None,
    });
    e.open_live_wallet(WalletId(1), &chain).unwrap();
    e.on_market_event(&launch(slot, mint));
    e.tick(Slot(slot + 1), Some(&chain));
    chain.advance();
    e.tick(Slot(slot + 2), Some(&chain));
    assert_eq!(chain.executions.get(), 1);
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));

    // Lamports the ledger never saw arrive: chain and ledger now disagree.
    chain
        .vm
        .borrow_mut()
        .svm
        .airdrop(&to_address(&wallet), 12_345)
        .unwrap();
    e.tick(Slot(slot + 3), Some(&chain));
    e.tick(Slot(slot + 4), Some(&chain));
    assert!(
        e.status()
            .log
            .iter()
            .any(|l| l.level == "critical" && l.message.contains("halted: drift")),
        "{:?}",
        e.status().log
    );
    // The exit comes due; a halted wallet signs nothing.
    for s in 20..26 {
        e.on_slot(Slot(slot + s));
        e.tick(Slot(slot + s), Some(&chain));
        chain.advance();
    }
    assert_eq!(chain.executions.get(), 1, "{:?}", e.status().log);
}

/// Syncs like the production syncer, then panics at the n-th sync: the
/// process dies with the n-th journal record written but its append never
/// returned to the engine.
#[derive(Clone)]
struct CrashSyncer {
    remaining: Arc<std::sync::atomic::AtomicU32>,
}

impl CrashSyncer {
    fn at(n: u32) -> Self {
        Self {
            remaining: Arc::new(std::sync::atomic::AtomicU32::new(n)),
        }
    }
}

impl Syncer for CrashSyncer {
    fn sync(&self, file: &std::fs::File) -> std::io::Result<()> {
        use std::sync::atomic::Ordering;
        file.sync_data()?;
        match self.remaining.load(Ordering::SeqCst) {
            0 => Ok(()),
            1 => {
                self.remaining.store(0, Ordering::SeqCst);
                panic!("injected crash");
            }
            n => {
                self.remaining.store(n - 1, Ordering::SeqCst);
                Ok(())
            }
        }
    }
}

/// Run a live buy until the n-th journal sync kills the process, then
/// restart from the same data directory and let the engine recover.
fn crash_and_restart(n: u32, name: &str) -> (Chain, PathBuf, Engine<FileSyncer>, Pubkey) {
    let (dir, snapshot, mint, wallet, chain) = setup(name);
    let slot = snapshot.context_slot;
    fn setup_for<'a>(
        dir: &'a Path,
        snapshot: &'a Snapshot,
        mint: Pubkey,
        wallet: Pubkey,
    ) -> Setup<'a> {
        Setup {
            dir,
            snapshot,
            mint,
            wallet,
            tip: 0,
            kill_file: None,
            exit_slots: 1_000,
            metrics: Arc::new(Metrics::new()),
            bundle: false,
            max_attempts: 1,
            strategies: None,
        }
    }
    {
        let mut e = engine_with(setup_for(&dir, &snapshot, mint, wallet), CrashSyncer::at(n));
        e.open_live_wallet(WalletId(1), &chain).unwrap();
        e.on_market_event(&launch(slot, mint));
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            e.tick(Slot(slot + 1), Some(&chain));
            e.tick(Slot(slot + 2), Some(&chain));
        }));
        assert!(crashed.is_err(), "the injected crash at sync {n} happened");
    }
    let mut e = engine(setup_for(&dir, &snapshot, mint, wallet));
    let journal = FileJournal::<FileSyncer>::scan(dir.join("journal.bin")).unwrap();
    e.recover(&journal.records).unwrap();
    e.open_live_wallet(WalletId(1), &chain).unwrap();
    for s in 3..9 {
        e.tick(Slot(slot + s), Some(&chain));
    }
    (chain, dir, e, mint)
}

fn kinds(dir: &Path) -> Vec<RecordKind> {
    FileJournal::<FileSyncer>::scan(dir.join("journal.bin"))
        .unwrap()
        .records
        .iter()
        .map(|r| r.kind)
        .collect()
}

fn signed_count(dir: &Path) -> usize {
    kinds(dir)
        .iter()
        .filter(|k| **k == RecordKind::Signed)
        .count()
}

#[test]
fn a_crash_after_planning_abandons_the_unsigned_attempt() {
    let (chain, dir, e, _) = crash_and_restart(1, "crash-planned");
    assert_eq!(chain.executions.get(), 0, "nothing was ever signed or sent");
    assert_eq!(signed_count(&dir), 0);
    assert_eq!(
        kinds(&dir),
        vec![RecordKind::Planned, RecordKind::Terminal],
        "closed as abandoned"
    );
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));
}

#[test]
fn a_crash_after_signing_resends_the_same_bytes_and_settles_once() {
    let (chain, dir, e, mint) = crash_and_restart(2, "crash-signed");
    assert_eq!(chain.executions.get(), 1, "{:?}", e.status().log);
    assert_eq!(signed_count(&dir), 1, "never signed again");
    let ledger = LedgerStore::scan(dir.join("ledger.bin")).unwrap();
    assert_eq!(ledger.records.len(), 1);
    let wallet = SigningKey::from_seed(&seed()).pubkey();
    assert_eq!(
        ledger.records[0].effects.tokens.get(&mint),
        Some(&chain.token_balance_of(&wallet, &mint))
    );
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));
}

#[test]
fn a_crash_after_submission_re_tracks_and_settles_once() {
    let (chain, dir, e, _) = crash_and_restart(3, "crash-submitted");
    assert_eq!(chain.executions.get(), 1);
    assert_eq!(signed_count(&dir), 1);
    assert_eq!(
        LedgerStore::scan(dir.join("ledger.bin"))
            .unwrap()
            .records
            .len(),
        1
    );
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));
}

#[test]
fn a_crash_between_the_terminal_record_and_settlement_settles_after_restart() {
    let (chain, dir, e, mint) = crash_and_restart(4, "crash-terminal");
    assert_eq!(chain.executions.get(), 1);
    assert_eq!(signed_count(&dir), 1);
    let ledger = LedgerStore::scan(dir.join("ledger.bin")).unwrap();
    assert_eq!(
        ledger.records.len(),
        1,
        "the landed trade reached the ledger"
    );
    let status = e.status();
    assert_eq!(status.live_pnl.unpriced.len(), 1, "its position is booked");
    let wallet = SigningKey::from_seed(&seed()).pubkey();
    assert_eq!(
        status.wallets[0].live_sol,
        Some(i128::from(chain.vm.borrow().lamports(&wallet))),
        "holdings read after the restart are not charged the trade twice"
    );
    assert_eq!(
        ledger.records[0].effects.tokens.get(&mint),
        Some(&chain.token_balance_of(&wallet, &mint))
    );
    assert!(critical(&e).is_empty(), "no drift: {:?}", critical(&e));
    assert!(
        status
            .log
            .iter()
            .any(|l| l.message.contains("was not settled before the restart")),
        "{:?}",
        status.log
    );
}

/// Each wallet's settlement against the VM: tokens and SOL to the unit.
fn assert_wallet_matches_chain(
    chain: &Chain,
    ledger: &[tool_ledger::SettlementRecord],
    id: WalletId,
    wallet: &Pubkey,
    mint: &Pubkey,
) {
    let records: Vec<_> = ledger.iter().filter(|r| r.wallet == id).collect();
    assert!(!records.is_empty(), "wallet {} settled", id.0);
    let tokens: i128 = records
        .iter()
        .map(|r| r.effects.tokens.get(mint).copied().unwrap_or(0))
        .sum();
    assert_eq!(
        tokens,
        chain.token_balance_of(wallet, mint),
        "ledger units = VM units, wallet {}",
        id.0
    );
    let sol: i128 = records.iter().map(|r| r.effects.sol_delta).sum();
    assert_eq!(
        i128::from(START_SOL) + sol,
        i128::from(chain.vm.borrow().lamports(wallet)),
        "ledger SOL = VM SOL, wallet {}",
        id.0
    );
}

#[test]
fn a_two_wallet_bundle_buys_atomically_then_each_wallet_settles_reconciles_and_exits() {
    let (dir, snapshot, mint, w1, chain) = setup("two-wallets");
    let w2 = SigningKey::from_seed(&seed2()).pubkey();
    chain.fund(w2);
    let slot = snapshot.context_slot;
    let tip = 10_000;
    let mut e = engine(Setup {
        dir: &dir,
        snapshot: &snapshot,
        mint,
        wallet: w1,
        tip,
        kill_file: None,
        exit_slots: 3,
        metrics: Arc::new(Metrics::new()),
        bundle: true,
        max_attempts: 1,
        strategies: None,
    });
    e.open_live_wallet(WalletId(1), &chain).unwrap();
    e.open_live_wallet(WalletId(2), &chain).unwrap();

    // One launch: one bundle, one transaction per wallet, each signed by its
    // own key (the VM verifies every signature).
    e.on_market_event(&launch(slot, mint));
    e.tick(Slot(slot + 1), Some(&chain));
    assert_eq!(chain.submissions.get(), 1, "{:?}", e.status().log);
    assert_eq!(chain.executions.get(), 2, "both legs executed");
    assert_eq!(*chain.routes.borrow(), vec![RouteId::JitoBundle]);
    let payers: BTreeSet<Pubkey> = chain
        .landed
        .borrow()
        .values()
        .map(|tx| tx.account_keys[0])
        .collect();
    assert_eq!(
        payers,
        BTreeSet::from([w1, w2]),
        "each leg paid by its own wallet"
    );
    chain.advance();
    e.tick(Slot(slot + 2), Some(&chain));
    let status = e.status();
    assert_eq!(status.attempts.len(), 1, "{:?}", status.log);
    assert_eq!(status.attempts[0].outcome, "landed_ok", "{:?}", status.log);
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));

    let ledger = LedgerStore::scan(dir.join("ledger.bin")).unwrap().records;
    assert_eq!(ledger.len(), 2, "one settlement per wallet");
    assert_wallet_matches_chain(&chain, &ledger, WalletId(1), &w1, &mint);
    assert_wallet_matches_chain(&chain, &ledger, WalletId(2), &w2, &mint);
    let tips: Vec<(u32, u64)> = ledger
        .iter()
        .map(|r| (r.wallet.0, r.effects.tips))
        .collect();
    assert!(
        tips.contains(&(1, 0)) && tips.contains(&(2, tip)),
        "the tip rides in the last leg, paid by the last wallet: {tips:?}"
    );
    for row in &status.wallets {
        let address = if row.id == 1 { w1 } else { w2 };
        assert_eq!(
            row.live_sol,
            Some(i128::from(chain.vm.borrow().lamports(&address))),
            "book = chain, wallet {}",
            row.id
        );
    }
    assert_eq!(
        status.live_pnl.unpriced.len(),
        2,
        "one open position per wallet"
    );

    // Exit by rule: each wallet sells its own position, independently.
    e.on_slot(Slot(slot + 6));
    e.tick(Slot(slot + 6), Some(&chain));
    assert_eq!(chain.executions.get(), 4, "{:?}", e.status().log);
    chain.advance();
    e.tick(Slot(slot + 7), Some(&chain));
    e.tick(Slot(slot + 8), Some(&chain));
    let status = e.status();
    assert_eq!(
        status
            .attempts
            .iter()
            .filter(|a| a.outcome == "landed_ok")
            .count(),
        3,
        "{:?}",
        status.log
    );
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));
    assert_eq!(chain.token_balance_of(&w1, &mint), 0);
    assert_eq!(chain.token_balance_of(&w2, &mint), 0);
    assert!(status.live_pnl.unpriced.is_empty(), "both positions closed");
    let ledger = LedgerStore::scan(dir.join("ledger.bin")).unwrap().records;
    assert_eq!(ledger.len(), 4);
    assert_wallet_matches_chain(&chain, &ledger, WalletId(1), &w1, &mint);
    assert_wallet_matches_chain(&chain, &ledger, WalletId(2), &w2, &mint);
}

#[test]
fn a_multi_wallet_group_waits_while_a_co_wallet_is_busy_then_runs_as_one_bundle() {
    let (dir, snapshot, mint, w1, chain) = setup("co-wallet-busy");
    let w2 = SigningKey::from_seed(&seed2()).pubkey();
    chain.fund(w2);
    let slot = snapshot.context_slot;
    // Wallet 2 buys alone at once; the bundle over both wallets waits two
    // slots after the launch.
    let mut solo = sniper_config(0, 1_000, false);
    solo.id = StrategyId("solo".into());
    solo.wallets = vec![WalletId(2)];
    let mut group = sniper_config(10_000, 1_000, true);
    group.min_token_age_slots = Some(2);
    let mut e = engine(Setup {
        dir: &dir,
        snapshot: &snapshot,
        mint,
        wallet: w1,
        tip: 0,
        kill_file: None,
        exit_slots: 1_000,
        metrics: Arc::new(Metrics::new()),
        bundle: true,
        max_attempts: 1,
        strategies: Some(vec![solo, group]),
    });
    e.open_live_wallet(WalletId(1), &chain).unwrap();
    e.open_live_wallet(WalletId(2), &chain).unwrap();

    // The solo buy is sent and dropped: wallet 2 stays busy.
    chain.drop_next.set(true);
    e.on_market_event(&launch(slot, mint));
    e.tick(Slot(slot + 1), Some(&chain));
    assert_eq!(chain.executions.get(), 0);
    assert_eq!(
        *chain.routes.borrow(),
        vec![RouteId::Rpc],
        "{:?}",
        e.status().log
    );

    // The group is approved; wallet 1 is idle but does not start it alone.
    e.on_slot(Slot(slot + 3));
    e.tick(Slot(slot + 3), Some(&chain));
    e.tick(Slot(slot + 4), Some(&chain));
    assert!(
        chain.routes.borrow().iter().all(|r| *r == RouteId::Rpc),
        "the group waits: {:?}",
        e.status().log
    );
    let status = e.status();
    let first = status.wallets.iter().find(|w| w.id == 1).unwrap();
    assert!(first.inflight.is_none(), "wallet 1 started nothing");
    assert_eq!(first.queued, 1, "the group waits at the head of its queue");
    assert_eq!(chain.executions.get(), 0);

    // The solo attempt expires; the next round runs the group as one bundle.
    chain.height.set(chain.height.get() + 200);
    chain.advance();
    e.tick(Slot(slot + 5), Some(&chain));
    e.tick(Slot(slot + 6), Some(&chain));
    assert!(
        chain.routes.borrow().contains(&RouteId::JitoBundle),
        "{:?}",
        e.status().log
    );
    assert_eq!(
        chain.executions.get(),
        2,
        "the bundle's two legs, nothing else"
    );
    chain.advance();
    e.tick(Slot(slot + 7), Some(&chain));
    let status = e.status();
    let outcomes: Vec<&str> = status.attempts.iter().map(|a| a.outcome.as_str()).collect();
    assert!(
        outcomes.contains(&"expired") && outcomes.contains(&"landed_ok"),
        "{outcomes:?}"
    );
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));
    let ledger = LedgerStore::scan(dir.join("ledger.bin")).unwrap().records;
    assert_eq!(
        ledger.len(),
        2,
        "the dropped buy never landed; the bundle did"
    );
    assert_wallet_matches_chain(&chain, &ledger, WalletId(1), &w1, &mint);
    assert_wallet_matches_chain(&chain, &ledger, WalletId(2), &w2, &mint);
}

/// A data volume that fills up: every sync from the `from`-th on fails the
/// way a full disk does.
#[derive(Clone)]
struct FullDisk {
    syncs: Arc<std::sync::atomic::AtomicU32>,
    from: u32,
}

impl Syncer for FullDisk {
    fn sync(&self, file: &std::fs::File) -> std::io::Result<()> {
        use std::sync::atomic::Ordering;
        let n = self.syncs.fetch_add(1, Ordering::SeqCst) + 1;
        if n >= self.from {
            return Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "no space left on device",
            ));
        }
        file.sync_data()
    }
}

/// Run a live launch on a volume that fills at the `from`-th journal sync,
/// then restart on a healthy volume. Returns the chain, the data directory,
/// the failed engine's status and metrics text, and the restarted engine
/// with what its recovery did.
fn storage_full(
    from: u32,
    name: &str,
) -> (
    Chain,
    PathBuf,
    tool_engine::status::EngineStatus,
    String,
    Engine<FileSyncer>,
    (usize, usize),
) {
    let (dir, snapshot, mint, wallet, chain) = setup(name);
    let slot = snapshot.context_slot;
    let metrics = Arc::new(Metrics::new());
    let setup_for = |metrics: Arc<Metrics>| Setup {
        dir: &dir,
        snapshot: &snapshot,
        mint,
        wallet,
        tip: 0,
        kill_file: None,
        exit_slots: 1_000,
        metrics,
        bundle: false,
        max_attempts: 1,
        strategies: None,
    };
    let (status, text) = {
        let mut e = engine_with(
            setup_for(metrics.clone()),
            FullDisk {
                syncs: Arc::new(std::sync::atomic::AtomicU32::new(0)),
                from,
            },
        );
        e.open_live_wallet(WalletId(1), &chain).unwrap();
        e.on_market_event(&launch(slot, mint));
        for s in 1..4 {
            e.tick(Slot(slot + s), Some(&chain));
        }
        (e.status(), metrics.render_prometheus())
    };
    let mut e = engine(setup_for(Arc::new(Metrics::new())));
    let journal = FileJournal::<FileSyncer>::scan(dir.join("journal.bin")).unwrap();
    assert_eq!(journal.torn_tail_bytes, 0, "the failed append left nothing");
    let recovered = e.recover(&journal.records).unwrap();
    e.open_live_wallet(WalletId(1), &chain).unwrap();
    for s in 4..8 {
        chain.advance();
        e.tick(Slot(slot + s), Some(&chain));
    }
    (chain, dir, status, text, e, recovered)
}

fn assert_full_disk_stopped_trading(status: &tool_engine::status::EngineStatus, text: &str) {
    assert!(
        status
            .log
            .iter()
            .any(|l| l.level == "critical" && l.message.contains("journal append failed")),
        "{:?}",
        status.log
    );
    assert!(status.kill.contains("Engaged"), "{}", status.kill);
    for line in ["tool_journal_ok 0", "tool_kill_switch_engaged 1"] {
        assert!(text.contains(line), "{line} missing:\n{text}");
    }
}

#[test]
fn a_full_disk_before_signing_stops_trading_and_signs_nothing() {
    let (chain, dir, status, text, e, recovered) = storage_full(1, "disk-full-plan");
    assert_full_disk_stopped_trading(&status, &text);
    assert_eq!(chain.submissions.get(), 0);
    assert_eq!(signed_count(&dir), 0);
    assert_eq!(
        recovered,
        (0, 0),
        "the plan was rolled back: nothing to recover"
    );
    assert_eq!(chain.executions.get(), 0, "nothing ever reached the chain");
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));
}

#[test]
fn a_full_disk_after_signing_never_submits_the_signed_bytes() {
    let (chain, dir, status, text, e, recovered) = storage_full(2, "disk-full-signed");
    assert_full_disk_stopped_trading(&status, &text);
    assert_eq!(
        chain.submissions.get(),
        0,
        "signed bytes that are not durable are never sent"
    );
    assert_eq!(signed_count(&dir), 0, "the signed record was rolled back");
    assert_eq!(
        recovered,
        (0, 1),
        "after restart the unsigned plan is abandoned, not resumed"
    );
    assert_eq!(chain.executions.get(), 0);
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));
}

/// Local compute cost of each hot-path stage: live round trips (buy, then
/// exit by rule) on the LiteSVM chain, all recorded into one registry.
/// `Submit` includes LiteSVM executing the transaction synchronously; no
/// network is involved anywhere, so none of this is landing latency.
///
/// Run: `cargo test --release -p tool-adapter-conformance --test
/// engine_litesvm_e2e hot_path_stage_costs -- --ignored --nocapture`
#[test]
#[ignore = "measurement: prints per-stage percentiles, asserts only that stages were measured"]
fn hot_path_stage_costs() {
    let metrics = Arc::new(Metrics::new());
    let rounds = 25u64;
    for round in 0..rounds {
        let (dir, snapshot, mint, wallet, chain) = setup(&format!("perf-{round}"));
        let slot = snapshot.context_slot;
        let mut e = engine(Setup {
            dir: &dir,
            snapshot: &snapshot,
            mint,
            wallet,
            tip: if round % 2 == 0 { 0 } else { 10_000 },
            kill_file: None,
            exit_slots: 3,
            metrics: metrics.clone(),
            bundle: false,
            max_attempts: 1,
            strategies: None,
        });
        e.open_live_wallet(WalletId(1), &chain).unwrap();
        e.on_market_event(&launch(slot, mint));
        e.tick(Slot(slot + 1), Some(&chain));
        chain.advance();
        e.tick(Slot(slot + 2), Some(&chain));
        e.on_slot(Slot(slot + 5));
        e.tick(Slot(slot + 5), Some(&chain));
        chain.advance();
        e.tick(Slot(slot + 6), Some(&chain));
        e.tick(Slot(slot + 7), Some(&chain));
        assert_eq!(chain.executions.get(), 2, "{:?}", e.status().log);
    }
    println!(
        "{:<12} {:>6} {:>10} {:>10} {:>10} {:>10}",
        "stage", "count", "p50 us", "p95 us", "p99 us", "max us"
    );
    for s in metrics.snapshots() {
        println!(
            "{:<12} {:>6} {:>10.1} {:>10.1} {:>10.1} {:>10.1}",
            s.stage.name(),
            s.count,
            s.p50_nanos as f64 / 1_000.0,
            s.p95_nanos as f64 / 1_000.0,
            s.p99_nanos as f64 / 1_000.0,
            s.max_nanos as f64 / 1_000.0
        );
    }
    assert!(metrics.snapshot(tool_metrics::Stage::Sign).is_some());
}

#[test]
fn an_operator_flatten_sells_a_live_position_on_chain_through_the_pipeline() {
    let (dir, snapshot, mint, wallet, chain) = setup("flatten");
    let slot = snapshot.context_slot;
    let mut e = engine(Setup {
        dir: &dir,
        snapshot: &snapshot,
        mint,
        wallet,
        tip: 0,
        kill_file: None,
        exit_slots: 1_000,
        metrics: Arc::new(Metrics::new()),
        bundle: false,
        max_attempts: 1,
        strategies: None,
    });
    e.open_live_wallet(WalletId(1), &chain).unwrap();
    e.on_market_event(&launch(slot, mint));
    e.tick(Slot(slot + 1), Some(&chain));
    chain.advance();
    e.tick(Slot(slot + 2), Some(&chain));
    assert!(chain.token_balance_of(&wallet, &mint) > 0);

    let result = e
        .command(
            tool_engine::control::Command::Flatten { wallet: Some(1) },
            "operator",
        )
        .unwrap();
    assert!(result.starts_with("1 exit intents"), "{result}");
    e.tick(Slot(slot + 3), Some(&chain));
    assert_eq!(chain.executions.get(), 2, "{:?}", e.status().log);
    chain.advance();
    e.tick(Slot(slot + 4), Some(&chain));
    let status = e.status();
    assert_eq!(chain.token_balance_of(&wallet, &mint), 0, "flat on chain");
    assert!(status.live_pnl.unpriced.is_empty(), "flat in the book");
    let exit = status
        .attempts
        .iter()
        .find(|a| a.strategy == "operator-flatten")
        .expect("the flatten exit");
    assert_eq!(exit.outcome, "landed_ok", "{:?}", status.log);
    assert_eq!(signed_count(&dir), 2, "journaled and signed like any trade");
    let ledger = LedgerStore::scan(dir.join("ledger.bin")).unwrap().records;
    assert_eq!(ledger.len(), 2);
    assert_wallet_matches_chain(&chain, &ledger, WalletId(1), &wallet, &mint);
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));
    assert!(
        status.audit.iter().any(|a| a.actor == "operator"
            && matches!(a.command, tool_engine::control::Command::Flatten { .. })),
        "audited"
    );
}

#[test]
fn an_rpc_outage_across_submission_and_confirmation_resends_the_same_bytes_and_settles_once() {
    let (dir, snapshot, mint, wallet, chain) = setup("rpc-outage");
    let slot = snapshot.context_slot;
    let metrics = Arc::new(Metrics::new());
    let mut e = engine(Setup {
        dir: &dir,
        snapshot: &snapshot,
        mint,
        wallet,
        tip: 0,
        kill_file: None,
        exit_slots: 1_000,
        metrics: metrics.clone(),
        bundle: false,
        max_attempts: 1,
        strategies: None,
    });
    e.open_live_wallet(WalletId(1), &chain).unwrap();

    // The endpoint fails the send: the signed transaction is journaled and
    // tracked, not lost and not re-signed.
    chain.down.set(true);
    e.on_market_event(&launch(slot, mint));
    e.tick(Slot(slot + 1), Some(&chain));
    assert_eq!(chain.executions.get(), 0);
    assert_eq!(signed_count(&dir), 1, "{:?}", e.status().log);
    // Status reads fail too for a while: nothing terminal, nothing re-signed.
    for s in 2..5 {
        e.tick(Slot(slot + s), Some(&chain));
    }
    assert_eq!(
        e.status().attempts.len(),
        0,
        "no outcome decided while blind"
    );
    assert!(
        metrics.counter(tool_metrics::Counter::TransportErrors) >= 3,
        "the outage is counted"
    );

    // The endpoint returns: the same bytes are resent, land and settle once.
    chain.down.set(false);
    e.tick(Slot(slot + 5), Some(&chain));
    assert_eq!(chain.executions.get(), 1, "{:?}", e.status().log);
    chain.advance();
    e.tick(Slot(slot + 6), Some(&chain));
    let status = e.status();
    assert_eq!(status.attempts.len(), 1);
    assert_eq!(status.attempts[0].outcome, "landed_ok", "{:?}", status.log);
    assert_eq!(signed_count(&dir), 1, "never signed again");
    let ledger = LedgerStore::scan(dir.join("ledger.bin")).unwrap().records;
    assert_eq!(ledger.len(), 1);
    assert_wallet_matches_chain(&chain, &ledger, WalletId(1), &wallet, &mint);
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));
}

#[test]
fn a_duplicated_launch_event_produces_one_trade() {
    let (dir, snapshot, mint, wallet, chain) = setup("duplicate-event");
    let slot = snapshot.context_slot;
    let mut e = engine(Setup {
        dir: &dir,
        snapshot: &snapshot,
        mint,
        wallet,
        tip: 0,
        kill_file: None,
        exit_slots: 1_000,
        metrics: Arc::new(Metrics::new()),
        bundle: false,
        max_attempts: 1,
        strategies: None,
    });
    e.open_live_wallet(WalletId(1), &chain).unwrap();
    // Redelivery before and after the first decision (stream reconnect).
    e.on_market_event(&launch(slot, mint));
    e.on_market_event(&launch(slot, mint));
    e.tick(Slot(slot + 1), Some(&chain));
    e.on_market_event(&launch(slot, mint));
    chain.advance();
    e.tick(Slot(slot + 2), Some(&chain));
    e.tick(Slot(slot + 3), Some(&chain));
    assert_eq!(chain.executions.get(), 1, "one trade");
    assert_eq!(signed_count(&dir), 1);
    assert_eq!(
        LedgerStore::scan(dir.join("ledger.bin"))
            .unwrap()
            .records
            .len(),
        1
    );
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));
}

#[test]
fn an_expired_attempt_retried_and_landed_is_still_exited_by_its_strategy() {
    let (dir, snapshot, mint, wallet, chain) = setup("expiry-retry");
    let slot = snapshot.context_slot;
    let mut e = engine(Setup {
        dir: &dir,
        snapshot: &snapshot,
        mint,
        wallet,
        tip: 0,
        kill_file: None,
        exit_slots: 3,
        metrics: Arc::new(Metrics::new()),
        bundle: false,
        max_attempts: 2,
        strategies: None,
    });
    e.open_live_wallet(WalletId(1), &chain).unwrap();
    chain.drop_next.set(true);
    e.on_market_event(&launch(slot, mint));
    e.tick(Slot(slot + 1), Some(&chain));
    assert_eq!((chain.submissions.get(), chain.executions.get()), (1, 0));

    // Past its last valid block height: expired, then retried as a new
    // attempt that lands.
    chain.height.set(chain.height.get() + 200);
    chain.advance();
    e.tick(Slot(slot + 2), Some(&chain));
    e.tick(Slot(slot + 3), Some(&chain));
    assert_eq!(chain.executions.get(), 1, "{:?}", e.status().log);
    chain.advance();
    e.tick(Slot(slot + 4), Some(&chain));
    let status = e.status();
    let outcomes: Vec<&str> = status.attempts.iter().map(|a| a.outcome.as_str()).collect();
    // Newest first.
    assert_eq!(outcomes, vec!["landed_ok", "expired"], "{:?}", status.log);
    assert_eq!(status.live_pnl.unpriced.len(), 1);

    // The strategy was still expecting the fill: its time stop exits.
    e.on_slot(Slot(slot + 9));
    e.tick(Slot(slot + 9), Some(&chain));
    assert_eq!(
        chain.executions.get(),
        2,
        "exited by rule: {:?}",
        e.status().log
    );
    chain.advance();
    e.tick(Slot(slot + 10), Some(&chain));
    e.tick(Slot(slot + 11), Some(&chain));
    assert_eq!(chain.token_balance_of(&wallet, &mint), 0, "sold out");
    assert!(e.status().live_pnl.unpriced.is_empty());
    assert!(critical(&e).is_empty(), "{:?}", critical(&e));
}
