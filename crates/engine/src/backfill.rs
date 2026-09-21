//! Wallet-history backfill for the intelligence layer.
//!
//! Fetches the recent history of chosen addresses (leaders, wallets under
//! study) over RPC, newest first, and stores every transaction durably so the
//! wallet graph and token intelligence can be rebuilt from it at startup.
//!
//! Three properties are held by construction and tested:
//! - **rate limits**: every RPC call first takes a token from a bucket
//!   refilled at a configured rate;
//! - **resumable**: the store (an append-only recording, torn tails cut off)
//!   and a cursor file (replaced atomically) survive interruption, and a
//!   resumed run continues from the cursor;
//! - **no duplicated history**: a signature already stored is neither
//!   fetched nor applied again, whatever point the interruption hit.
//!
//! Backfilled transactions feed intelligence only
//! ([`crate::Engine::on_backfill_transaction`]); strategies never see them.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tool_chain_tx::ChainTransaction;
use tool_ingest::{IngestEvent, Recorder, Recording, TransactionView};
use tool_rpc::RpcError;
use tool_rpc::solana::{Commitment, SolanaRpc};
use tool_types::{Certainty, Pubkey, Signature, Slot};

/// Where history comes from.
pub trait HistorySource {
    /// One page of `address`'s signatures, newest first, strictly older than
    /// `before`.
    ///
    /// # Errors
    /// [`RpcError`].
    fn signatures(
        &self,
        address: &Pubkey,
        before: Option<&Signature>,
        limit: usize,
    ) -> Result<Vec<(Signature, Slot)>, RpcError>;

    /// A landed transaction.
    ///
    /// # Errors
    /// [`RpcError`].
    fn transaction(&self, signature: &Signature) -> Result<Option<ChainTransaction>, RpcError>;
}

impl HistorySource for SolanaRpc {
    fn signatures(
        &self,
        address: &Pubkey,
        before: Option<&Signature>,
        limit: usize,
    ) -> Result<Vec<(Signature, Slot)>, RpcError> {
        Ok(self
            .signatures_for_address_before(address, before, limit, Commitment::Finalized)?
            .into_iter()
            .map(|(s, slot, _)| (s, slot))
            .collect())
    }

    fn transaction(&self, signature: &Signature) -> Result<Option<ChainTransaction>, RpcError> {
        Self::transaction(self, signature, Commitment::Finalized)
    }
}

/// Monotonic time for the rate limiter; injectable so tests run instantly.
pub trait Pacer {
    /// Time elapsed since an arbitrary fixed origin.
    fn now(&self) -> Duration;
    /// Wait.
    fn sleep(&self, duration: Duration);
}

/// The real clock.
#[derive(Debug)]
pub struct SystemPacer(std::time::Instant);

impl Default for SystemPacer {
    fn default() -> Self {
        Self(std::time::Instant::now())
    }
}

impl Pacer for SystemPacer {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// A token bucket: at most `per_second` calls in any one-second window after
/// the initial burst of `burst`.
#[derive(Debug)]
pub struct RateLimiter {
    per_second: u32,
    burst: u32,
    tokens: f64,
    last: Option<Duration>,
}

impl RateLimiter {
    /// A limiter. `per_second` must be at least 1.
    #[must_use]
    pub fn new(per_second: u32, burst: u32) -> Self {
        let per_second = per_second.max(1);
        let burst = burst.max(1);
        Self {
            per_second,
            burst,
            tokens: f64::from(burst),
            last: None,
        }
    }

    /// Wait for a token, then take it.
    pub fn acquire(&mut self, pacer: &dyn Pacer) {
        loop {
            let now = pacer.now();
            if let Some(last) = self.last {
                let refill = (now - last).as_secs_f64() * f64::from(self.per_second);
                self.tokens = (self.tokens + refill).min(f64::from(self.burst));
            }
            self.last = Some(now);
            if self.tokens >= 1.0 {
                self.tokens -= 1.0;
                return;
            }
            let wait = (1.0 - self.tokens) / f64::from(self.per_second);
            pacer.sleep(Duration::from_secs_f64(wait));
        }
    }
}

/// Per-address progress.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressCursor {
    /// The oldest signature whose page has been fully stored: the next page
    /// starts strictly before it.
    pub before: Option<String>,
    /// Transactions stored for this address.
    pub stored: u64,
    /// The history ran out (or the cap was reached).
    pub complete: bool,
}

/// Backfill progress, replaced atomically after every page.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    /// By base58 address.
    pub addresses: BTreeMap<String, AddressCursor>,
}

/// Backfill failures.
#[derive(Debug, thiserror::Error)]
pub enum BackfillError {
    /// The history source failed; progress so far is kept.
    #[error("history source: {0}")]
    Source(#[from] RpcError),
    /// Storage failed.
    #[error("backfill store: {0}")]
    Store(String),
}

/// The durable backfill store: `history.jsonl` and `cursor.json`.
pub struct BackfillStore {
    dir: PathBuf,
    recorder: Recorder,
    seen: HashSet<Signature>,
    cursor: Cursor,
}

impl std::fmt::Debug for BackfillStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackfillStore")
            .field("dir", &self.dir)
            .field("stored", &self.seen.len())
            .finish_non_exhaustive()
    }
}

fn store_err(e: impl std::fmt::Display) -> BackfillError {
    BackfillError::Store(e.to_string())
}

impl BackfillStore {
    /// Open (creating) the store in `dir`, returning it with every stored
    /// transaction, once each, in stored order.
    ///
    /// # Errors
    /// [`BackfillError::Store`] if the files cannot be read or written.
    pub fn open(
        dir: impl AsRef<Path>,
    ) -> Result<(Self, Vec<Arc<ChainTransaction>>), BackfillError> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir).map_err(store_err)?;
        let history = dir.join("history.jsonl");
        let mut seen = HashSet::new();
        let mut stored = Vec::new();
        if history.exists() {
            for event in Recording::load(&history).map_err(store_err)?.events {
                if let IngestEvent::Transaction(view) = event
                    && let Some(tx) = view.transaction
                    && seen.insert(tx.signature)
                {
                    stored.push(tx);
                }
            }
        }
        let cursor = match fs::read(dir.join("cursor.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(store_err)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Cursor::default(),
            Err(e) => return Err(store_err(e)),
        };
        let recorder = Recorder::append(&history).map_err(store_err)?;
        Ok((
            Self {
                dir,
                recorder,
                seen,
                cursor,
            },
            stored,
        ))
    }

    /// Whether a signature is stored.
    #[must_use]
    pub fn contains(&self, signature: &Signature) -> bool {
        self.seen.contains(signature)
    }

    /// Transactions stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// Whether nothing is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// Progress.
    #[must_use]
    pub const fn cursor(&self) -> &Cursor {
        &self.cursor
    }

    fn store(&mut self, tx: &ChainTransaction) -> Result<(), BackfillError> {
        self.recorder
            .push(&IngestEvent::Transaction(TransactionView {
                signature: tx.signature,
                slot: tx.slot,
                index: 0,
                is_vote: false,
                failed: tx.failed(),
                account_keys: tx.account_keys.clone(),
                instruction_count: tx.wire.instructions.len(),
                certainty: Certainty::Finalized,
                transaction: Some(Arc::new(tx.clone())),
            }))
            .map_err(store_err)?;
        self.recorder.sync().map_err(store_err)?;
        self.seen.insert(tx.signature);
        Ok(())
    }

    fn save_cursor(&self) -> Result<(), BackfillError> {
        let tmp = self.dir.join("cursor.json.tmp");
        let bytes = serde_json::to_vec_pretty(&self.cursor).map_err(store_err)?;
        let mut f = File::create(&tmp).map_err(store_err)?;
        f.write_all(&bytes).map_err(store_err)?;
        f.sync_all().map_err(store_err)?;
        fs::rename(&tmp, self.dir.join("cursor.json")).map_err(store_err)?;
        Ok(())
    }
}

/// What a run did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BackfillStats {
    /// Signature pages requested.
    pub pages: u64,
    /// Transactions fetched and stored.
    pub fetched: u64,
    /// Signatures skipped because they were already stored.
    pub skipped: u64,
    /// Signatures the source had no transaction for.
    pub missing: u64,
}

/// Limits of one run.
#[derive(Clone, Copy, Debug)]
pub struct BackfillLimits {
    /// Signatures per page (≤ 1000).
    pub page: usize,
    /// Stop an address after this many stored transactions.
    pub max_per_address: u64,
}

/// Backfill `addresses` into `store`, calling `apply` once for every newly
/// stored transaction.
///
/// # Errors
/// [`BackfillError`]; everything stored before the error is kept and a
/// later run resumes from the saved cursor.
pub fn run<H: HistorySource + ?Sized>(
    source: &H,
    store: &mut BackfillStore,
    addresses: &[Pubkey],
    limits: BackfillLimits,
    limiter: &mut RateLimiter,
    pacer: &dyn Pacer,
    apply: &mut dyn FnMut(&ChainTransaction),
) -> Result<BackfillStats, BackfillError> {
    let mut stats = BackfillStats::default();
    for address in addresses {
        let key = tool_chain_tx::pubkey_to_base58(address);
        loop {
            let progress = store
                .cursor
                .addresses
                .get(&key)
                .cloned()
                .unwrap_or_default();
            if progress.complete {
                break;
            }
            let before = progress
                .before
                .as_deref()
                .map(tool_chain_tx::signature_from_base58)
                .transpose()
                .map_err(store_err)?;
            limiter.acquire(pacer);
            let page = source.signatures(address, before.as_ref(), limits.page)?;
            stats.pages += 1;
            let mut stored = progress.stored;
            for (signature, _) in &page {
                if stored >= limits.max_per_address {
                    break;
                }
                if store.contains(signature) {
                    stats.skipped += 1;
                    continue;
                }
                limiter.acquire(pacer);
                match source.transaction(signature)? {
                    Some(tx) => {
                        store.store(&tx)?;
                        apply(&tx);
                        stats.fetched += 1;
                        stored += 1;
                    }
                    None => stats.missing += 1,
                }
            }
            let entry = store.cursor.addresses.entry(key.clone()).or_default();
            entry.stored = stored;
            entry.before = page
                .last()
                .map(|(s, _)| tool_chain_tx::signature_to_base58(s))
                .or_else(|| entry.before.clone());
            entry.complete = page.len() < limits.page || stored >= limits.max_per_address;
            store.save_cursor()?;
        }
    }
    Ok(stats)
}
