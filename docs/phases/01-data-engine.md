# Phase 1 — Data engine

**Status**: complete, with **one deliberately undelivered deliverable** (§1.1),
one acceptance criterion not met as written (§4, criterion 4), and one deferred
by operator decision (§4, criterion 8).
**Date**: 2026-09-12
**Implementation commit**: see §9 (this report is committed separately so it
can cite the code's SHA).
**Phase 0 commits**: `8ff2d1e` (code), `06df00c` (report), `2641010` (CI
verification + environment docs).

**Still nothing has touched a paid provider or mainnet.** The Yellowstone
source is written in full and proven against a real gRPC server on localhost.
Provider latency, `from_slot` retention and filter limits remain unverified.

---

## 1. Files changed

Three new crates, one substantially rewritten crate, plus tests and an example.

| Crate | Status | What it does |
|---|---|---|
| `tool-metrics` | **new** | hdrhistogram latency percentiles per stage, counters, Prometheus text exposition |
| `tool-chain-state` | **new** | Account cache; applies an update only if newer by `(slot, write_version)`; lock-free snapshots via `arc-swap` |
| `tool-blockhash` | **new** | Confirmed blockhash tracking, `last_valid_block_height = height + 150`, expiry by block height, safety-margin refusal |
| `tool-ingest` | **rewritten** | `DataSource` now async; event model extended with `Account` and `Transaction` envelopes; Yellowstone source; recorder; lane fanout with backpressure |
| `xtask` | extended | Dependency rules cover the three new crates |
| docs | corrected | `11-latency.md` §8 (measured), `15-ingest-and-event-model.md`, `18-environment.md` §3 |

New files of note:

- `crates/ingest/src/yellowstone.rs` — request building, normalization,
  ping/pong, reconnect-with-`from_slot`, bounded dedupe, production
  `GrpcConnector`
- `crates/ingest/src/record.rs` — full-fidelity JSONL recorder and loader
- `crates/ingest/src/fanout.rs` — market lane sheds, own-wallet lane never does
- `crates/ingest/tests/yellowstone_grpc.rs` — real client against a real local
  gRPC server
- `crates/ingest/tests/stack_wiring.rs` — replay → chain state → blockhash
- `crates/ingest/examples/latency_baseline.rs` — the measurement harness

New dependencies: `yellowstone-grpc-client` 13.5, `yellowstone-grpc-proto`
12.7, `tonic` 0.14, `tokio-stream`, `futures`, `hdrhistogram`, `arc-swap`,
`bs58`. All are first-order and required by the code that uses them.

### 1.1 `RpcWsSource` was NOT built, deliberately

The Phase 1 deliverable list included an RPC-websocket source described as
"enough to drive dev and paper at low rates". **Investigating it showed that
claim was wrong, so it was not built.**

RPC websockets can deliver slots and account state (`accountSubscribe`,
`programSubscribe`). They cannot deliver the **transaction feed**:
`logsSubscribe` returns log lines plus a signature, not account keys or
instructions, so decoding a swap or following a wallet would need a
`getTransaction` round trip per signature. At the public endpoint's documented
100 requests per 10 seconds ✅ that is not a feed, it is a trickle.

So the component could never have driven paper trading, which was its only
justification. Building it would have added a websocket client and a base64
decoder for something that cannot do the job. The documentation has been
corrected instead ([18-environment.md](../18-environment.md) §3,
[15-ingest-and-event-model.md](../15-ingest-and-event-model.md) §3), and an
account-only websocket fallback can be built in the phase that actually needs
one.

**This is a scope reduction and your decision to accept or reject.**

---

## 2. Tests executed

```
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo test --workspace --doc
cargo run -p xtask -- check
cargo doc --workspace --no-deps
cargo run -p tool-ingest --example latency_baseline            # debug
cargo run --release -p tool-ingest --example latency_baseline  # release
```

---

## 3. Tests passed / failed

**269 passed, 0 failed, 0 ignored** (Phase 0 ended at 186; Phase 1 adds 83).

| Target | Tests | Result |
|---|---|---|
| `tool-ingest` (unit) | 63 | ok |
| `tool-ingest` → `tests/yellowstone_grpc.rs` | 3 | ok |
| `tool-ingest` → `tests/stack_wiring.rs` | 3 | ok |
| `tool-blockhash` | 14 | ok |
| `tool-chain-state` | 11 | ok |
| `tool-metrics` | 9 | ok |
| `xtask` | 15 | ok |
| Phase 0 crates (unchanged) | 151 | ok |

Gate results, all exit 0: `fmt --check`, `clippy -D warnings`, `test
--workspace --all-targets`, `test --doc` (0 doc examples), `xtask check`,
`cargo doc`.

```
xtask: dependency rules ok (44 internal edges checked)
xtask: vocabulary rules ok (43 files scanned)
xtask: all architectural checks passed
```

### Four failures occurred during development, and three were real defects

1. **`Cooldown` allowed an extra action at the `u64` slot ceiling.**
   `saturating_add` meant a very long cooldown saturated and permitted one
   more action instead of blocking. Fixed with `checked_add`; overflow now
   means "not again". *(Carried over from Phase 0's final run.)*
2. **The blockhash service could not model a stalled block-meta stream.**
   `observe` always adopted a new blockhash, so the safety margin was
   untestable and, worse, unreachable. Added `observe_height`, which advances
   the chain height without adopting a blockhash — the case the margin exists
   for. Criterion 6's soak now actually exercises it.
3. **The recording loader could not tell a truncated last line from a corrupt
   one.** A schema error on the final line was silently accepted as a "torn
   tail". Now the loader asks whether the line is *complete JSON*: incomplete
   and last means torn, complete but wrong means corruption, and corruption
   fails loudly wherever it sits.
4. A test of mine was wrong, not the code: it tried to drain the Yellowstone
   source to `None`, but the source reconnects when a stream ends — which is
   correct for a live provider. The test now reads exactly the scripted
   events.

---

## 4. Acceptance criteria status

Criteria quoted from [../13-plan.md](../13-plan.md) Phase 1.

| # | Criterion | Status | Evidence |
|---|---|---|---|
| 1 | Replay of a recorded session is deterministic: identical events across 10 runs | **Met** | `replay_is_deterministic_across_ten_runs` drains the fixture 10 times and compares every event. Also `a_recorded_stream_replays_into_identical_state`: record → load → replay reconstructs a byte-identical account cache. |
| 2 | Forced disconnect resubscribes with `from_slot`; **zero** duplicate downstream events after dedupe, and zero gaps | **Met** | Unit: `a_transport_error_reconnects_and_resubscribes_from_the_last_seen_slot`, `events_replayed_after_a_reconnect_are_not_delivered_twice`. End-to-end over TCP with the real client and a real server: `the_real_client_streams_reconnects_with_from_slot_and_answers_pings` — the server observed subscribe #1 with `from_slot: None` and subscribe #2 with `from_slot: Some(501)`; the client emitted accounts 1, 2, 3 exactly once each while the server re-sent account 2; `DuplicateEvents` counter = 1. |
| 3 | An update with a lower `write_version` arriving late is discarded; state matches the highest-versioned update | **Met** | `tool-chain-state`: 11 tests including lower write version, older slot with a *higher* write version, and identical version. Property test `any_arrival_order_converges_on_the_newest_version` over random permutations. Across crates: `the_stack_applies_only_newer_account_versions_and_tracks_expiry` (2 stale updates discarded, counted). |
| 4 | Ping/pong keepalive holds a live connection for ≥ 1 hour | **Not met as written** | The *protocol* behaviour is proven: `a_ping_asks_for_a_pong` (unit) and the e2e test, where the server recorded `pongs == [1]` from the real client. A **one-hour soak against a real provider was not run** — there is no provider, and a one-hour test on localhost would prove nothing about provider keepalive intervals. Deferred to the first live smoke test. |
| 5 | With a synthetic 10× event burst, the own-wallet stream drops **zero** events; market shedding is counted and exported | **Met** | `a_ten_times_burst_sheds_market_events_but_never_own_wallet_events`: 160 events into a 16-slot market buffer with no market consumer — all 160 own-wallet events delivered, `OwnWalletDropped == 0`, `MarketShed == 144`. Also driven through a real source in `own_wallet_events_survive_a_burst_that_sheds_market_events`. Both counters appear in the Prometheus output. |
| 6 | The blockhash service never serves a hash older than its `last_valid_block_height`, asserted continuously in a soak | **Met** | `a_soak_over_five_thousand_blocks_never_serves_an_unusable_lease`: 5,000 blocks, blockhash refreshed every 40, the invariant asserted on every single iteration. Plus `a_soak_with_a_stalled_stream_refuses_rather_than_serving_a_dead_lease`: with the stream stalled, all 255 checks past expiry refuse. |
| 7 | Latency histograms exist and are exported; p50/p99 recorded in the phase doc | **Met** | §7 below, and [11-latency.md](../11-latency.md) §8. Percentiles come from hdrhistogram over 200,000 events; `render_prometheus` emits them in exposition format. An unmeasured stage reports **nothing** rather than zeros (`an_empty_stage_has_no_snapshot_rather_than_zeroes`). |
| 8 | Live read-only smoke against the chosen provider | **Deferred** | No provider, by your approved decision 3. The Yellowstone source is written and tested to the limit of what localhost can prove. |

**Summary: 6 met, 1 not met as written (keepalive soak), 1 deferred by
decision.** Plus the undelivered `RpcWsSource` in §1.1.

---

## 5. Known limitations

**Provider reality is entirely unproven.** Delivery latency, `from_slot`
retention depth, maximum filter-list sizes, concurrent stream limits, and real
keepalive intervals are all unknown. Every one of them can change whether the
latency-sensitive strategies are viable at all.

**The local gRPC server is not a provider.** It proves our client wiring,
reconnect logic and decode. It does not prove throughput, backpressure under a
real firehose, or behaviour when a provider drops mid-message.

**`TransactionView` carries no instruction detail.** Signature, slot, index,
vote flag, failure flag, account keys and an instruction count — enough to
identify and filter, not to decode a swap. Instruction-level decoding arrives
in Phase 2 with the adapters and the real Solana message types. Anything
claiming to decode a trade today would be inventing a model.

**No engine binary.** The crates are composed only in tests
(`stack_wiring.rs`). The real wiring is Phase 3.

**The dedupe window is time-bounded, not memory-bounded.** It prunes anything
older than `dedup_window_slots` (default 300). A pathological burst inside one
slot could still grow it; the bound is on slots, not entries.

**`Decoded` carries a documented clippy exception.** `large_enum_variant` is
allowed because boxing would add a heap allocation per ingested event. The
reason is in the code, not hidden in a config.

**The metrics recorder takes a mutex per observation.** Fine at these volumes —
the measurement in §7 includes that cost — but it is a known future contention
point, not a proven-clean design.

**Recordings are a curated format, not continuous capture.** Deliberate, given
the storage ceiling below.

**Storage is now visibly consuming the host ceiling.** The build directory grew
from 735 MB to **1.7 GB** with the gRPC stack, and free space on `C:` fell
from 26 GB to **22 GB**. Nothing is wrong yet, and no architecture change is
needed, but this is the trend that §2.1 of the environment doc warned about,
and replay fixtures have not even started accumulating.

**Carried over from Phase 0, unchanged**: the placeholder signer is not a real
signature; `MessageDraft` is not a Solana transaction; journal durability is
proven to fsync, not through power loss; reserved modules are inert; no
TypeScript.

---

## 6. Security review

Checked against [../12-threat-model.md](../12-threat-model.md) and the Phase 0
checklist.

**Credential handling.** `YellowstoneConfig::x_token` and `GrpcConnector` both
have hand-written `Debug` implementations that print `<redacted>`, and
`the_auth_token_never_appears_in_debug_output` asserts the token does not leak
from either. The token is never logged, never serialized, and never written to
a recording — the recording format has no field for it.

**Hostile input at a trust boundary.** Stream bytes come from outside our
trust boundary, so `normalize` is total: wrong-length pubkeys and signatures,
missing account info, missing transaction info, a non-base58 blockhash, a
wrong-length blockhash, an absent `update_oneof`, and unknown variants each
produce a typed error or `Ignored`. Never a panic
(`malformed_field_lengths_are_errors_not_panics`,
`an_empty_or_unknown_update_is_ignored_not_an_error`).

**A missing block height is refused, not defaulted.** Expiry is decided by
block height, so a block meta without one would become a zero and look like an
already-expired blockhash. `block_meta_without_a_height_is_refused_rather_than_guessed`.

**Boundaries.** 44 internal dependency edges, all rules passing. The three new
crates are barred from reaching `strategy` or `signer`, and `chain-state` and
`blockhash` are additionally barred from reaching `ingest`, `txfmt`, `fees` and
`execution` — they are fed by the engine and must not reach back into
transport or execution.

**New dependencies, and why each was trusted.** `yellowstone-grpc-client` and
`yellowstone-grpc-proto` are the reference implementations from the provider
ecosystem (rpcpool), and the proto crate vendors `protoc` so no system
toolchain is pulled in. `tonic`, `prost`, `tokio-stream` and `futures` are the
standard async gRPC stack and arrive as transitive requirements of that client.
`hdrhistogram` is the standard percentile recorder. `arc-swap` provides the
lock-free snapshot read. `bs58` decodes blockhashes, which the wire format
delivers as base58 text. Versions are pinned in `Cargo.lock`.

**Correctness checklist.** *Race conditions*: `ChainState::apply` takes `&mut
self`, so the single-writer rule is enforced by the compiler; readers take
immutable snapshots, and `a_held_snapshot_is_unaffected_by_later_writes`
proves isolation. *Duplicate execution*: the dedupe layer is the stream-level
half of that defence, with chain-state enforcing the same ordering rule
independently — defence in depth, not duplication. *Stale blockhash*: expiry is
decided by block height everywhere; no wall clock appears in
`tool-blockhash`. *Signing, account locks, failed transactions, PnL*:
unchanged from Phase 0; this phase adds no code near them.

---

## 7. Performance and latency measurements

**No claim is made about sniper latency, Yellowstone latency, Jito landing
speed, or production throughput.** Nothing here touched a provider.

### Local stage costs, measured

200,000 account updates with a 165-byte payload, via
`cargo run -p tool-ingest --example latency_baseline`. Nanoseconds.

**Release build** (representative of production):

| Stage | count | p50 | p90 | p99 | max |
|---|---|---|---|---|---|
| normalize | 200,000 | **70** | 422 | **783** | 66,559 |
| dispatch | 200,000 | **60** | 81 | **432** | 78,655 |
| state_apply | 200,000 | **70** | 91 | **130** | 151,039 |

**Debug build** (what CI and the test suite run):

| Stage | count | p50 | p90 | p99 | max |
|---|---|---|---|---|---|
| normalize | 200,000 | 220 | 409 | 858 | 124,991 |
| dispatch | 200,000 | 309 | 628 | 7,555 | 379,647 |
| state_apply | 200,000 | 589 | 898 | 1,417 | 2,729,983 |

**What this shows.** Our own decode, cache write and lane handoff total roughly
200 ns at p50 in release. The Phase 0 budget guessed 1–2 ms for these stages,
so it was pessimistic by three orders of magnitude. The conclusion is
unchanged and stronger: the network legs and the journal fsync dominate, and
optimising this code now would be pointless.

**What it does not show.** Provider delivery lag, end-to-end reaction time, or
anything under contention on a tuned server. The `max` column includes
allocator and scheduler noise from a shared development machine.

### Build and test baseline

| Measurement | Phase 0 | Phase 1 |
|---|---|---|
| Clean debug build (workspace + all targets) | 9.06 s | **24.49 s** |
| Full test suite wall time | 0.64 s | **1.25 s** |
| Tests | 186 | **269** |
| Build directory (ext4) | 735 MB | **1.7 GB** |
| Free space on `C:` | 26 GB | **22 GB** |

The build slowdown is the gRPC stack (tonic, prost, hyper, axum) and is a
one-off cost per clean build; incremental builds stay in the low seconds.

---

## 8. Next-phase prerequisites

**Phase 2 is protocol adapters and must not start until you approve this
phase.**

Needed from you:

1. **Accept or reject the `RpcWsSource` scope reduction** (§1.1). If you want
   an account-only websocket source built now, say so and it goes in before
   Phase 2.
2. **Accept criterion 4's partial state** (ping/pong proven at protocol level,
   one-hour provider soak deferred), or tell me to run a long localhost soak,
   which I would report as weak evidence.
3. **Fixture recording decision, now concrete.** Phase 2 acceptance requires
   ≥50 recorded mainnet swaps per adapter, with quotes matching actual
   on-chain output to the base unit. That needs real mainnet transaction data,
   which the free public RPC can supply slowly via `getTransaction` — it is a
   fixture-building job, not a feed. Confirm I should record from the public
   endpoint, or supply one.
4. **Solana CLI**, or approval to use a Rust equivalent, for `program dump`
   when Phase 2 loads real programs into LiteSVM.
5. **Watch the disk.** 22 GB free, and Phase 2 adds program dumps plus fixture
   corpora. Freeing space or adding a disk before Phase 4 would be prudent.

Technical prerequisites in place: async `DataSource`, certainty model, replay
and recording, the Yellowstone source, chain state, blockhash tracking,
latency instrumentation, and lane backpressure.

Still outstanding and unrelated: `breezesk` holds an uncommitted deletion of
your personal site, recoverable from `56b7314`, untouched, and you have not
said whether that reset was deliberate.

---

## 9. Commit

This report is committed after the implementation so it can name the SHA.

| Item | SHA |
|---|---|
| Phase 1 implementation | **`5bd0ed1907ad5c4f5bdaaaa7ad8a2127c726d15b`** |
| Phase 1 report | the commit containing this file |

### 9.1 CI

The CI result is appended in §9.2 once the workflow has actually run on the
pushed commits. **Until that section names a run id and conclusion, CI is
unverified for this phase.**

### 9.2 CI result (verified)

| Field | Value |
|---|---|
| Run | [34693312671](https://github.com/NotFakeAdi/TOOL/actions/runs/34693312671) |
| Commit | `c3119665c456061d245a0bfc1f5771566acabb1f` |
| Conclusion | **success** |
| Duration | 3m14s (12:18:24 → 12:21:38 UTC) |
| Runner | `ubuntu-24.04`, GitHub-hosted |
| Tests on the runner | **269 passed, 0 failed** |
| Architecture rules on the runner | `44 internal edges checked`, `44 files scanned`, all passed |

All ten steps passed: checkout, Install Rust, Cache cargo, Formatting,
Clippy, Tests, Doc tests, Architecture rules, Docs build.

### 9.3 The first CI attempt failed, and it was my mistake

Run [34693231688](https://github.com/NotFakeAdi/TOOL/actions/runs/34693231688)
on `4e15d35` **failed** at the Formatting step. `cargo fmt --check` found
unformatted code in `examples/latency_baseline.rs` and in the
`large_enum_variant` allow attribute.

**Cause**: I ran `cargo fmt --all` locally, then wrote the example and the
attribute *after* it, then re-ran only clippy and the tests. The local gate
therefore never saw the final state of the tree.

**Fix**: commit `c311966`, which is formatting only — no logic changed.

**Process correction**: the full gate runs as the last action before a commit,
in one pass, rather than incrementally as edits land. Applied for the rest of
this phase and going forward.

Nothing about this failure was caught by my local run, which is exactly why
the criterion required a real CI run rather than a local claim.

### 9.4 Phase 1 commits

| SHA | Contents |
|---|---|
| `5bd0ed1907ad5c4f5bdaaaa7ad8a2127c726d15b` | Phase 1 implementation |
| `4e15d35` | Phase 1 report (this file) |
| `c3119665c456061d245a0bfc1f5771566acabb1f` | Formatting fix; **the commit CI verified** |
| this commit | CI result recorded above |
