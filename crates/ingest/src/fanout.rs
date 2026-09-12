//! Lane separation and backpressure.
//!
//! The rule, from `docs/ARCHITECTURE.md` §4.3: under load the engine sheds
//! **market** events and never **own-wallet** events. A dropped market event
//! costs an opportunity; a dropped own-wallet event corrupts accounting, which
//! is unrecoverable without a reconciliation pass.
//!
//! So the two lanes behave differently on a full channel:
//! - market: drop the event, count it, keep going
//! - own wallet: wait for room, applying backpressure to the source

use std::sync::Arc;

use tokio::sync::mpsc;
use tool_metrics::{Counter, Metrics};

use crate::IngestEvent;

/// Which lane an event belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    /// Everything about the market at large. May be shed under load.
    Market,
    /// Anything touching our own wallets. Never shed.
    OwnWallet,
}

/// What happened to a dispatched event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// Handed to the consumer.
    Delivered,
    /// Dropped because the market lane was full. Counted.
    Shed,
    /// The consumer is gone.
    Closed,
}

/// The receiving ends, handed to consumers.
#[derive(Debug)]
pub struct Receivers {
    /// Market lane.
    pub market: mpsc::Receiver<IngestEvent>,
    /// Own-wallet lane.
    pub own_wallet: mpsc::Receiver<IngestEvent>,
}

/// Splits an event stream into the two lanes.
#[derive(Debug, Clone)]
pub struct Fanout {
    market: mpsc::Sender<IngestEvent>,
    own_wallet: mpsc::Sender<IngestEvent>,
    metrics: Arc<Metrics>,
}

impl Fanout {
    /// Create the fanout and its receivers.
    ///
    /// The market capacity bounds how far behind a consumer may fall before
    /// events are shed. The own-wallet capacity bounds memory only: that lane
    /// waits rather than dropping.
    #[must_use]
    pub fn new(
        market_capacity: usize,
        own_wallet_capacity: usize,
        metrics: Arc<Metrics>,
    ) -> (Self, Receivers) {
        let (market_tx, market_rx) = mpsc::channel(market_capacity.max(1));
        let (own_tx, own_rx) = mpsc::channel(own_wallet_capacity.max(1));
        (
            Self {
                market: market_tx,
                own_wallet: own_tx,
                metrics,
            },
            Receivers {
                market: market_rx,
                own_wallet: own_rx,
            },
        )
    }

    /// Dispatch an event to its lane.
    ///
    /// Market events are offered without waiting. Own-wallet events wait for
    /// room, which pushes backpressure up to the source rather than losing
    /// accounting data.
    pub async fn dispatch(&self, lane: Lane, event: IngestEvent) -> DispatchOutcome {
        match lane {
            Lane::Market => match self.market.try_send(event) {
                Ok(()) => {
                    self.metrics.incr(Counter::EventsDelivered);
                    DispatchOutcome::Delivered
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    self.metrics.incr(Counter::MarketShed);
                    DispatchOutcome::Shed
                }
                Err(mpsc::error::TrySendError::Closed(_)) => DispatchOutcome::Closed,
            },
            Lane::OwnWallet => match self.own_wallet.send(event).await {
                Ok(()) => {
                    self.metrics.incr(Counter::EventsDelivered);
                    DispatchOutcome::Delivered
                }
                Err(_) => {
                    // The consumer is gone, so this own-wallet event is lost.
                    // It is counted because the invariant "own-wallet drops are
                    // always zero" must fail loudly if it is ever broken.
                    self.metrics.incr(Counter::OwnWalletDropped);
                    DispatchOutcome::Closed
                }
            },
        }
    }

    /// How many market events have been shed.
    #[must_use]
    pub fn shed_count(&self) -> u64 {
        self.metrics.counter(Counter::MarketShed)
    }

    /// How many own-wallet events were lost. Must be zero.
    #[must_use]
    pub fn own_wallet_dropped(&self) -> u64 {
        self.metrics.counter(Counter::OwnWalletDropped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_types::Slot;

    fn event(slot: u64) -> IngestEvent {
        IngestEvent::Slot { slot: Slot(slot) }
    }

    #[tokio::test]
    async fn a_delivered_event_reaches_its_lane() {
        let metrics = Arc::new(Metrics::new());
        let (fanout, mut receivers) = Fanout::new(4, 4, Arc::clone(&metrics));
        assert_eq!(
            fanout.dispatch(Lane::Market, event(1)).await,
            DispatchOutcome::Delivered
        );
        assert_eq!(receivers.market.recv().await.unwrap(), event(1));
        assert_eq!(metrics.counter(Counter::EventsDelivered), 1);
    }

    #[tokio::test]
    async fn lanes_are_independent() {
        let metrics = Arc::new(Metrics::new());
        let (fanout, mut receivers) = Fanout::new(4, 4, metrics);
        fanout.dispatch(Lane::Market, event(1)).await;
        fanout.dispatch(Lane::OwnWallet, event(2)).await;
        assert_eq!(receivers.market.recv().await.unwrap(), event(1));
        assert_eq!(receivers.own_wallet.recv().await.unwrap(), event(2));
    }

    #[tokio::test]
    async fn a_full_market_lane_sheds_and_counts_instead_of_blocking() {
        let metrics = Arc::new(Metrics::new());
        let (fanout, _receivers) = Fanout::new(2, 2, Arc::clone(&metrics));
        assert_eq!(
            fanout.dispatch(Lane::Market, event(1)).await,
            DispatchOutcome::Delivered
        );
        assert_eq!(
            fanout.dispatch(Lane::Market, event(2)).await,
            DispatchOutcome::Delivered
        );
        // Third does not fit and must not wait.
        assert_eq!(
            fanout.dispatch(Lane::Market, event(3)).await,
            DispatchOutcome::Shed
        );
        assert_eq!(fanout.shed_count(), 1);
        assert_eq!(fanout.own_wallet_dropped(), 0);
    }

    #[tokio::test]
    async fn a_ten_times_burst_sheds_market_events_but_never_own_wallet_events() {
        // Acceptance criterion 5. The market consumer is deliberately absent,
        // while the own-wallet consumer drains concurrently.
        let metrics = Arc::new(Metrics::new());
        let capacity = 16;
        let burst = capacity * 10;
        let (fanout, receivers) = Fanout::new(capacity, capacity, Arc::clone(&metrics));
        let Receivers {
            market: _market,
            mut own_wallet,
        } = receivers;

        let drain = tokio::spawn(async move {
            let mut seen = 0usize;
            while own_wallet.recv().await.is_some() {
                seen += 1;
            }
            seen
        });

        for index in 0..burst {
            let slot = u64::try_from(index).expect("burst index fits in u64");
            fanout.dispatch(Lane::Market, event(slot)).await;
            fanout.dispatch(Lane::OwnWallet, event(slot)).await;
        }
        drop(fanout);

        let own_received = drain.await.expect("drain task panicked");
        assert_eq!(own_received, burst, "every own-wallet event must arrive");
        assert_eq!(
            metrics.counter(Counter::OwnWalletDropped),
            0,
            "own-wallet drops must be zero"
        );
        assert_eq!(
            metrics.counter(Counter::MarketShed),
            u64::try_from(burst - capacity).expect("shed count fits in u64"),
            "everything beyond the market buffer must be shed and counted"
        );
    }

    #[tokio::test]
    async fn a_closed_market_lane_is_reported_not_counted_as_shed() {
        let metrics = Arc::new(Metrics::new());
        let (fanout, receivers) = Fanout::new(2, 2, Arc::clone(&metrics));
        drop(receivers);
        assert_eq!(
            fanout.dispatch(Lane::Market, event(1)).await,
            DispatchOutcome::Closed
        );
        assert_eq!(metrics.counter(Counter::MarketShed), 0);
    }

    #[tokio::test]
    async fn a_lost_own_wallet_event_is_counted_so_the_invariant_fails_loudly() {
        let metrics = Arc::new(Metrics::new());
        let (fanout, receivers) = Fanout::new(2, 2, Arc::clone(&metrics));
        drop(receivers);
        assert_eq!(
            fanout.dispatch(Lane::OwnWallet, event(1)).await,
            DispatchOutcome::Closed
        );
        assert_eq!(
            metrics.counter(Counter::OwnWalletDropped),
            1,
            "a lost own-wallet event must be visible, not silent"
        );
    }
}
