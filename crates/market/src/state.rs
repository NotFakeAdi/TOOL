//! Market state: everything strategies may read, built from ingest.
//!
//! One structure owns the account cache, the pool registry (which pool
//! trades which mint on which protocol), token intelligence and the wallet
//! graph. It is fed accounts and transactions; transactions are decoded by
//! every adapter into normalized events. [`View`] exposes it to strategies
//! through [`MarketView`]. The engine and the backtester use the same code,
//! so a backtest decides exactly as live would on the same inputs.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use tool_adapters::{Observed, PoolSnapshot};
use tool_chain_state::{AccountRecord, ChainState};
use tool_chain_tx::ChainTransaction;
use tool_strategy::MarketView;
use tool_token_intel::TokenIntel;
use tool_types::programs::decode_system_transfer;
use tool_types::tx::{AccountMeta, Instruction};
use tool_types::{
    EventProvenance, MarketEvent, PoolFacts, PositionFacts, ProtocolId, Pubkey, QuoteFacts, Side,
    Slot, TokenFacts, WalletFacts, WalletId,
};
use tool_wallet_graph::{FundingEdge, GraphConfig, TradeObservation, WalletGraph};

use crate::{ResolveError, adapters, facts, quote_facts, resolve};

/// A registered pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolEntry {
    /// Protocol.
    pub protocol: ProtocolId,
    /// Base mint.
    pub base_mint: Pubkey,
    /// Quote mint.
    pub quote_mint: Pubkey,
    /// First slot the pool was seen.
    pub first_seen: Slot,
}

/// Decode counters, for health.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodeStats {
    /// Transactions offered to adapters.
    pub transactions: u64,
    /// Transactions an adapter recognised but could not decode.
    pub failures: u64,
    /// Events produced.
    pub events: u64,
}

/// Ledger-side facts a view needs: positions and token-account rent.
pub trait PositionSource {
    /// A wallet's position.
    fn position(&self, wallet: WalletId, mint: &Pubkey) -> Option<PositionFacts>;
    /// Rent a trade must deposit for the wallet's token accounts.
    fn token_account_rent(&self, wallet: WalletId, mint: &Pubkey) -> Option<u64>;
    /// Whether any wallet holds the mint.
    fn holds(&self, mint: &Pubkey) -> bool;
}

/// A source with no positions (producers, intel services).
pub struct NoPositions;

impl PositionSource for NoPositions {
    fn position(&self, _: WalletId, _: &Pubkey) -> Option<PositionFacts> {
        None
    }
    fn token_account_rent(&self, _: WalletId, _: &Pubkey) -> Option<u64> {
        None
    }
    fn holds(&self, _: &Pubkey) -> bool {
        false
    }
}

/// The market state.
pub struct MarketState {
    chain: ChainState,
    pools: BTreeMap<Pubkey, PoolEntry>,
    /// Token intelligence.
    pub intel: TokenIntel,
    /// The wallet graph.
    pub graph: WalletGraph,
    cluster_slot: Option<Slot>,
    ingested_slot: Option<Slot>,
    stats: DecodeStats,
    lamport_quotes: Vec<Pubkey>,
}

fn instructions(tx: &ChainTransaction) -> Vec<Instruction> {
    tx.invocations()
        .map(|inv| {
            inv.into_iter()
                .map(|i| Instruction {
                    program_id: i.program_id,
                    accounts: i
                        .accounts
                        .iter()
                        .map(|k| AccountMeta::readonly(*k))
                        .collect(),
                    data: i.data.to_vec(),
                })
                .collect()
        })
        .unwrap_or_default()
}

impl MarketState {
    /// An empty state. `lamport_quotes` are the quote mints whose base units
    /// are lamports (wrapped SOL): trades in them feed wallet PnL.
    #[must_use]
    pub fn new(graph: GraphConfig, lamport_quotes: Vec<Pubkey>) -> Self {
        Self {
            chain: ChainState::new(),
            pools: BTreeMap::new(),
            intel: TokenIntel::new(),
            graph: WalletGraph::new(graph),
            cluster_slot: None,
            ingested_slot: None,
            stats: DecodeStats::default(),
            lamport_quotes,
        }
    }

    /// Apply an account update; stale versions are discarded by the cache.
    pub fn apply_account(&mut self, record: AccountRecord) -> bool {
        self.observe_ingested(record.slot);
        let changed = self.chain.apply(record).changed();
        if changed {
            self.chain.publish();
        }
        changed
    }

    /// The cluster's newest slot, from slot notifications.
    pub fn observe_cluster_slot(&mut self, slot: Slot) {
        self.cluster_slot = Some(self.cluster_slot.map_or(slot, |s| s.max(slot)));
        self.chain.observe_slot(slot);
    }

    fn observe_ingested(&mut self, slot: Slot) {
        self.ingested_slot = Some(self.ingested_slot.map_or(slot, |s| s.max(slot)));
    }

    /// Ingest lag, when both ends are known.
    #[must_use]
    pub fn lag(&self) -> Option<u64> {
        Some(self.cluster_slot?.0.saturating_sub(self.ingested_slot?.0))
    }

    /// The newest slot seen from either end.
    #[must_use]
    pub fn slot(&self) -> Slot {
        self.cluster_slot
            .into_iter()
            .chain(self.ingested_slot)
            .max()
            .unwrap_or_default()
    }

    /// Decode counters.
    #[must_use]
    pub const fn stats(&self) -> DecodeStats {
        self.stats
    }

    /// Register a pool learnt elsewhere (configuration, RPC discovery).
    pub fn register_pool(&mut self, pool: Pubkey, entry: PoolEntry) {
        self.intel.register_pool(pool, entry.base_mint);
        self.pools.entry(pool).or_insert(entry);
    }

    /// Registered pools.
    #[must_use]
    pub const fn pools(&self) -> &BTreeMap<Pubkey, PoolEntry> {
        &self.pools
    }

    /// Decode a transaction with every adapter; feed intelligence; return
    /// normalized events in a stable order.
    pub fn apply_transaction(
        &mut self,
        tx: &ChainTransaction,
        provenance: EventProvenance,
    ) -> Vec<MarketEvent> {
        self.observe_ingested(tx.slot);
        self.stats.transactions += 1;
        let mut observed = Vec::new();
        for adapter in adapters() {
            let touches = adapter
                .program_ids()
                .iter()
                .any(|p| tx.account_keys.contains(p));
            if !touches {
                continue;
            }
            match adapter.decode_transaction(tx) {
                Ok(list) => observed.extend(list),
                Err(_) => self.stats.failures += 1,
            }
        }
        let mut events = Vec::with_capacity(observed.len());
        for (i, o) in observed.iter().enumerate() {
            match o {
                Observed::Swap(s) => {
                    self.register_pool(
                        s.pool,
                        PoolEntry {
                            protocol: s.protocol,
                            base_mint: s.base_mint,
                            quote_mint: s.quote_mint,
                            first_seen: tx.slot,
                        },
                    );
                }
                Observed::PoolCreated {
                    protocol,
                    pool,
                    base_mint,
                    quote_mint,
                    ..
                } => self.register_pool(
                    *pool,
                    PoolEntry {
                        protocol: *protocol,
                        base_mint: *base_mint,
                        quote_mint: *quote_mint,
                        first_seen: tx.slot,
                    },
                ),
                Observed::Migration { .. } => {}
            }
            let event = o.to_market_event(
                tx.signature,
                u16::try_from(i).unwrap_or(u16::MAX),
                provenance,
            );
            self.intel.observe(&event);
            if let Observed::Swap(s) = o
                && self.lamport_quotes.contains(&s.quote_mint)
            {
                // Market cap at the trade's own executed price: supply ×
                // lamports / base units. Unknown without the mint's account.
                let market_cap = self.mint_supply(&s.base_mint).and_then(|supply| {
                    (u128::from(s.quote_amount.raw()) * u128::from(supply))
                        .checked_div(u128::from(s.base_amount.raw()))
                });
                self.graph.trade(&TradeObservation {
                    wallet: s.trader,
                    mint: s.base_mint,
                    pool: s.pool,
                    protocol: s.protocol,
                    side: s.side,
                    base: s.base_amount.raw(),
                    lamports: s.quote_amount.raw(),
                    slot: tx.slot,
                    market_cap,
                    launched: self.intel.facts(&s.base_mint).launched_slot,
                });
            }
            events.push(event);
        }
        self.stats.events += events.len() as u64;
        if !tx.failed() {
            for b in &tx.meta.post_token_balances {
                if let Some(owner) = b.owner {
                    self.intel.observe_balance(b.mint, owner, b.amount);
                }
            }
            for ix in instructions(tx) {
                if let Some((from, to, lamports)) = decode_system_transfer(&ix) {
                    self.graph.funding(FundingEdge {
                        from,
                        to,
                        lamports,
                        slot: tx.slot,
                    });
                }
            }
        }
        events
    }

    /// Resolve a registered pool.
    ///
    /// # Errors
    /// [`ResolveError`], including an unregistered pool.
    pub fn resolve(&self, pool: &Pubkey) -> Result<(PoolSnapshot, PoolFacts), ResolveError> {
        let entry = self.pools.get(pool).ok_or(ResolveError::Missing {
            what: "registered pool",
            key: *pool,
        })?;
        let snapshot = self.chain.snapshot();
        let resolved = resolve(&*snapshot, entry.protocol, pool, Some(&entry.base_mint))?;
        let base = crate::AccountSource::account(&*snapshot, &entry.base_mint).ok_or(
            ResolveError::Missing {
                what: "mint",
                key: entry.base_mint,
            },
        )?;
        let info = tool_adapters::token_safety::decode_mint(&base.owner, base.data)
            .map_err(|e| ResolveError::Mint(entry.base_mint, e.to_string()))?;
        let f = facts(&resolved, &info);
        Ok((resolved, f))
    }

    /// Accounts to subscribe to: every registered pool and what resolving it
    /// reads.
    #[must_use]
    pub fn subscriptions(&self) -> BTreeSet<Pubkey> {
        let snapshot = self.chain.snapshot();
        let mut out = BTreeSet::new();
        for (pool, e) in &self.pools {
            out.insert(*pool);
            out.insert(e.base_mint);
            if e.protocol == ProtocolId::PumpFun {
                out.insert(crate::pump_curve_address(&e.base_mint));
            }
            if let Ok(deps) = crate::dependencies(&*snapshot, e.protocol, pool, Some(&e.base_mint))
            {
                out.extend(deps);
            }
        }
        out
    }

    /// A view for strategies at `now`.
    pub fn view<'a>(&'a self, positions: &'a dyn PositionSource) -> View<'a> {
        View {
            state: self,
            positions,
            cache: RefCell::new(BTreeMap::new()),
        }
    }

    /// Signature-less account read, for the builder.
    #[must_use]
    pub fn account(&self, key: &Pubkey) -> Option<std::sync::Arc<AccountRecord>> {
        self.chain.snapshot().get(key).cloned()
    }

    /// A mint's total supply from chain state (the SPL layout both token
    /// programs share), when its account is known.
    #[must_use]
    pub fn mint_supply(&self, mint: &Pubkey) -> Option<u64> {
        let a = self.account(mint)?;
        if a.owner != tool_adapters::keys::TOKEN_PROGRAM
            && a.owner != tool_adapters::keys::TOKEN_2022_PROGRAM
        {
            return None;
        }
        let bytes: [u8; 8] = a.data.get(36..44)?.try_into().ok()?;
        Some(u64::from_le_bytes(bytes))
    }

    /// The account snapshot, for builders and resolvers.
    #[must_use]
    pub fn accounts(&self) -> std::sync::Arc<tool_chain_state::Snapshot> {
        self.chain.snapshot()
    }
}

type Resolved = Option<(PoolSnapshot, PoolFacts)>;

/// A strategy's view. Resolutions are cached for the view's lifetime, which
/// is one callback round.
pub struct View<'a> {
    state: &'a MarketState,
    positions: &'a dyn PositionSource,
    cache: RefCell<BTreeMap<Pubkey, Resolved>>,
}

impl View<'_> {
    fn resolved(&self, pool: &Pubkey) -> Resolved {
        if let Some(r) = self.cache.borrow().get(pool) {
            return r.clone();
        }
        let r = self.state.resolve(pool).ok();
        self.cache.borrow_mut().insert(*pool, r.clone());
        r
    }

    /// The executable snapshot behind a pool, for the builder.
    #[must_use]
    pub fn snapshot(&self, pool: &Pubkey) -> Option<PoolSnapshot> {
        self.resolved(pool).map(|r| r.0)
    }
}

impl MarketView for View<'_> {
    fn slot(&self) -> Slot {
        self.state.slot()
    }

    fn holds_position(&self, mint: &Pubkey) -> bool {
        self.positions.holds(mint)
    }

    fn stream_lag_slots(&self) -> Option<u64> {
        self.state.lag()
    }

    fn pool(&self, pool: &Pubkey) -> Option<PoolFacts> {
        self.resolved(pool).map(|r| r.1)
    }

    fn pools_for_mint(&self, mint: &Pubkey) -> Vec<PoolFacts> {
        self.state
            .pools
            .iter()
            .filter(|(_, e)| e.base_mint == *mint)
            .filter_map(|(p, _)| self.pool(p))
            .collect()
    }

    fn quote(
        &self,
        pool: &Pubkey,
        side: Side,
        amount_in: u64,
        slippage_bps: u16,
    ) -> Option<QuoteFacts> {
        let (snapshot, _) = self.resolved(pool)?;
        quote_facts(&snapshot, side, amount_in, slippage_bps)
            .ok()
            .map(|(_, f)| f)
    }

    fn token(&self, mint: &Pubkey) -> TokenFacts {
        self.state.intel.facts(mint)
    }

    fn position(&self, wallet: WalletId, mint: &Pubkey) -> Option<PositionFacts> {
        self.positions.position(wallet, mint)
    }

    fn wallet(&self, wallet: &Pubkey) -> Option<WalletFacts> {
        self.state.graph.facts(wallet)
    }

    fn wallet_cluster(&self, wallet: &Pubkey) -> Option<u64> {
        self.state.graph.cluster_of(wallet).map(|c| c.0)
    }

    fn token_account_rent(&self, wallet: WalletId, mint: &Pubkey) -> Option<u64> {
        self.positions.token_account_rent(wallet, mint)
    }
}

/// Provenance for a transaction delivered by a source.
#[must_use]
pub const fn provenance(
    source: tool_types::SourceId,
    certainty: tool_types::Certainty,
    slot: Slot,
    recv_millis: u64,
) -> EventProvenance {
    EventProvenance {
        source_id: source,
        certainty,
        slot,
        write_version: None,
        recv_millis,
    }
}
