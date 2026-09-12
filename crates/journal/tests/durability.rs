//! Journal behaviour that the rest of the system's safety rests on.

use std::io::Write;

use tool_journal::{FileJournal, FileSyncer, JournalError, Syncer};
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
        journal.append(intent(b"a"), 0, b"plan-a").unwrap();
        assert_eq!(
            spy.calls(),
            1,
            "append must sync exactly once before returning"
        );
        journal.append(intent(b"b"), 0, b"plan-b").unwrap();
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
        .append(id, 0, b"plan")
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

    assert_eq!(journal.append(id, 0, b"first").unwrap(), 1);
    let err = journal
        .append(id, 0, b"second")
        .expect_err("the same intent must not be journaled twice");
    assert!(
        matches!(err, JournalError::DuplicateIntent(_)),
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
        journal.append(id, 0, b"plan-a").unwrap();
        journal.append(intent(b"b"), 1, b"plan-b").unwrap();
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
    assert_eq!(recovery.records.len(), 2);
    assert_eq!(recovery.torn_tail_bytes, 0);
    assert_eq!(recovery.records[0].seq, 1);
    assert_eq!(recovery.records[1].seq, 2);
    assert_eq!(recovery.records[1].attempt, 1);
    assert_eq!(recovery.records[0].payload, b"plan-a");
}

#[test]
fn sequence_numbers_continue_after_a_restart() {
    let dir = TempDir::new("wal-seq");
    let path = dir.join("wal");
    {
        let mut journal = FileJournal::open(&path, FileSyncer).unwrap();
        journal.append(intent(b"a"), 0, b"x").unwrap();
    }
    let mut journal = FileJournal::open(&path, FileSyncer).unwrap();
    assert_eq!(
        journal.append(intent(b"b"), 0, b"y").unwrap(),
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
        journal.append(intent(b"a"), 0, b"complete").unwrap();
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
        journal.append(intent(b"a"), 0, b"payload").unwrap();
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
    journal.append(intent(b"real"), 0, b"payload").unwrap();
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
