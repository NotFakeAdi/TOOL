# Continuous build status

Working checkpoint for the post-Phase-2 continuous implementation run
(operator instruction 2026-09-17: no phase stops; finish the platform).
Updated at milestone boundaries so work is resumable from the repository.

Legend: done · in progress · todo. "Verified" names the evidence.

## Canonical location (since 2026-09-21)

| | Path |
|---|---|
| Windows | `E:\dev\TOOL` |
| WSL | `/mnt/e/dev/TOOL` |
| Build dir (WSL ext4; distro disk at `E:\WSL\Ubuntu-24.04\ext4.vhdx`) | `~/.cargo-target/TOOL` |
| Archived pre-move copy (read-only; delete at will) | `E:\dev\_archive\TOOL-old-C-copy-2026-09-21` |
| WSL distro safety export (delete at will) | `E:\WSL\backup\Ubuntu-24.04-2026-09-22.tar` |

Move evidence: [18-environment.md](18-environment.md) §2.2.

In-flight work carried over uncommitted: R1 had started, adding
`PositionBook::apply_trade` and `realize` to `crates/ledger/src/pnl.rs`. The
store module and engine wiring are not written yet.

## Recovered state (takeover 2026-09-21)

HEAD at takeover: `817bf46`. Gate re-run in WSL at takeover: fmt ✅, clippy
`-D warnings` ✅, `xtask check` ✅, doctests ✅, `cargo test --workspace
--all-targets` **490 passed / 0 failed / 5 ignored** (all 5 ignored are network
tests). `origin/main` is at `bb03284` (Phase 2 report); later commits are
local only.

| # | Milestone | State | Evidence / notes |
|---|---|---|---|
| 1 | Yellowstone protobuf → `ChainTransaction`; wire encoder | done | `chain-tx/tests/corpus.rs`, `ingest/tests/chain_conversion.rs` |
| 2 | Message compilation legacy/v0/v1, ALTs, fee encodings | done | `txfmt/tests/formats.rs`, `chain-tx` |
| 3 | Real ed25519 signer, encrypted keystore, policy revalidation | done | `signer/tests/hostile.rs` (15 tests) |
| 4 | RPC/Jito clients, submission, confirmation, expiry, recovery | done | `execution/tests/lifecycle.rs`, `rpc` |
| 5 | Bundler (planner/tip/submission/fee), multi-wallet, reservations | done | `execution/tests/bundler.rs`, engine bundle route |
| 6 | Risk engine, ledger/PnL, reconciliation halt | done (ledger not durable) | `risk` proptest, `ledger/tests/chain_truth.rs` |
| 7 | Strategies + opportunity engine | done | `strategy` (45 tests) |
| 8 | Intel crates, alerts, exec-analytics | done (thin) | 2–3 tests each |
| 9 | Engine binary, API, dashboard | done | `engine/tests/*`, `api/tests/http.rs`, `dashboard/test` |
| 10 | Observability, deployment/runbook, security tooling, final gate | todo | |

## Remaining work (takeover plan, in order)

| # | Item | State |
|---|---|---|
| R1 | Durable ledger store (append-only, checksummed, idempotent replay; engine rebuilds lots on restart) | todo |
| R2 | Backtest / paper / shadow evaluator replacing the reserved backtester | todo |
| R3 | Acceptance tests: key-material log scrape, paper vs live message identity, kill-file with bus down | todo |
| R4 | Intel depth: wallet PnL through the ledger crate, deterministic scores, explanations, alert coverage | todo |
| R5 | Observability: Prometheus rules + Grafana dashboard checked against exported metric names | todo |
| R6 | Deployment: systemd units, backup/restore (performed), runbook per alert, region RTT tool | todo |
| R7 | Security tooling: secret scan, dependency policy, CI wiring | todo |
| R8 | Network evidence: mainnet simulate, devnet engine run, Jito testnet bundle (where reachable) | todo |
| R9 | Final report, gate, commit | todo |

## Environment facts that decide what can be verified
- No local Postgres, NATS, Docker, Solana CLI, cargo-audit; no sudo. Node 24 on the Windows host.
- Free public RPC: fixtures and devnet only; never a production ingest path.
- Cargo runs in WSL from `/mnt/e/dev/TOOL` (`docs/18-environment.md` §1): script file + `MSYS_NO_PATHCONV=1`,
  `CARGO_TARGET_DIR=~/.cargo-target/TOOL`.
