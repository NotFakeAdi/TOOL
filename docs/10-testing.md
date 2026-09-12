# Testing strategy

Eight levels, each answering a question the others cannot (ADR-016). No level
is optional before real money moves.

---

## 1. The ladder

| # | Level | Answers | Network | Cost | Speed |
|---|---|---|---|---|---|
| 1 | Unit + property | Is the logic correct in isolation? | none | none | ms |
| 2 | Replay / fixtures | Do we decode and react to real mainnet data correctly? | none | none | ms–s |
| 3 | LiteSVM | Does our transaction actually execute against real program bytecode? | none | none | ms |
| 4 | Local validator | Does it behave under real runtime semantics? | local | none | s–min |
| 5 | Devnet | Does it work against real deployed programs and real RPC? | yes | free ✅ | min |
| 6 | Mainnet simulate-only | Does it work against real pool state? | yes | none (read-only) | s |
| 7 | Paper / shadow | Would it have made money, including costs? | yes | none | days |
| 8 | Canary live | Does it work with real money at trivial size? | yes | real | days |

**Jito bundles cannot be tested on devnet** — devnet is not supported ✅.
Bundle mechanics are tested against the **testnet** block engine (dallas/ny)
✅, and bundle *construction* is unit-tested offline.

---

## 2. Level 1 — unit and property tests

Per crate, no I/O. The property tests that matter:

| Property | Crate |
|---|---|
| Ledger: for every journal and asset, entries sum to zero | `ledger` |
| Ledger: replaying a transaction twice changes nothing (idempotent) | `ledger` |
| Ledger: FIFO lot consumption never leaves a negative remainder | `ledger` |
| Ledger: realized + unrealized is consistent after arbitrary fill sequences | `ledger` |
| Risk: no sequence of approvals can exceed a limit, including reservations | `risk` |
| Quotes: monotonic in input size; never returns more than reserves allow | `adapters` |
| Quotes: rounding always favours the pool, never us | `adapters` |
| Intent ids: stable across runs, distinct across legs and config epochs | `pipeline` |
| Chain-state: applying updates in any order converges to the highest `(slot, write_version)` | `chain-state` |

Fuzzing: adapter decoders against truncated and mutated account data — must
error, never panic.

---

## 3. Level 2 — replay and fixtures

Fixtures are recorded Yellowstone updates, account snapshots and transaction
metas stored in `fixtures/`, captured by a recorder built in Phase 1.

Scenarios that must exist as fixtures:

- A pump.fun launch through to migration ✅ to PumpSwap.
- A Raydium CPMM and AMM v4 swap.
- A Token-2022 mint with a transfer fee, and one with a transfer hook ✅.
- A honeypot (buy succeeds, sell fails).
- A stream reconnect with `from_slot` replay ✅ producing duplicate events.
- Out-of-order account updates (lower `write_version` arriving late) ✅.
- A failed own-wallet transaction with fees charged.
- A bundle that did not land.

Replay is deterministic: same fixture, same decisions, byte-identical
unsigned messages. A diff in produced messages is a test failure, which makes
refactors safe.

---

## 4. Level 3 — LiteSVM

`litesvm` 0.16.0 ✅ runs an in-process SVM and loads real programs from `.so`
dumps ✅ plus account snapshots. This is where "our instruction actually
works" is proven without a network or money.

Used for: adapter acceptance criterion 3
([04-protocol-adapters.md](04-protocol-adapters.md) §3), compute-unit
measurement, slippage-guard verification, and multi-leg arbitrage atomicity.

⚠️ Windows support unverified — verify in Phase 0. If it does not build on
Windows, this tier runs in WSL/CI, which is an argument for the WSL route.

---

## 5. Level 4 — local validator

A `solana-test-validator` (or equivalent) tier for behaviour LiteSVM does not
model: slot progression, blockhash expiry over real blocks, and confirmation
semantics. Deliberately small: it is slow, and ⚠️ Windows support is doubtful,
so it runs in Linux CI.

The chaos suite lives here, because it needs real block progression:

| Injected condition | Must hold |
|---|---|
| Transaction never lands until expiry | Attempt ends `Expired`, no second signature, reservation released |
| Transaction lands after we stopped waiting | Detected, reconciled, exposure corrected |
| Duplicate trigger delivered twice | One intent, one signature |
| Engine killed between journal and submit | Restart re-tracks, never re-signs |
| Engine killed after submit | Restart finds the signature and resolves it |
| RPC returns 429/5xx on send | Backoff; bytes unchanged; no re-sign |
| Blockhash source stalls | Submission refuses near expiry rather than sending a doomed transaction |
| Two attempts for one intent (forced bug) | Risk reservations prevent exceeding limits |

---

## 6. Level 5 — devnet

pump.fun and PumpSwap are deployed on devnet at the same addresses ✅, and
Raydium has devnet deployments ✅. This tier proves the real client stack:
real RPC behaviour, real account fetches, real ATA creation, real Token-2022
paths, and a real buy/sell round trip with worthless tokens.

It does **not** prove: latency, competition, liquidity, or bundle behaviour
(no Jito on devnet ✅).

---

## 7. Levels 6–8 — mainnet without risking money, then with a little

**Level 6, simulate-only.** Every strategy runs against live mainnet state
with the pipeline terminating at `simulateTransaction` ✅. This catches
account-resolution and CU problems that only real pool state reveals. No
signature is ever produced with a funded key.

**Level 7, paper/shadow** (ADR-017). The full pipeline minus submit, running
on the live stream for days. The evaluator compares each shadow attempt with
what actually happened on-chain in that slot and reports:

- would-be fill vs actual achievable fill
- rejection reasons by rule
- costs it *would* have paid — priority fee on requested CU ✅ and tip
- the honest conclusion: gross edge, cost, net

A strategy that is net-negative on paper does not proceed. Paper that ignores
tips and fees is worthless, so those are mandatory in the evaluation.

**Level 8, canary.** Real money at the §3 default limits in
[07-risk.md](07-risk.md) — 0.05 SOL per transaction — on one wallet, one
strategy, with the kill switch tested *before* the first trade. Exit criteria
for the canary are decided in advance, in writing, including the loss at which
it stops.

---

## 8. CI

| Stage | Runs |
|---|---|
| Every commit | `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`, dependency-rule check, `tsc`, eslint, vitest |
| Every commit | Levels 1–3 (unit, replay, LiteSVM) |
| Nightly | Level 4 chaos suite, fixture re-record diff (early warning on protocol changes) |
| Pre-release | Levels 5–6, plus the security checks in [06-keys-and-signing.md](06-keys-and-signing.md) §7 |
| Always | `cargo deny` / `cargo audit` for advisories and licences |

Coverage targets are per crate and meaningful: `ledger`, `risk`, `pipeline`
and `signer` are the crates where a gap is a real risk, and they are held to a
higher bar than the rest.

---

## 9. What "tested" means in this project

A feature is not described as working until the specific test that proves it
has been run and its output seen. Not "should work", not "implemented". If a
phase gate cannot run — for example because the toolchain is missing — the
phase is **not** complete, and the report says exactly which checks did not
run.
