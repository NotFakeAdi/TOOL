//! The event bus abstraction, plus an in-process implementation.
//!
//! The in-process bus is what tests and single-process deployments use;
//! [`nats::NatsBus`] carries the same subjects between processes.
//!
//! The bus is never in the trading decision path: it carries facts outward.

pub mod nats;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use thiserror::Error;
use tokio::sync::broadcast;

/// A subject name, e.g. `trade.fill`.
pub type Subject = String;

/// An opaque payload. Encoding is the caller's business; protobuf in
/// production, bytes here.
pub type Payload = Vec<u8>;

/// Bus failures.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum BusError {
    /// The bus was poisoned by a panicking writer.
    #[error("bus lock poisoned")]
    Poisoned,
    /// The transport failed.
    #[error("bus transport: {0}")]
    Transport(String),
    /// Subject did not match the allowed grammar.
    #[error("invalid subject '{0}'")]
    InvalidSubject(String),
}

/// Publish/subscribe transport.
pub trait Bus: Send + Sync {
    /// Publish a payload to a subject. Returns the number of receivers that
    /// were listening, which is informational only: publishing to nobody is
    /// not an error.
    ///
    /// # Errors
    /// [`BusError`] if the subject is invalid or internal state is poisoned.
    fn publish(&self, subject: &str, payload: Payload) -> Result<usize, BusError>;

    /// Subscribe to a subject, or to a prefix using a trailing `*`.
    ///
    /// # Errors
    /// [`BusError`] if the subject is invalid or internal state is poisoned.
    fn subscribe(&self, subject: &str) -> Result<broadcast::Receiver<Payload>, BusError>;
}

/// An in-process bus backed by one broadcast channel per registered subject.
#[derive(Clone)]
pub struct InProcBus {
    channels: Arc<RwLock<HashMap<Subject, broadcast::Sender<Payload>>>>,
    capacity: usize,
}

impl InProcBus {
    /// Create a bus whose per-subject buffer holds `capacity` messages.
    ///
    /// A slow subscriber that exceeds the buffer receives
    /// [`broadcast::error::RecvError::Lagged`] rather than blocking the
    /// publisher: the trading path must never wait on a consumer.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            channels: Arc::new(RwLock::new(HashMap::new())),
            capacity: capacity.max(1),
        }
    }

    pub(crate) fn validate(subject: &str) -> Result<(), BusError> {
        let body = subject.strip_suffix('*').unwrap_or(subject);
        let ok = !subject.is_empty()
            && body
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-');
        if ok {
            Ok(())
        } else {
            Err(BusError::InvalidSubject(subject.to_owned()))
        }
    }

    /// Subjects a publish on `subject` should reach: the exact subject plus any
    /// registered prefix wildcard that covers it.
    fn matching_senders(&self, subject: &str) -> Result<Vec<broadcast::Sender<Payload>>, BusError> {
        let guard = self.channels.read().map_err(|_| BusError::Poisoned)?;
        Ok(guard
            .iter()
            .filter(|(registered, _)| match registered.strip_suffix('*') {
                Some(prefix) => subject.starts_with(prefix),
                None => registered.as_str() == subject,
            })
            .map(|(_, sender)| sender.clone())
            .collect())
    }
}

impl Default for InProcBus {
    fn default() -> Self {
        Self::new(1024)
    }
}

impl Bus for InProcBus {
    fn publish(&self, subject: &str, payload: Payload) -> Result<usize, BusError> {
        Self::validate(subject)?;
        let senders = self.matching_senders(subject)?;
        let mut delivered = 0;
        for sender in senders {
            // An Err means every receiver for that subject has been dropped,
            // which is not a publish failure.
            if let Ok(count) = sender.send(payload.clone()) {
                delivered += count;
            }
        }
        Ok(delivered)
    }

    fn subscribe(&self, subject: &str) -> Result<broadcast::Receiver<Payload>, BusError> {
        Self::validate(subject)?;
        let mut guard = self.channels.write().map_err(|_| BusError::Poisoned)?;
        let sender = guard
            .entry(subject.to_owned())
            .or_insert_with(|| broadcast::channel(self.capacity).0);
        Ok(sender.subscribe())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn publish_reaches_an_exact_subscriber() {
        let bus = InProcBus::default();
        let mut rx = bus.subscribe("trade.fill").unwrap();
        assert_eq!(bus.publish("trade.fill", b"one".to_vec()).unwrap(), 1);
        assert_eq!(rx.recv().await.unwrap(), b"one".to_vec());
    }

    #[tokio::test]
    async fn a_prefix_wildcard_receives_matching_subjects() {
        let bus = InProcBus::default();
        let mut rx = bus.subscribe("events.market.*").unwrap();
        bus.publish("events.market.swap", b"swap".to_vec()).unwrap();
        assert_eq!(rx.recv().await.unwrap(), b"swap".to_vec());
    }

    #[tokio::test]
    async fn a_wildcard_does_not_receive_unrelated_subjects() {
        let bus = InProcBus::default();
        let mut rx = bus.subscribe("events.market.*").unwrap();
        bus.publish("control.command", b"stop".to_vec()).unwrap();
        assert!(
            rx.try_recv().is_err(),
            "unrelated subject must not be delivered"
        );
    }

    #[test]
    fn publishing_with_no_subscribers_is_not_an_error() {
        let bus = InProcBus::default();
        assert_eq!(bus.publish("trade.fill", b"x".to_vec()).unwrap(), 0);
    }

    #[test]
    fn invalid_subjects_are_rejected() {
        let bus = InProcBus::default();
        assert!(matches!(
            bus.publish("bad subject", vec![]),
            Err(BusError::InvalidSubject(_))
        ));
        assert!(matches!(
            bus.subscribe(""),
            Err(BusError::InvalidSubject(_))
        ));
    }

    #[tokio::test]
    async fn a_slow_subscriber_lags_instead_of_blocking_the_publisher() {
        // The property that matters: the publisher (the trading path) is never
        // held up by a consumer that cannot keep up.
        let bus = InProcBus::new(2);
        let mut rx = bus.subscribe("trade.attempt").unwrap();
        for i in 0..5u8 {
            bus.publish("trade.attempt", vec![i]).unwrap();
        }
        let err = rx.recv().await.expect_err("expected a lag error");
        assert!(
            matches!(err, broadcast::error::RecvError::Lagged(_)),
            "got {err:?}"
        );
    }
}
