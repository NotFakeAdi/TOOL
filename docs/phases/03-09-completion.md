# Phases 3–9: completion report (takeover run)

**Status**: implementation complete as far as this environment allows.
Items that need funds, a production host, days of live data, or operator
approval are marked UNPROVEN, each with the reason.
**Date**: 2026-09-21/22
**Commit range**: `817bf46..HEAD` (the takeover point to this report)
**Environment**: WSL2 Ubuntu 24.04, rustc 1.98.1. The repository is at
`E:\dev\TOOL` (`/mnt/e/dev/TOOL`) and the WSL disk is on E: ([18-environment.md](../18-environment.md) §2.2).

Legend: **VERIFIED** = demonstrated by a test or run in this environment,
with evidence named; **PARTIAL** = part demonstrated, rest named;
**UNPROVEN** = not demonstrated, with the reason.

---

## 1. Files changed

`git diff --stat 817bf46..HEAD` (before this report): 71 files, +7 344 / −349.

| Area | What and why |
|---|---|
| `crates/ledger/src/store.rs` (new) | Durable settlement ledger: append-only and checksummed, fsync before return, idempotent by (signature, wallet). The engine appends before its book changes and replays lots/PnL at start. |
| `crates/ledger/src/pnl.rs` | `apply_trade` and `realize`: one settlement rule, shared by live, replay, paper, backtest and the wallet graph. A sale of untracked units no longer books its proceeds as profit. |
| `crates/journal/src/lib.rs` | A torn tail is cut off before appending (records appended after it used to vanish on the next restart). A checksum failure before the tail refuses to open. |
| `crates/engine/src/{engine,book,run}.rs` | Ledger wiring. Paper route parity (tip rule, per-leg fees, costs debited, unsigned messages journaled). Intent outcome attribution. Real daily loss in health. Health gauges. Policy selection by name. Backfill replay at start. |
| `crates/engine/src/{backtest,backfill}.rs` (new) | Replay through the paper path with shadow re-quotes; rate-limited, resumable wallet-history backfill that feeds intelligence only. |
| `crates/engine/src/bin/engine.rs` | `backfill`, `backtest` and `inspect` commands. |
| `crates/backtest` | The reserved stub is replaced by the evaluator: per-strategy ledger books, rejections by rule, costs, shadow checks, verdicts. |
| `crates/wallet-graph` | PnL through the ledger crate (FIFO). `score.rs`: deterministic scores, plain-English components, leaders. |
| `crates/execution` | `fallback-v1` submission policy, fallback hook in the lifecycle, `submission_policy(name)`. |
| `crates/rpc` | `JitoClient` send pacing (1/s/region); paginated signature history; testnet bundle tests. |
| `crates/risk` | `day_totals` accessor (feeds the daily-loss alert). |
| `crates/alerts` | Test proving the four Phase 9 alerts fire. |
| `crates/ingest` | `Recorder::append`, which truncates a torn final line, and `sync`. |
| `crates/adapter-conformance/tests/engine_litesvm_e2e.rs` (new) | The whole engine against LiteSVM (6 tests). |
| `deploy/` (new) | Prometheus rules and config, Grafana dashboard, hardened systemd units, example configs, backup/restore scripts, README. |
| `docs/runbook.md` (new) | A procedure for every alert and operation. |
| `xtask/src/{deploy,secrets,region}.rs` (new) | Deploy-consistency check, secret scan, region RTT tool. |
| `deny.toml`, `.github/workflows/ci.yml` | Dependency policy; CI `deps` and `dashboard` jobs. |
| `dashboard/test/bundle.test.ts` (new) | Client bundle holds no key material or signing code. |
| `Cargo.toml` | `async-nats` 0.42 → 0.50 (TLS advisories). |
| `.gitignore`, `.gitattributes` | IDL manifest fixture tracked (it was hidden by `id*.json`); LF for shell scripts. |

### Defects found and fixed

| # | Defect | Impact before the fix | Evidence of the fix |
|---|---|---|---|
| 1 | Journal kept appending after a torn tail | After a crash mid-append, every later record, `Signed` included, disappeared on the next restart: a re-sign hazard | `appends_after_a_torn_tail_survive_the_next_restart` |
| 2 | Ledger lived only in memory | Lots, cost basis and realized PnL were lost on every restart | `a_restart_replays_the_ledger_and_re_signs_nothing` |
| 3 | Multi-leg (arbitrage) SOL result never reached the live PnL report | Arbitrage profit was invisible | `several_legs_realize_the_sol_flow_and_hold_residuals_at_zero_cost` |
| 4 | A sale of untracked units booked its full proceeds as profit | Inflated live PnL and inflated leader records | `untracked_units_lend_no_proceeds_to_realized_pnl` |
| 5 | Paper mode charged no tips and never debited fee, tip or rent from paper SOL | Tipped strategies looked better on paper than live | `paper_charges_the_tip_and_journals_the_legs_live_bundles_apart_from_the_tip` |
| 6 | The engine's daily loss was hard-coded to 0 | Daily-loss alerts could never fire | e2e `tool_daily_loss_lamports == -realized` |
| 7 | 5 vulnerability advisories (rustls 0.23.44, rustls-webpki 0.102.8) | TLS/cert validation flaws in NATS and RPC TLS | `cargo deny check`: advisories ok |
| 8 | IDL manifest fixture was untracked (`id*.json`) | A clean CI checkout would fail `idl_errors` | now tracked; fixture ignore check empty |
| 9 | No block-engine pacing | Rebroadcasts could exceed 1 req/s/region and draw 429s | `sends_are_paced_locally_to_the_block_engines_rate` |
| 10 | Wallet graph used average cost with truncated cost basis | Leader PnL measured differently from ours | `a_leaders_pnl_and_ours_come_from_the_same_ledger_rule` |

## 2. Tests executed

```text
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo test --workspace --doc
cargo run -p xtask -- check        # deps, vocabulary, deploy consistency, secret scan
cargo doc --workspace --no-deps
cargo deny check
(dashboard) npm run typecheck && npm run lint && npm run build && npm test
# network (ignored by default), run individually:
cargo test -p tool-engine --test devnet mainnet_simulate_mode_builds_what_the_live_program_accepts -- --ignored --exact
cargo test -p tool-engine --test devnet devnet_simulate_mode_builds_what_the_live_program_accepts -- --ignored --exact
cargo test -p tool-rpc --test live -- --ignored
cargo test -p tool-rpc --test testnet_bundle the_testnet_block_engine_parses_our_bundle_request -- --ignored --exact
TOOL_TESTNET=1 cargo test -p tool-rpc --test testnet_bundle a_bundle_sent_to_the_testnet_block_engine_lands -- --ignored
deploy/scripts/backup.sh + restore.sh drill on real engine state (below)
cargo run -p xtask -- region api.mainnet-beta.solana.com:443 api.devnet.solana.com:443 api.testnet.solana.com:443
```

## 3. Tests passed / failed

| Suite | Passed | Failed | Ignored | Notes |
|---|---|---|---|---|
| `cargo test --workspace --all-targets` (74 binaries) | 537 | 0 | 7 | All 7 ignored are network tests. At takeover: 490 / 0 / 5. |
| Doc tests | ok | 0 | – | |
| clippy `-D warnings`, fmt | ok | – | – | |
| `xtask check` | ok | – | – | 121 dependency edges; 158 files vocabulary; 15 alerts consistent; 2 230 files secret-scanned |
| `cargo deny check` | ok | – | – | 5 "unmaintained" notices ignored with reasons (all test-only, via LiteSVM) |
| Dashboard | 7 | 0 | – | typecheck, lint, build clean |
| Mainnet simulate (pump, public RPC, no key) | 6 of 8 runs | 1 | – | The failure was `6042 BuySlippageBelowMinTokensOut` on a mayhem-mode curve with 0.116 SOL virtual reserves (see §5). One run made no attempt. |
| Devnet simulate | 1 | 0 | – | 88 259 CU. An earlier run hit a devnet 429 storm. |
| Devnet RPC methods; Jito mainnet tip accounts + tip floor | 2 | 0 | – | tip floor p50 3 095, p99 1 206 843 lamports |
| Testnet block engine accepts our bundle request | 1 | 0 | – | returned bundle id `a9804bb1…`, unfunded |
| Testnet bundle landing | 0 | 1 | – | faucet refused (`429 airdrop limit / dry`); not a code failure |
| Devnet engine buy→sell (funded) | not run | – | – | faucet refused (`-32603`); wallet holds 0 |

**Not run**:
- The 7-day live paper run: no gRPC provider, and time.
- A canary: live trading is gated off by design.
- A real server deployment and the Prometheus/Grafana stack.
- The phone kill drill.

## 4. Acceptance criteria status

### Phase 3 — Transaction pipeline
| # | Criterion | Status | Evidence |
|---|---|---|---|
| 1 | End-to-end in LiteSVM: intent → reconciled fill, ledger = executed deltas | **VERIFIED** | `engine_litesvm_e2e`: sniper → risk → builder → journal → signer (real ed25519) → LiteSVM (sigverify and blockhash checks on) → settlement → durable ledger. Ledger SOL = VM SOL to the lamport, units and fee exact, reconcile clean; RPC and bundle routes both covered |
| 2 | Mainnet simulate succeeds for every adapter, no funded key | **PARTIAL** | pump: 6 of 8 live runs OK (no key in process). PumpSwap, CPMM and AMM v4 were not simulated on mainnet through the engine; all four execute in LiteSVM on dumped mainnet programs |
| 3 | Signer refuses 5 hostile cases, each alerting | **PARTIAL** | refusals: `signer/tests/hostile.rs` (15 tests). A separate alert per refusal is not asserted; refusals are logged |
| 4 | Chaos: never-lands → Expired with no 2nd signature; kill between journal and submit → re-track, no re-sign; duplicate trigger → one signature | **VERIFIED** | `rebroadcast_stops_at_expiry_…`, `restart_resumes_signed_attempts_with_their_exact_bytes_…`, `a_duplicate_intent_is_refused`, `a_restart_replays_the_ledger_and_re_signs_nothing` |
| 5 | Jito bundle confirmed on testnet; 1 req/s/region; 429 never re-signs | **PARTIAL** | request accepted by the testnet block engine (bundle id); **landing UNPROVEN** (faucet refused). Pacing: `sends_are_paced_locally_…`. 429: `throttled_and_failing_resends_keep_identical_bytes_…` |
| 6 | Fee accounting: `fee_of` = on-chain fee | **VERIFIED** (LiteSVM + corpus) | e2e: ledger fee = runtime-charged fee; v1 fee on 190/190 recorded transactions (Phase 2). On a live cluster: UNPROVEN (no funded run) |
| 7 | No key material in output of a full run | **VERIFIED** | `no_key_material_appears_in_any_output_of_a_full_live_run`: every data file, status JSON/Debug, metrics and key Debug scanned for 10 encodings, with the public address as control |

### Phase 4 — Risk, wallets, ledger
| # | Criterion | Status | Evidence |
|---|---|---|---|
| 1 | No approval sequence exceeds a limit | **VERIFIED** | `caps_hold_under_any_sequence` (proptest) |
| 2 | Kill switch within one cycle via each trigger, API and bus down | **VERIFIED** | flag file: `the_kill_file_stops_signing_within_one_tick_with_no_bus_or_api`; automatic: drift halt e2e (journal/ledger failures engage the same global kill in code); command path the API uses over the bus: `commands_lower_but_never_raise` (the API process itself was not exercised here) |
| 3 | Ledger invariants: zero-sum per asset, idempotent replay, non-negative lots | **PARTIAL** | idempotent replay proptest and FIFO proptests. The ledger is single-entry chain-truth effects, not double-entry, so "zero-sum per asset" does not apply as written |
| 4 | Replaying own-wallet history reproduces chain balances exactly | **VERIFIED** (LiteSVM, recorded mainnet) | e2e ledger = VM balances; `ledger/tests/chain_truth.rs` on recorded transactions |
| 5 | Fees, tips, rent, wSOL and Token-2022 transfer fees separated | **PARTIAL** | fees, tips, rent and wSOL separated and tested. The Token-2022 transfer-fee line exists but is not decoded (always 0) |
| 6 | Drift halts the wallet (injected) | **VERIFIED** | `an_injected_balance_discrepancy_halts_the_wallet` |
| 7 | Unpriced reports null, never 0 | **VERIFIED** | ledger, backtest and dashboard tests |

### Phase 5 — Paper trading
| # | Criterion | Status | Evidence |
|---|---|---|---|
| 1 | Paper = identical path; messages byte-identical to live apart from blockhash and tip | **VERIFIED** | `paper_journals_the_exact_unsigned_message_live_signs_apart_from_the_blockhash`, `…apart_from_the_tip` |
| 2 | ≥ 7 days live, no crash, no growth, no unbounded queue | **UNPROVEN** | no gRPC provider; queues are bounded by construction (outcomes 10k, logs 2k) but untested over days |
| 3 | Evaluator: would-be vs achievable fills, rejections by rule, all costs | **VERIFIED** | `crates/backtest` (5 tests), `engine/tests/backtest.rs` (3) |
| 4 | Written go/no-go per strategy, net of cost | **PARTIAL** | the tooling produces it (`engine backtest`); on the recorded fixture the sniper is NO-GO (curve fees exceed a 3-slot hold). No real 7-day data |

### Phase 6 — Strategies
| # | Criterion | Status | Evidence |
|---|---|---|---|
| 1 | Deterministic on scripted fixtures with an injected clock | **VERIFIED** (existing) | `strategy` crate, 45 tests; not re-audited in this run |
| 2 | Filters tested including negatives | **PARTIAL** | existing tests; not audited filter by filter in this run |
| 3 | Paper ≥ 7 days net of costs | **UNPROVEN** | as Phase 5 #2 |
| 4 | Canary with real money | **UNPROVEN, by design** | live trading off; needs your approval per strategy and wallet |
| 5 | Post-canary reconciliation | **UNPROVEN** | no canary |

### Phase 7 — Smart-wallet intelligence
| # | Criterion | Status | Evidence |
|---|---|---|---|
| 1 | Wallet PnL by the same ledger crate, tested over one fixture | **VERIFIED** | `a_leaders_pnl_and_ours_come_from_the_same_ledger_rule` |
| 2 | Scores deterministic, reproducible from stored inputs | **VERIFIED** | `scores_are_reproducible_from_the_stored_observations`; backfill rebuild equality |
| 3 | Every score explained in plain English | **VERIFIED** | `every_component_is_explained_in_plain_english` |
| 4 | Backfill respects rate limits, resumes without duplicates | **VERIFIED** (offline, 120 real mainnet transactions) | `every_call_waits_for_the_rate_limit`, `an_interrupted_backfill_resumes_without_duplicating_history`, `a_torn_history_line_is_cut_off_and_refetched`. A live RPC backfill run: UNPROVEN |
| 5 | Known-outcome wallets score in order | **VERIFIED** | `known_outcome_wallets_score_in_the_expected_order` |

### Phase 8 — API and dashboard
The design named Fastify and Next.js; the implementation (from before this
run) is an axum API and a static TypeScript dashboard.

| # | Criterion | Status | Evidence |
|---|---|---|---|
| 1 | Contract tests for every endpoint incl. auth failures | **PARTIAL** | `api/tests/http.rs` covers roles, status, commands, audit and intel queries in 4 tests; not audited endpoint by endpoint |
| 2 | No endpoint accepts instructions, transactions or keys (route inventory) | **VERIFIED** (existing) | `auth_roles_status_commands_audit_and_no_transaction_route` |
| 3 | Every mutating call audited with actor and result | **VERIFIED** (existing) | same test; engine audit log |
| 4 | Engine stopped → stale shown, control 503 | **PARTIAL** | `an_engine_that_does_not_answer_times_out_honestly`; the 503 path was not re-verified in this run |
| 5 | Unpriced renders as unpriced in a UI test | **VERIFIED** | dashboard model tests |
| 6 | Build passes; no keys in the client bundle | **VERIFIED** | `npm run build`; `bundle.test.ts` |

### Phase 9 — Hardening and deployment
| # | Criterion | Status | Evidence |
|---|---|---|---|
| 1 | Region RTT to every block engine and provider, pairing justified | **PARTIAL** | measured from the **development machine** (below); a production host is not chosen, so no pairing decision |
| 2 | Restart drill: killed mid-flight, re-tracks, re-sends nothing | **PARTIAL** | tests: lifecycle restart with signed-not-terminal attempts, e2e restart. A real `kill -9` of the process: not done |
| 3 | Kill drill from a phone over the tunnel, timed | **UNPROVEN** | no deployed host or tunnel |
| 4 | Backup and restore actually performed | **VERIFIED** (locally) | drill on real engine state: journal, ledger and alert log restored byte-identical, keystore identical and lists the same key, `engine inspect` identical. A non-empty target and a tampered archive were refused |
| 5 | Alerts fire for lag, decode spike, drift, daily-loss approach | **VERIFIED** | `stream_lag_decode_failures_drift_and_daily_loss_approach_each_fire`; daily loss end to end (defect 6) |
| 6 | A runbook for each alert | **VERIFIED** | `docs/runbook.md`, enforced by `xtask check` |

### The live-trading gate
Mainnet live trading stays **off**:
- It needs `allow_live_trading`, a live strategy, an unexpired arm file for
  the cluster the endpoint proves by genesis hash, and a `mainnet-live`
  build. This build does not enable that feature.
- Tests: `mainnet_is_refused_even_when_armed_and_allowed`,
  `live_needs_config_cluster_and_an_unexpired_matching_arm`.
- The gate's own preconditions are not all met (Phase 5 #2, Phase 6
  canary), so no live mainnet use is recommended.

## 5. Known limitations

- **Funded testnet and devnet runs** were blocked by the public faucets.
  The web faucet needs a sign-in and CAPTCHA, which were not attempted.
  Unfunded evidence (block-engine acceptance, devnet simulation) is above.
  To finish them, fund these throwaway addresses:
  - testnet `B2aLxpVkPgK6cGypomxaisCts71FJoXkRsDX4vfyvrZG`
  - devnet `Ax8spz2XgK1gG7PTF45dFZj4BmefmhEt1LSTN84xU9fs`

  Then run the two commands in §2.
- **Mainnet simulate 6042** on a mayhem-mode curve. Public trades on mayhem
  coins reproduce our quote to the base unit in the recorded corpus. The
  Mayhem agent's own fee-free trades follow unpublished pricing and move
  very thin curves (0.116 SOL virtual) between our read and our simulation.
  The on-chain guard refused, which is correct, but such curves are hostile
  to a 5% guard. A strategy-level filter for mayhem curves is not
  implemented.
- **Holdings after a crash** that lands a transaction before its settlement
  is recorded. Holdings are re-read from chain at start, and re-settling
  that transaction would double-apply it to holdings. Drift detection then
  halts the wallet (fail-safe), but it needs a person.
- **Backtest fidelity** models decisions and costs only; the caveats travel
  with every report.
- **fallback-v1** gives up the block engine's privacy for single-transaction
  bundles; it is opt-in.
- **Token-2022 transfer fees** are not decoded into their own ledger line.
- **No engine latency histograms** from production: the stages are
  instrumented (`tool_stage_latency_nanos`) but were never measured under a
  live feed.
- **Deployment** assets are tested for consistency and parse, not run on a
  real systemd host.

## 6. Security review

- **Key exposure**: full-run output scan (Phase 3 #7), dashboard bundle
  scan, and `xtask` secret scan of 2 230 tracked files. The API runs as a
  separate user with `InaccessiblePaths` on the engine's data and keystore.
  Backups copy the keystore still encrypted.
- **Signer boundary**: unchanged. Paper journals unsigned messages only. The
  testnet test signs with its own throwaway key outside the engine. No new
  path reaches the signer. `xtask` dependency rules pass (121 edges).
- **WAL before signing**: unchanged, and strengthened by defect 1. Corruption
  before the tail now refuses to start instead of silently truncating.
- **New dependencies**:
  - `blake3` in `tool-ledger` (already used in the workspace).
  - `tool-backtest` into the engine.
  - `tool-ledger` into `wallet-graph`.
  - `ed25519-dalek` and `getrandom` as test-only dependencies in `tool-rpc`.
  - `async-nats` upgraded for advisories.
  - `cargo-deny` installed from crates.io as a local tool.
- **Trust-boundary inputs**:
  - Backfill history is stored and replayed into intelligence only;
    strategies never see it (tested).
  - Restore verifies a manifest before placing anything.
  - Config examples are parsed by tests; unknown keys are rejected.
- **Secrets**: none committed. The runbook uses placeholders, `deploy/config/engine.env.example` is empty, and the testnet seed lives outside the repo.

## 7. Performance / latency measurements

- **Region RTT** (TCP handshake, 5 samples, from the development machine via
  WSL NAT; not the production host):

  | endpoint | min ms | median ms |
  |---|---|---|
  | Jito global (resolves to Singapore here) | 67.8 | 71.0 |
  | api.mainnet-beta.solana.com | 69.0 | 83.6 |
  | Jito singapore | 69.1 | 69.6 |
  | api.testnet / api.devnet | 70.8 / 72.8 | 73.2 / 92.2 |
  | Jito tokyo | 134.3 | 137.2 |
  | Jito frankfurt / london / amsterdam / dublin | 187–206 | 198–212 |
  | Jito ny / slc | 242.8 / 253.4 | 263.1 / 260.0 |
  | Jito testnet ny / dallas | 256.2 / 258.1 | 267.9 / 262.4 |

- **Build and test**: clean workspace build about 63 s. The full test suite
  takes seconds; the longest binaries are about 6 s (corpus conversion,
  LiteSVM).
- **Not measured**: per-stage engine latency under a live feed (no provider).

## 8. Next-phase prerequisites (operator)

1. **Fund the throwaway test wallets** (§5) and run the funded devnet and
   testnet tests. That closes Phase 3 #5 and the devnet round trip.
2. **Choose and buy a Yellowstone provider and a host.** Run
   `xtask region` on the host, then start the ≥ 7-day paper run
   (Phase 5 #2, Phase 6 #3).
3. **Deploy per [`deploy/README.md`](../../deploy/README.md)**, then run:
   - the restart drill with a real process kill;
   - the phone kill drill over the tunnel;
   - a backup/restore on the host.
4. **Review the `engine backtest` go/no-go** reports from the paper run.
5. **Canary**: only after the above, and only with your explicit approval
   of a specific strategy and wallet. That approval would also be the
   decision to build `mainnet-live`.
