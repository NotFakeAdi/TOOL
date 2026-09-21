//! Recording and replaying a live stream, byte-for-byte.
//!
//! Recordings are the input to every deterministic test in later phases, so
//! the format is **full fidelity**: no truncation, no rounding, hex for every
//! byte array. A recording round-trips to identical [`IngestEvent`]s, and
//! `recording_round_trips_every_event_kind` is the test that holds it.
//!
//! The format is JSON Lines: one event per line, append-only, so a recording
//! can be tailed and truncated safely and a partial last line is simply
//! dropped rather than corrupting the file.
//!
//! Recordings cover what a *source* produces (accounts, transactions, slots,
//! block meta). Already-decoded market events come from the hand-written
//! fixture format in [`crate::replay`] instead, because only adapters can
//! produce them and adapters do not exist until Phase 2.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tool_types::{Certainty, Pubkey, Signature, Slot};

use crate::{AccountUpdate, IngestEvent, TransactionView};

/// Recording failures.
#[derive(Debug, Error)]
pub enum RecordError {
    /// The file could not be read or written.
    #[error("recording io failed: {0}")]
    Io(#[from] std::io::Error),
    /// A line could not be parsed.
    #[error("recording line {line} is malformed: {reason}")]
    Malformed {
        /// 1-based line number.
        line: usize,
        /// What went wrong.
        reason: String,
    },
    /// A hex field was not the expected length.
    #[error("expected {expected} bytes of hex, got {got}")]
    BadHexLength {
        /// Bytes expected.
        expected: usize,
        /// Bytes decoded.
        got: usize,
    },
    /// A hex field contained a non-hex character.
    #[error("invalid hex character '{0}'")]
    BadHexChar(char),
    /// A full transaction could not be rendered or converted back.
    #[error("full transaction: {0}")]
    Transaction(#[from] tool_chain_tx::ChainTxError),
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn from_hex(text: &str) -> Result<Vec<u8>, RecordError> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::with_capacity(chars.len() / 2);
    for pair in chars.chunks(2) {
        let mut value = 0u8;
        for (index, character) in pair.iter().enumerate() {
            let digit = character
                .to_digit(16)
                .ok_or(RecordError::BadHexChar(*character))?;
            let digit = u8::try_from(digit).unwrap_or(0);
            value = if index == 0 {
                digit << 4
            } else {
                value | digit
            };
        }
        out.push(value);
    }
    Ok(out)
}

fn fixed<const N: usize>(text: &str) -> Result<[u8; N], RecordError> {
    let bytes = from_hex(text)?;
    <[u8; N]>::try_from(bytes.as_slice()).map_err(|_| RecordError::BadHexLength {
        expected: N,
        got: text.len() / 2,
    })
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireCertainty {
    Unconfirmed,
    Processed,
    Confirmed,
    Finalized,
}

impl From<Certainty> for WireCertainty {
    fn from(value: Certainty) -> Self {
        match value {
            Certainty::Unconfirmed => Self::Unconfirmed,
            Certainty::Processed => Self::Processed,
            Certainty::Confirmed => Self::Confirmed,
            Certainty::Finalized => Self::Finalized,
        }
    }
}

impl From<WireCertainty> for Certainty {
    fn from(value: WireCertainty) -> Self {
        match value {
            WireCertainty::Unconfirmed => Self::Unconfirmed,
            WireCertainty::Processed => Self::Processed,
            WireCertainty::Confirmed => Self::Confirmed,
            WireCertainty::Finalized => Self::Finalized,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum WireEvent {
    Account {
        pubkey: String,
        owner: String,
        lamports: u64,
        data: String,
        slot: u64,
        write_version: u64,
        executable: bool,
        certainty: WireCertainty,
    },
    Transaction {
        signature: String,
        slot: u64,
        index: u64,
        is_vote: bool,
        failed: bool,
        account_keys: Vec<String>,
        instruction_count: usize,
        certainty: WireCertainty,
        /// The full transaction in `getTransaction` shape, when present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        full: Option<serde_json::Value>,
    },
    Slot {
        slot: u64,
    },
    BlockMeta {
        slot: u64,
        block_height: u64,
        blockhash: String,
    },
}

impl WireEvent {
    fn encode(event: &IngestEvent) -> Result<Option<Self>, RecordError> {
        match event {
            IngestEvent::Account(update) => Ok(Some(Self::Account {
                pubkey: to_hex(update.pubkey.as_bytes()),
                owner: to_hex(update.owner.as_bytes()),
                lamports: update.lamports,
                data: to_hex(&update.data),
                slot: update.slot.0,
                write_version: update.write_version,
                executable: update.executable,
                certainty: update.certainty.into(),
            })),
            IngestEvent::Transaction(view) => Ok(Some(Self::Transaction {
                signature: to_hex(view.signature.as_bytes()),
                slot: view.slot.0,
                index: view.index,
                is_vote: view.is_vote,
                failed: view.failed,
                account_keys: view
                    .account_keys
                    .iter()
                    .map(|k| to_hex(k.as_bytes()))
                    .collect(),
                instruction_count: view.instruction_count,
                certainty: view.certainty.into(),
                full: view
                    .transaction
                    .as_deref()
                    .map(tool_chain_tx::rpc::to_get_transaction)
                    .transpose()?,
            })),
            IngestEvent::Slot { slot } => Ok(Some(Self::Slot { slot: slot.0 })),
            IngestEvent::BlockMeta {
                slot,
                block_height,
                blockhash,
            } => Ok(Some(Self::BlockMeta {
                slot: slot.0,
                block_height: *block_height,
                blockhash: to_hex(blockhash),
            })),
            // Decoded market events are adapter output, not source output.
            IngestEvent::Market(_) => Ok(None),
        }
    }

    fn decode(self) -> Result<IngestEvent, RecordError> {
        match self {
            Self::Account {
                pubkey,
                owner,
                lamports,
                data,
                slot,
                write_version,
                executable,
                certainty,
            } => Ok(IngestEvent::Account(AccountUpdate {
                pubkey: Pubkey::new(fixed::<32>(&pubkey)?),
                owner: Pubkey::new(fixed::<32>(&owner)?),
                lamports,
                data: Arc::from(from_hex(&data)?.into_boxed_slice()),
                slot: Slot(slot),
                write_version,
                executable,
                certainty: certainty.into(),
            })),
            Self::Transaction {
                signature,
                slot,
                index,
                is_vote,
                failed,
                account_keys,
                instruction_count,
                certainty,
                full,
            } => {
                let signature_hex = signature.clone();
                let transaction = full
                    .map(|doc| {
                        let sig = Signature::new(fixed::<64>(&signature_hex)?);
                        tool_chain_tx::rpc::from_get_transaction(
                            &tool_chain_tx::signature_to_base58(&sig),
                            &doc,
                        )
                        .map(Arc::new)
                        .map_err(RecordError::from)
                    })
                    .transpose()?;
                let mut keys = Vec::with_capacity(account_keys.len());
                for key in &account_keys {
                    keys.push(Pubkey::new(fixed::<32>(key)?));
                }
                Ok(IngestEvent::Transaction(TransactionView {
                    signature: Signature::new(fixed::<64>(&signature)?),
                    slot: Slot(slot),
                    index,
                    is_vote,
                    failed,
                    account_keys: keys,
                    instruction_count,
                    certainty: certainty.into(),
                    transaction,
                }))
            }
            Self::Slot { slot } => Ok(IngestEvent::Slot { slot: Slot(slot) }),
            Self::BlockMeta {
                slot,
                block_height,
                blockhash,
            } => Ok(IngestEvent::BlockMeta {
                slot: Slot(slot),
                block_height,
                blockhash: fixed::<32>(&blockhash)?,
            }),
        }
    }
}

/// Appends events to a recording file.
///
/// Recordings are **bounded by intent**: a named scenario, stopped
/// deliberately. Continuous capture would outgrow the host's storage
/// (`docs/18-environment.md` §2.1).
#[derive(Debug)]
pub struct Recorder {
    writer: BufWriter<File>,
    written: u64,
    skipped: u64,
}

impl Recorder {
    /// Create or truncate a recording at `path`.
    ///
    /// # Errors
    /// [`RecordError::Io`] if the file cannot be created.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, RecordError> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        Ok(Self {
            writer: BufWriter::new(file),
            written: 0,
            skipped: 0,
        })
    }

    /// Open a recording for appending, creating it if needed. A torn final
    /// line (a process that died mid-write) is cut off first, so the next
    /// event starts on its own line instead of fusing with the fragment into
    /// one malformed line that would fail every later load.
    ///
    /// # Errors
    /// [`RecordError::Io`] if the file cannot be opened, read or truncated.
    pub fn append(path: impl AsRef<Path>) -> Result<Self, RecordError> {
        let path = path.as_ref();
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)?;
        let len = file.metadata()?.len();
        if len > 0 {
            let bytes = std::fs::read(path)?;
            let keep = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1) as u64;
            if keep < len {
                file.set_len(keep)?;
                file.sync_data()?;
            }
        }
        Ok(Self {
            writer: BufWriter::new(file),
            written: 0,
            skipped: 0,
        })
    }

    /// Flush buffered events and make them durable, keeping the recorder open.
    ///
    /// # Errors
    /// [`RecordError::Io`] if flushing or syncing fails.
    pub fn sync(&mut self) -> Result<(), RecordError> {
        self.writer.flush()?;
        self.writer.get_ref().sync_data()?;
        Ok(())
    }

    /// Append one event.
    ///
    /// Events that a source cannot produce (decoded market events) are skipped
    /// and counted rather than silently written in a lossy form.
    ///
    /// # Errors
    /// [`RecordError`] if serialization or writing fails.
    pub fn push(&mut self, event: &IngestEvent) -> Result<(), RecordError> {
        let Some(wire) = WireEvent::encode(event)? else {
            self.skipped += 1;
            return Ok(());
        };
        let line = serde_json::to_string(&wire).map_err(|e| RecordError::Malformed {
            line: 0,
            reason: e.to_string(),
        })?;
        self.writer.write_all(line.as_bytes())?;
        self.writer.write_all(b"\n")?;
        self.written += 1;
        Ok(())
    }

    /// Flush to disk.
    ///
    /// # Errors
    /// [`RecordError::Io`] if flushing fails.
    pub fn finish(mut self) -> Result<u64, RecordError> {
        self.writer.flush()?;
        Ok(self.written)
    }

    /// How many events were written.
    #[must_use]
    pub const fn written(&self) -> u64 {
        self.written
    }

    /// How many events were skipped as unrecordable.
    #[must_use]
    pub const fn skipped(&self) -> u64 {
        self.skipped
    }
}

/// A recording loaded from disk.
#[derive(Debug, Default)]
pub struct Recording {
    /// The events, in recorded order.
    pub events: Vec<IngestEvent>,
    /// A trailing partial line, if the recording was cut mid-write.
    pub partial_tail: bool,
}

impl Recording {
    /// Load a recording.
    ///
    /// A truncated final line is reported via [`Recording::partial_tail`]
    /// rather than failing the load: a recording cut short is still useful.
    ///
    /// # Errors
    /// [`RecordError`] if the file cannot be read or a complete line is
    /// malformed.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, RecordError> {
        let reader = BufReader::new(File::open(path)?);
        let mut events = Vec::new();
        let mut partial_tail = false;
        let mut lines = reader.lines().enumerate().peekable();

        while let Some((index, line)) = lines.next() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<WireEvent>(&line) {
                Ok(wire) => events.push(wire.decode()?),
                Err(error) => {
                    // A truncated write and a schema error look the same to
                    // the typed parser, so distinguish them by asking whether
                    // the line is *complete JSON* at all. An incomplete final
                    // line is a torn tail; a complete line that does not match
                    // the schema is corruption, wherever it sits.
                    let complete_json = serde_json::from_str::<serde_json::Value>(&line).is_ok();
                    if !complete_json && lines.peek().is_none() {
                        partial_tail = true;
                    } else {
                        return Err(RecordError::Malformed {
                            line: index + 1,
                            reason: error.to_string(),
                        });
                    }
                }
            }
        }
        Ok(Self {
            events,
            partial_tail,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_testkit::TempDir;
    use tool_types::{
        EventKey, EventKind, EventProvenance, MarketEvent, MarketPayload, ProtocolId, SourceId,
    };

    fn account() -> IngestEvent {
        IngestEvent::Account(AccountUpdate {
            pubkey: Pubkey::new([3; 32]),
            owner: Pubkey::new([4; 32]),
            lamports: 1_234_567,
            data: Arc::from(vec![9, 8, 7, 0, 255].into_boxed_slice()),
            slot: Slot(101),
            write_version: 42,
            executable: false,
            certainty: Certainty::Confirmed,
        })
    }

    fn transaction() -> IngestEvent {
        IngestEvent::Transaction(TransactionView {
            signature: Signature::new([7; 64]),
            slot: Slot(102),
            index: 5,
            is_vote: false,
            failed: true,
            account_keys: vec![Pubkey::new([1; 32]), Pubkey::new([2; 32])],
            instruction_count: 3,
            certainty: Certainty::Processed,
            transaction: None,
        })
    }

    fn all_kinds() -> Vec<IngestEvent> {
        vec![
            IngestEvent::Slot { slot: Slot(100) },
            IngestEvent::BlockMeta {
                slot: Slot(100),
                block_height: 95,
                blockhash: [170; 32],
            },
            account(),
            transaction(),
        ]
    }

    #[test]
    fn hex_round_trips() {
        let bytes = vec![0u8, 1, 15, 16, 127, 128, 255];
        assert_eq!(from_hex(&to_hex(&bytes)).unwrap(), bytes);
    }

    #[test]
    fn bad_hex_is_reported() {
        assert!(matches!(from_hex("zz"), Err(RecordError::BadHexChar('z'))));
        assert!(matches!(
            fixed::<32>("aabb"),
            Err(RecordError::BadHexLength {
                expected: 32,
                got: 2
            })
        ));
    }

    #[test]
    fn recording_round_trips_every_event_kind() {
        let dir = TempDir::new("recording");
        let path = dir.join("stream.jsonl");

        let mut recorder = Recorder::create(&path).unwrap();
        for event in &all_kinds() {
            recorder.push(event).unwrap();
        }
        assert_eq!(recorder.finish().unwrap(), 4);

        let loaded = Recording::load(&path).unwrap();
        assert!(!loaded.partial_tail);
        assert_eq!(
            loaded.events,
            all_kinds(),
            "a recording must replay byte-identical events"
        );
    }

    #[test]
    fn account_data_survives_exactly_including_zero_bytes() {
        let dir = TempDir::new("recording-data");
        let path = dir.join("s.jsonl");
        let mut recorder = Recorder::create(&path).unwrap();
        recorder.push(&account()).unwrap();
        recorder.finish().unwrap();

        let loaded = Recording::load(&path).unwrap();
        match &loaded.events[0] {
            IngestEvent::Account(update) => {
                assert_eq!(&*update.data, &[9, 8, 7, 0, 255]);
                assert_eq!(update.write_version, 42);
                assert_eq!(update.certainty, Certainty::Confirmed);
            }
            other => panic!("expected an account update, got {other:?}"),
        }
    }

    #[test]
    fn a_failed_transaction_records_its_failure() {
        // Own-wallet streams include failures, because a landed failure still
        // costs fees and must reach the ledger.
        let dir = TempDir::new("recording-failed");
        let path = dir.join("s.jsonl");
        let mut recorder = Recorder::create(&path).unwrap();
        recorder.push(&transaction()).unwrap();
        recorder.finish().unwrap();

        match &Recording::load(&path).unwrap().events[0] {
            IngestEvent::Transaction(view) => assert!(view.failed),
            other => panic!("expected a transaction, got {other:?}"),
        }
    }

    #[test]
    fn decoded_market_events_are_skipped_and_counted_not_written_lossily() {
        let dir = TempDir::new("recording-market");
        let path = dir.join("s.jsonl");
        let mut recorder = Recorder::create(&path).unwrap();
        let market = IngestEvent::Market(MarketEvent {
            key: EventKey {
                kind: EventKind::Swap,
                signature: Signature::default(),
                index: 0,
            },
            provenance: EventProvenance {
                source_id: SourceId::Replay,
                certainty: Certainty::Confirmed,
                slot: Slot(1),
                write_version: None,
                recv_millis: 0,
            },
            payload: MarketPayload::Migration {
                from: ProtocolId::PumpFun,
                to: ProtocolId::PumpSwap,
                base_mint: Pubkey::default(),
                pool: None,
            },
        });
        recorder.push(&market).unwrap();
        assert_eq!(recorder.skipped(), 1);
        assert_eq!(recorder.written(), 0);
        recorder.finish().unwrap();
        assert!(Recording::load(&path).unwrap().events.is_empty());
    }

    #[test]
    fn a_truncated_final_line_is_reported_not_fatal() {
        let dir = TempDir::new("recording-torn");
        let path = dir.join("s.jsonl");
        let mut recorder = Recorder::create(&path).unwrap();
        recorder.push(&IngestEvent::Slot { slot: Slot(1) }).unwrap();
        recorder.finish().unwrap();

        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"type\":\"slo").unwrap();
        drop(file);

        let loaded = Recording::load(&path).unwrap();
        assert_eq!(loaded.events.len(), 1);
        assert!(
            loaded.partial_tail,
            "the partial tail must be visible to the caller"
        );
    }

    #[test]
    fn a_malformed_middle_line_fails_loudly() {
        let dir = TempDir::new("recording-corrupt");
        let path = dir.join("s.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"slot\",\"slot\":1}\nnot json\n{\"type\":\"slot\",\"slot\":2}\n",
        )
        .unwrap();
        let err =
            Recording::load(&path).expect_err("corruption in the middle is not a partial tail");
        assert!(
            matches!(err, RecordError::Malformed { line: 2, .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn an_unknown_field_in_a_recording_is_rejected() {
        let dir = TempDir::new("recording-unknown");
        let path = dir.join("s.jsonl");
        std::fs::write(&path, "{\"type\":\"slot\",\"slot\":1,\"surprise\":true}\n").unwrap();
        assert!(
            Recording::load(&path).is_err(),
            "a renamed field must fail, not be dropped"
        );
    }
}
