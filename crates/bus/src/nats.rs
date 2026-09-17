//! NATS transport.
//!
//! Publishing never waits: payloads go to a bounded queue drained by one
//! task, and a full queue drops the payload and counts it (the bus carries
//! facts outward; the trading path must not block on it). Subscriptions are
//! bridged into the same broadcast receivers the in-process bus returns.
//!
//! Subject mapping: our trailing `*` prefix wildcard becomes NATS's `>`.
//!
//! Not verified against a running NATS server in this repository's test
//! environment (none is available); the protocol client is `async-nats`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::StreamExt;
use tokio::runtime::Handle;
use tokio::sync::{broadcast, mpsc};

use crate::{Bus, BusError, InProcBus, Payload};

/// A NATS-backed bus.
#[derive(Clone)]
pub struct NatsBus {
    client: async_nats::Client,
    outbound: mpsc::Sender<(String, Payload)>,
    handle: Handle,
    dropped: Arc<AtomicU64>,
    capacity: usize,
}

/// Translate a subject to NATS syntax.
#[must_use]
pub fn nats_subject(subject: &str) -> String {
    match subject.strip_suffix('*') {
        Some(prefix) if prefix.ends_with('.') => format!("{prefix}>"),
        Some(prefix) => format!("{prefix}>"),
        None => subject.to_owned(),
    }
}

impl NatsBus {
    /// Connect. Must be called inside a tokio runtime.
    ///
    /// # Errors
    /// [`BusError::Transport`] when the server cannot be reached.
    pub async fn connect(url: &str, capacity: usize) -> Result<Self, BusError> {
        let client = async_nats::connect(url)
            .await
            .map_err(|e| BusError::Transport(e.to_string()))?;
        let (outbound, mut rx) = mpsc::channel::<(String, Payload)>(capacity.max(1));
        let publisher = client.clone();
        tokio::spawn(async move {
            while let Some((subject, payload)) = rx.recv().await {
                // A failed publish is a lost fact, not a trading failure.
                let _ = publisher.publish(subject, payload.into()).await;
            }
        });
        Ok(Self {
            client,
            outbound,
            handle: Handle::current(),
            dropped: Arc::new(AtomicU64::new(0)),
            capacity: capacity.max(1),
        })
    }

    /// Payloads dropped because the outbound queue was full.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Request/reply with a timeout.
    ///
    /// # Errors
    /// [`BusError::Transport`].
    pub async fn request(&self, subject: &str, payload: Payload) -> Result<Payload, BusError> {
        InProcBus::validate(subject)?;
        self.client
            .request(nats_subject(subject), payload.into())
            .await
            .map(|m| m.payload.to_vec())
            .map_err(|e| BusError::Transport(e.to_string()))
    }
}

impl Bus for NatsBus {
    fn publish(&self, subject: &str, payload: Payload) -> Result<usize, BusError> {
        InProcBus::validate(subject)?;
        match self.outbound.try_send((nats_subject(subject), payload)) {
            Ok(()) => Ok(1),
            Err(_) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                Ok(0)
            }
        }
    }

    fn subscribe(&self, subject: &str) -> Result<broadcast::Receiver<Payload>, BusError> {
        InProcBus::validate(subject)?;
        let (tx, rx) = broadcast::channel(self.capacity);
        let client = self.client.clone();
        let subject = nats_subject(subject);
        self.handle.spawn(async move {
            let Ok(mut sub) = client.subscribe(subject).await else {
                return;
            };
            while let Some(message) = sub.next().await {
                if tx.send(message.payload.to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards_map_to_nats_tail_tokens() {
        assert_eq!(nats_subject("tool.engine.a.status"), "tool.engine.a.status");
        assert_eq!(nats_subject("tool.engine.*"), "tool.engine.>");
    }

    #[tokio::test]
    async fn connecting_to_nothing_is_a_transport_error_not_a_hang() {
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            NatsBus::connect("nats://127.0.0.1:1", 8),
        )
        .await
        .expect("connect returns");
        assert!(matches!(r, Err(BusError::Transport(_))));
    }
}
