# Ingest evolution and the normalized event model

Amendment from the architecture review (item 7): ShredStream must be addable
later **without changing strategies or the event model**. That requirement has
one real consequence, and it has to be paid for now rather than later.

---

## 1. The consequence: certainty is part of the event model

ShredStream delivers shreds before consensus. An event derived from a shred
may describe a transaction that **never lands**. Every other source we use
(Yellowstone, RPC websockets, replay) delivers events for transactions that at
least reached `processed`.

If certainty were not modelled now, adding ShredStream later would mean either
lying to strategies about what an event means, or changing the event type and
breaking every strategy — exactly what the review forbids.

```rust
pub enum Certainty {
    Unconfirmed,  // from shreds: may never land. Reserved for ShredStream.
    Processed,
    Confirmed,
    Finalized,
}

pub struct EventProvenance {
    pub source_id: SourceId,
    pub certainty: Certainty,
    pub slot: Slot,
    pub write_version: Option<u64>,   // accounts only
    pub recv_ts: Instant,
    pub source_ts: Option<Timestamp>,
}
```

Every `MarketEvent` carries `EventProvenance`. Every strategy declares a
`min_certainty` in its spec, and the engine will not deliver events below it.
Today nothing emits `Unconfirmed`, so nothing behaves differently — but the
contract is already correct, and turning ShredStream on later is a config
change plus one new `DataSource` implementation.

---

## 2. Event upgrades, not duplicates

The same logical event can arrive more than once at rising certainty: a shred
first, then `processed`, then `confirmed`.

```rust
pub struct EventKey { pub kind: EventKind, pub signature: Signature, pub index: u16 }
```

Events are keyed. A later delivery of the same key with higher certainty is an
**upgrade**, delivered as the same event with new provenance, not a second
event. Strategies see: `on_event(&MarketEvent)` where `event.provenance.certainty`
may rise over time for a key they have already seen.

This is also the machinery that makes `from_slot` replay after a reconnect ✅
harmless: replayed events carry keys already seen and are deduped or upgraded,
never re-fired as new triggers ([05-tx-lifecycle.md](05-tx-lifecycle.md) §3).

---

## 3. `DataSource` with declared capabilities

```rust
pub trait DataSource: Send {
    fn id(&self) -> SourceId;
    fn capabilities(&self) -> SourceCapabilities;
    async fn subscribe(&mut self, spec: &SubscriptionSpec) -> Result<(), IngestError>;
    async fn next(&mut self) -> Result<IngestEvent, IngestError>;
}

pub struct SourceCapabilities {
    pub max_certainty: Certainty,
    pub min_certainty: Certainty,
    pub account_updates: bool,
    pub block_meta: bool,
    pub failed_transactions: bool,
    pub replay_from_slot: bool,
    pub ordering: Ordering,          // PerAccountVersioned | SlotOrdered | BestEffort
}
```

The engine reads capabilities and refuses impossible configurations at
startup: a strategy needing account state cannot be wired to a source that
does not provide it; a strategy with `min_certainty: Confirmed` will never be
fed a shred-derived event. **Misconfiguration is a startup error, not a
surprise at 3am.**

| Source | max certainty | accounts | block meta | failed txs | replay |
|---|---|---|---|---|---|
| `ReplaySource` | as recorded | ✅ | ✅ | ✅ | ✅ |
| `YellowstoneSource` | Finalized | ✅ | ✅ | ✅ | ✅ (`from_slot`) |
| `RpcWsSource` (not built; see [18-environment.md](18-environment.md) §3) | Confirmed | ✅ accounts and slots only | ❌ | ❌ **no transaction feed** | ❌ |
| `ShredStreamSource` (later) | **Unconfirmed** | ❌ | ❌ | n/a | ❌ |

---

## 4. Merging sources

`MergedSource` composes several `DataSource`s behind the same trait: shreds
for early signal, Yellowstone for truth and account state. Merge rules:

1. Dedupe and upgrade by `EventKey` (§2).
2. Account state comes only from sources with `PerAccountVersioned` ordering,
   applied under `(slot, write_version)` monotonicity ✅.
3. Provenance always names the source that produced the delivered version.
4. A source falling behind or dying is a metric and an alert; the merge
   continues from whatever remains, at its lower certainty.

Strategies are unaware that merging happens.

---

## 5. Conformance suite

Every `DataSource` implementation must pass one shared test suite before it
can be used:

1. Same fixture in → identical normalized events out (ordering, keys,
   provenance except `source_id`).
2. Reconnect mid-stream → zero duplicate triggers, zero gaps.
3. Out-of-order account updates → highest `(slot, write_version)` wins.
4. Declared capabilities match observed behaviour (a source claiming
   `block_meta` must produce it).
5. Backpressure: the own-wallet stream never drops.

This is what lets ShredStream be added later with confidence: it is not
trusted because it compiles, it is trusted because it produces the same
normalized events as a source we already believe.

---

## 6. What ShredStream will require (documented, not built)

Recorded here so the later work is scoped, not discovered:

- An approved pubkey with Jito ⚠️, and a proxy process per region.
- Shred reconstruction into transactions — an entire decode layer that
  Yellowstone currently does for us.
- No account state at all: it must be paired with another source.
- UDP ingress (default port 20000) and firewall rules ⚠️.
- Strategies that want it must tolerate `Unconfirmed`: an event that never
  becomes a transaction. Any strategy acting on it must size for being wrong.

**Not in the initial phases** (review item 7).
