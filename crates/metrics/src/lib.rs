//! Latency histograms and counters.
//!
//! Two rules, both from `docs/11-latency.md`:
//!
//! 1. **Percentiles, never averages.** An average hides the tail, and the tail
//!    is what loses races.
//! 2. **Numbers are measured, not estimated.** Anything this crate reports came
//!    from a recorded observation.

use std::collections::BTreeMap;
use std::sync::Mutex;

use hdrhistogram::Histogram;

/// A stage of the ingest path that is timed separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    /// Wire bytes received to decoded protobuf.
    Decode,
    /// Decoded protobuf to normalized `IngestEvent`.
    Normalize,
    /// Normalized event handed to, and applied by, its consumer.
    Dispatch,
    /// Applying an account update to chain state.
    StateApply,
    /// Strategy callbacks for one event.
    Strategy,
    /// Opportunity engine and risk for one batch.
    Opportunity,
    /// Intent to message draft.
    Build,
    /// Signer revalidation and signing.
    Sign,
    /// Durable journal append.
    Journal,
    /// Transport submission.
    Submit,
    /// Submission to terminal outcome.
    Confirm,
    /// Risk checks and reservations.
    Risk,
    /// Cluster simulation of a built message.
    Simulate,
    /// Submission to the first landed status.
    Land,
}

impl Stage {
    /// Every stage, for reporting.
    #[must_use]
    pub const fn all() -> [Self; 14] {
        [
            Self::Decode,
            Self::Normalize,
            Self::Dispatch,
            Self::StateApply,
            Self::Strategy,
            Self::Opportunity,
            Self::Build,
            Self::Sign,
            Self::Journal,
            Self::Submit,
            Self::Confirm,
            Self::Risk,
            Self::Simulate,
            Self::Land,
        ]
    }

    /// Stable lowercase name for metric output.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Decode => "decode",
            Self::Normalize => "normalize",
            Self::Dispatch => "dispatch",
            Self::StateApply => "state_apply",
            Self::Strategy => "strategy",
            Self::Opportunity => "opportunity",
            Self::Build => "build",
            Self::Sign => "sign",
            Self::Journal => "journal",
            Self::Submit => "submit",
            Self::Confirm => "confirm",
            Self::Risk => "risk",
            Self::Simulate => "simulate",
            Self::Land => "land",
        }
    }
}

/// Things worth counting that are not latencies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Counter {
    /// Market-lane events dropped under load. Expected to be non-zero under
    /// burst; a sustained rate means we are trading on a market we cannot see.
    MarketShed,
    /// Own-wallet events dropped. **Must always be zero**: dropping one
    /// corrupts accounting.
    OwnWalletDropped,
    /// Stream reconnections.
    Reconnects,
    /// Events suppressed because their key was already seen at equal or higher
    /// certainty.
    DuplicateEvents,
    /// Events re-delivered at higher certainty.
    UpgradedEvents,
    /// Account updates discarded as older than cached state.
    StaleAccountUpdates,
    /// Events delivered to consumers.
    EventsDelivered,
    /// Intents strategies emitted.
    IntentsEmitted,
    /// Intents rejected before execution.
    IntentsRejected,
    /// Attempts landed and succeeded.
    AttemptsLanded,
    /// Attempts landed and failed.
    AttemptsFailed,
    /// Attempts expired.
    AttemptsExpired,
    /// Paper fills.
    PaperFills,
    /// Simulations run.
    Simulations,
    /// RPC and block-engine errors.
    TransportErrors,
    /// Transactions an adapter could not decode.
    DecodeFailures,
    /// Wallets halted for ledger drift.
    DriftHalts,
    /// Strategy outputs dropped for breaking their role.
    RoleViolations,
    /// Fees and tips paid, lamports.
    SpendLamports,
    /// A new attempt took its blockhash from the stream-fed service.
    BlockhashFromStream,
    /// A new attempt had to ask the cluster for a blockhash.
    BlockhashFromRpc,
    /// Tips paid, lamports.
    TipLamports,
    /// Operator flatten requests.
    Flattens,
}

impl Counter {
    /// Every counter, for reporting.
    #[must_use]
    pub const fn all() -> [Self; 23] {
        [
            Self::MarketShed,
            Self::OwnWalletDropped,
            Self::Reconnects,
            Self::DuplicateEvents,
            Self::UpgradedEvents,
            Self::StaleAccountUpdates,
            Self::EventsDelivered,
            Self::IntentsEmitted,
            Self::IntentsRejected,
            Self::AttemptsLanded,
            Self::AttemptsFailed,
            Self::AttemptsExpired,
            Self::PaperFills,
            Self::Simulations,
            Self::TransportErrors,
            Self::DecodeFailures,
            Self::DriftHalts,
            Self::RoleViolations,
            Self::SpendLamports,
            Self::BlockhashFromStream,
            Self::BlockhashFromRpc,
            Self::TipLamports,
            Self::Flattens,
        ]
    }

    /// Stable lowercase name for metric output.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::MarketShed => "market_shed",
            Self::OwnWalletDropped => "own_wallet_dropped",
            Self::Reconnects => "reconnects",
            Self::DuplicateEvents => "duplicate_events",
            Self::UpgradedEvents => "upgraded_events",
            Self::StaleAccountUpdates => "stale_account_updates",
            Self::EventsDelivered => "events_delivered",
            Self::IntentsEmitted => "intents_emitted",
            Self::IntentsRejected => "intents_rejected",
            Self::AttemptsLanded => "attempts_landed",
            Self::AttemptsFailed => "attempts_failed",
            Self::AttemptsExpired => "attempts_expired",
            Self::PaperFills => "paper_fills",
            Self::Simulations => "simulations",
            Self::TransportErrors => "transport_errors",
            Self::DecodeFailures => "decode_failures",
            Self::DriftHalts => "drift_halts",
            Self::RoleViolations => "role_violations",
            Self::SpendLamports => "spend_lamports",
            Self::BlockhashFromStream => "blockhash_from_stream",
            Self::BlockhashFromRpc => "blockhash_from_rpc",
            Self::TipLamports => "tip_lamports",
            Self::Flattens => "flatten_requests",
        }
    }
}

/// Percentiles for one stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageSnapshot {
    /// Which stage.
    pub stage: Stage,
    /// Observations recorded.
    pub count: u64,
    /// Median, nanoseconds.
    pub p50_nanos: u64,
    /// 90th percentile, nanoseconds.
    pub p90_nanos: u64,
    /// 95th percentile, nanoseconds.
    pub p95_nanos: u64,
    /// 99th percentile, nanoseconds.
    pub p99_nanos: u64,
    /// Highest observation, nanoseconds.
    pub max_nanos: u64,
}

/// Records latencies and counters.
///
/// Phase 1 uses a mutex per histogram. That is fine for ingest volumes and is
/// measured rather than assumed; if the lock ever shows up in a profile it
/// becomes a per-thread histogram merged on read (a Phase 9 concern, not a
/// Phase 1 guess).
#[derive(Debug)]
pub struct Metrics {
    latencies: BTreeMap<Stage, Mutex<Histogram<u64>>>,
    counters: BTreeMap<Counter, Mutex<u64>>,
    gauges: Mutex<BTreeMap<String, i128>>,
}

impl Metrics {
    /// A recorder covering 1ns to 60s with three significant figures.
    ///
    /// # Panics
    /// If the histogram bounds are invalid, which is a programming error here
    /// rather than a runtime condition.
    #[must_use]
    pub fn new() -> Self {
        let mut latencies = BTreeMap::new();
        for stage in Stage::all() {
            let histogram = Histogram::<u64>::new_with_bounds(1, 60_000_000_000, 3)
                .expect("1ns..60s with 3 significant figures is a valid histogram");
            latencies.insert(stage, Mutex::new(histogram));
        }
        let mut counters = BTreeMap::new();
        for counter in Counter::all() {
            counters.insert(counter, Mutex::new(0));
        }
        Self {
            latencies,
            counters,
            gauges: Mutex::new(BTreeMap::new()),
        }
    }

    /// Record one latency observation.
    ///
    /// Values above the histogram ceiling are clamped to it rather than
    /// dropped: losing an outlier would flatter the tail.
    pub fn record(&self, stage: Stage, nanos: u64) {
        if let Some(histogram) = self.latencies.get(&stage)
            && let Ok(mut guard) = histogram.lock()
        {
            let ceiling = guard.high();
            guard.saturating_record(nanos.clamp(1, ceiling));
        }
    }

    /// Increment a counter.
    pub fn incr(&self, counter: Counter) {
        self.add(counter, 1);
    }

    /// Add to a counter.
    pub fn add(&self, counter: Counter, amount: u64) {
        if let Some(cell) = self.counters.get(&counter)
            && let Ok(mut guard) = cell.lock()
        {
            *guard = guard.saturating_add(amount);
        }
    }

    /// Set a gauge (`name` may carry Prometheus labels, e.g.
    /// `tool_wallet_balance_lamports{wallet="1"}`).
    pub fn gauge(&self, name: &str, value: i128) {
        if let Ok(mut g) = self.gauges.lock() {
            g.insert(name.to_owned(), value);
        }
    }

    /// Remove a gauge (the thing it measured is gone or unknown).
    pub fn clear_gauge(&self, name: &str) {
        if let Ok(mut g) = self.gauges.lock() {
            g.remove(name);
        }
    }

    /// Read a counter.
    #[must_use]
    pub fn counter(&self, counter: Counter) -> u64 {
        self.counters
            .get(&counter)
            .and_then(|c| c.lock().ok())
            .map_or(0, |g| *g)
    }

    /// Percentiles for one stage, or `None` if nothing was recorded.
    #[must_use]
    pub fn snapshot(&self, stage: Stage) -> Option<StageSnapshot> {
        let guard = self.latencies.get(&stage)?.lock().ok()?;
        if guard.is_empty() {
            return None;
        }
        Some(StageSnapshot {
            stage,
            count: guard.len(),
            p50_nanos: guard.value_at_quantile(0.50),
            p90_nanos: guard.value_at_quantile(0.90),
            p95_nanos: guard.value_at_quantile(0.95),
            p99_nanos: guard.value_at_quantile(0.99),
            max_nanos: guard.max(),
        })
    }

    /// Percentiles for every stage that has observations.
    #[must_use]
    pub fn snapshots(&self) -> Vec<StageSnapshot> {
        Stage::all()
            .into_iter()
            .filter_map(|stage| self.snapshot(stage))
            .collect()
    }

    /// Prometheus text exposition.
    ///
    /// This is the text a scrape endpoint would return. Phase 1 renders it;
    /// serving it over HTTP belongs to Phase 9.
    #[must_use]
    pub fn render_prometheus(&self) -> String {
        let mut out = String::new();
        out.push_str("# HELP tool_stage_latency_nanos Per-stage latency percentiles.\n");
        out.push_str("# TYPE tool_stage_latency_nanos gauge\n");
        for snapshot in self.snapshots() {
            for (quantile, value) in [
                ("0.5", snapshot.p50_nanos),
                ("0.9", snapshot.p90_nanos),
                ("0.95", snapshot.p95_nanos),
                ("0.99", snapshot.p99_nanos),
            ] {
                out.push_str(&format!(
                    "tool_stage_latency_nanos{{stage=\"{}\",quantile=\"{quantile}\"}} {value}\n",
                    snapshot.stage.name()
                ));
            }
            out.push_str(&format!(
                "tool_stage_latency_max_nanos{{stage=\"{}\"}} {}\n",
                snapshot.stage.name(),
                snapshot.max_nanos
            ));
            out.push_str(&format!(
                "tool_stage_observations_total{{stage=\"{}\"}} {}\n",
                snapshot.stage.name(),
                snapshot.count
            ));
        }
        out.push_str(
            "# HELP tool_events_total Ingest counters.\n# TYPE tool_events_total counter\n",
        );
        for counter in Counter::all() {
            out.push_str(&format!(
                "tool_events_total{{kind=\"{}\"}} {}\n",
                counter.name(),
                self.counter(counter)
            ));
        }
        if let Ok(g) = self.gauges.lock() {
            for (name, value) in g.iter() {
                out.push_str(&format!(
                    "{name} {value}
"
                ));
            }
        }
        out
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_stage_has_no_snapshot_rather_than_zeroes() {
        // Zero percentiles would read as "we measured, and it was instant".
        let metrics = Metrics::new();
        assert!(metrics.snapshot(Stage::Decode).is_none());
    }

    #[test]
    fn percentiles_are_ordered_and_reflect_the_distribution() {
        let metrics = Metrics::new();
        for value in 1..=1_000u64 {
            metrics.record(Stage::Decode, value * 1_000);
        }
        let snapshot = metrics.snapshot(Stage::Decode).expect("observations exist");
        assert_eq!(snapshot.count, 1_000);
        assert!(snapshot.p50_nanos <= snapshot.p90_nanos);
        assert!(snapshot.p90_nanos <= snapshot.p95_nanos);
        assert!(snapshot.p95_nanos <= snapshot.p99_nanos);
        assert!(snapshot.p99_nanos <= snapshot.max_nanos);
        // p50 of 1..1000 microseconds should sit near 500us, within the
        // histogram's 3-significant-figure precision.
        assert!(
            (495_000..=505_000).contains(&snapshot.p50_nanos),
            "p50 was {}",
            snapshot.p50_nanos
        );
    }

    #[test]
    fn a_single_huge_outlier_shows_in_the_tail_not_the_median() {
        let metrics = Metrics::new();
        for _ in 0..999 {
            metrics.record(Stage::Dispatch, 1_000);
        }
        metrics.record(Stage::Dispatch, 5_000_000_000);
        let snapshot = metrics.snapshot(Stage::Dispatch).unwrap();
        assert!(snapshot.p50_nanos < 2_000, "p50 {}", snapshot.p50_nanos);
        assert!(
            snapshot.max_nanos >= 5_000_000_000,
            "max {}",
            snapshot.max_nanos
        );
    }

    #[test]
    fn values_above_the_ceiling_are_clamped_not_lost() {
        let metrics = Metrics::new();
        metrics.record(Stage::Normalize, u64::MAX);
        let snapshot = metrics
            .snapshot(Stage::Normalize)
            .expect("the outlier must be recorded");
        assert_eq!(snapshot.count, 1);
        assert!(
            snapshot.max_nanos >= 59_000_000_000,
            "max {}",
            snapshot.max_nanos
        );
    }

    #[test]
    fn zero_is_recorded_as_the_smallest_observable_value() {
        let metrics = Metrics::new();
        metrics.record(Stage::Decode, 0);
        assert_eq!(metrics.snapshot(Stage::Decode).unwrap().count, 1);
    }

    #[test]
    fn counters_start_at_zero_and_accumulate() {
        let metrics = Metrics::new();
        assert_eq!(metrics.counter(Counter::MarketShed), 0);
        metrics.incr(Counter::MarketShed);
        metrics.add(Counter::MarketShed, 4);
        assert_eq!(metrics.counter(Counter::MarketShed), 5);
    }

    #[test]
    fn counters_saturate_instead_of_wrapping() {
        let metrics = Metrics::new();
        metrics.add(Counter::EventsDelivered, u64::MAX);
        metrics.incr(Counter::EventsDelivered);
        assert_eq!(metrics.counter(Counter::EventsDelivered), u64::MAX);
    }

    #[test]
    fn prometheus_output_includes_every_counter_and_recorded_stage() {
        let metrics = Metrics::new();
        metrics.record(Stage::Decode, 5_000);
        metrics.incr(Counter::Reconnects);
        let text = metrics.render_prometheus();
        assert!(
            text.contains("stage=\"decode\",quantile=\"0.99\""),
            "{text}"
        );
        assert!(
            text.contains("tool_events_total{kind=\"reconnects\"} 1"),
            "{text}"
        );
        assert!(text.contains("kind=\"own_wallet_dropped\"} 0"), "{text}");
        assert!(
            !text.contains("stage=\"dispatch\""),
            "an unmeasured stage must not be reported at all"
        );
    }

    #[test]
    fn metrics_are_shareable_across_threads() {
        let metrics = std::sync::Arc::new(Metrics::new());
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let metrics = std::sync::Arc::clone(&metrics);
                std::thread::spawn(move || {
                    for _ in 0..250 {
                        metrics.record(Stage::StateApply, 2_000);
                        metrics.incr(Counter::EventsDelivered);
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("worker thread panicked");
        }
        assert_eq!(metrics.counter(Counter::EventsDelivered), 1_000);
        assert_eq!(metrics.snapshot(Stage::StateApply).unwrap().count, 1_000);
    }
}
