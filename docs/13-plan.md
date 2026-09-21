# Phased implementation plan with acceptance criteria

**Architecture approved with amendments on 2026-09-12**
([README.md](README.md)). The three environment decisions are resolved in
[18-environment.md](18-environment.md); one of them — WSL2 — still needs an
elevated command and a reboot from the operator, so **Phase 0 has not
started**.

**Phase 1+ does not begin until Phase 0 passes every acceptance criterion
below** (review item 14).

Every phase ends with the **standard gate** and an eight-section report in
`docs/phases/NN-<name>.md` following
[19-phase-reporting.md](19-phase-reporting.md): files changed, tests executed,
passed/failed, acceptance-criteria status, known limitations, security review,
latency measurements where applicable, and exact next-phase prerequisites.
Anything that did not run is listed as not run, with the reason:

- `cargo fmt --check`
- `cargo clippy --all-targets -- -D warnings`
- `cargo test --workspace`
- dependency-rule check ([ARCHITECTURE.md](ARCHITECTURE.md) §5.1)
- `tsc`, eslint, vitest (where TypeScript exists)
- the phase's own acceptance criteria below
- a written review against the correctness checklist (§12)

---

## Phase 0 — Foundations

**Blocked on**: WSL2. Needs an elevated `wsl --install -d Ubuntu-24.04` and a
reboot from the operator ([18-environment.md](18-environment.md) §1), then
`rustup`. Nothing else blocks it.

**Deliverables**

*Working crates*
- Cargo workspace + npm workspace skeleton
- `types`: `Amount`, ids, `MarketEvent`, `SwapIntent`, `Fill`, and
  `EventProvenance`/`Certainty` (ADR-022)
- `config`: typed, validated, secrets by reference, redacting `Debug`
- `bus`: trait + in-process implementation
- error taxonomy, `testkit` skeleton, injected `Clock`/`Rng`
- dependency-rule check script + CI pipeline
- `CARGO_TARGET_DIR` on ext4 inside WSL

*Reserved interfaces — compiled, unimplemented, no stub values*
- Execution policy traits: `BundlePlanner`, `TipPolicy`, `SubmissionPolicy`,
  `FeePolicy`, plus the `default-v1` config ([14-execution-abstraction.md](14-execution-abstraction.md))
- `DataSource` + `SourceCapabilities` + `EventKey` ([15-ingest-and-event-model.md](15-ingest-and-event-model.md))
- `Strategy`, `StrategySpec`, `Signal`, signal bus types ([16-strategy-framework.md](16-strategy-framework.md))
- The six arbitrage traits ([16-strategy-framework.md](16-strategy-framework.md) §4)
- Reserved module crates ([17-reserved-modules.md](17-reserved-modules.md))

**Acceptance**
1. Standard gate passes in WSL and in CI.
2. Dependency-rule check **fails** when a deliberate forbidden edge is added
   and passes when removed — the check is itself tested. Covers strategies and
   the reserved crates (no path to `signer`, `submit`, `wallets`).
3. `Amount` arithmetic has property tests; no `f64` anywhere in `types`
   (grep-asserted in CI).
4. TypeScript 7 lint path resolved: typescript-eslint works ⚠️ or a documented
   alternative is in place.
5. Zero warnings; lockfiles committed and reproducible.
6. **Reserved interfaces are provably inert**: a test asserts every reserved
   trait method either does not compile without an implementation or returns
   `unimplemented!()` / `NotSupported`. No reserved path returns a plausible
   value (ADR-025).
7. **Certainty is enforceable**: a test shows an event below a strategy's
   declared `min_certainty` is never delivered, and that a source whose
   declared capabilities cannot satisfy a strategy spec is a **startup
   error** (ADR-022).
8. **Execution policy is configurable and bounded**: `default-v1` parses and
   validates; the §3 invariants of
   [14-execution-abstraction.md](14-execution-abstraction.md) (≤5 transactions,
   ≤1232 bytes, minimum tip, tip caps, no tip account in a lookup table) are
   unit-tested offline, and a policy violating one fails closed.
9. **Environment recorded**: WSL distro, kernel, `rustc`/`cargo` versions,
   `CARGO_TARGET_DIR` location, and a clean-build wall time — the baseline for
   the §1 revisit trigger in [18-environment.md](18-environment.md).
10. **Fee handling is format-agnostic** (ADR-027): `FeeIntent`/`FeePlan`
    carry lamports only; a CI grep proves `cu_price`, `compute_unit_price`,
    `compute_unit_limit` and `micro_lamports` appear only inside the v0
    format crate and its tests; and a fixture `TransactionFormat` using
    `MessageLevelFee` compiles and is selectable **without editing**
    `strategy`, `risk`, `signer` or the execution interfaces
    ([14-execution-abstraction.md](14-execution-abstraction.md) §6.4).
11. Phase 0 report written to `docs/phases/00-foundations.md` in the
    [19-phase-reporting.md](19-phase-reporting.md) format, including the exact
    commit SHA and verbatim test output.

**Not in this phase**: any chain interaction, any network call, any
implementation behind a reserved interface.

---

## Phase 1 — Data engine

**Deliverables**: `DataSource` trait with `ReplaySource`, `YellowstoneSource`,
`RpcWsSource`; recorder; `chain-state` with `(slot, write_version)`
monotonicity ✅; `blockhash` service at `confirmed` ✅; latency
instrumentation.

**Acceptance**
1. Replay of a recorded session is deterministic: identical decisions and
   identical emitted events across 10 runs.
2. Reconnect test: a forced disconnect resubscribes with `from_slot` ✅ and
   produces **zero** duplicate downstream events after dedupe, and zero gaps.
3. Out-of-order test: an update with a lower `write_version` arriving late is
   discarded; state matches the highest-versioned update.
4. Ping/pong keepalive holds a live connection for ≥ 1 hour without drop ✅.
5. Backpressure: with a synthetic 10× event burst, the own-wallet stream drops
   **zero** events; market shedding is counted and exported.
6. Blockhash service never serves a hash older than its
   `last_valid_block_height`, asserted continuously in a soak test.
7. Latency histograms exist and are exported; p50/p99 recorded in the phase
   doc (first real numbers, replacing the budgets in
   [11-latency.md](11-latency.md)).
8. Live read-only smoke against the chosen provider, if one exists by then.

---

## Phase 2 — Protocol adapters

**Deliverables**: `ProtocolAdapter` trait; pump.fun, PumpSwap, Raydium CPMM
and AMM v4; `token_safety` module; fixture corpus.

**Acceptance** (per adapter, all eight criteria in
[04-protocol-adapters.md](04-protocol-adapters.md) §3)
1. ≥ 50 recorded mainnet transactions decode correctly, including a migration
   ✅ and a failed swap.
2. **Quote equals actual on-chain output to the base unit** on ≥ 50 recorded
   swaps. Approximate is a failure.
3. `build_swap` output executes in LiteSVM ✅ and yields the quoted amount.
4. A stale quote fails on-chain via the guard instead of filling badly.
5. Fuzzed account data produces errors, zero panics.
6. Computed lock set matches what the executed transaction actually wrote.
7. Known program errors map to `FailureClass`, verified from real failures.
8. Devnet buy and sell round trip completes ✅.
9. Token-2022 fee mints quote net of fee ✅; hook/non-transferable/pausable
   mints are blocked.

**Status**: see [phases/02-protocol-adapters.md](phases/02-protocol-adapters.md) §4 —
criterion 8 not met (Phase 2 was non-executing by operator decision).

---

## Phase 3 — Transaction pipeline

**Deliverables**: all eight stages; `signer` with policy and encrypted
keystore; `fees`; Jito client; RPC fan-out; `confirm`; WAL journal.

**Acceptance**
1. End-to-end in LiteSVM: intent → reconciled fill, with ledger entries
   matching executed deltas exactly.
2. Mainnet `simulateTransaction` ✅ succeeds for every adapter, **with no
   funded key present in the process**.
3. Signer refuses: an unjournaled message; a message differing from the
   approved plan by one account; an outflow above cap; a tip above cap; a
   transfer to a non-allowlisted address. Five tests, five rejections, each
   alerting.
4. Chaos suite ([10-testing.md](10-testing.md) §5) passes, in particular:
   never-lands → `Expired` with no second signature; kill between journal and
   submit → restart re-tracks and never re-signs; forced duplicate trigger →
   exactly one signature.
5. Jito bundle submitted and confirmed on **testnet** ✅ (devnet unsupported
   ✅); rate limiting respects 1 req/s/region ✅ and a 429 never triggers a
   re-sign.
6. Fee accounting, stated format-independently (ADR-027): for 20
   transactions, `TransactionFormat::fee_of(message)` in lamports equals the
   actual on-chain fee. The v0 encoder's own conformance test additionally
   checks `5000 × signatures + ceil(cu_price × cu_limit / 1e6)` ✅ against
   `fee_of`, and that check lives in the v0 crate, not in the pipeline.
7. No key material appears in `TRACE`-level output of a full run
   (log-scraping test).

---

## Phase 4 — Risk, wallets, ledger

**Deliverables**: risk engine and limits; kill switch (three triggers); wallet
actors and reservations; double-entry ledger; reconciliation.

**Acceptance**
1. Property test: no sequence of approvals, including concurrent in-flight
   reservations, exceeds any limit.
2. Kill switch stops new signatures within one decision cycle, via each of the
   three triggers independently, including with the API and bus **down**.
3. Ledger invariants hold under property testing: zero-sum per asset,
   idempotent replay, non-negative lots.
4. Replaying recorded own-wallet history reproduces on-chain balances **exactly**
   for every wallet and mint.
5. Fees, tips, rent deposits, wSOL wrap/unwrap and Token-2022 transfer fees ✅
   are separated into distinct entry types and reconcile.
6. Reconciliation drift halts the wallet, verified by an injected discrepancy.
7. Unpriced positions report `null`, never 0, end to end into the read model.

---

## Phase 5 — Paper trading

**Deliverables**: paper terminal stage (ADR-017); shadow evaluator.

**Acceptance**
1. Paper runs the identical code path through journaling, proven by comparing
   the produced unsigned messages with live-mode messages for the same inputs
   (byte-identical apart from blockhash and tip).
2. ≥ 7 days on the live stream with no crash, no memory growth trend, no
   unbounded queue.
3. The evaluator reports, per strategy: would-be fills vs achievable fills,
   rejection reasons by rule, and **costs including tips and priority fees** ✅.
4. A written go/no-go per strategy based on net-of-cost results. Net-negative
   means it does not proceed.

---

## Phase 6 — Strategies

**Deliverables**: sniper, then copy trader, then arbitrage — each behind the
existing interfaces, each with its own fixtures.

**Acceptance** (per strategy)
1. Deterministic behaviour on a scripted fixture sequence with an injected
   clock.
2. All filters have tests, including the negative cases (a token that should
   be skipped, is).
3. Paper results over ≥ 7 days, net of costs, presented honestly.
4. Canary: real money at Phase-4 default limits (0.05 SOL/tx), one wallet,
   kill switch exercised **before** the first trade, with pre-agreed stop
   criteria.
5. Post-canary reconciliation: ledger matches chain exactly, and realized PnL
   including fees and tips is reported without rounding in our favour.

---

## Phase 7 — Smart-wallet intelligence

**Deliverables**: scoring, clustering, leader lists, explanations.

**Acceptance**
1. Wallet PnL is computed by the **same ledger crate** as our own accounting —
   asserted by a test that runs both paths over the same fixture.
2. Scores are deterministic and reproducible from stored inputs.
3. Every score can render its components in plain English.
4. Backfill respects RPC rate limits and resumes after interruption without
   duplicating history.
5. Known-outcome fixture wallets score in the expected order.

---

## Phase 8 — API and dashboard

**Deliverables**: Fastify API, Next.js dashboard, SSE stream, audit log.
*As built*: Axum API (`tool-api`), static TypeScript dashboard, polled
status, audit log ([09-api-and-dashboard.md](09-api-and-dashboard.md) §0).

**Acceptance**
1. Contract tests for every endpoint, including authorization failures.
2. No endpoint accepts instructions, transactions or key material — asserted
   by a route inventory test.
3. Every mutating call appears in `audit_log` with actor and result, including
   rejections.
4. Staleness is visible: with the engine stopped, the dashboard shows stale
   data as stale and control returns 503.
5. Unpriced and unavailable values render as such, never as 0 — checked in a
   UI test.
6. `next build` passes; keys appear nowhere in the client bundle (bundle
   grep test).

---

## Phase 9 — Hardening and deployment

**Deliverables**: Linux deployment, systemd units, Prometheus/Grafana/alerts,
backups, runbooks, region measurement.

**Acceptance**
1. Region measurement recorded: RTT to every block engine region ✅ and to the
   provider, with the chosen pairing justified by numbers.
2. Restart drill: engine killed mid-flight recovers, re-tracks every
   non-terminal attempt, and re-sends nothing.
3. Kill-switch drill from a phone, over the tunnel, timed.
4. Backup and restore of the database and keystore actually performed, not
   just configured.
5. Alerts fire in a test for: stream lag, decode-failure spike, reconciliation
   drift, daily-loss approach.
6. A written runbook for each alert, stating what to do at 3am.

---

## Dependencies between phases

```mermaid
flowchart LR
  P0[0 Foundations] --> P1[1 Data engine]
  P1 --> P2[2 Adapters]
  P2 --> P3[3 Pipeline]
  P3 --> P4[4 Risk/Wallets/Ledger]
  P4 --> P5[5 Paper]
  P5 --> P6[6 Strategies]
  P4 --> P7[7 Intel]
  P7 -.leader lists.-> P6
  P4 --> P8[8 API/Dashboard]
  P6 --> P9[9 Hardening]
  P8 --> P9
```

A read-only dashboard can be pulled forward to just after Phase 4 if
visibility is wanted sooner; it needs no new interfaces.

---

## The live-trading gate

No mainnet transaction is signed with a funded key until **all** of:

1. Phases 3, 4 and 5 pass their acceptance criteria.
2. Paper results, net of fees and tips, are positive for that strategy.
3. Limits are set, and the kill switch has been exercised in that deployment.
4. You give explicit approval for that specific strategy and wallet.

---

## 12. Correctness checklist (every phase review)

**Race conditions** — Is every piece of mutable state owned by one task? Are
out-of-order updates rejected by `(slot, write_version)`? Can two tasks decide
the same thing?

**Signing** — Can any path reach the signer without a journal entry and a
policy check? Can a key reach a log, error, metric or `Debug` output? Does any
TypeScript process have key access?

**Stale blockhash** — Taken at `confirmed`? Expiry by block height, never
wall clock? Does submit refuse near-expiry?

**Account locks** — Lock set computed per intent? Same-wallet writable
conflicts serialized? Bundle write conflicts checked?

**Failed transactions** — Every outcome class handled? Fees on landed-failed
transactions in the ledger? Bundle failures distinguished from transaction
failures?

**Duplicate execution** — Deterministic intent ids? A second signature only
after provable expiry? Does restart re-track rather than re-send? Are
reservations held until terminal?

**PnL** — On-chain deltas only? Fees, tips, rent, wSOL and Token-2022 fees
separated? Integer math throughout? Unpriced distinct from zero? Does it
reconcile to chain balances exactly?
