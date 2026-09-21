//! The durable ledger: settled transactions survive restarts.
//!
//! Holdings are re-read from chain at startup, but lots, cost basis and
//! realized PnL exist nowhere on chain. Every settlement is appended here —
//! durable before the call returns — and *then* applied to the in-memory book,
//! so a restart replays exactly the position history it had.
//!
//! Record layout: `[seq u64][len u32][payload][blake3(seq‖len‖payload)]`.
//! The same recovery rules as the execution journal apply: a torn final record
//! is cut off before anything new is written, and a checksum failure before
//! the tail is corruption, which refuses to open rather than guessing.
//!
//! Records are idempotent by `(signature, wallet)`: settling the same landed
//! transaction twice (a restart that re-tracks an attempt) changes nothing.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use thiserror::Error;
use tool_types::{Pubkey, Side, Signature, Slot, WalletId};

use crate::pnl::PositionBook;
use crate::{WSOL_MINT, WalletEffects};

/// One landed transaction's settled effect on one wallet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettlementRecord {
    /// The wallet.
    pub wallet: WalletId,
    /// The legs this transaction covered: one leg is a trade; several (an
    /// atomic multi-leg transaction) realize the net SOL flow.
    pub legs: Vec<(Pubkey, Side)>,
    /// What the transaction did to the wallet, decoded from chain truth.
    pub effects: WalletEffects,
}

impl SettlementRecord {
    /// The idempotency key.
    #[must_use]
    pub const fn key(&self) -> (Signature, WalletId) {
        (self.effects.signature, self.wallet)
    }

    /// Apply to lots and cost lines. Returns realized PnL and the change in
    /// open positions.
    ///
    /// One leg: a FIFO trade of that leg's mint against the trade value.
    /// Several legs in one transaction: the SOL result is realized now; a
    /// token residual is held at zero cost, so a later sale realizes exactly
    /// its proceeds and the total over both equals the chain's SOL flow.
    pub fn apply(&self, book: &mut PositionBook) -> (i128, i8) {
        let e = &self.effects;
        book.costs(
            e.fee,
            e.tips,
            0,
            i128::from(e.rent_deposits) - i128::from(e.rent_reclaimed),
        );
        if let [(mint, side)] = self.legs.as_slice() {
            let units = e.tokens.get(mint).copied().unwrap_or(0);
            return book.apply_trade(
                self.wallet,
                *mint,
                *side,
                units,
                e.trade_sol_including_wsol(),
                e.slot,
            );
        }
        let sol = e.trade_sol_including_wsol();
        book.realize(sol);
        let mut delta = 0i8;
        for (mint, units) in &e.tokens {
            if *units > 0 && *mint != WSOL_MINT {
                let (_, d) = book.apply_trade(self.wallet, *mint, Side::Buy, *units, 0, e.slot);
                delta = delta.saturating_add(d);
            }
        }
        (sol, delta)
    }
}

/// Rebuild lots, costs and realized PnL from records, once per key.
#[must_use]
pub fn replay<'a>(records: impl IntoIterator<Item = &'a SettlementRecord>) -> PositionBook {
    let mut book = PositionBook::default();
    let mut seen = HashSet::new();
    for r in records {
        if seen.insert(r.key()) {
            r.apply(&mut book);
        }
    }
    book
}

/// Ledger store failures.
#[derive(Debug, Error)]
pub enum StoreError {
    /// The write or the sync failed; the record is **not** committed.
    #[error("ledger io failed (record not committed): {0}")]
    Io(#[from] io::Error),
    /// The file is corrupt before its tail.
    #[error("ledger is corrupt at offset {offset}: {reason}")]
    Corrupt {
        /// Byte offset of the bad record.
        offset: u64,
        /// What was wrong.
        reason: &'static str,
    },
    /// An earlier failed append could not be rolled back, so the file's tail
    /// is unknown: nothing more is appended until a restart rescans it.
    #[error("ledger refuses appends: an earlier failed append could not be rolled back")]
    Poisoned,
}

/// What a scan found.
#[derive(Debug, Default)]
pub struct Loaded {
    /// Valid records, in order (duplicates included, as written).
    pub records: Vec<SettlementRecord>,
    /// Bytes of a torn final record.
    pub torn_tail_bytes: u64,
}

const FRAME: usize = 8 + 4;
const HASH: usize = 32;

/// An append-only, checksummed settlement log on one file.
pub struct LedgerStore {
    file: File,
    path: PathBuf,
    next_seq: u64,
    keys: HashSet<(Signature, WalletId)>,
    poisoned: bool,
    /// Syncs to fail before succeeding again (fault injection in tests).
    #[cfg(test)]
    fail_syncs: u32,
}

impl std::fmt::Debug for LedgerStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LedgerStore")
            .field("path", &self.path)
            .field("records", &self.keys.len())
            .finish_non_exhaustive()
    }
}

impl LedgerStore {
    /// Open (creating if needed), returning the store and what it held.
    /// A torn tail is cut off before anything new is appended.
    ///
    /// # Errors
    /// [`StoreError`] if the file cannot be read or is corrupt before its tail.
    pub fn open(path: impl AsRef<Path>) -> Result<(Self, Loaded), StoreError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let loaded = Self::scan(&path)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&path)?;
        if loaded.torn_tail_bytes > 0 {
            let valid = file.metadata()?.len() - loaded.torn_tail_bytes;
            file.set_len(valid)?;
            file.sync_data()?;
        }
        let store = Self {
            file,
            path,
            next_seq: loaded.records.len() as u64 + 1,
            keys: loaded.records.iter().map(SettlementRecord::key).collect(),
            poisoned: false,
            #[cfg(test)]
            fail_syncs: 0,
        };
        Ok((store, loaded))
    }

    fn sync(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_syncs > 0 {
            self.fail_syncs -= 1;
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "no space left on device",
            ));
        }
        self.file.sync_data()
    }

    /// Append a record, durable before returning. Returns `false`, writing
    /// nothing, when a record with the same key is already stored.
    ///
    /// # Errors
    /// [`StoreError::Io`] if the write or sync failed; nothing is committed.
    pub fn append(&mut self, record: &SettlementRecord) -> Result<bool, StoreError> {
        if self.poisoned {
            return Err(StoreError::Poisoned);
        }
        if self.keys.contains(&record.key()) {
            return Ok(false);
        }
        let payload = encode(record);
        let len = u32::try_from(payload.len()).map_err(|_| StoreError::Corrupt {
            offset: 0,
            reason: "record too large",
        })?;
        let mut bytes = Vec::with_capacity(FRAME + payload.len() + HASH);
        bytes.extend_from_slice(&self.next_seq.to_le_bytes());
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes.extend_from_slice(&payload);
        let hash = blake3::hash(&bytes);
        bytes.extend_from_slice(hash.as_bytes());
        let committed = self.file.metadata()?.len();
        let written = self.file.write_all(&bytes).and_then(|()| self.sync());
        if let Err(e) = written {
            // Nothing uncommitted may stay in the file: a record torn by a
            // full disk, followed by a later append, is corruption before the
            // tail, and the next open refuses the ledger. When even the
            // rollback fails, stop appending.
            let rolled_back = self.file.set_len(committed).and_then(|()| self.sync());
            if rolled_back.is_err() {
                self.poisoned = true;
            }
            return Err(StoreError::Io(e));
        }
        self.next_seq += 1;
        self.keys.insert(record.key());
        Ok(true)
    }

    /// Whether a key is stored.
    #[must_use]
    pub fn contains(&self, key: &(Signature, WalletId)) -> bool {
        self.keys.contains(key)
    }

    /// Records stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether the store is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The backing file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read every valid record.
    ///
    /// # Errors
    /// [`StoreError`] if the file cannot be read, a checksum fails before the
    /// final record, or a checksummed payload does not decode.
    pub fn scan(path: impl AsRef<Path>) -> Result<Loaded, StoreError> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Loaded::default());
        }
        let mut bytes = Vec::new();
        File::open(path)?.read_to_end(&mut bytes)?;
        let mut loaded = Loaded::default();
        let mut offset = 0usize;
        while offset < bytes.len() {
            let remaining = bytes.len() - offset;
            if remaining < FRAME {
                break;
            }
            let len = u32::from_le_bytes(
                bytes[offset + 8..offset + 12]
                    .try_into()
                    .expect("four bytes"),
            ) as usize;
            let total = FRAME + len + HASH;
            if remaining < total {
                break;
            }
            let body = &bytes[offset..offset + FRAME + len];
            if blake3::hash(body).as_bytes() != &bytes[offset + FRAME + len..offset + total] {
                if remaining == total {
                    break;
                }
                return Err(StoreError::Corrupt {
                    offset: offset as u64,
                    reason: "checksum failure before the tail",
                });
            }
            let record = decode(&body[FRAME..]).ok_or(StoreError::Corrupt {
                offset: offset as u64,
                reason: "checksummed record does not decode",
            })?;
            loaded.records.push(record);
            offset += total;
        }
        loaded.torn_tail_bytes = (bytes.len() - offset) as u64;
        Ok(loaded)
    }
}

fn encode(r: &SettlementRecord) -> Vec<u8> {
    let e = &r.effects;
    let mut out = Vec::with_capacity(200 + 33 * r.legs.len() + 48 * e.tokens.len());
    out.push(1); // encoding version
    out.extend_from_slice(&r.wallet.0.to_le_bytes());
    out.push(u8::try_from(r.legs.len()).unwrap_or(u8::MAX));
    for (mint, side) in r.legs.iter().take(usize::from(u8::MAX)) {
        out.extend_from_slice(mint.as_bytes());
        out.push(match side {
            Side::Buy => 0,
            Side::Sell => 1,
        });
    }
    out.extend_from_slice(e.signature.as_bytes());
    out.extend_from_slice(&e.slot.0.to_le_bytes());
    out.push(u8::from(e.failed));
    out.extend_from_slice(&e.sol_delta.to_le_bytes());
    out.extend_from_slice(&e.fee.to_le_bytes());
    out.extend_from_slice(&e.tips.to_le_bytes());
    out.extend_from_slice(&e.rent_deposits.to_le_bytes());
    out.extend_from_slice(&e.rent_reclaimed.to_le_bytes());
    out.extend_from_slice(&e.trade_sol.to_le_bytes());
    out.extend_from_slice(
        &u32::try_from(e.tokens.len())
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    for (mint, delta) in &e.tokens {
        out.extend_from_slice(mint.as_bytes());
        out.extend_from_slice(&delta.to_le_bytes());
    }
    out
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let slice = self.bytes.get(self.at..self.at + N)?;
        self.at += N;
        slice.try_into().ok()
    }
    fn u8(&mut self) -> Option<u8> {
        self.take::<1>().map(|b| b[0])
    }
    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }
    fn u64(&mut self) -> Option<u64> {
        self.take().map(u64::from_le_bytes)
    }
    fn i128(&mut self) -> Option<i128> {
        self.take().map(i128::from_le_bytes)
    }
    fn pubkey(&mut self) -> Option<Pubkey> {
        self.take().map(Pubkey::new)
    }
}

fn decode(bytes: &[u8]) -> Option<SettlementRecord> {
    let mut r = Reader { bytes, at: 0 };
    if r.u8()? != 1 {
        return None;
    }
    let wallet = WalletId(r.u32()?);
    let legs_len = r.u8()?;
    let mut legs = Vec::with_capacity(usize::from(legs_len));
    for _ in 0..legs_len {
        let mint = r.pubkey()?;
        let side = match r.u8()? {
            0 => Side::Buy,
            1 => Side::Sell,
            _ => return None,
        };
        legs.push((mint, side));
    }
    let signature = Signature::new(r.take()?);
    let slot = Slot(r.u64()?);
    let failed = match r.u8()? {
        0 => false,
        1 => true,
        _ => return None,
    };
    let sol_delta = r.i128()?;
    let fee = r.u64()?;
    let tips = r.u64()?;
    let rent_deposits = r.u64()?;
    let rent_reclaimed = r.u64()?;
    let trade_sol = r.i128()?;
    let tokens_len = r.u32()?;
    let mut tokens = std::collections::BTreeMap::new();
    for _ in 0..tokens_len {
        let mint = r.pubkey()?;
        tokens.insert(mint, r.i128()?);
    }
    if r.at != bytes.len() {
        return None;
    }
    Some(SettlementRecord {
        wallet,
        legs,
        effects: WalletEffects {
            signature,
            slot,
            failed,
            sol_delta,
            fee,
            tips,
            rent_deposits,
            rent_reclaimed,
            trade_sol,
            tokens,
        },
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::*;

    const MINT: Pubkey = Pubkey::new([7; 32]);
    const OTHER: Pubkey = Pubkey::new([8; 32]);

    fn temp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tool-ledger-store-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("ledger.bin")
    }

    fn record(sig: u8, side: Side, units: i128, trade_sol: i128) -> SettlementRecord {
        SettlementRecord {
            wallet: WalletId(1),
            legs: vec![(MINT, side)],
            effects: WalletEffects {
                signature: Signature::new([sig; 64]),
                slot: Slot(u64::from(sig)),
                failed: false,
                sol_delta: trade_sol - 5_000,
                fee: 5_000,
                tips: 1_000,
                rent_deposits: if side == Side::Buy { 2_039_280 } else { 0 },
                rent_reclaimed: 0,
                trade_sol,
                tokens: BTreeMap::from([(MINT, units)]),
            },
        }
    }

    #[test]
    fn records_round_trip_through_reopen_and_rebuild_the_same_book() {
        let path = temp("round-trip");
        let records = [
            record(1, Side::Buy, 1_000, -10_000_000),
            record(2, Side::Sell, -400, 6_000_000),
        ];
        {
            let (mut store, loaded) = LedgerStore::open(&path).unwrap();
            assert!(loaded.records.is_empty());
            for r in &records {
                assert!(store.append(r).unwrap());
            }
        }
        let (store, loaded) = LedgerStore::open(&path).unwrap();
        assert_eq!(loaded.records, records);
        assert_eq!(store.len(), 2);
        let marks = BTreeMap::new();
        assert_eq!(
            replay(&loaded.records).report(&marks),
            replay(&records).report(&marks)
        );
        let report = replay(&loaded.records).report(&marks);
        assert_eq!(report.realized, 6_000_000 - 4_000_000);
        assert_eq!((report.fees, report.tips), (10_000, 2_000));
        assert_eq!(report.unpriced.len(), 1, "600 units still held, unpriced");
    }

    #[test]
    fn a_duplicate_settlement_writes_nothing_and_counts_once() {
        let path = temp("duplicate");
        let (mut store, _) = LedgerStore::open(&path).unwrap();
        let r = record(3, Side::Buy, 10, -1_000);
        assert!(store.append(&r).unwrap());
        let size = std::fs::metadata(&path).unwrap().len();
        assert!(!store.append(&r).unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
        assert_eq!(replay([&r, &r]).held(WalletId(1), &MINT), 10);
    }

    #[test]
    fn a_torn_tail_is_cut_off_and_later_records_survive() {
        let path = temp("torn");
        {
            let (mut store, _) = LedgerStore::open(&path).unwrap();
            store.append(&record(1, Side::Buy, 5, -500)).unwrap();
        }
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&[9u8; 17])
            .unwrap();
        {
            let (mut store, loaded) = LedgerStore::open(&path).unwrap();
            assert_eq!((loaded.records.len(), loaded.torn_tail_bytes), (1, 17));
            store.append(&record(2, Side::Buy, 5, -500)).unwrap();
        }
        let loaded = LedgerStore::scan(&path).unwrap();
        assert_eq!((loaded.records.len(), loaded.torn_tail_bytes), (2, 0));
    }

    #[test]
    fn a_failed_append_is_rolled_back_and_the_next_lands_after_the_last_commit() {
        let path = temp("rollback");
        let (mut store, _) = LedgerStore::open(&path).unwrap();
        assert!(
            store
                .append(&record(1, Side::Buy, 100, -1_000_000))
                .unwrap()
        );
        let committed = std::fs::metadata(&path).unwrap().len();
        store.fail_syncs = 1;
        let sell = record(2, Side::Sell, -100, 1_100_000);
        assert!(matches!(store.append(&sell), Err(StoreError::Io(_))));
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            committed,
            "nothing uncommitted stays in the file"
        );
        assert!(
            store.append(&sell).unwrap(),
            "the key was not consumed by the failed append"
        );
        drop(store);
        let (_, loaded) = LedgerStore::open(&path).unwrap();
        assert_eq!(loaded.torn_tail_bytes, 0);
        assert_eq!(loaded.records.len(), 2, "each settlement exactly once");
    }

    #[test]
    fn a_store_that_cannot_roll_back_refuses_further_appends() {
        let path = temp("poisoned");
        let (mut store, _) = LedgerStore::open(&path).unwrap();
        store.fail_syncs = 2;
        assert!(matches!(
            store.append(&record(1, Side::Buy, 100, -1_000_000)),
            Err(StoreError::Io(_))
        ));
        assert!(matches!(
            store.append(&record(2, Side::Buy, 100, -1_000_000)),
            Err(StoreError::Poisoned)
        ));
    }

    #[test]
    fn corruption_before_the_tail_refuses_to_open() {
        let path = temp("corrupt");
        {
            let (mut store, _) = LedgerStore::open(&path).unwrap();
            store.append(&record(1, Side::Buy, 5, -500)).unwrap();
            store.append(&record(2, Side::Buy, 5, -500)).unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[20] ^= 0x55;
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            LedgerStore::open(&path),
            Err(StoreError::Corrupt { offset: 0, .. })
        ));
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "left untouched");
    }

    #[test]
    fn several_legs_realize_the_sol_flow_and_hold_residuals_at_zero_cost() {
        let r = SettlementRecord {
            wallet: WalletId(2),
            legs: vec![(MINT, Side::Buy), (MINT, Side::Sell)],
            effects: WalletEffects {
                signature: Signature::new([4; 64]),
                slot: Slot(9),
                failed: false,
                sol_delta: 70_000,
                fee: 5_000,
                tips: 25_000,
                rent_deposits: 0,
                rent_reclaimed: 0,
                trade_sol: 100_000,
                tokens: BTreeMap::from([(OTHER, 3), (WSOL_MINT, 0)]),
            },
        };
        let mut book = PositionBook::default();
        assert_eq!(r.apply(&mut book), (100_000, 1));
        let report = book.report(&BTreeMap::new());
        assert_eq!(report.realized, 100_000, "the arbitrage result is realized");
        assert_eq!(report.net_realized, 100_000 - 30_000);
        assert_eq!(book.position(WalletId(2), &OTHER), Some((3, 0, Slot(9))));
    }

    proptest! {
        /// Replay is idempotent and order-preserving: any interleaving of
        /// duplicates yields the book of the unique sequence, and the store
        /// returns exactly what was appended.
        #[test]
        fn replay_is_idempotent_under_duplicates(
            steps in proptest::collection::vec((1u8..40, any::<bool>(), 1i128..1_000_000, 1i128..1_000_000_000), 1..25),
            dup_every in 1usize..5,
        ) {
            let mut unique = Vec::new();
            let mut held = 0i128;
            let mut used = HashSet::new();
            for (sig, buy, units, sol) in steps {
                if !used.insert(sig) { continue; }
                let r = if buy || held == 0 {
                    held += units;
                    record(sig, Side::Buy, units, -sol)
                } else {
                    let sell = units.min(held);
                    held -= sell;
                    record(sig, Side::Sell, -sell, sol)
                };
                unique.push(r);
            }
            let mut noisy = Vec::new();
            for (i, r) in unique.iter().enumerate() {
                noisy.push(r.clone());
                if i % dup_every == 0 { noisy.push(r.clone()); }
            }
            let marks = BTreeMap::new();
            prop_assert_eq!(replay(&noisy).report(&marks), replay(&unique).report(&marks));
            prop_assert_eq!(replay(&unique).held(WalletId(1), &MINT), held.unsigned_abs());

            let path = temp("prop");
            let (mut store, _) = LedgerStore::open(&path).unwrap();
            for r in &noisy { store.append(r).unwrap(); }
            drop(store);
            let (_, loaded) = LedgerStore::open(&path).unwrap();
            prop_assert_eq!(loaded.records, unique);
        }
    }
}
