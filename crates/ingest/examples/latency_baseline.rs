//! Measures the local stages of the ingest path.
//!
//! Run with: `cargo run -p tool-ingest --example latency_baseline`
//!
//! **What these numbers are**: the cost of our own decode, state-apply and
//! dispatch work on this machine, with no network involved.
//!
//! **What they are not**: provider delivery latency, end-to-end reaction time,
//! or anything that could be called sniper latency. Those need a real
//! Yellowstone endpoint and a colocated host, and nothing here measures them.

use std::sync::Arc;

use tool_chain_state::{AccountRecord, ChainState};
use tool_ingest::IngestEvent;
use tool_ingest::fanout::{Fanout, Lane};
use tool_ingest::yellowstone::{Decoded, normalize};
use tool_metrics::{Metrics, Stage};
use tool_types::{Certainty, Slot};
use yellowstone_grpc_proto::geyser::{
    SubscribeUpdate, SubscribeUpdateAccount, SubscribeUpdateAccountInfo,
    subscribe_update::UpdateOneof,
};

const ITERATIONS: u64 = 200_000;

fn account_update(slot: u64, write_version: u64) -> SubscribeUpdate {
    SubscribeUpdate {
        filters: vec![],
        update_oneof: Some(UpdateOneof::Account(SubscribeUpdateAccount {
            account: Some(SubscribeUpdateAccountInfo {
                pubkey: vec![7; 32],
                lamports: 1_000_000,
                owner: vec![200; 32],
                executable: false,
                rent_epoch: 0,
                // A realistic pool-account payload size rather than a toy one.
                data: vec![9; 165],
                write_version,
                txn_signature: None,
            }),
            slot,
            is_startup: false,
        })),
        created_at: None,
    }
}

#[tokio::main]
async fn main() {
    let metrics = Arc::new(Metrics::new());
    let mut state = ChainState::new();
    let (fanout, mut receivers) = Fanout::new(1024, 1024, Arc::clone(&metrics));

    // Drain the market lane so dispatch measures handoff, not shedding.
    let drain = tokio::spawn(async move {
        let mut seen = 0u64;
        while receivers.market.recv().await.is_some() {
            seen += 1;
        }
        seen
    });

    for index in 0..ITERATIONS {
        let update = account_update(1_000 + index, index);

        let started = std::time::Instant::now();
        let decoded = normalize(update, Certainty::Confirmed).expect("decode");
        metrics.record(
            Stage::Normalize,
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
        );

        let Decoded::Event(event) = decoded else {
            continue;
        };

        if let IngestEvent::Account(update) = &event {
            let started = std::time::Instant::now();
            state.apply(AccountRecord {
                pubkey: update.pubkey,
                owner: update.owner,
                lamports: update.lamports,
                data: Arc::clone(&update.data),
                slot: update.slot,
                write_version: update.write_version,
                executable: update.executable,
            });
            metrics.record(
                Stage::StateApply,
                u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            );
        }

        let started = std::time::Instant::now();
        fanout.dispatch(Lane::Market, event).await;
        metrics.record(
            Stage::Dispatch,
            u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
        );
    }

    state.publish();
    drop(fanout);
    let delivered = drain.await.expect("drain");

    println!("iterations: {ITERATIONS}");
    println!("delivered to market lane: {delivered}");
    println!("accounts cached: {}", state.snapshot().len());
    println!();
    println!(
        "{:<12} {:>8} {:>10} {:>10} {:>10} {:>12}",
        "stage", "count", "p50 ns", "p90 ns", "p99 ns", "max ns"
    );
    for snapshot in metrics.snapshots() {
        println!(
            "{:<12} {:>8} {:>10} {:>10} {:>10} {:>12}",
            snapshot.stage.name(),
            snapshot.count,
            snapshot.p50_nanos,
            snapshot.p90_nanos,
            snapshot.p99_nanos,
            snapshot.max_nanos
        );
    }
    println!();
    println!("--- prometheus exposition ---");
    print!("{}", metrics.render_prometheus());
    let _ = Slot(0);
}
