# Phase 0 — Foundations

**Status**: complete, with one acceptance criterion deferred and one not yet
observed (§4).
**Date**: 2026-09-12
**Implementation commit**: `8ff2d1ef3ca98bd90e5c28753e7d3e66253df964`
**Parent**: `56b31a9` (docs only)

**Nothing in this phase has touched Solana.** No network call, no keypair, no
transaction, no RPC, no Yellowstone, no Jito. Read §5 before trusting any word
in this report as "working".

---

## 1. Files changed

66 files added, 8,658 lines of Rust across 21 crates plus `xtask`. No files
were modified or deleted; the documentation set is untouched.

| Area | Crates | Purpose |
|---|---|---|
| Foundation | `types`, `errors`, `config`, `bus` | Integer money, deterministic ids, certainty model, error taxonomy, typed config with secret redaction, in-process bus |
| Safety primitives | `journal`, `risk`, `signer` | Write-ahead journal with fsync-before-return, reservation model, signing boundary with message revalidation |
| Format boundary | `txfmt`, `txfmt-fixture` | `TransactionFormat` trait, v0 compute-budget implementation, and a second format proving ADR-027 |
| Policy interfaces | `fees`, `execution` | `FeePolicy` in lamports, `BundlePlanner`/`TipPolicy`/`SubmissionPolicy` plus `default-v1` and hard invariants |
| Ingest | `ingest` | `DataSource` with declared capabilities, certainty gate, dedupe/upgrade, account version guard, replay source + JSON fixture |
| Strategy | `strategy` | Producer/executor split, seven families, shared blocks, six-stage arbitrage interfaces (inert) |
| Reserved | `token-intel`, `wallet-graph`, `scanner`, `opportunity`, `backtest`, `alerts`, `exec-analytics` | Traits only; every method returns `NotSupported` |
| Tooling | `testkit`, `xtask`, `.github/workflows/ci.yml` | Test doubles, architecture rule checker, CI |

Full list: `git show --stat 8ff2d1e`.

---

## 2. Tests executed

Run inside WSL2 Ubuntu 24.04, with `CARGO_TARGET_DIR` on ext4:

```
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo test --workspace --doc
cargo run -p xtask -- check          # dependency graph + vocabulary rules
cargo doc --workspace --no-deps
```

Plus a live negative control for the dependency checker (§3).

---

## 3. Tests passed / failed

**186 passed, 0 failed, 0 ignored**, across 23 test binaries.

| Crate | Tests | Result |
|---|---|---|
| `tool-types` | 14 | ok |
| `tool-errors` | 3 | ok |
| `tool-config` | 14 | ok |
| `tool-bus` | 6 | ok |
| `tool-txfmt` | 11 | ok |
| `tool-txfmt-fixture` | 5 | ok |
| `tool-fees` | 5 | ok |
| `tool-execution` | 21 | ok |
| `tool-ingest` | 20 | ok |
| `tool-journal` (integration) | 9 | ok |
| `tool-risk` | 12 | ok |
| `tool-signer` | 16 | ok |
| `tool-strategy` | 21 | ok |
| `tool-testkit` | 4 | ok |
| `xtask` | 15 | ok |
| 7 reserved crates | 10 | ok |

Gate results:

```
cargo fmt --all -- --check          exit 0
cargo clippy ... -D warnings        exit 0
cargo test --workspace --all-targets exit 0   (186 passed, 0 failed)
cargo test --workspace --doc        exit 0    (0 tests: no doc examples written)
cargo doc --workspace --no-deps     exit 0
```

### One test failure occurred during development and was a real bug

`cooldown_does_not_overflow_at_the_slot_ceiling` failed on first run.
`Cooldown` used `saturating_add`, so a cooldown long enough to overflow
saturated at `u64::MAX` and **allowed one extra action** at the slot ceiling
instead of blocking. Fixed in `crates/strategy/src/common.rs` with
`checked_add`, where overflow means "not again". The test was not changed.

### Dependency-graph validation

```
$ cargo run -q -p xtask -- check
xtask: dependency rules ok (38 internal edges checked)
xtask: vocabulary rules ok (35 files scanned)
xtask: all architectural checks passed
exit 0
```

**Negative control** — the checker was proven to fail, not just to pass. A
`tool-signer` dependency was added to `crates/strategy/Cargo.toml`, then
removed:

```
### 2. negative control: strategy -> signer added deliberately
xtask: 4 dependency rule violation(s):
  tool-strategy must not depend on tool-signer (via tool-strategy -> tool-signer)
    - strategies emit intents only; they must not reach keys, submission, fees or transport
  [3 further violations: transitive reaches through signer]
exit=1

### 3. restored manifest
xtask: dependency rules ok (38 internal edges checked)
exit=0
manifest diff after restore (empty means byte-identical):
```

The vocabulary checker also caught 11 real violations on its first run,
including two categories worth recording:

1. Test code in `signer` and `txfmt-fixture` constructed the v0 fee encoding
   by naming `cu_limit` / `cu_price_micro_lamports`. Fixed by building
   encodings through `TransactionFormat::encode_fee`, so no crate above the
   format layer spells out compute units — which is the point of ADR-027.
2. The doc comments *explaining* the no-float and no-serde rules tripped their
   own rules. The scanner now skips comment-only lines, and a test
   (`code_with_a_trailing_comment_still_trips`) proves a comment cannot
   launder real code.

---

## 4. Acceptance criteria status

Criteria are quoted from [../13-plan.md](../13-plan.md) Phase 0.

| # | Criterion | Status | Evidence |
|---|---|---|---|
| 1 | Standard gate passes in WSL **and in CI** | **Met** (CI verified after this report was first written — see §9) | WSL: all six commands exit 0 (§3). CI: run [34691510124](https://github.com/NotFakeAdi/TOOL/actions/runs/34691510124) on `06df00c`, conclusion **success**, 1m26s, all 10 steps green. |
| 2 | Dependency-rule check fails on a deliberate forbidden edge, passes when removed; the check is itself tested | **Met** | Live negative control (§3): exit 1 then exit 0, manifest byte-identical. 15 `xtask` unit tests including direct edge, transitive path, dev-dependency exemption, cycle safety, and test-only crate misuse. |
| 3 | `Amount` property tests; no `f64` anywhere in `types` | **Met** | 14 `tool-types` tests including 5 proptest properties (add/sub round trip, commutativity, `mul_bps` identity and monotonicity, no panics on random lamport ops). `f64`/`f32` banned in `crates/types/` by `xtask check-greps`. |
| 4 | TypeScript 7 lint path resolved | **Not met — deferred** | No TypeScript exists in Phase 0. Your scope list for this phase contained no TS or npm work, and installing Node to lint an empty workspace would be an unnecessary dependency. Moves to Phase 8; flagged for your approval. |
| 5 | Zero warnings; lockfiles committed and reproducible | **Met, with one caveat** | `clippy -D warnings` exits 0; `Cargo.lock` is committed. "Reproducible" is asserted only for this machine — no second machine or CI run has rebuilt from the lockfile yet. |
| 6 | Reserved interfaces provably inert; nothing returns a plausible value | **Met** | 10 tests across the 7 reserved crates assert `NotSupported`. `strategy::arb` has 4 tests including one asserting the reserved pipeline stops at stage one, and one proving a non-atomic route is rejected *before* the profit gate is consulted. Refusal messages name the stage and the phase it lands in. |
| 7 | Certainty is enforceable; a capability mismatch is a startup error | **Met at unit level** | 20 `tool-ingest` tests: gate blocks `Unconfirmed` and `Processed` below a `Confirmed` floor; `negotiate` returns `CertaintyTooLow` for a ShredStream-like source; missing account updates, block meta, failed transactions and weaker ordering each produce a specific error. **Caveat**: no engine binary exists yet to *call* `negotiate` at startup, so "startup error" is proven as a function, not as process behaviour. |
| 8 | Execution policy invariants unit-tested offline; a violating policy fails closed | **Met, with one caveat** | 21 `tool-execution` tests: 5-transaction limit (6 rejected, 5 allowed), 1232-byte limit (1233 rejected, 1232 allowed), minimum tip, tip cap, missing tip account, tip behind a lookup table, tip placement out of range, unintended vs intended write conflicts. A tip above cap returns an error rather than being clamped. **Caveat**: the `execution.policy = "default-v1"` string is validated by config, but resolving that string to a policy object needs the engine, which does not exist yet. |
| 9 | Environment recorded | **Met** | §7. |
| 10 | Fee handling format-agnostic; a fixture format is selectable without editing `strategy`, `risk`, `signer` or execution interfaces | **Met** | `tool-txfmt-fixture` implements a message-level-fee format outside the core crates. 5 tests show the **unmodified** `TieredFeePolicy` plans for it, the cap still binds, and the **unmodified** `SignerPolicy` revalidates and still enforces the fee cap. `xtask` confines compute-unit vocabulary to `crates/txfmt/`. `tool-risk` has no dependency on `txfmt` or `fees` at all. |
| 11 | Phase 0 report with the exact commit SHA and verbatim test output | **Met** | This document. |

**Summary: 10 met, 1 not met (TypeScript, deferred with operator approval).**

---

## 5. Known limitations

Read this section as the counterweight to §3. These are things that do **not**
work, are **not** proven, or would be easy to mistake for more than they are.

**The signature is not a signature.** `SigningKey::sign_digest_placeholder`
returns a deterministic byte array derived from the digest and key. It is
explicitly **not ed25519** and is named so it cannot be mistaken for one. It
exists so the surrounding policy can be tested. Real signing lands in Phase 3.

**`MessageDraft` is not a Solana transaction.** It models signers,
instructions with account roles, lamport movement and a fee directive. There
is no serialization, so:
- the 1232-byte invariant is checked against a size the caller supplies, not a
  real encoded length;
- `InstructionTag` is assigned by the builder rather than derived from real
  program ids (Phase 3 derives it, and the signer's program allowlist is the
  independent check either way).

**Journal durability is proven up to fsync, not through power loss.** Tests
prove `sync` is called before `append` returns, that a failed sync is not
treated as a commit, that records survive reopening, and that a torn tail or a
checksum failure is reported rather than parsed. Power-loss durability would
need hardware fault injection and has **not** been tested.

**Key zeroization is best-effort.** `Drop` fills the buffer with zeros and
calls `black_box`. Without `unsafe` — which this workspace forbids — there is
no guaranteed non-elidable erase, and nothing prevents the OS from having
paged the memory out earlier.

**`DataSource::next` is synchronous.** The only implementation is replay.
Phase 1 converts it to async for the streaming sources. This does not reach
strategies, which never see the trait, but it is a breaking change to the
ingest crate.

**Nothing is wired together.** There is no engine binary. The crates compile
and are tested in isolation; no code yet runs the hot path end to end. Phase 1
starts that.

~~**CI has never executed.**~~ Resolved: see §9.

**The bus is in-process only.** No NATS implementation exists.

**No TypeScript, no API, no dashboard.** Not in this phase.

**Property tests are not proofs.** proptest's default 256 cases per property.

**Reserved code is inert by design**: arbitrage, token intelligence, wallet
graph, scanner, opportunity ranking, backtesting, alerts and execution
analytics all refuse when called.

**Not installed because Phase 0 does not need them**: `clang`, `cmake`,
`node`, Solana CLI. Phase 2 will need the Solana CLI (or a Rust equivalent)
for `program dump` when recording fixtures.

---

## 6. Security review

Reviewed against [../12-threat-model.md](../12-threat-model.md) and the
checklist in [../13-plan.md](../13-plan.md) §12.

**Key exposure paths.** `SigningKey` has no `Debug` derive (a manual redacted
one), no `Display`, no `Serialize`, no accessor returning its bytes, and no
`Clone`. Two tests assert the redaction, including when nested inside a larger
structure. `xtask check-greps` fails the build if `Serialize`, `Deserialize`
or `serde` appears anywhere in `crates/signer/`. `SecretRef` prints the entry
id but not the store path, and a test asserts a whole `Config` debug-prints no
store path. **Not yet done**: a log-scraping test over a full engine run at
`TRACE` level, because there is no engine to run (Phase 3).

**Signer boundary.** `revalidate` re-derives everything it checks: journal
record present, signers within the approved set, every instruction either
fingerprint-matched or an allowed addition (compute budget, or a capped tip to
an allowlisted account), no approved instruction dropped, program allowlist,
and fee re-derived from the message via `TransactionFormat::fee_of`. 16 tests,
including single changed account, changed instruction data, dropped trade
instruction, unapproved signer, tip above cap, tip to an unknown destination,
program off the allowlist, fee above cap, missing fee directive, and kill
switch precedence. Approved instructions match at most once, so duplicating an
approved instruction is refused.

**Crate dependency results.** 38 internal edges, all rules passing.
`tool-strategy` cannot reach `signer`, `execution`, `txfmt`, `fees` or `bus`.
`tool-signer` reaches only `types`, `errors`, `txfmt`, `blake3`, `thiserror`.
`tool-risk` reaches only `types` and `thiserror` — no format layer at all.
Test doubles (`testkit`, `txfmt-fixture`) are barred from shipping
dependencies.

**New dependencies, and why each was trusted.** Seven, all widely used and
first-order: `serde` + `serde_json` (config and fixtures), `toml` (config),
`thiserror` (error taxonomy), `blake3` (intent ids, journal checksums,
instruction fingerprints), `tokio` (broadcast channel in the bus, sync/rt/
macros/time features only), `proptest` (dev-only). No transitive dependency
was added for convenience, and `protoc` is not needed because Yellowstone
vendors it (not yet a dependency).

**Input validation on trust boundaries.** Config rejects unknown keys, so a
misspelled limit is an error rather than a silent default (explicitly tested).
Fixtures reject unknown fields. The journal verifies a per-record checksum and
refuses to parse a torn tail. Decoders return errors rather than panicking.

**Secrets in tests and fixtures.** None. No key material, no endpoint
credentials, no `.env`. The `.gitignore` blocks `.env*`, `*.key`,
`*.keystore`, `id*.json` and `wallets/`.

**Correctness checklist.**
- *Race conditions*: no shared mutable state exists yet; `AccountVersionGuard`
  enforces `(slot, write_version)` monotonicity and is tested with stale
  slots, stale write versions and independent accounts.
- *Signing*: covered above. No path reaches a signer without a journal check.
- *Stale blockhash*: block height is carried in `IngestEvent::BlockMeta` and
  the rebroadcast policy decides on `blocks_until_expiry`, never wall clock.
  The blockhash service itself is Phase 1.
- *Account locks*: `check_write_conflicts` rejects unintended overlap between
  bundle members; intended conflicts must be declared.
- *Failed transactions*: `RetryAdvice` distinguishes resend-identical from
  new-decision-after-expiry. Outcome handling is Phase 3.
- *Duplicate execution*: deterministic `IntentId` (4 tests including
  length-prefixing so field boundaries cannot smear), journal refuses a
  duplicate intent, risk refuses a second live reservation for one intent, and
  a property test shows no request sequence exceeds a cap.
- *PnL*: no ledger yet (Phase 4). `Fill` carries on-chain deltas only, and no
  floating point exists in the money types.

---

## 7. Performance and environment baseline

**No latency claims are made.** Nothing has contacted a network. There is no
sniper, no Yellowstone subscription, no bundle submission, and therefore
nothing to measure about any of them.

| Measurement | Value |
|---|---|
| Clean debug build, workspace + all targets | **9.06 s** (cargo registry already warm; `cargo clean` before) |
| Full test suite wall time | **0.64 s** (186 tests) |
| `cargo clippy --workspace --all-targets` (warm) | 0.62 s |
| Build artifacts on ext4 | 735 MB at `~/.cargo-target/TOOL` |
| ext4 free space | 952 GB reported (backed by a sparse disk on `C:`, which has **26 GB** free — that is the real ceiling) |

### Environment

| Component | Version |
|---|---|
| Ubuntu (WSL2) | 24.04.4 LTS (Noble Numbat) |
| Kernel | 6.18.33.2-microsoft-standard-WSL2 |
| rustc | 1.98.1 (48a229cea 2026-09-01) |
| cargo | 1.98.1 (797e8a9bc 2026-08-05) |
| rustfmt | 1.9.0-stable (48a229ceae 2026-09-01) |
| clippy | 0.1.98 (48a229ceae 2026-09-01) |
| rustup toolchain | stable-x86_64-unknown-linux-gnu |
| git (WSL) | 2.43.0 |
| gcc | 13.3.0 (Ubuntu 13.3.0-6ubuntu2~24.04.1) |
| GNU ld | 2.42 |
| pkg-config | 1.8.1 |
| OpenSSL (dev) | 3.0.13 |
| clang | not installed — not required by Phase 0 |
| cmake | not installed — not required by Phase 0 |
| node | not installed — no TypeScript in Phase 0 |
| Solana CLI | not installed — first needed in Phase 2 |
| Host | Windows 11 build 26200, Ryzen 5 7600X, 12 threads, 31 GB RAM |
| Source path | `C:\dev\TOOL` (Windows-backed, per requirement 4) |
| Build path | `~/.cargo-target/TOOL` (ext4, per requirement 4) |

---

## 8. Next-phase prerequisites

**Phase 1 is data engine work and must not start until you approve this
phase.**

Needed from you:
1. **Approval of the TypeScript deferral** (criterion 4), or instruction to
   install Node and set up the lint path now.
2. **A decision on fixture recording.** Phase 1's replay corpus needs real
   mainnet data. The free public RPC is rate-limited (100 requests/10s per IP)
   and documented as not for production, but it is enough to record fixtures.
   Confirm that recording from it is acceptable, or supply an endpoint.
3. **Confirmation that the Yellowstone deferral still holds** (ADR-026): the
   `YellowstoneSource` will be written and tested against a recorded protobuf
   stream, with real latency, `from_slot` retention and filter limits left
   explicitly unproven until an endpoint exists.
4. **Acknowledgement that `DataSource::next` becomes async** in Phase 1.

Still outstanding from earlier, unrelated to Phase 0: `breezesk` holds an
uncommitted deletion of your personal site, recoverable from commit `56b7314`,
untouched by me, and you have not said whether the reset was deliberate.

Technical prerequisites already in place: workspace, boundaries, CI
definition, certainty model, replay source and fixture format.

---

## 9. CI verification note (added 2026-09-12, after the report was written)

Acceptance criterion 1 required the gate to pass in CI, and when this report
was first written the workflow had never executed. It has now run.

| Field | Value |
|---|---|
| Run | [34691510124](https://github.com/NotFakeAdi/TOOL/actions/runs/34691510124) |
| Commit | `06df00c75cd822af20bb1a8fa1721290c04f2a37` |
| Trigger | push to `main` |
| Conclusion | **success** |
| Duration | 1m26s |
| Runner | `ubuntu-24.04` (GitHub-hosted) |

All ten steps passed: Set up job, checkout, Install Rust, Cache cargo,
**Formatting**, **Clippy**, **Tests**, **Doc tests**, **Architecture rules**,
**Docs build**.

Output from the architecture step, on a clean machine that is not this
developer box:

```
xtask: dependency rules ok (38 internal edges checked)
xtask: vocabulary rules ok (35 files scanned)
xtask: all architectural checks passed
```

This also settles the second half of criterion 5: the workspace builds and
tests from the committed `Cargo.lock` on a machine other than this one.

One non-blocking annotation: GitHub warns that `actions/checkout@v4` and
`actions/cache@v4` target Node.js 20, which is deprecated on their runners and
was forced to Node 24. It did not affect the result; the action versions will
be bumped when convenient.

**Criterion 1 is therefore met, and the phase is no longer partial.** The only
outstanding criterion is 4 (TypeScript), deferred with operator approval on
2026-09-12 until the API and dashboard exist.
