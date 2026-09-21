# Decision log

Every architectural decision, why it was chosen, and what was rejected.
Format: decision → rationale → rejected alternatives → how we would know it
was wrong.

Facts marked ✅ were verified against current documentation on 2026-09-11/12;
sources are listed in [03-providers-and-infra.md](03-providers-and-infra.md).
⚠️ marks something still unverified.

---

## ADR-001 — Rust for the execution path, TypeScript for API and dashboard

**Decision.** Ingest, adapters, strategies, pipeline, signer, risk and ledger
are Rust. API and dashboard are TypeScript.

**Why.** The execution path has a hard latency budget and runs for days at a
time; predictable memory behaviour and no GC pauses matter more than iteration
speed. Account decoding is byte-layout work Rust does without a serialization
layer. The dashboard is a UI problem where the ecosystem is TypeScript, and
the repo already has Next.js 16. (As built: the dashboard is plain TypeScript
without Next.js, and the API is Rust; see ADR-013.)

**Rejected.**
- *All TypeScript.* GC pauses land inside a decision window; web3.js decode
  paths allocate heavily; no zero-copy account decoding.
- *All Rust including the UI.* Slower UI iteration for no execution benefit.
- *Go.* Viable, but Yellowstone, Jito and the Solana SDK are Rust-first, and
  GC pauses remain.

**Wrong if.** Measured p99 decision latency is dominated by network time to
the point where language choice is irrelevant — the Rust hot path still
stands, but later components can be written in whatever is fastest to build.

---

## ADR-002 — Hot path in one process; everything else as separate services

**Decision.** `engine` contains ingest, chain-state, adapters, strategies,
pipeline, risk, signer, submit and confirm, in-process. `ledger`, `intel`,
`api` and `dashboard` are separate processes over NATS and Postgres.

**Why.** The requirement is independently testable modules with strict
interfaces, which is a source-level property, not a deployment property. A
network hop between feed and strategy, or strategy and signer, adds delay to
the exact path that must be fastest and introduces partial-failure modes (half
a trade decided) with no upside. Ledger, intel and API failures must never
stop trading, so those are isolated as processes.

**Rejected.**
- *A service per module.* Every hop costs latency and adds an ordering
  problem. A distributed handshake between a "risk service" and a "signing
  service" makes double execution more likely, not less.
- *One process for everything including the UI.* A dashboard bug or dependency
  upgrade takes the engine down with it.

**Wrong if.** One engine process cannot keep up with event volume. The answer
is then partitioning by wallet/strategy across engine instances, not splitting
the hot path.

---

## ADR-003 — Crates plus traits as the module boundary, with enforced dependency rules

**Decision.** One crate per component, interfaces as traits, and a CI check
over `cargo metadata` that fails the build when a forbidden edge appears, such
as `strategy` depending on `signer`.

**Why.** "No strategy bypasses the pipeline" must be mechanically true. If
`strategy` cannot depend on `signer` or `submit`, no strategy can reach a key
or the network, and keeping it that way costs no review attention.

**Rejected.**
- *Module separation inside one crate.* Nothing stops an import.
- *Separate repositories.* Version churn and cross-repo refactors for a
  single-operator system.
- *Dynamically loaded strategy plugins.* Unstable Rust ABI, and a plugin runs
  with full process privileges, including memory access to keys.

---

## ADR-004 — Yellowstone gRPC as the primary feed, behind a `DataSource` trait

**Decision.** `DataSource` has four implementations: `YellowstoneSource`
(production), `RpcWsSource` (free fallback, dev and paper only),
`ReplaySource` (recorded fixtures), and later `ShredStreamSource`.

**Why.** Yellowstone provides filtered account, transaction and block-meta
streams carrying slot and `write_version` ✅, which is what correct ordering
and low latency both require. The trait exists because the provider is the
most likely thing to change, and because tests must run with no network.

**Rejected.**
- *RPC websockets as the primary feed.* Public endpoints are documented as not
  for production, with 100 requests per 10s per IP ✅; subscriptions arrive
  later and carry less data.
- *Our own validator with a Geyser plugin.* Best fidelity and latency, but a
  full-time operational commitment and hardware cost far above a subscription.
- *ShredStream first.* Lower latency, but it needs an approved pubkey ⚠️,
  delivers shreds that must be reconstructed, and carries no account state.
  Worth adding after the pipeline is proven.
- *Third-party "new token" webhooks.* Higher latency, opaque coverage, and we
  would be trading on someone else's filtering decisions.

---

## ADR-005 — Our own thin Jito client over the documented JSON-RPC

**Decision.** Implement `sendBundle`, `getBundleStatuses`,
`getInflightBundleStatuses`, `getTipAccounts` and `sendTransaction` directly
against the block engine's documented HTTP JSON-RPC endpoints ✅.

**Why.** The surface is five methods. `jito-sdk-rust` last shipped 2025-06-21
✅ and would pin transitive Solana crate versions against ours.

**Rejected.**
- *`jito-sdk-rust`.* Stale; a `solana-*` version conflict is likely and we
  would end up forking it.
- *The gRPC searcher API.* Auth key management for capabilities we do not need
  yet; JSON-RPC requires no auth at the default rate limit ✅.

---

## ADR-006 — The Jito tip goes inside the trading transaction

**Decision.** The tip transfer is an instruction in the same transaction as the
swap, not a separate bundle transaction, and the tip account never goes in an
address lookup table ✅.

**Why.** Jito documents integrating tip instructions within the main
transaction with post-transaction checks ✅. A standalone tip transaction can
land alone if a block is uncled, paying for nothing.

**Rejected.**
- *Separate tip transaction.* Simpler to build, pays tips for trades that did
  not happen.
- *Priority fee only, no tip.* Gives up bundle atomicity and revert protection
  ✅, which is what makes a failed arbitrage attempt free.

---

## ADR-007 — Deterministic intent ids and a write-ahead journal fsynced before signing

**Decision.** `intent_id = hash(strategy_id, trigger_id, leg)`. The journal
entry is written and fsynced **before** the signer is called, then shipped to
Postgres asynchronously.

**Why.** Two independent duplicate-execution risks: the same trigger arriving
twice after a stream reconnect, and a crash between signing and recording.
Deterministic ids kill the first. A durable pre-signing record kills the
second, because recovery can ask "did I sign something I never recorded?" and
answer no.

**Rejected.**
- *Postgres as the only journal.* A database round trip inside the signing
  path, and trading stops whenever the database blips.
- *Record after signing.* The crash window loses a live transaction that may
  still land — the worst case for both accounting and risk.
- *No journal, in-memory state only.* A restart can re-send.

---

## ADR-008 — Never re-sign before provable expiry; in-flight attempts hold reservations

**Decision.** A new signature for an intent is created only once the previous
attempt is past its `lastValidBlockHeight`. Until an attempt resolves it
reserves worst-case exposure against every risk limit.

**Why.** Solana's documentation is explicit that before re-signing you must
ensure the original blockhash has expired, or both transactions can be
accepted ✅. Rebroadcasting the same signed bytes is the supported retry ✅.
Reservations mean that if a second concurrent attempt is ever allowed, risk has
already sized for both landing.

**Rejected.**
- *Re-sign with a fresh blockhash on timeout.* The classic double-fill bug.
- *Durable nonces everywhere.* Removes expiry, but adds a nonce account per
  concurrent attempt, a serialization point per wallet, and an extra
  instruction. Kept as an option for treasury operations, where latency does
  not matter ⚠️ (nonce semantics to be verified before use).

---

## ADR-009 — Blockhashes taken at `confirmed`

**Decision.** The blockhash service tracks `confirmed` block meta, not
`processed`.

**Why.** A `processed` blockhash can belong to a losing fork, and the
transaction then never lands ✅. `confirmed` costs a little of the 150-block
window ✅ and removes that failure mode.

**Rejected.** *`processed`* (fork risk). *`finalized`* (burns most of the
validity window for nothing).

---

## ADR-010 — Two validation modes, chosen per strategy and recorded per attempt

**Decision.** Stage 2 runs either RPC `simulateTransaction` or local validation
(adapter math over cached state; LiteSVM for complex routes). The mode is
configuration, and every attempt records which mode it used.

**Why.** Simulation is a network round trip and cannot fit a sniper's budget,
but "never simulate" is unsafe for everything slower. Making the choice
explicit and recorded puts the trade-off in the data instead of hiding it in
code. On-chain `min_out` / `max_in` guards ✅ mean an unsimulated transaction
still cannot fill at an unacceptable price.

**Rejected.**
- *Always simulate.* Removes the sniper's reason to exist.
- *Never simulate.* Loses compute-unit measurement and pre-flight error
  detection for strategies that can afford them.

---

## ADR-011 — Postgres as system of record; no Redis initially

**Decision.** Postgres for durable state. Hot state lives in process. No cache
tier at the start.

**Why.** The data that must be fast — pool state, balances, in-flight attempts
— is owned by the engine and already in memory. A network cache would be
slower than the thing it caches. Postgres gives the ledger the transactional
guarantees it needs.

**Rejected.**
- *Redis for hot state.* A hop, plus a second source of truth for state that
  must not diverge.
- *SQLite.* Fine for one process, awkward with several writers.
- *ClickHouse or Timescale now.* Deferred until analytics volume justifies it;
  the event model keeps the door open.

---

## ADR-012 — NATS JetStream as the event bus

**Decision.** JetStream subjects carry market events, attempts, fills and
control commands between processes, with durable consumers for ledger and
intel.

**Why.** Single binary, no heavyweight dependency, durable replay for consumers
that fall behind, and subject wildcards that match the event model.

**Rejected.**
- *Kafka.* Operationally heavy for one operator.
- *Redis streams.* Weaker delivery guarantees for the ledger.
- *Postgres LISTEN/NOTIFY or polling.* Couples every consumer to the database
  and loses replay.

---

## ADR-013 — A separate TypeScript API service, not Next.js route handlers

**Decision.** `services/api` (Fastify) owns auth, read models, control commands
and the live SSE stream. The dashboard talks only to it.

**As built.** The separation held; the stack did not. The API is Rust (Axum,
`crates/api`, binary `tool-api`), a separate process that depends only on
`tool-protocol` and `tool-bus` (enforced by `xtask check`), so the engine
still serves no UI traffic. The dashboard is a static TypeScript app served
by the API; status is polled, not streamed. See
[09-api-and-dashboard.md](09-api-and-dashboard.md) §0.

**Why.** Next's own documentation warns that route handlers deployed as
functions cannot hold WebSockets and may be terminated when long-running ✅.
The control plane also needs to deploy and be tested independently of UI
changes, and to stay available when a UI build is broken.

**Rejected.**
- *Next route handlers.* Couples control-plane availability to UI deploys.
- *A Rust API.* The engine would then serve UI traffic, the exact coupling
  ADR-002 avoids.
- *Dashboard reading Postgres directly.* Two places to enforce authorization.

---

## ADR-014 — Keys only in the engine, encrypted at rest, policy enforced at signing

**Decision.** An encrypted keystore, decrypted at engine startup into zeroizing
memory, behind a `Signer` trait that enforces policy independently of the risk
engine. No key material in API, dashboard, database, logs or environment
variables.

**Why.** Defence in depth: a risk-engine bug or a compromised dashboard must
not be able to move funds. The signer re-checks the final message against the
approved plan, so even a pipeline bug cannot sign something unapproved.

**Rejected.**
- *Keys in environment variables.* Visible in process listings, captured by
  crash handlers, copied into container configs.
- *Keys in the database.* Makes a read-only database compromise fatal.
- *External KMS or HSM from day one.* A network round trip per signature. The
  trait keeps it available later, especially for treasury keys.

---

## ADR-015 — Double-entry ledger, FIFO lots, integer math, on-chain deltas only

**Decision.** PnL is computed only from confirmed on-chain balance deltas, in
base units as integers, with FIFO cost basis, and every transaction produces
balancing entries.

**Why.** Quotes lie once slippage, partial fills or transfer fees are
involved; floats drift; an unbalanced ledger cannot be reconciled against the
chain. Double-entry makes "does this match the chain?" a mechanical check.

**Rejected.**
- *PnL from quoted prices.* Wrong the moment slippage or a Token-2022 transfer
  fee ✅ appears.
- *Floating point.* Rounding drift that compounds silently.
- *Average cost basis.* Workable, but harder to audit trade by trade. FIFO
  first; other methods later if needed.

---

## ADR-016 — Test ladder: unit → replay → LiteSVM → local validator → devnet → mainnet-simulate → paper → canary

**Decision.** Several verification environments, each answering a different
question, before any real-money execution.

**Why.** Each level catches what the others cannot. LiteSVM executes real
mainnet bytecode deterministically ✅. A local validator gives real runtime
semantics. Devnet has real deployments of pump, PumpSwap and Raydium ✅.
Mainnet `simulateTransaction` is the only place real pool state exists.

**Rejected.**
- *`solana-test-validator` as the main harness.* Slow per test and Windows
  support is doubtful ⚠️; kept for a narrow integration tier.
- *Devnet only.* No real liquidity or competition, so it proves wiring, not
  profitability or latency.
- *Straight to small mainnet size.* Pays real money to find bugs fixtures
  catch for free.

---

## ADR-017 — Paper and dry-run are a pipeline terminal stage, not a strategy flag

**Decision.** In paper mode an intent runs build → validate → risk → fees, and
stops before submit, recording exactly what would have been sent.

**Why.** If each strategy simulated itself, paper results would exercise
different code from live trading and would miss pipeline bugs. Stopping at
submit means paper and live share every stage up to the network.

**Rejected.** *Strategy-level simulation* (unrepresentative). *A global
dry-run boolean checked only inside submitters* (skips risk and fee realism).

---

## ADR-018 — Protocol logic lives only in adapters

**Decision.** A `ProtocolAdapter` trait with feature-gated implementations.
Strategies see only `MarketEvent`, `Quote` and `SwapIntent`.

**Why.** An explicit requirement, and it makes adding a protocol a contained
change with its own fixtures.

**Rejected.**
- *Protocol branches inside strategies.* Every new protocol edits every
  strategy.
- *Jupiter for all routing.* An extra network hop and an external dependency
  in the hot path. Retained as an optional exit route and as a cross-check on
  our own quotes ⚠️.

---

## ADR-019 — Linux is the deployment target; Windows is a development box

**Decision.** Production runs on a Linux server near the chosen block engine
region. The local Windows machine is for building, tests, replay and the
dashboard.

**Why.** Latency to the block engine and the gRPC provider dominates
everything else, and the Solana toolchain is Linux-first.

**Rejected.** *Trading from the home machine.* Acceptable for copy trading and
intel; not viable for sniping or arbitrage, and it makes the machine's uptime
a trading risk.

---

## ADR-020 — Sandwich attacks and wash trading are out of scope

**Decision.** The platform does not front-run or sandwich other users'
transactions and has no wash or volume-trading features. Arbitrage operates on
landed state. Our own transactions may carry the `jitodontfront` marker ✅.

**Why.** Sandwiching extracts value from ordinary users, and it is impractical
anyway without a public mempool, which Solana does not have. Arbitrage and
sniping are ordinary trading.

---

# Amendments from the architecture review (2026-09-12)

## ADR-021 — Bundling and tipping are policy-driven, not hardcoded

**Decision.** `BundlePlanner`, `TipPolicy`, `SubmissionPolicy` and `FeePolicy`
are traits selected by configuration and recorded per attempt. ADR-006's tip
placement survives as the shipping default `default-v1`, not as the
architecture. See [14-execution-abstraction.md](14-execution-abstraction.md).

**Why.** Jito's tip guidance is operational advice that can change ✅; a
multi-wallet bundle has no single "main transaction" to hold the tip; and tip
percentile versus land rate is measurable, so it must be configurable and
recorded rather than baked in.

**Rejected.**
- *Keep it hardcoded.* Cheapest now, but blocks the experiment that determines
  whether tipping more is worth it.
- *Let each strategy choose its tip.* Strategies must not know about
  execution, and per-strategy tipping is unbounded cost.
- *Adaptive/learned tipping now.* Nothing to learn from until attempts exist;
  reserved as `TipSource::Adaptive`.

**Constraint.** A policy can pick tactics but cannot break the invariants in
§3 of that document, and cannot raise a risk cap or widen a signer allowlist.

---

## ADR-022 — Certainty is part of the normalized event model

**Decision.** Every `MarketEvent` carries `EventProvenance` including a
`Certainty` ladder (`Unconfirmed | Processed | Confirmed | Finalized`), and
every strategy declares `min_certainty`. Nothing emits `Unconfirmed` yet.
See [15-ingest-and-event-model.md](15-ingest-and-event-model.md).

**Why.** ShredStream delivers pre-consensus data: an event that may never
become a transaction. Requirement 7 says adding it later must not change
strategies or the event model — which is only possible if the model can
already express "this might not land".

**Rejected.**
- *Add certainty when ShredStream arrives.* A breaking change to every
  strategy, which is precisely what the requirement forbids.
- *A separate event type per source.* Strategies would branch on source, and
  protocol knowledge would leak into them.
- *A boolean `is_unconfirmed`.* Cannot express the confirmed/finalized
  distinction the ledger already depends on.

---

## ADR-023 — Strategies split into signal producers and executors

**Decision.** Launch intelligence, whale/flow and wallet-following are
*producers* emitting `Signal`s; sniper, copy trading, momentum and arbitrage
are *executors* emitting intents. Shared blocks (sizing, exits, cooldowns,
filters, position book) live in `strategy/common`.

**Why.** The seven required families are not seven of the same thing. Without
the split, every executor rebuilds its own derived data and the same market
condition gets three inconsistent answers.

**Rejected.**
- *Every strategy self-contained.* Duplicate derived series, duplicated
  filters, and no way to reuse a signal across executors.
- *One configurable mega-strategy.* A mode switch is not an abstraction; it
  makes every family's bugs everyone's bugs.

---

## ADR-024 — Arbitrage gets six explicit interfaces, reserved and unimplemented

**Decision.** `OpportunityDetector`, `RouteGenerator`, `ProfitCalculator`,
`ExecutionCostModel`, `AtomicityValidator`, `NetProfitGate`, in that mandatory
order, with `NetProfitGate` the only path to an intent. Defined in Phase 0,
implemented no earlier than Phase 6.

**Why.** Arbitrage fails on cost accounting and atomicity far more often than
on detection. Separating exact gross profit from total execution cost — base
fee, priority fee on the requested CU limit ✅, tip, ATA rent, Token-2022
transfer fees ✅ — makes the failure mode visible instead of hidden in one
"is it profitable?" function.

**Rejected.**
- *Implement it now.* It needs the pipeline, ledger and adapters proven first.
- *A single `find_arbitrage()`.* Hides cost and atomicity, the two things that
  decide whether the trade is real.
- *Float profit estimation.* Rounding decides marginal trades, and marginal
  trades are most of them.

**Atomicity rule.** A route that cannot execute in one transaction executes as
a bundle or not at all. A half-executed cycle is an unhedged position nobody
chose.

---

## ADR-025 — Reserved modules get boundaries now, implementations later

**Decision.** `token-intel`, `wallet-graph`, `scanner`, `opportunity`,
`backtest`, `alerts` and `exec-analytics` exist as crates with traits and no
implementations. See [17-reserved-modules.md](17-reserved-modules.md).

**Why.** A boundary reserved now costs a file; retrofitted after three
strategies have grown private versions of the same logic costs a refactor of
all three. The dependency rules for these crates enter CI when the crates are
created, so the boundary is enforced from the first commit.

**Rejected.**
- *Create them when needed.* Guarantees the retrofit.
- *Stub implementations returning defaults.* That is fake functionality
  wearing a real interface; an unimplemented path must fail loudly.

---

## ADR-026 — Environment: WSL2, a repo outside OneDrive, deferred Yellowstone purchase

**Decision.** Develop in WSL2 Ubuntu; repository at `C:\dev\TOOL` pushed to a
private GitHub repo; no paid Yellowstone endpoint until the replay and RPC
pipeline works, with the Yellowstone implementation still written to
production standard. See [18-environment.md](18-environment.md).

*Amended 2026-09-21:* the repository moved to `E:\dev\TOOL` (WSL
`/mnt/e/dev/TOOL`) because C: ran low on space; the decision is otherwise
unchanged ([18-environment.md](18-environment.md) §2.2).

**Why.** Production is Linux, so development should be. OneDrive would sync
and lock a multi-gigabyte `target/` directory. And paying for a feed before
there is a pipeline to consume it buys nothing.

**Rejected.**
- *Native Windows toolchain.* Loses production parity, and leaves LiteSVM and
  local-validator tiers unverified on Windows ⚠️.
- *Repo on the Desktop.* That is inside OneDrive.
- *Buy the feed now.* Untestable until Phase 1 exists; the interface being
  ready is what matters, not the subscription.

**Accepted cost.** Latency numbers, `from_slot` retention and provider filter
limits stay unproven until an endpoint exists, and are reported as known
limitations rather than quietly assumed.

---

## ADR-027 — Fees are lamports; the CU-price model is one encoding behind `FeePolicy`

**Decision.** Fee amounts crossing any module boundary are **lamports**.
`compute_unit_price`, micro-lamports and compute-unit limits exist only inside
a `TransactionFormat` implementation for the current (v0) message format.
`FeePolicy` returns a `FeePlan` carrying `expected_fee` / `max_fee` in
lamports plus an opaque `FeeEncoding`, and only the format layer turns that
into instructions. See [14-execution-abstraction.md](14-execution-abstraction.md)
§6.

**Why.** Solana's fee documentation states that the upcoming v1 message format
replaces `compute_unit_price × compute_unit_limit` with an absolute lamport
amount set in message configuration ✅. If the CU-price model leaks into risk
limits, signer caps, ledger maths, strategy config and analytics, adopting
that format means editing all of them — and each edit is a chance to get a
money calculation wrong. Lamports are the one unit both formats agree on.

**Rejected.**
- *Keep `cu_price` in the interfaces and adapt later.* The v0 assumption would
  reach risk caps (`max_cu_price`), the signer, the ledger and every strategy
  config. That is the retrofit this decision exists to avoid.
- *Abstract only at build time, leave risk and analytics on CU price.* Caps
  expressed in micro-lamports per CU are not comparable across formats, so a
  limit would silently change meaning the day the format changes.
- *Wait until the new format ships.* The cost of the abstraction now is one
  struct and one trait; the cost later is a cross-cutting change to money
  code under time pressure.

**Enforcement.** A CI grep asserts `cu_price`, `compute_unit_price`,
`compute_unit_limit` and `micro_lamports` appear only inside the v0 format
crate and its tests — the same mechanical style as the no-`f64` rule.

**Wrong if.** The future format never ships, in which case we carry one small
indirection for nothing. That is a cheap bet against a documented change.

---

## ADR-028 — Adapters read a normalized transaction, never a provider format

**Decision.** Protocol adapters consume `tool_chain_tx::ChainTransaction`: a
fully decoded message (legacy, v0 and SIMD-0385 v1), resolved account keys,
the instruction tree with stack heights, log frames aligned to invocations,
and balance changes. Adapters never see RPC JSON or Yellowstone protobuf.
Each adapter recognises its own instructions and events and produces
`Observed` values; there is no shared parser that knows every protocol.

**Why.** It is the pipeline the operator specified — raw chain data →
normalized transaction → adapter → normalized market event — and it keeps a
provider change out of protocol code. It also lets one corpus test every
adapter without any network.

**Rejected.**
- *A universal protocol-aware transaction parser.* Every protocol change would
  touch a shared component; the operator ruled it out explicitly.
- *Adapters decoding provider formats directly.* Each adapter would carry RPC
  and gRPC parsing, twice over.

**Accepted cost.** Only the RPC `getTransaction` conversion exists so far. The
Yellowstone protobuf → `ChainTransaction` conversion is not built (Phase 2
report §5); until it is, adapters are proven on RPC-sourced transactions only.

---

## ADR-029 — Adapter decoding fails closed on trades it cannot read

**Decision.** A trade event (pump `TradeEvent`, PumpSwap `BuyEvent`/`SellEvent`,
CPMM `SwapEvent`) or a trade `ray_log` emitted by an instruction the adapter
does not recognise is a `DecodeError::UnsupportedLayout`, not a skipped
instruction.

**Why.** Adapters find swaps by instruction. A program upgrade that adds a
trade instruction would otherwise make real trades — and the reserve changes
they cause — silently vanish. This is not hypothetical: the check found
PumpSwap's `boost_buy_and_burn`, a reserve-moving buy the adapter had been
ignoring, in the recorded corpus on its first run.

**Rejected.** *Decode events without instructions.* The instruction carries
the request and the guard, and cross-checking the two is what catches a
misread layout.

**Accepted cost.** An upgrade that adds a trade instruction stops that
adapter's decoding until it is supported — the §4 "pause the venue" outcome
in [04-protocol-adapters.md](04-protocol-adapters.md), intentionally.

---

## ADR-030 — Execution evidence comes from dumped programs in LiteSVM, in a test-only crate

**Decision.** Adapter-built instructions run in LiteSVM 0.16 against program
bytes dumped from mainnet (`fixtures/programs/`, loader-v3 program data with
the ELF trimmed to its section-header table) and accounts recorded in a single
`getMultipleAccounts` call. The harness lives in `tool-adapter-conformance`,
which has no library and which nothing may depend on (xtask
`TEST_ONLY_CRATES`). Transactions carry zero signatures with signature
verification off: no key is created, loaded or used.

**Why.** It is the smallest reliable way to prove a built instruction is
accepted by the real program and fills exactly the quoted amount, with no
Solana CLI, no validator and no network. Keeping the agave runtime in a
test-only crate keeps it out of every shipping dependency graph.

**Rejected.**
- *`solana-test-validator`.* Needs the CLI and minutes per run.
- *Devnet.* Requires real signing, excluded by the operator for Phase 2; and
  devnet programs and state differ from mainnet's.

**Accepted cost.** LiteSVM's defaults are not mainnet's; the harness sets rent
to the SIMD-0194 rate observed on chain (5 080 lamports/byte) and a fixed
clock. Recorded snapshots can omit accounts that rotate (fee recipients);
where a test completes one, it says so.

---

## ADR-031 — Fixtures record their provenance and are hash-checked

**Decision.** Every recorded file is listed in a manifest with its blake3
hash, the endpoint, the RPC methods and parameters, the selection rule and the
slot range; tests refuse unlisted or modified files. Recording checks free
disk space against a floor (8 GiB refuse, 15 GiB warn) and a 64 MiB per-run
cap. Fixtures are stored byte for byte (`.gitattributes`: `-text`).

**Why.** A corpus test is only evidence if the corpus is what was recorded.
The free public RPC was approved for fixture recording only, so where each
file came from must be checkable, and recording must not silently fill the
host disk.

**Rejected.** *Anonymous JSON dumps.* Nothing would stop an edited fixture
from "proving" a wrong implementation.
