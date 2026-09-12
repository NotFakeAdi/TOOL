//! Deterministic replay, from recordings or hand-written fixtures.
//!
//! This is the source every offline test uses, and the reason the ingest layer
//! is behind a trait: the same normalized events are produced with no network,
//! identically, on every run.
//!
//! Two input formats, for two different jobs:
//!
//! - **Recordings** ([`crate::record`]): full-fidelity captures of what a live
//!   source produced. Used to prove decode and ordering behaviour.
//! - **Fixtures** (this module): compact, hand-written JSON describing
//!   already-decoded market events. Used to drive strategy tests, where
//!   writing a byte-exact capture by hand would be unreadable. Account
//!   addresses are written as a single byte and expanded to 32 identical
//!   bytes; that is a fixture convenience, not a chain encoding.

use std::collections::VecDeque;

use serde::Deserialize;
use tool_types::{
    Amount, Certainty, EventKey, EventKind, EventProvenance, MarketEvent, MarketPayload,
    ProtocolId, Pubkey, Signature, Slot, SourceId,
};

use crate::record::Recording;
use crate::{DataSource, IngestError, IngestEvent, Ordering, SourceCapabilities};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FixtureCertainty {
    Unconfirmed,
    Processed,
    Confirmed,
    Finalized,
}

impl From<FixtureCertainty> for Certainty {
    fn from(value: FixtureCertainty) -> Self {
        match value {
            FixtureCertainty::Unconfirmed => Self::Unconfirmed,
            FixtureCertainty::Processed => Self::Processed,
            FixtureCertainty::Confirmed => Self::Confirmed,
            FixtureCertainty::Finalized => Self::Finalized,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FixtureProtocol {
    PumpFun,
    PumpSwap,
    RaydiumCpmm,
    RaydiumAmmV4,
}

impl From<FixtureProtocol> for ProtocolId {
    fn from(value: FixtureProtocol) -> Self {
        match value {
            FixtureProtocol::PumpFun => Self::PumpFun,
            FixtureProtocol::PumpSwap => Self::PumpSwap,
            FixtureProtocol::RaydiumCpmm => Self::RaydiumCpmm,
            FixtureProtocol::RaydiumAmmV4 => Self::RaydiumAmmV4,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum FixtureEvent {
    Slot {
        slot: u64,
    },
    BlockMeta {
        slot: u64,
        block_height: u64,
        blockhash: u8,
    },
    PoolCreated {
        slot: u64,
        certainty: FixtureCertainty,
        signature: u8,
        #[serde(default)]
        index: u16,
        protocol: FixtureProtocol,
        pool: u8,
        base_mint: u8,
        quote_mint: u8,
        creator: Option<u8>,
    },
    Swap {
        slot: u64,
        certainty: FixtureCertainty,
        signature: u8,
        #[serde(default)]
        index: u16,
        protocol: FixtureProtocol,
        pool: u8,
        trader: u8,
        base_raw: u64,
        quote_raw: u64,
        decimals: u8,
        base_is_input: bool,
    },
    Migration {
        slot: u64,
        certainty: FixtureCertainty,
        signature: u8,
        #[serde(default)]
        index: u16,
        from: FixtureProtocol,
        to: FixtureProtocol,
        base_mint: u8,
        pool: Option<u8>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    events: Vec<FixtureEvent>,
}

fn key(byte: u8) -> Pubkey {
    Pubkey::new([byte; 32])
}

fn signature(byte: u8) -> Signature {
    Signature::new([byte; 64])
}

fn provenance(slot: u64, certainty: Certainty) -> EventProvenance {
    EventProvenance {
        source_id: SourceId::Replay,
        certainty,
        slot: Slot(slot),
        write_version: None,
        // Replay is deterministic, so the receive timestamp is fixed rather
        // than read from a clock. Nothing under test may use it for logic.
        recv_millis: 0,
    }
}

impl FixtureEvent {
    fn into_ingest_event(self) -> IngestEvent {
        match self {
            Self::Slot { slot } => IngestEvent::Slot { slot: Slot(slot) },
            Self::BlockMeta {
                slot,
                block_height,
                blockhash,
            } => IngestEvent::BlockMeta {
                slot: Slot(slot),
                block_height,
                blockhash: [blockhash; 32],
            },
            Self::PoolCreated {
                slot,
                certainty,
                signature: sig,
                index,
                protocol,
                pool,
                base_mint,
                quote_mint,
                creator,
            } => IngestEvent::Market(MarketEvent {
                key: EventKey {
                    kind: EventKind::PoolCreated,
                    signature: signature(sig),
                    index,
                },
                provenance: provenance(slot, certainty.into()),
                payload: MarketPayload::PoolCreated {
                    protocol: protocol.into(),
                    pool: key(pool),
                    base_mint: key(base_mint),
                    quote_mint: key(quote_mint),
                    creator: creator.map(key),
                },
            }),
            Self::Swap {
                slot,
                certainty,
                signature: sig,
                index,
                protocol,
                pool,
                trader,
                base_raw,
                quote_raw,
                decimals,
                base_is_input,
            } => IngestEvent::Market(MarketEvent {
                key: EventKey {
                    kind: EventKind::Swap,
                    signature: signature(sig),
                    index,
                },
                provenance: provenance(slot, certainty.into()),
                payload: MarketPayload::Swap {
                    protocol: protocol.into(),
                    pool: key(pool),
                    trader: key(trader),
                    base_in: Amount::new(base_raw, decimals),
                    quote_in: Amount::new(quote_raw, 9),
                    base_is_input,
                },
            }),
            Self::Migration {
                slot,
                certainty,
                signature: sig,
                index,
                from,
                to,
                base_mint,
                pool,
            } => IngestEvent::Market(MarketEvent {
                key: EventKey {
                    kind: EventKind::Migration,
                    signature: signature(sig),
                    index,
                },
                provenance: provenance(slot, certainty.into()),
                payload: MarketPayload::Migration {
                    from: from.into(),
                    to: to.into(),
                    base_mint: key(base_mint),
                    pool: pool.map(key),
                },
            }),
        }
    }
}

/// A source that replays a recorded sequence.
#[derive(Debug)]
pub struct ReplaySource {
    events: VecDeque<IngestEvent>,
    capabilities: SourceCapabilities,
}

impl ReplaySource {
    /// Build from already-constructed events.
    #[must_use]
    pub fn from_events(events: Vec<IngestEvent>) -> Self {
        let account_updates = events.iter().any(|e| matches!(e, IngestEvent::Account(_)));
        let block_meta = events
            .iter()
            .any(|e| matches!(e, IngestEvent::BlockMeta { .. }));
        Self {
            events: events.into(),
            capabilities: SourceCapabilities {
                max_certainty: Certainty::Finalized,
                min_certainty: Certainty::Unconfirmed,
                account_updates,
                block_meta,
                failed_transactions: true,
                replay_from_slot: true,
                // Recordings preserve arrival order, including deliberate
                // out-of-order account updates, so per-account versioning is
                // what a consumer must rely on.
                ordering: Ordering::PerAccountVersioned,
            },
        }
    }

    /// Replay a full-fidelity recording.
    #[must_use]
    pub fn from_recording(recording: Recording) -> Self {
        Self::from_events(recording.events)
    }

    /// Parse a compact market-event fixture.
    ///
    /// # Errors
    /// [`IngestError::Decode`] if the JSON does not match the fixture schema.
    /// Unknown fields are rejected, so a renamed field in a fixture is a test
    /// failure rather than a silently dropped value.
    pub fn from_fixture_json(json: &str) -> Result<Self, IngestError> {
        let fixture: Fixture =
            serde_json::from_str(json).map_err(|e| IngestError::Decode(e.to_string()))?;
        Ok(Self::from_events(
            fixture
                .events
                .into_iter()
                .map(FixtureEvent::into_ingest_event)
                .collect(),
        ))
    }

    /// How many events remain.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.events.len()
    }
}

impl DataSource for ReplaySource {
    fn id(&self) -> SourceId {
        SourceId::Replay
    }

    fn capabilities(&self) -> SourceCapabilities {
        self.capabilities
    }

    async fn next(&mut self) -> Result<Option<IngestEvent>, IngestError> {
        Ok(self.events.pop_front())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Admission, CertaintyGate, EventTracker};

    const BASIC: &str = include_str!("../fixtures/replay-basic.json");

    async fn drain(json: &str) -> Vec<IngestEvent> {
        let mut source = ReplaySource::from_fixture_json(json).expect("fixture must parse");
        let mut out = Vec::new();
        while let Some(event) = source.next().await.expect("replay must not fail") {
            out.push(event);
        }
        out
    }

    fn market_events(events: Vec<IngestEvent>) -> Vec<MarketEvent> {
        events
            .into_iter()
            .filter_map(|e| match e {
                IngestEvent::Market(m) => Some(m),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn the_fixture_parses_and_yields_every_event() {
        assert_eq!(drain(BASIC).await.len(), 7);
    }

    #[tokio::test]
    async fn replay_is_deterministic_across_ten_runs() {
        // Acceptance criterion 1.
        let first = drain(BASIC).await;
        for run in 1..10 {
            assert_eq!(drain(BASIC).await, first, "run {run} differed from run 0");
        }
    }

    #[tokio::test]
    async fn a_redelivered_event_is_deduplicated() {
        // The fixture contains the same pool-created event twice, as a
        // reconnect replay would deliver it.
        let mut tracker = EventTracker::new();
        let admissions: Vec<Admission> = market_events(drain(BASIC).await)
            .iter()
            .map(|m| tracker.admit(m))
            .collect();
        assert!(
            admissions.contains(&Admission::Duplicate),
            "the repeated event must be seen as a duplicate: {admissions:?}"
        );
    }

    #[tokio::test]
    async fn a_higher_certainty_redelivery_upgrades_rather_than_duplicating() {
        let mut tracker = EventTracker::new();
        let upgrades = market_events(drain(BASIC).await)
            .iter()
            .filter(|m| matches!(tracker.admit(m), Admission::Upgraded { .. }))
            .count();
        assert_eq!(
            upgrades, 1,
            "the fixture contains exactly one certainty upgrade"
        );
    }

    #[tokio::test]
    async fn the_fixture_contains_an_unconfirmed_event_that_a_confirmed_gate_drops() {
        let gate = CertaintyGate::new(Certainty::Confirmed);
        let blocked = market_events(drain(BASIC).await)
            .iter()
            .filter(|m| !gate.allows_market(m))
            .count();
        assert!(
            blocked > 0,
            "the fixture must exercise the gate, or certainty is untested"
        );
    }

    #[tokio::test]
    async fn block_meta_carries_the_block_height_expiry_depends_on() {
        let heights: Vec<u64> = drain(BASIC)
            .await
            .into_iter()
            .filter_map(|e| match e {
                IngestEvent::BlockMeta { block_height, .. } => Some(block_height),
                _ => None,
            })
            .collect();
        assert_eq!(heights, vec![95]);
    }

    #[test]
    fn an_unknown_fixture_field_is_rejected() {
        let json = r#"{"events":[{"type":"slot","slot":1,"unexpected":true}]}"#;
        assert!(
            ReplaySource::from_fixture_json(json).is_err(),
            "typos must fail loudly"
        );
    }

    #[test]
    fn malformed_json_is_reported_not_panicked() {
        assert!(matches!(
            ReplaySource::from_fixture_json("{not json"),
            Err(IngestError::Decode(_))
        ));
    }

    #[tokio::test]
    async fn an_exhausted_source_returns_none() {
        let mut source = ReplaySource::from_events(vec![]);
        assert!(source.next().await.unwrap().is_none());
    }

    #[test]
    fn declared_capabilities_match_what_the_events_actually_contain() {
        // A source claiming block meta it does not deliver would pass
        // negotiation and then starve the blockhash service.
        let with_meta = ReplaySource::from_events(vec![IngestEvent::BlockMeta {
            slot: Slot(1),
            block_height: 1,
            blockhash: [0; 32],
        }]);
        assert!(with_meta.capabilities().block_meta);

        let without = ReplaySource::from_events(vec![IngestEvent::Slot { slot: Slot(1) }]);
        assert!(!without.capabilities().block_meta);
        assert!(!without.capabilities().account_updates);
    }
}
