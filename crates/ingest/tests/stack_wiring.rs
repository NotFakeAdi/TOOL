//! The Phase 1 stack, composed: replay → chain state → blockhash service.
//!
//! There is no engine binary yet (that is Phase 3), so this test is the
//! evidence that the pieces fit together and that the ordering and expiry
//! rules hold across the boundary between them.

use std::sync::Arc;

use tool_blockhash::BlockhashService;
use tool_chain_state::{AccountRecord, ApplyOutcome, ChainState};
use tool_ingest::{
    AccountUpdate, DataSource, IngestEvent, Lane, Recorder, Recording, ReplaySource, fanout::Fanout,
};
use tool_metrics::{Counter, Metrics, Stage};
use tool_testkit::TempDir;
use tool_types::{Certainty, Pubkey, Slot};

fn key(byte: u8) -> Pubkey {
    Pubkey::new([byte; 32])
}

fn account(pubkey: u8, slot: u64, write_version: u64, lamports: u64) -> IngestEvent {
    IngestEvent::Account(AccountUpdate {
        pubkey: key(pubkey),
        owner: key(200),
        lamports,
        data: Arc::from(vec![1, 2, 3].into_boxed_slice()),
        slot: Slot(slot),
        write_version,
        executable: false,
        certainty: Certainty::Confirmed,
    })
}

/// A stream that deliberately delivers account updates out of order, as a
/// reconnect replay does.
fn out_of_order_stream() -> Vec<IngestEvent> {
    vec![
        IngestEvent::Slot { slot: Slot(100) },
        IngestEvent::BlockMeta {
            slot: Slot(100),
            block_height: 1_000,
            blockhash: [1; 32],
        },
        account(1, 100, 5, 500),
        // Stale: lower write version in the same slot.
        account(1, 100, 4, 400),
        // Stale: older slot, higher write version.
        account(1, 99, 99, 300),
        // Newer: applied.
        account(1, 101, 0, 700),
        IngestEvent::Slot { slot: Slot(101) },
        IngestEvent::BlockMeta {
            slot: Slot(101),
            block_height: 1_001,
            blockhash: [2; 32],
        },
    ]
}

#[tokio::test]
async fn the_stack_applies_only_newer_account_versions_and_tracks_expiry() {
    // Acceptance criteria 3 and 6, across the real crate boundaries.
    let metrics = Arc::new(Metrics::new());
    let mut source = ReplaySource::from_events(out_of_order_stream());
    let mut state = ChainState::new();
    let mut blockhash = BlockhashService::new(5);
    let mut stale = 0u64;

    while let Some(event) = source.next().await.expect("replay must not fail") {
        match event {
            IngestEvent::Account(update) => {
                let started = std::time::Instant::now();
                let outcome = state.apply(AccountRecord {
                    pubkey: update.pubkey,
                    owner: update.owner,
                    lamports: update.lamports,
                    data: update.data,
                    slot: update.slot,
                    write_version: update.write_version,
                    executable: update.executable,
                });
                metrics.record(
                    Stage::StateApply,
                    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                );
                if let ApplyOutcome::Stale { .. } = outcome {
                    stale += 1;
                    metrics.incr(Counter::StaleAccountUpdates);
                }
            }
            IngestEvent::Slot { slot } => {
                state.observe_slot(slot);
                blockhash.observe_height(slot.0);
            }
            IngestEvent::BlockMeta {
                slot,
                block_height,
                blockhash: hash,
            } => {
                blockhash.observe(slot, block_height, hash);
            }
            other => panic!("unexpected event in this fixture: {other:?}"),
        }
    }
    state.publish();

    assert_eq!(stale, 2, "both stale updates must be discarded");
    assert_eq!(metrics.counter(Counter::StaleAccountUpdates), 2);

    let snapshot = state.snapshot();
    let held = snapshot.get(&key(1)).expect("the account is cached");
    assert_eq!(held.lamports, 700, "the newest version must win");
    assert_eq!(held.version(), (Slot(101), 0));

    // The blockhash service saw two blocks and serves the newer one.
    let lease = blockhash
        .lease_for_submission()
        .expect("a fresh lease is usable");
    assert_eq!(lease.blockhash, [2; 32]);
    assert_eq!(lease.block_height, 1_001);
    assert_eq!(
        lease.last_valid_block_height, 1_151,
        "150 blocks of validity"
    );
    assert!(!lease.is_expired(blockhash.current_block_height()));

    // Latency was measured, not estimated.
    let applied = metrics
        .snapshot(Stage::StateApply)
        .expect("state applies were timed");
    assert_eq!(applied.count, 4, "four account updates were offered");
    assert!(applied.p99_nanos >= applied.p50_nanos);
}

#[tokio::test]
async fn a_recorded_stream_replays_into_identical_state() {
    // Determinism across the record/replay boundary: the same bytes produce
    // the same cache contents, which is what later phases' fixtures rely on.
    let dir = TempDir::new("stack");
    let path = dir.join("stream.jsonl");

    let mut recorder = Recorder::create(&path).expect("recorder");
    for event in &out_of_order_stream() {
        recorder.push(event).expect("record");
    }
    recorder.finish().expect("flush");

    let build_state = |events: Vec<IngestEvent>| async move {
        let mut source = ReplaySource::from_events(events);
        let mut state = ChainState::new();
        while let Some(event) = source.next().await.expect("replay") {
            if let IngestEvent::Account(update) = event {
                state.apply(AccountRecord {
                    pubkey: update.pubkey,
                    owner: update.owner,
                    lamports: update.lamports,
                    data: update.data,
                    slot: update.slot,
                    write_version: update.write_version,
                    executable: update.executable,
                });
            }
        }
        state.publish();
        state.snapshot()
    };

    let from_memory = build_state(out_of_order_stream()).await;
    let recording = Recording::load(&path).expect("load");
    assert!(!recording.partial_tail);
    let from_disk = build_state(recording.events).await;

    assert_eq!(from_memory.len(), from_disk.len());
    let memory_account = from_memory.get(&key(1)).expect("cached");
    let disk_account = from_disk.get(&key(1)).expect("cached");
    assert_eq!(
        memory_account, disk_account,
        "a recording must reconstruct identical state"
    );
}

#[tokio::test]
async fn own_wallet_events_survive_a_burst_that_sheds_market_events() {
    // Acceptance criterion 5, driven through a real source rather than a
    // synthetic loop: a slow market consumer must not cost us an own-wallet
    // event.
    let metrics = Arc::new(Metrics::new());
    let capacity = 8;
    let own_events = 40;

    let mut events = Vec::new();
    for index in 0..own_events {
        events.push(account(1, 100 + u64::from(index), u64::from(index), 1));
        events.push(IngestEvent::Slot {
            slot: Slot(100 + u64::from(index)),
        });
    }

    let mut source = ReplaySource::from_events(events);
    let (fanout, receivers) = Fanout::new(capacity, capacity, Arc::clone(&metrics));
    let mut own_rx = receivers.own_wallet;
    let _market_rx = receivers.market; // deliberately never drained

    let drain = tokio::spawn(async move {
        let mut seen = 0u32;
        while own_rx.recv().await.is_some() {
            seen += 1;
        }
        seen
    });

    while let Some(event) = source.next().await.expect("replay") {
        let lane = match event {
            IngestEvent::Account(_) => Lane::OwnWallet,
            _ => Lane::Market,
        };
        fanout.dispatch(lane, event).await;
    }
    drop(fanout);

    assert_eq!(
        drain.await.expect("drain"),
        own_events,
        "every own-wallet event must arrive"
    );
    assert_eq!(metrics.counter(Counter::OwnWalletDropped), 0);
    assert!(
        metrics.counter(Counter::MarketShed) > 0,
        "the market lane should have shed under this burst"
    );
}
