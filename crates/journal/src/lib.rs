//! The write-ahead journal of execution attempts.
//!
//! One rule gives this crate its reason to exist: **a record is durable before
//! the append call returns**, so a crash can never leave a signature in the
//! world that no record describes (ADR-007).
//!
//! Each attempt of an intent moves through records in a fixed order:
//!
//! ```text
//! Planned ──► Signed ──► Submitted* ──► Terminal
//!    └──────────────────────────────────► Terminal   (rejected / never signed)
//! ```
//!
//! The journal enforces that order, so the lifecycle's safety rules are held
//! by the durable log itself:
//! - an intent's attempt 0 may be planned once — a trigger delivered twice
//!   cannot become two trades;
//! - attempt *n + 1* may only be planned after attempt *n* is terminal — a
//!   second signature cannot exist while the first may still land;
//! - nothing is signed before it is planned, and nothing is submitted before
//!   it is signed.
//!
//! # What is and is not proven here
//!
//! The tests prove that `sync` is called before `append` returns, that a
//! failed sync is not treated as committed, that ordering rules hold across
//! reopening, and that torn tails are discarded. They do **not** prove
//! power-loss durability, which needs hardware-level fault injection.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use thiserror::Error;
use tool_types::IntentId;

/// Flushes a file to durable storage. Injectable so tests can observe
/// ordering and simulate failure.
pub trait Syncer: Send + Sync {
    /// Make everything written to `file` durable.
    ///
    /// # Errors
    /// The underlying I/O error.
    fn sync(&self, file: &File) -> io::Result<()>;
}

/// The production syncer: `fdatasync`/`fsync` via `File::sync_data`.
#[derive(Debug, Default, Clone, Copy)]
pub struct FileSyncer;

impl Syncer for FileSyncer {
    fn sync(&self, file: &File) -> io::Result<()> {
        file.sync_data()
    }
}

impl<S: Syncer + ?Sized> Syncer for &S {
    fn sync(&self, file: &File) -> io::Result<()> {
        (**self).sync(file)
    }
}

/// Which step of an attempt a record describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecordKind {
    /// The attempt's plan, written before signing.
    Planned,
    /// The signed bytes, written before any submission.
    Signed,
    /// A submission receipt; may repeat (rebroadcasts, several routes).
    Submitted,
    /// The terminal outcome.
    Terminal,
}

impl RecordKind {
    const fn byte(self) -> u8 {
        match self {
            Self::Planned => 1,
            Self::Signed => 2,
            Self::Submitted => 3,
            Self::Terminal => 4,
        }
    }

    const fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::Planned),
            2 => Some(Self::Signed),
            3 => Some(Self::Submitted),
            4 => Some(Self::Terminal),
            _ => None,
        }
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
    /// Which step.
    pub kind: RecordKind,
    /// Opaque bytes. The pipeline decides the encoding.
    pub payload: Vec<u8>,
}

/// Journal failures.
#[derive(Debug, Error)]
pub enum JournalError {
    /// The record would break the attempt ordering rules.
    #[error("intent {intent} attempt {attempt}: {reason}")]
    OutOfOrder {
        /// The intent.
        intent: String,
        /// The attempt.
        attempt: u32,
        /// Which rule.
        reason: &'static str,
    },
    /// The write or the sync failed. The record is **not** committed.
    #[error("journal io failed (record not committed): {0}")]
    Io(#[from] io::Error),
    /// A record could not be parsed.
    #[error("journal is corrupt at offset {offset}: {reason}")]
    Corrupt {
        /// Byte offset where parsing stopped.
        offset: u64,
        /// What was wrong.
        reason: &'static str,
    },
    /// An earlier failed append could not be rolled back, so the file's tail
    /// is unknown: nothing more is appended until a restart rescans it.
    #[error("journal refuses appends: an earlier failed append could not be rolled back")]
    Poisoned,
}

/// Result of scanning a journal file.
#[derive(Debug, Default)]
pub struct Recovery {
    /// Records that parsed and passed their checksum.
    pub records: Vec<JournalRecord>,
    /// Bytes at the tail that did not form a complete, valid record: the
    /// process died mid-write. The partial record is discarded, never guessed.
    pub torn_tail_bytes: u64,
}

/// What the journal knows about one attempt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AttemptProgress {
    /// Planned.
    pub planned: bool,
    /// Signed.
    pub signed: bool,
    /// Submission records written.
    pub submissions: u32,
    /// Terminal.
    pub terminal: bool,
}

const HEADER_LEN: usize = 8 + 32 + 4 + 1 + 4; // seq, intent, attempt, kind, payload len
const HASH_LEN: usize = 32;

/// An append-only journal on a single file.
pub struct FileJournal<S: Syncer> {
    file: File,
    path: PathBuf,
    syncer: S,
    next_seq: u64,
    attempts: HashMap<(IntentId, u32), AttemptProgress>,
    latest: HashMap<IntentId, u32>,
    discarded_tail_bytes: u64,
    poisoned: bool,
}

impl<S: Syncer> FileJournal<S> {
    /// Open (creating if needed) and replay the existing records, so ordering
    /// is enforced against everything written before a restart.
    ///
    /// A torn tail — the partial record of a write the process died in — is
    /// cut off before anything new is appended. Appending after it instead
    /// would hide every later record from the next restart's scan, which
    /// stops at the first unreadable byte.
    ///
    /// # Errors
    /// [`JournalError`] if the file cannot be read, is corrupt before its
    /// tail, or holds records that break the ordering rules (which would mean
    /// corruption or tampering).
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
        if recovery.torn_tail_bytes > 0 {
            let valid = file.metadata()?.len() - recovery.torn_tail_bytes;
            file.set_len(valid)?;
            syncer.sync(&file)?;
        }
        let mut journal = Self {
            file,
            path,
            syncer,
            next_seq: 1,
            attempts: HashMap::new(),
            latest: HashMap::new(),
            discarded_tail_bytes: recovery.torn_tail_bytes,
            poisoned: false,
        };
        for record in &recovery.records {
            journal.admit(&record.intent_id, record.attempt, record.kind)?;
            journal.next_seq = record.seq + 1;
        }
        Ok(journal)
    }

    fn out_of_order(intent: &IntentId, attempt: u32, reason: &'static str) -> JournalError {
        JournalError::OutOfOrder {
            intent: intent.to_hex(),
            attempt,
            reason,
        }
    }

    /// Check the ordering rules and update the in-memory view.
    fn admit(
        &mut self,
        intent: &IntentId,
        attempt: u32,
        kind: RecordKind,
    ) -> Result<(), JournalError> {
        let progress = self
            .attempts
            .get(&(*intent, attempt))
            .copied()
            .unwrap_or_default();
        let mut next = progress;
        match kind {
            RecordKind::Planned => {
                if progress.planned {
                    return Err(Self::out_of_order(intent, attempt, "already planned"));
                }
                match (attempt, self.latest.get(intent)) {
                    (0, None) => {}
                    (0, Some(_)) => {
                        return Err(Self::out_of_order(
                            intent,
                            attempt,
                            "intent already journaled",
                        ));
                    }
                    (n, Some(&latest)) if latest + 1 == n => {
                        let previous = self
                            .attempts
                            .get(&(*intent, latest))
                            .copied()
                            .unwrap_or_default();
                        if !previous.terminal {
                            return Err(Self::out_of_order(
                                intent,
                                attempt,
                                "previous attempt is not terminal",
                            ));
                        }
                    }
                    _ => {
                        return Err(Self::out_of_order(
                            intent,
                            attempt,
                            "attempts must be consecutive",
                        ));
                    }
                }
                next.planned = true;
                self.latest.insert(*intent, attempt);
            }
            RecordKind::Signed => {
                if !progress.planned || progress.signed || progress.terminal {
                    return Err(Self::out_of_order(
                        intent,
                        attempt,
                        "signing requires a live plan, once",
                    ));
                }
                next.signed = true;
            }
            RecordKind::Submitted => {
                if !progress.signed || progress.terminal {
                    return Err(Self::out_of_order(
                        intent,
                        attempt,
                        "submission requires signed, non-terminal",
                    ));
                }
                next.submissions = next.submissions.saturating_add(1);
            }
            RecordKind::Terminal => {
                if !progress.planned || progress.terminal {
                    return Err(Self::out_of_order(
                        intent,
                        attempt,
                        "terminal requires a plan, once",
                    ));
                }
                next.terminal = true;
            }
        }
        self.attempts.insert((*intent, attempt), next);
        Ok(())
    }

    /// Append a record, returning its sequence number once it is durable.
    ///
    /// # Errors
    /// [`JournalError::OutOfOrder`] if the record breaks the ordering rules,
    /// or [`JournalError::Io`] if the write or sync failed; in either case
    /// nothing is committed.
    pub fn append(
        &mut self,
        intent_id: IntentId,
        attempt: u32,
        kind: RecordKind,
        payload: &[u8],
    ) -> Result<u64, JournalError> {
        if self.poisoned {
            return Err(JournalError::Poisoned);
        }
        // Check against a copy first: the view only changes once durable.
        let saved = (self.attempts.clone(), self.latest.clone());
        self.admit(&intent_id, attempt, kind)?;
        let (attempts_after, latest_after) = (self.attempts.clone(), self.latest.clone());
        (self.attempts, self.latest) = saved;

        let seq = self.next_seq;
        let payload_len = u32::try_from(payload.len()).map_err(|_| JournalError::Corrupt {
            offset: 0,
            reason: "payload too large",
        })?;
        let mut bytes = Vec::with_capacity(HEADER_LEN + payload.len() + HASH_LEN);
        bytes.extend_from_slice(&seq.to_le_bytes());
        bytes.extend_from_slice(intent_id.as_bytes());
        bytes.extend_from_slice(&attempt.to_le_bytes());
        bytes.push(kind.byte());
        bytes.extend_from_slice(&payload_len.to_le_bytes());
        bytes.extend_from_slice(payload);
        let hash = blake3::hash(&bytes);
        bytes.extend_from_slice(hash.as_bytes());

        let committed = self.file.metadata()?.len();
        // Durability before return: the entire point of the crate.
        let written = self
            .file
            .write_all(&bytes)
            .and_then(|()| self.syncer.sync(&self.file));
        if let Err(e) = written {
            // Nothing uncommitted may stay in the file (a full disk, a failed
            // sync): a later append would follow it with a duplicate sequence
            // number, or behind a torn record the next open refuses as
            // corruption. When even the rollback fails, stop appending.
            let rolled_back = self
                .file
                .set_len(committed)
                .and_then(|()| self.syncer.sync(&self.file));
            if rolled_back.is_err() {
                self.poisoned = true;
            }
            return Err(JournalError::Io(e));
        }

        self.next_seq += 1;
        self.attempts = attempts_after;
        self.latest = latest_after;
        Ok(seq)
    }

    /// Whether an intent has any journaled attempt.
    #[must_use]
    pub fn contains(&self, intent_id: &IntentId) -> bool {
        self.latest.contains_key(intent_id)
    }

    /// Progress of one attempt.
    #[must_use]
    pub fn progress(&self, intent_id: &IntentId, attempt: u32) -> AttemptProgress {
        self.attempts
            .get(&(*intent_id, attempt))
            .copied()
            .unwrap_or_default()
    }

    /// Attempts that are planned but not terminal, for restart recovery.
    #[must_use]
    pub fn open_attempts(&self) -> Vec<(IntentId, u32, AttemptProgress)> {
        let mut out: Vec<_> = self
            .attempts
            .iter()
            .filter(|(_, p)| p.planned && !p.terminal)
            .map(|((i, a), p)| (*i, *a, *p))
            .collect();
        out.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()).then(a.1.cmp(&b.1)));
        out
    }

    /// How many intents are journaled.
    #[must_use]
    pub fn len(&self) -> usize {
        self.latest.len()
    }

    /// Whether the journal is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.latest.is_empty()
    }

    /// The file backing this journal.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Bytes of a torn tail cut off when this journal was opened (0 when the
    /// file ended on a complete record). Non-zero means the previous process
    /// died mid-append; worth an operator's attention, not a failure.
    #[must_use]
    pub const fn discarded_tail_bytes(&self) -> u64 {
        self.discarded_tail_bytes
    }

    /// Read every valid record from a journal file.
    ///
    /// # Errors
    /// [`JournalError::Io`] if the file cannot be read, or
    /// [`JournalError::Corrupt`] for a checksummed record with an unknown kind,
    /// or a checksum failure anywhere but the final record.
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
                u32::from_le_bytes([header[45], header[46], header[47], header[48]]) as usize;
            let total = HEADER_LEN + payload_len + HASH_LEN;
            if remaining < total {
                break;
            }
            let record_bytes = &bytes[offset..offset + HEADER_LEN + payload_len];
            let stored_hash = &bytes[offset + HEADER_LEN + payload_len..offset + total];
            if blake3::hash(record_bytes).as_bytes() != stored_hash {
                // The last record: a write that never completed (a torn
                // tail). Anything before the last record was durable before
                // the next append began, so a failure there is corruption,
                // and truncating would destroy the valid records after it.
                if remaining == total {
                    break;
                }
                return Err(JournalError::Corrupt {
                    offset: offset as u64,
                    reason: "checksum failure before the tail",
                });
            }
            let kind = RecordKind::from_byte(header[44]).ok_or(JournalError::Corrupt {
                offset: offset as u64,
                reason: "unknown record kind",
            })?;
            let mut seq = [0u8; 8];
            seq.copy_from_slice(&header[0..8]);
            let mut intent = [0u8; 32];
            intent.copy_from_slice(&header[8..40]);
            let mut attempt = [0u8; 4];
            attempt.copy_from_slice(&header[40..44]);
            recovery.records.push(JournalRecord {
                seq: u64::from_le_bytes(seq),
                intent_id: IntentId::from_bytes(intent),
                attempt: u32::from_le_bytes(attempt),
                kind,
                payload: bytes[offset + HEADER_LEN..offset + HEADER_LEN + payload_len].to_vec(),
            });
            offset += total;
        }
        recovery.torn_tail_bytes = (bytes.len() - offset) as u64;
        Ok(recovery)
    }
}
