# System architecture and service boundaries

Status: **design gate — no implementation started.** Last updated 2026-09-12.
Index and review-item map: [README.md](README.md). Rationale and rejected
alternatives for everything below: [decisions.md](decisions.md).

---

## 0. Starting conditions

**Repo.** `breezesk` is a Next.js 16.3.4 / React 19.2 / TypeScript 7.0.2 /
Tailwind 4 skeleton. The previous personal site is deleted in the working tree
but not committed (last commit `56b7314`). No Rust, no Solana code, no tests,
no CI, no git remote.

**Machine.** Windows 11, Ryzen 5 7600X (12 threads), 31 GB RAM, 35 GB free on
C:. Node 24.19, npm 11.17, Git and winget are present. Rust, MSVC Build Tools,
Solana CLI, Docker, WSL and Postgres are absent. `protoc` is not needed ✅.

**Two environment facts that shape the design.** The repo sits inside
OneDrive, which will fight Rust `target/` directories; and the production
deployment target is Linux near a block engine region (ADR-019), so the
Windows box is a development environment, not a trading host.

---

## 1. Principles

1. **Crates are modules; processes are a deployment decision** (ADR-002).
2. **Strategies never touch protocols.** They see `MarketEvent`, `Quote`,
   `SwapIntent` (ADR-018).
3. **One pipeline, no side doors.** Only the pipeline reaches a signer, and
   the crate graph enforces it (ADR-003, §5.1).
4. **Money is integers.** `u64`/`u128` base units plus decimals. No `f64` in
   quoting or accounting (ADR-015).
5. **Chain truth over intent.** PnL comes from confirmed on-chain deltas only.
6. **Replayable.** Every input stream can be recorded and replayed
   deterministically (ADR-004).
7. **Safe by default.** Strategies start `off`; `paper` before `live`; caps
   enforced in the signer regardless of what any other component believes
   (ADR-017, ADR-014).
8. **No fake functionality presented as real.** Test doubles live in
   `testkit`, never in release binaries. Unimplemented paths return a typed
   `NotSupported` error or `unimplemented!()`, never a plausible-looking
   default.

---

## 2. System context and service boundaries

```mermaid
flowchart LR
  subgraph ext[External services]
    YG[Yellowstone gRPC]
    RPC[RPC / staked RPC]
    JBE[Jito Block Engine]
  end

  subgraph engine["engine — Rust — hot path — holds keys"]
    ING[ingest] --> CS[chain-state]
    ING --> AD[adapters]
    CS --> AD
    AD --> STR[strategies]
    STR -->|SwapIntent| PIPE[tx pipeline]
    BH[blockhash] --> PIPE
    RISK[risk] --- PIPE
    PIPE --> SIG[signer + policy]
    PIPE --> SUB[submit]
    SUB --> CONF[confirm]
    WAL[wallet actors] --- PIPE
  end

  YG --> ING
  RPC --> PIPE
  SUB --> JBE
  SUB --> RPC
  ING -->|market events| BUS[(NATS JetStream)]
  CONF -->|attempts, fills| BUS
  BUS --> LED[ledger — Rust]
  BUS --> INT[intel — Rust]
  LED --> DB[(Postgres)]
  INT --> DB
  INT -->|scores, leader lists| BUS
  API[api — Rust/Axum, as built] --> DB
  API -->|ControlCommand| BUS
  BUS -->|control| engine
  DASH[dashboard — static TypeScript, as built] --> API
```

### 2.1 The boundaries and what each one guarantees

| Service | Owns | Must never | Fails how |
|---|---|---|---|
| `engine` | Feed consumption, market state, strategy decisions, the transaction pipeline, **private keys**, risk enforcement | Serve UI traffic; accept an instruction to sign from outside; trust any input from `api` beyond a bounded control command | Trading stops. Nothing else is affected. In-flight attempts are re-tracked on restart, never re-sent (ADR-007). |
| `ledger` | Positions, lots, PnL, reconciliation against chain balances | Influence trading decisions or hold keys | PnL goes stale. Trading continues; the dashboard shows the staleness rather than old numbers as if fresh. |
| `intel` | Wallet scoring, clustering, leader lists | Write to trading state directly | Copy-trade leader lists go stale; the sniper's creator filter degrades to "unknown", which is a *block*, not an *allow*. |
| `api` | AuthN/Z, read models, validated control commands, live stream | Sign, hold keys, or construct transactions | Dashboard and remote control are down. Trading continues. The file-flag kill switch still works (§[07-risk.md](07-risk.md) §4). |
| `dashboard` | Presentation only | Talk to the database or the bus directly | Cosmetic. |

### 2.2 Contracts between services

Everything crossing a process boundary is a versioned protobuf message in
`proto/`, generated into Rust (prost) and TypeScript (@bufbuild/protobuf).
Schemas are additive-only: new fields are optional, and field numbers are
never reused. Message list and subjects:
[08-data-model.md](08-data-model.md) §5.

The one asymmetry worth stating: **control flows in, funds never flow out.**
`api` can pause, lower limits, change strategy mode and request a flatten. It
cannot say "send this transaction". A flatten request becomes an *intent*
inside the engine and takes the same pipeline as any other trade.

---

## 3. Deployment topology and scaling

| Process | Where | Count |
|---|---|---|
| `engine` | Linux VM/bare metal in the block engine region | 1 per wallet partition |
| `ledger`, `intel` | Same host initially, or a cheaper box | 1 each |
| `nats`, `postgres` | Same host initially | 1 each |
| `api` | Same host, bound to localhost behind a tunnel/VPN | 1 |
| `dashboard` | Anywhere (or local) | 1 |

**Wallet ownership is exclusive.** Exactly one engine instance may sign for a
given wallet, enforced by a Postgres advisory lock taken at startup and held
for the process lifetime; an engine that cannot take the lock for its
configured wallets refuses to start. This is what makes the per-wallet actor
model sound (§4.2) and is the only scaling axis: partition wallets and
strategies across engines, never share them (ADR-002).

**Region choice is a measurement, not a guess.** The engine's region is picked
by measuring round-trip time to the block engine regions ✅ and to the gRPC
provider, then pinning both to the same metro
(§[11-latency.md](11-latency.md) §5).

---

## 4. Runtime model inside the engine

### 4.1 Task layout

| Task | Responsibility | Channel discipline |
|---|---|---|
| `ingest` | One task per subscription stream; decode, stamp receive time | Bounded `mpsc` to fan-out; market feed may shed load with a counted drop metric, own-wallet stream never drops |
| `chain-state` | Applies account updates under `(slot, write_version)` monotonicity ✅ | Single writer; readers take `arc-swap` snapshots |
| `strategy` | One task per strategy instance; pure decision logic | Receives events, emits intents; no I/O, no clock reads outside an injected `Clock` |
| `wallet actor` | One task per wallet; reservations, lock-set queue, in-flight set | Sole owner of wallet state; all access by message |
| `pipeline` | One task per attempt, spawned by the wallet actor | Owns the attempt to a terminal state |
| `confirm` | Signature tracking and expiry by block height | Single task, drives terminal outcomes |
| `blockhash` | Maintains current `confirmed` blockhash + `lastValidBlockHeight` ✅ | `arc-swap` snapshot read by pipeline |
| `control` | Applies `ControlCommand`s from the bus | Only writer of runtime config |

**Concurrency rule.** Every piece of mutable state has exactly one owning
task. Cross-task access is by message or by immutable snapshot. There is no
shared `Mutex` on the hot path, which removes lock-ordering deadlocks and the
"two tasks decided at once" class of bug by construction.

### 4.2 Why the wallet actor is the concurrency unit

A wallet is the natural serialization point: it is the fee payer whose
lamport balance every one of its transactions writes, it owns the token
accounts a strategy trades through, and it is the unit of exposure the risk
engine limits. Making it an actor means reservations, in-flight attempts and
account-lock conflicts are all decided in one place, in one thread, in arrival
order — no distributed agreement, no compare-and-swap races.

### 4.3 Backpressure and shedding

Under load the engine sheds *market* events, never *own-wallet* events. A
dropped market event costs an opportunity; a dropped own-wallet event corrupts
accounting. Shed counts are metrics, and a sustained shed rate is an alert,
because it means the engine is no longer seeing the market it thinks it is.

---

## 5. Repository and module structure

```
Cargo.toml                # [workspace]
package.json              # npm workspaces
proto/                    # cross-process contracts
crates/
  types/                  # Amount{raw,decimals}, ids, MarketEvent, SwapIntent, Fill, Clock
  config/                 # typed config; secrets by reference only
  bus/                    # Bus trait; in-proc impl (tests) + NATS impl
  ingest/                 # DataSource trait; yellowstone | rpc-ws | replay | (shredstream)
  chain-state/            # account cache, (slot, write_version) monotonic
  blockhash/              # confirmed blockhash + lastValidBlockHeight
  adapters/               # ProtocolAdapter trait + feature-gated protocol modules
  pipeline/               # stage traits, orchestrator, intent journal (WAL)
  signer/                 # Signer trait, encrypted keystore, signing policy
  fees/                   # CU price + Jito tip estimation
  submit/                 # Jito JSON-RPC client, RPC fan-out
  confirm/                # signature tracking, outcome classification
  risk/                   # pre-trade checks, limits, kill switch
  wallets/                # registry, wallet actor, reservations
  ledger/                 # double-entry ledger, lots, PnL
  intel/                  # wallet scoring
  strategy/               # Strategy trait + sniper/, copytrade/, arb/
  store/                  # sqlx Postgres repositories + migrations
  testkit/                # fixtures, LiteSVM harness, fake clock, chaos injectors
services/
  engine/ ledger/ intel/  # thin main.rs: parse config, wire crates, run
  api/                    # as built: crates/api (Rust, Axum); the design said Fastify
apps/
  dashboard/              # as built: dashboard/ (static TypeScript, tsc); the design said Next.js
fixtures/                 # recorded stream updates, account snapshots, program dumps
docs/
```

### 5.1 Dependency rules (CI-enforced, ADR-003)

| Rule | Reason |
|---|---|
| `strategy` may depend only on `types`, `adapters` (trait only), `chain-state` (read) | A strategy cannot sign, submit, or bypass risk |
| Nothing outside `pipeline` may depend on `signer` | One route to a key |
| `signer` depends only on `types` | Smallest possible audit surface |
| `adapters` may not depend on `strategy`, `pipeline`, `submit` | Adapters stay pure and fixture-testable |
| `ledger` may not depend on `strategy` or `submit` | Accounting cannot be influenced by intent |
| `types` depends on nothing in the workspace | No cycles |
| No crate may depend on `testkit` outside `[dev-dependencies]` | Test doubles never ship |

A failing check is a build failure, not a warning.

### 5.2 Module testability

Every crate is testable alone: `ingest` against recorded fixtures, `adapters`
against recorded accounts and swaps, `pipeline` against a fake signer and fake
submitter, `risk` and `ledger` as pure functions, `strategy` against scripted
event sequences with an injected clock. No test requires a network
(§[10-testing.md](10-testing.md)).

---

## 6. Configuration and modes

- **Typed config**, loaded once at startup and validated; unknown keys are an
  error, not a warning.
- **Secrets by reference only**: a keystore path and a key id. No secret
  values in config files, and the config struct's `Debug` implementation
  redacts them.
- **Strategy mode** is `off` | `paper` | `live`, per strategy, per wallet.
  Default `off`. Moving to `live` requires the config change *and* an
  operator-issued control command, so a bad config alone cannot start trading.
- **Runtime-changeable** values (limits, modes, tip caps) arrive as audited
  control commands; everything else needs a restart.

---

## 7. Observability

- **Structured logs** with an `intent_id` / `attempt_id` on every line in the
  trade path; keys, seeds and raw signing material have no `Debug`/`Display`
  implementation that can print them.
- **Metrics** (Prometheus): per-stage latency histograms, shed counts, stream
  lag in slots, decode-failure rate per adapter, attempts by outcome class,
  tip and fee spend, reconciliation drift.
- **Alerts** that matter: decode-failure rate above baseline (a protocol
  changed), stream lag, reconciliation drift, kill switch engaged, daily-loss
  approach, wallet balance floor.
- **The latency numbers in this design are budgets, not measurements**
  (§[11-latency.md](11-latency.md)). They are replaced by histogram data as
  soon as Phase 1 runs.

---

## 8. Open decisions (blocking Phase 0)

1. **Toolchain**: native Windows (rustup + VS Build Tools) or WSL2.
2. **Location**: this repo, or a new repo outside OneDrive.
3. **Data provider and budget**: which Yellowstone endpoint, or start on
   replay plus free RPC and defer latency-sensitive strategies.

Detail and trade-offs: [03-providers-and-infra.md](03-providers-and-infra.md)
§9.
