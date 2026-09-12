# Latency-sensitive components and expected bottlenecks

**Every number in this document is a budget, not a measurement.** Nothing has
been built or timed. The point of Phase 1 is to replace these with histogram
data; where a claim is a guess, it says so.

---

## 1. What is actually latency-sensitive

| Component | Sensitivity | Why |
|---|---|---|
| Ingest decode → strategy decision | **Critical** | The sniper's entire edge |
| Build + local validation | **Critical** | On the same path |
| Signing | High | Microseconds, but on the path |
| Submission to block engine | **Critical** | Network-dominated |
| Blockhash freshness | High | A stale blockhash wastes the whole attempt |
| Confirmation tracking | Low | Correctness matters, speed does not |
| Risk checks | Low cost, high placement | Must be microseconds, and they are: in-memory comparisons |
| Ledger, intel, API, dashboard | None | Off the path by design (ADR-002) |

---

## 2. The budget

For a sniper entry, from the moment the launch transaction is visible to the
provider, to our transaction being accepted by the block engine:

| Stage | Budget | Nature | Confidence |
|---|---|---|---|
| Provider sees event → we receive it | 1–50 ms | Network + provider internals | ⚠️ Guess; depends entirely on provider and distance |
| gRPC decode + protobuf → our types | < 1 ms | CPU | ⚠️ Guess |
| Adapter decode + safety lookup | < 1 ms | CPU, cached mint data | ⚠️ Guess |
| Strategy decision | < 100 µs | Pure CPU | ⚠️ Guess |
| Build instructions | < 200 µs | CPU | ⚠️ Guess |
| Local validation | < 500 µs | CPU, cached state | ⚠️ Guess |
| Risk + reservation | < 50 µs | In-memory | ⚠️ Guess |
| Fee/tip decision | < 50 µs | Cached tip floor | ⚠️ Guess |
| **Journal fsync** | 0.1–2 ms | **Disk** | ⚠️ Measure early — this is a deliberate correctness cost (ADR-007) |
| Sign (ed25519) | < 100 µs | CPU | Reasonably certain |
| Submit → block engine accepts | 1–50 ms | Network | ⚠️ Dominated by geography |

**The conclusion that matters**: our own compute is likely to be a small
fraction of the total, and the two network legs plus the fsync dominate. That
is why ADR-019 puts the engine next to the block engine region, and why
optimizing Rust code before measuring the network would be the wrong order.

---

## 3. Expected bottlenecks, in the order they will likely bite

1. **Geography.** A home connection in one continent to a block engine in
   another can cost more than every other stage combined. Unfixable in code.
2. **Provider delivery lag.** How fast the gRPC provider forwards an event
   varies by provider and plan; this is a selection criterion
   ([03-providers-and-infra.md](03-providers-and-infra.md) §3.2), not a coding
   problem.
3. **Journal fsync.** A correctness requirement on the hot path. Mitigations if
   measurement demands: NVMe, a dedicated device, group commit across
   concurrent attempts. **Not** removing the fsync.
4. **RPC simulation**, if a strategy uses it — a full round trip, which is why
   the sniper does not (ADR-010).
5. **Jito rate limit**: 1 request/second per IP per region ✅ is a throughput
   ceiling, not a latency cost, but it becomes a queueing delay under bursts.
6. **Tail latency from allocation and lock contention** in our own code — the
   only part that is genuinely ours to fix, and the last one to look at.
7. **Backpressure and shedding**: when the market feed sheds, decisions are
   made on an incomplete view; the shed metric is therefore a latency signal.

---

## 4. Measurement methodology

Every attempt carries timestamps: `t_provider_ts` (from the update, where
available), `t_recv`, `t_decoded`, `t_decided`, `t_validated`, `t_journaled`,
`t_signed`, `t_submitted`, `t_ack`. Differences are recorded as
`hdrhistogram` metrics and exported to Prometheus, reported as p50/p90/p99/max
— never as an average, which hides exactly the tail that loses races.

Two additional measurements:
- **Slot lag**: our processing slot versus chain head, the honest measure of
  whether we are keeping up.
- **Outcome-linked latency**: latency distribution split by outcome, which
  answers "how fast did we have to be to land?" — the only number that says
  whether more optimization is worth anything.

---

## 5. Region selection (an experiment, not an opinion)

Before committing to a host: measure RTT from candidate hosts to all block
engine regions ✅ and to the candidate gRPC providers, then pin the engine,
its provider and its region to one metro. Record the numbers in
`docs/phases/09.md`. If the numbers say a different region wins, the config
changes, not the architecture.

---

## 6. Deliberate latency costs we accept

| Cost | Why we keep it |
|---|---|
| Journal fsync before signing | Prevents double execution after a crash (ADR-007) |
| `confirmed` blockhash instead of `processed` | Prevents fork-orphaned transactions (ADR-009) |
| Risk checks before every signature | The whole point |
| Signer policy re-check | Catches pipeline bugs that would otherwise sign the wrong thing |

Each is a few hundred microseconds at most, against failure modes that cost
whole positions. If a strategy cannot survive these, the answer is that the
strategy is not viable at our infrastructure level — not that the safety comes
out.

---

## 7. What we will not do

- No `unsafe` for speed without a measured, documented reason.
- No optimization before Phase 1 histograms exist.
- No claim of "low latency" in any report without p99 numbers behind it.
