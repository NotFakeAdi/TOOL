//! Journal behaviour that the rest of the system's safety rests on.

use std::io::Write;

use tool_journal::{FileJournal, FileSyncer, JournalError, RecordKind, Syncer};
use tool_testkit::{SpySyncer, TempDir};
use tool_types::{IntentId, StrategyId};

fn intent(trigger: &[u8]) -> IntentId {
    IntentId::derive(&StrategyId("sniper-1".to_owned()), trigger, 0, 1)
}

#[test]
fn append_syncs_before_returning() {
    let dir = TempDir::new("wal-sync");
    let spy = SpySyncer::new();
    // The spy is borrowed by the journal, so check the count afterwards: if
    // append had returned without syncing, the count would be zero.
    {
        let mut journal = FileJournal::open(dir.join("wal"), &spy).unwrap();
        assert_eq!(spy.calls(), 0, "opening must not sync");
        journal
            .append(intent(b"a"), 0, RecordKind::Planned, b"plan-a")
            .unwrap();
        assert_eq!(
            spy.calls(),
            1,
            "append must sync exactly once before returning"
        );
        journal
            .append(intent(b"b"), 0, RecordKind::Planned, b"plan-b")
            .unwrap();
        assert_eq!(spy.calls(), 2);
    }
}

#[test]
fn a_failed_sync_is_not_a_commit() {
    let dir = TempDir::new("wal-failsync");
    let spy = SpySyncer::failing();
    let mut journal = FileJournal::open(dir.join("wal"), &spy).unwrap();
    let id = intent(b"a");

    let err = journal
        .append(id, 0, RecordKind::Planned, b"plan")
        .expect_err("a failed sync must fail the append");
    assert!(matches!(err, JournalError::Io(_)), "got {err:?}");
    assert!(
        !journal.contains(&id),
        "a record whose sync failed must not be treated as journaled, or the id would be consumed without being durable"
    );
}

#[test]
fn a_duplicate_intent_is_refused() {
    let dir = TempDir::new("wal-dupe");
    let mut journal = FileJournal::open(dir.join("wal"), FileSyncer).unwrap();
    let id = intent(b"same-trigger");

    assert_eq!(
        journal
            .append(id, 0, RecordKind::Planned, b"first")
            .unwrap(),
        1
    );
    let err = journal
        .append(id, 0, RecordKind::Planned, b"second")
        .expect_err("the same intent must not be journaled twice");
    assert!(
        matches!(err, JournalError::OutOfOrder { .. }),
        "got {err:?}"
    );
    assert_eq!(journal.len(), 1);
}

#[test]
fn records_survive_reopening_and_rebuild_the_seen_set() {
    let dir = TempDir::new("wal-reopen");
    let path = dir.join("wal");
    let id = intent(b"a");

    {
        let mut journal = FileJournal::open(&path, FileSyncer).unwrap();
        journal
            .append(id, 0, RecordKind::Planned, b"plan-a")
            .unwrap();
        journal
            .append(intent(b"b"), 0, RecordKind::Planned, b"plan-b")
            .unwrap();
        journal
            .append(intent(b"b"), 0, RecordKind::Terminal, b"expired")
            .unwrap();
        journal
            .append(intent(b"b"), 1, RecordKind::Planned, b"plan-b2")
            .unwrap();
    }

    let reopened = FileJournal::open(&path, FileSyncer).unwrap();
    assert_eq!(
        reopened.len(),
        2,
        "replay on open must rebuild the journaled set"
    );
    assert!(
        reopened.contains(&id),
        "a restart must know this intent was already journaled"
    );

    let recovery = FileJournal::<FileSyncer>::scan(&path).unwrap();
    assert_eq!(recovery.records.len(), 4);
    assert_eq!(recovery.torn_tail_bytes, 0);
    assert_eq!(recovery.records[0].seq, 1);
    assert_eq!(recovery.records[3].seq, 4);
    assert_eq!(recovery.records[3].attempt, 1);
    assert_eq!(recovery.records[2].kind, RecordKind::Terminal);
    assert_eq!(recovery.records[0].payload, b"plan-a");
}

#[test]
fn sequence_numbers_continue_after_a_restart() {
    let dir = TempDir::new("wal-seq");
    let path = dir.join("wal");
    {
        let mut journal = FileJournal::open(&path, FileSyncer).unwrap();
        journal
            .append(intent(b"a"), 0, RecordKind::Planned, b"x")
            .unwrap();
    }
    let mut journal = FileJournal::open(&path, FileSyncer).unwrap();
    assert_eq!(
        journal
            .append(intent(b"b"), 0, RecordKind::Planned, b"y")
            .unwrap(),
        2,
        "sequence must not restart at 1"
    );
}

#[test]
fn a_torn_tail_is_discarded_not_guessed() {
    let dir = TempDir::new("wal-torn");
    let path = dir.join("wal");
    {
        let mut journal = FileJournal::open(&path, FileSyncer).unwrap();
        journal
            .append(intent(b"a"), 0, RecordKind::Planned, b"complete")
            .unwrap();
    }
    // Simulate a crash mid-write: a partial record appended after a good one.
    {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(&[1u8; 20]).unwrap();
        file.sync_data().unwrap();
    }

    let recovery = FileJournal::<FileSyncer>::scan(&path).unwrap();
    assert_eq!(
        recovery.records.len(),
        1,
        "the complete record must still be readable"
    );
    assert_eq!(
        recovery.torn_tail_bytes, 20,
        "the partial tail must be reported, not parsed"
    );

    let journal = FileJournal::open(&path, FileSyncer).unwrap();
    assert_eq!(journal.len(), 1);
}

#[test]
fn a_corrupted_payload_fails_its_checksum_and_is_not_returned() {
    let dir = TempDir::new("wal-corrupt");
    let path = dir.join("wal");
    {
        let mut journal = FileJournal::open(&path, FileSyncer).unwrap();
        journal
            .append(intent(b"a"), 0, RecordKind::Planned, b"payload")
            .unwrap();
    }

    let mut bytes = std::fs::read(&path).unwrap();
    let last = bytes.len() - 40; // inside the payload, before the hash
    bytes[last] ^= 0xff;
    std::fs::write(&path, &bytes).unwrap();

    let recovery = FileJournal::<FileSyncer>::scan(&path).unwrap();
    assert!(
        recovery.records.is_empty(),
        "a checksum failure must not yield a record"
    );
    assert!(
        recovery.torn_tail_bytes > 0,
        "the unreadable bytes must be reported"
    );
}

#[test]
fn the_real_syncer_works_on_this_filesystem() {
    // Guards against the journal appearing to work only with the spy.
    let dir = TempDir::new("wal-real");
    let path = dir.join("wal");
    let mut journal = FileJournal::open(&path, FileSyncer).unwrap();
    journal
        .append(intent(b"real"), 0, RecordKind::Planned, b"payload")
        .unwrap();
    assert_eq!(
        FileJournal::<FileSyncer>::scan(&path)
            .unwrap()
            .records
            .len(),
        1
    );
}

#[test]
fn a_borrowed_syncer_satisfies_the_trait() {
    // The spy tests above rely on this: the journal takes a syncer by value,
    // and a shared reference must itself be a Syncer so the test can keep
    // observing the original.
    fn assert_syncer<S: Syncer>(_: &S) {}
    let spy = SpySyncer::new();
    assert_syncer(&&spy);
}

#[test]
fn attempt_ordering_is_enforced_and_survives_a_restart() {
    let dir = TempDir::new("wal-order");
    let path = dir.join("wal");
    let id = intent(b"ordered");
    {
        let mut j = FileJournal::open(&path, FileSyncer).unwrap();
        // Nothing before a plan.
        for kind in [
            RecordKind::Signed,
            RecordKind::Submitted,
            RecordKind::Terminal,
        ] {
            assert!(
                matches!(
                    j.append(id, 0, kind, b""),
                    Err(JournalError::OutOfOrder { .. })
                ),
                "{kind:?}"
            );
        }
        j.append(id, 0, RecordKind::Planned, b"plan").unwrap();
        assert!(
            matches!(
                j.append(id, 0, RecordKind::Submitted, b""),
                Err(JournalError::OutOfOrder { .. })
            ),
            "submit before sign"
        );
        j.append(id, 0, RecordKind::Signed, b"bytes").unwrap();
        assert!(
            matches!(
                j.append(id, 0, RecordKind::Signed, b""),
                Err(JournalError::OutOfOrder { .. })
            ),
            "sign twice"
        );
        j.append(id, 0, RecordKind::Submitted, b"rpc").unwrap();
        j.append(id, 0, RecordKind::Submitted, b"rebroadcast")
            .unwrap();
        // A second attempt while the first may still land: refused.
        assert!(matches!(
            j.append(id, 1, RecordKind::Planned, b""),
            Err(JournalError::OutOfOrder { .. })
        ));
        assert!(matches!(
            j.append(id, 2, RecordKind::Planned, b""),
            Err(JournalError::OutOfOrder { .. })
        ));
    }
    let mut j = FileJournal::open(&path, FileSyncer).unwrap();
    let open = j.open_attempts();
    assert_eq!(open.len(), 1);
    assert!(open[0].2.signed && open[0].2.submissions == 2 && !open[0].2.terminal);
    assert!(
        matches!(
            j.append(id, 1, RecordKind::Planned, b""),
            Err(JournalError::OutOfOrder { .. })
        ),
        "still refused after restart"
    );
    j.append(id, 0, RecordKind::Terminal, b"expired").unwrap();
    assert!(
        matches!(
            j.append(id, 0, RecordKind::Submitted, b""),
            Err(JournalError::OutOfOrder { .. })
        ),
        "no submission after terminal"
    );
    j.append(id, 1, RecordKind::Planned, b"retry").unwrap();
    assert_eq!(j.open_attempts().len(), 1);
}

#[test]
fn a_rejected_attempt_goes_straight_to_terminal() {
    let dir = TempDir::new("wal-reject");
    let mut j = FileJournal::open(dir.join("wal"), FileSyncer).unwrap();
    let id = intent(b"rejected");
    j.append(id, 0, RecordKind::Planned, b"plan").unwrap();
    j.append(id, 0, RecordKind::Terminal, b"signer refused")
        .unwrap();
    assert!(j.open_attempts().is_empty());
    assert!(!j.progress(&id, 0).signed);
}

#[test]
fn appends_after_a_torn_tail_survive_the_next_restart() {
    // The failure this guards against: open() appending after the torn bytes,
    // so the next restart's scan stops at them and loses everything written
    // since, Signed records included (a re-sign hazard).
    let dir = TempDir::new("wal-torn-then-append");
    let path = dir.join("wal");
    {
        let mut journal = FileJournal::open(&path, FileSyncer).unwrap();
        journal
            .append(intent(b"a"), 0, RecordKind::Planned, b"one")
            .unwrap();
    }
    {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(&[7u8; 33]).unwrap();
        file.sync_data().unwrap();
    }
    {
        let mut journal = FileJournal::open(&path, FileSyncer).unwrap();
        assert_eq!(journal.discarded_tail_bytes(), 33);
        journal
            .append(intent(b"a"), 0, RecordKind::Signed, b"two")
            .unwrap();
        journal
            .append(intent(b"b"), 0, RecordKind::Planned, b"three")
            .unwrap();
    }
    let recovery = FileJournal::<FileSyncer>::scan(&path).unwrap();
    assert_eq!(recovery.torn_tail_bytes, 0);
    let seen: Vec<(u64, RecordKind)> = recovery.records.iter().map(|r| (r.seq, r.kind)).collect();
    assert_eq!(
        seen,
        vec![
            (1, RecordKind::Planned),
            (2, RecordKind::Signed),
            (3, RecordKind::Planned)
        ]
    );
    let journal = FileJournal::open(&path, FileSyncer).unwrap();
    assert_eq!(journal.discarded_tail_bytes(), 0);
    assert!(journal.progress(&intent(b"a"), 0).signed);
}

#[test]
fn corruption_before_the_tail_refuses_to_open_instead_of_truncating() {
    let dir = TempDir::new("wal-corrupt-middle");
    let path = dir.join("wal");
    {
        let mut journal = FileJournal::open(&path, FileSyncer).unwrap();
        journal
            .append(intent(b"a"), 0, RecordKind::Planned, b"first payload")
            .unwrap();
        journal
            .append(intent(b"b"), 0, RecordKind::Planned, b"second payload")
            .unwrap();
    }
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[50] ^= 0xff; // inside the first record's payload
    std::fs::write(&path, &bytes).unwrap();

    assert!(matches!(
        FileJournal::<FileSyncer>::scan(&path),
        Err(JournalError::Corrupt { offset: 0, .. })
    ));
    assert!(FileJournal::open(&path, FileSyncer).is_err());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        bytes,
        "a refused open must not modify the file"
    );
}

/// Fails the first `n` syncs, then succeeds: a disk that fills up and then
/// has room again.
struct FailFirst {
    remaining: std::sync::atomic::AtomicU32,
}

impl FailFirst {
    fn new(n: u32) -> Self {
        Self {
            remaining: std::sync::atomic::AtomicU32::new(n),
        }
    }
}

impl Syncer for FailFirst {
    fn sync(&self, file: &std::fs::File) -> std::io::Result<()> {
        use std::sync::atomic::Ordering;
        if self.remaining.load(Ordering::SeqCst) > 0 {
            self.remaining.fetch_sub(1, Ordering::SeqCst);
            return Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "no space left on device",
            ));
        }
        file.sync_data()
    }
}

#[test]
fn a_failed_append_leaves_nothing_in_the_file_and_the_sequence_continues() {
    let dir = TempDir::new("wal-rollback");
    let path = dir.join("wal");
    {
        let mut journal = FileJournal::open(&path, FailFirst::new(1)).unwrap();
        journal
            .append(intent(b"a"), 0, RecordKind::Planned, b"plan-a")
            .expect_err("the sync fails");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            0,
            "the uncommitted record was rolled back"
        );
        assert_eq!(
            journal
                .append(intent(b"b"), 0, RecordKind::Planned, b"plan-b")
                .unwrap(),
            1,
            "no sequence number was consumed by the failed append"
        );
    }
    let recovery = FileJournal::<FileSyncer>::scan(&path).unwrap();
    assert_eq!(recovery.torn_tail_bytes, 0);
    assert_eq!(recovery.records.len(), 1);
    assert_eq!(recovery.records[0].intent_id, intent(b"b"));
    assert_eq!(recovery.records[0].seq, 1);
    // And it reopens.
    FileJournal::open(&path, FileSyncer).unwrap();
}

#[test]
fn a_journal_that_cannot_roll_back_refuses_further_appends() {
    let dir = TempDir::new("wal-poisoned");
    let spy = SpySyncer::failing();
    let mut journal = FileJournal::open(dir.join("wal"), &spy).unwrap();
    assert!(matches!(
        journal.append(intent(b"a"), 0, RecordKind::Planned, b"plan"),
        Err(JournalError::Io(_))
    ));
    assert!(
        matches!(
            journal.append(intent(b"b"), 0, RecordKind::Planned, b"plan"),
            Err(JournalError::Poisoned)
        ),
        "a tail that could not be restored is never appended to"
    );
}
