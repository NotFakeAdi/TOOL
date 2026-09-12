//! The write-ahead journal.
//!
//! One rule gives this crate its reason to exist: **a record is durable before
//! the append call returns**, so a crash can never leave a signature in the
//! world that no record describes (ADR-007).
//!
//! The second rule is idempotency: an intent id may be journaled once. A
//! trigger delivered twice therefore cannot become two trades.
//!
//! # What is and is not proven here
//!
//! The tests prove that `sync` is called before `append` returns, that a
//! failed sync is *not* treated as committed, and that records survive
//! reopening. They do **not** prove power-loss durability, which needs
//! hardware-level fault injection and is listed as unproven in the Phase 0
//! report.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use thiserror::Error;
use tool_types::IntentId;

/// Flushes a file to durable storage.
///
/// Injectable so tests can observe ordering and simulate failure.
pub trait Syncer: Send + Sync {
    /// Force file contents to storage.
    ///
    /// # Errors
    /// Whatever the underlying filesystem reports.
    fn sync(&self, file: &File) -> io::Result<()>;
}

/// The real syncer: `fsync` on the data.
#[derive(Clone, Copy, Debug, Default)]
pub struct FileSyncer;

impl Syncer for FileSyncer {
    fn sync(&self, file: &File) -> io::Result<()> {
        file.sync_data()
    }
}

/// A shared reference to a syncer is itself a syncer, so a test can hand the
/// journal `&spy` and keep observing the original.
impl<S: Syncer + ?Sized> Syncer for &S {
    fn sync(&self, file: &File) -> io::Result<()> {
        (**self).sync(file)
    }
}

/// One journal record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalRecord {
    /// Monotonic sequence number, starting at 1.
    pub seq: u64,
    /// The intent this record belongs to.
    pub intent_id: IntentId,
    /// Which attempt for that intent, starting at 0.
    pub attempt: u32,
    /// Opaque plan bytes. The pipeline decides the encoding.
    pub payload: Vec<u8>,
}

/// Journal failures.
#[derive(Debug, Error)]
pub enum JournalError {
    /// This intent has already been journaled.
    #[error("intent {0} is already journaled; refusing to write a second record")]
    DuplicateIntent(String),
    /// The write or the sync failed. The record is **not** committed.
    #[error("journal io failed (record not committed): {0}")]
    Io(#[from] io::Error),
    /// A record header was unreadable.
    #[error("journal is corrupt at offset {offset}: {reason}")]
    Corrupt {
        /// Byte offset where parsing stopped.
        offset: u64,
        /// What was wrong.
        reason: &'static str,
    },
}

/// Result of scanning a journal file.
#[derive(Debug, Default)]
pub struct Recovery {
    /// Records that parsed and passed their checksum.
    pub records: Vec<JournalRecord>,
    /// Bytes at the tail that did not form a complete, valid record.
    ///
    /// A non-zero value means the process died mid-write. The partial record
    /// is discarded, never guessed at.
    pub torn_tail_bytes: u64,
}

const HEADER_LEN: usize = 8 + 32 + 4 + 4; // seq, intent, attempt, payload len
const HASH_LEN: usize = 32;

/// An append-only journal on a single file.
pub struct FileJournal<S: Syncer> {
    file: File,
    path: PathBuf,
    syncer: S,
    next_seq: u64,
    seen: HashSet<IntentId>,
}

impl<S: Syncer> FileJournal<S> {
    /// Open (creating if needed) and replay the existing records.
    ///
    /// Replaying on open is what makes restart safe: the set of already
    /// journaled intents is rebuilt before anything new can be written.
    ///
    /// # Errors
    /// [`JournalError`] if the file cannot be opened or read.
    pub fn open(path: impl AsRef<Path>, syncer: S) -> Result<Self, JournalError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let recovery = Self::scan(&path)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&path)?;
        let next_seq = recovery.records.last().map_or(1, |r| r.seq + 1);
        let seen = recovery.records.iter().map(|r| r.intent_id).collect();
        Ok(Self {
            file,
            path,
            syncer,
            next_seq,
            seen,
        })
    }

    /// Append a record, returning its sequence number once it is durable.
    ///
    /// # Errors
    /// [`JournalError::DuplicateIntent`] if this intent was already journaled,
    /// or [`JournalError::Io`] if the write or sync failed. In the failure case
    /// the intent is **not** recorded as seen, so the caller may retry without
    /// having consumed the id.
    pub fn append(
        &mut self,
        intent_id: IntentId,
        attempt: u32,
        payload: &[u8],
    ) -> Result<u64, JournalError> {
        if self.seen.contains(&intent_id) {
            return Err(JournalError::DuplicateIntent(intent_id.to_hex()));
        }

        let seq = self.next_seq;
        let payload_len = u32::try_from(payload.len()).map_err(|_| JournalError::Corrupt {
            offset: 0,
            reason: "payload too large",
        })?;

        let mut bytes = Vec::with_capacity(HEADER_LEN + payload.len() + HASH_LEN);
        bytes.extend_from_slice(&seq.to_le_bytes());
        bytes.extend_from_slice(intent_id.as_bytes());
        bytes.extend_from_slice(&attempt.to_le_bytes());
        bytes.extend_from_slice(&payload_len.to_le_bytes());
        bytes.extend_from_slice(payload);
        let hash = blake3::hash(&bytes);
        bytes.extend_from_slice(hash.as_bytes());

        self.file.write_all(&bytes)?;
        // Durability before return. This ordering is the entire point of the
        // crate, and `append_syncs_before_returning` is the test that holds it.
        self.syncer.sync(&self.file)?;

        self.next_seq += 1;
        self.seen.insert(intent_id);
        Ok(seq)
    }

    /// Whether an intent has a journal record.
    #[must_use]
    pub fn contains(&self, intent_id: &IntentId) -> bool {
        self.seen.contains(intent_id)
    }

    /// How many intents are journaled.
    #[must_use]
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// Whether the journal is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// The file backing this journal.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read every valid record from a journal file.
    ///
    /// # Errors
    /// [`JournalError::Io`] if the file cannot be read.
    pub fn scan(path: impl AsRef<Path>) -> Result<Recovery, JournalError> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Recovery::default());
        }
        let mut bytes = Vec::new();
        File::open(path)?.read_to_end(&mut bytes)?;

        let mut recovery = Recovery::default();
        let mut offset = 0usize;
        while offset < bytes.len() {
            let remaining = bytes.len() - offset;
            if remaining < HEADER_LEN {
                break;
            }
            let header = &bytes[offset..offset + HEADER_LEN];
            let payload_len =
                u32::from_le_bytes([header[44], header[45], header[46], header[47]]) as usize;
            let total = HEADER_LEN + payload_len + HASH_LEN;
            if remaining < total {
                break;
            }

            let record_bytes = &bytes[offset..offset + HEADER_LEN + payload_len];
            let stored_hash = &bytes[offset + HEADER_LEN + payload_len..offset + total];
            if blake3::hash(record_bytes).as_bytes() != stored_hash {
                break; // torn or corrupt: stop, do not guess
            }

            let mut seq_bytes = [0u8; 8];
            seq_bytes.copy_from_slice(&header[0..8]);
            let mut intent_bytes = [0u8; 32];
            intent_bytes.copy_from_slice(&header[8..40]);
            let mut attempt_bytes = [0u8; 4];
            attempt_bytes.copy_from_slice(&header[40..44]);

            recovery.records.push(JournalRecord {
                seq: u64::from_le_bytes(seq_bytes),
                intent_id: IntentId::from_bytes(intent_bytes),
                attempt: u32::from_le_bytes(attempt_bytes),
                payload: bytes[offset + HEADER_LEN..offset + HEADER_LEN + payload_len].to_vec(),
            });
            offset += total;
        }
        recovery.torn_tail_bytes = (bytes.len() - offset) as u64;
        Ok(recovery)
    }
}
