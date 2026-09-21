# Continuous build status

Working checkpoint for the post-Phase-2 continuous implementation run
(operator instruction 2026-09-17: no phase stops; finish the platform).
Updated at milestone boundaries so work is resumable from the repository.

**State (2026-09-22): implementation complete as far as this environment
allows.** The acceptance matrix with VERIFIED / PARTIAL / UNPROVEN is in
[phases/03-09-completion.md](phases/03-09-completion.md).

## Canonical location (since 2026-09-21)

| | Path |
|---|---|
| Windows | `E:\dev\TOOL` |
| WSL | `/mnt/e/dev/TOOL` |
| Build dir (WSL ext4; distro disk at `E:\WSL\Ubuntu-24.04\ext4.vhdx`) | `~/.cargo-target/TOOL` |
| Archived pre-move copy (read-only; delete at will) | `E:\dev\_archive\TOOL-old-C-copy-2026-09-21` |
| WSL distro safety export (delete at will) | `E:\WSL\backup\Ubuntu-24.04-2026-09-22.tar` |

Move evidence: [18-environment.md](18-environment.md) §2.2.

## Gate at the last checkpoint

fmt ✅ · clippy `-D warnings` ✅ · `cargo test --workspace --all-targets`
**537 passed / 0 failed / 7 ignored** (all network) · doctests ✅ ·
`xtask check` ✅ (dependencies, vocabulary, deploy consistency, secret scan) ·
`cargo doc` ✅ · `cargo deny check` ✅ · dashboard typecheck/lint/build ✅, 7/7
tests. At takeover (`817bf46`): 490 / 0 / 5.

## Takeover plan (all done)

| # | Item | State | Commit |
|---|---|---|---|
| R1 | Durable ledger; journal torn-tail fix; whole engine on LiteSVM | done | `ddcf971` |
| R2 | Backtest / paper / shadow evaluator; paper route parity | done | `d2a27da` |
| R3 | Key-material scan; paper = live message identity; kill file with no bus/API; drift halt | done | `d2a27da` |
| R4 | Wallet PnL through the ledger; scores, leaders, explanations; resumable backfill | done | `b41b866` |
| R5 | Prometheus rules, Grafana dashboard, health gauges; daily-loss alert fix | done | `663e1c6` |
| R6 | systemd units, backup/restore performed, runbook per alert, region RTT tool | done | `663e1c6` |
| R7 | Secret scan, dependency policy (TLS advisories fixed), CI jobs | done | `663e1c6` |
| R8 | Network evidence; fallback-v1 policy; Jito pacing | done (funded runs blocked by faucets) | `d8f66bd` + final |
| R9 | Completion report, final gate, commit | done | final |

## What only the operator can unblock

1. Fund testnet `B2aLxpVkPgK6cGypomxaisCts71FJoXkRsDX4vfyvrZG` and devnet
   `Ax8spz2XgK1gG7PTF45dFZj4BmefmhEt1LSTN84xU9fs` (throwaway), then run the
   funded testnet-bundle and devnet round-trip tests.
2. A Yellowstone provider and a production host: region measurement, 7-day
   paper run, deployment drills.
3. Any canary: explicit approval per strategy and wallet. `mainnet-live`
   stays unbuilt until then.

## Environment facts that decide what can be verified
- No local Postgres, NATS, Docker or Solana CLI; no sudo. `cargo-deny` 0.20.2
  is installed in WSL. Node 24 on the Windows host.
- Free public RPC: fixtures, simulation and devnet only; never a production
  ingest path. The public devnet and testnet faucets refused airdrops on
  2026-09-21.
- Cargo runs in WSL from `/mnt/e/dev/TOOL` (`docs/18-environment.md` §1):
  script file + `MSYS_NO_PATHCONV=1`, `CARGO_TARGET_DIR=~/.cargo-target/TOOL`.

## Final implementation run (2026-09-22) — checkpoint

| # | Item | State |
|---|---|---|
| F1 | Restart hardening: no holdings double-apply after crash-before-settlement; crash-point suite (after plan/sign/submit/land/settle) | done |
| F2 | Blockhash manager in the hot path (stream-fed `BlockhashService`, RPC fallback) | done |
| F3 | Multi-wallet atomic bundles in the engine (co-wallet reservation, per-leg signer/settlement). Fixed on the way: opportunity refused every group spanning wallets; live and paper abandoned untipped multi-wallet groups; co-wallet deferral could livelock; bundles below the minimum tip were topped up without authorization; an expired-then-retried intent was reported rejected, so its landed retry was never exited. LiteSVM: two-wallet bundle, per-wallet settle/reconcile/exit, co-wallet deferral, expiry retry; paper/live parity | done |
| F4 | Token facts (token program, top-holder/creator share, age) + sniper filters (+ max position, Token-2022 policy, multi-wallet entry) (filters fail closed; per-wallet exit book) | done |
| F5 | Operator flatten command through the normal pipeline: live and paper books, one intent per position, queued entries dropped, pending exits not doubled, unknown wallet refused, counted; LiteSVM on-chain flatten + paper test; runbook | done |
| F6 | Observability: land stage (first landed status), dispatch stage, p95 exported beside p50/p90/p99, tip lamports counter, per-wallet healthy/inflight/queued gauges, isolation logged; the running engine now measures its data volume (it never did: disk alerts could not fire). Alerts ToolWalletUnhealthy, ToolDiskUnmeasured + runbook; Grafana wallet health | done |
| F7 | Local validator: engine live path over real RPC (agave test validator). Not installed on this host; installing means downloading and running a third-party release, which was not authorized in this run. The LiteSVM suite runs the dumped pump program with signature and blockhash checks instead | UNPROVEN |
| F8 | Storage exhaustion and wallet contention. Fixed: a failed journal or ledger append left uncommitted bytes in the file (duplicate sequence numbers, or a torn record before the tail that makes the file unopenable); both now roll back to the last commit and refuse appends when rollback fails. LiteSVM: full disk before signing (nothing signed, kill engaged, clean restart) and after signing (signed bytes never sent, plan abandoned on restart); wallet availability/requeue tests | done |
| F9 | Wallet intel: market cap at entry (trade price × mint supply from chain state; unknown without the mint account), recorded-transaction test | done |
| F10 | Dashboard coverage: controls (pause, resume, flatten all/per wallet, global/strategy/wallet kill, set mode, lower limits) were present; the sniper page now shows the filters in force, caps, open positions and recent skip reasons, the copy page each leader's sizing, caps and mirroring beside its copy delay stats; token page shows supply shares and token program | done |

Final gate (2026-09-22): fmt, clippy `-D warnings`, 570 passed / 0 failed / 8 ignored (7 network, 1 measurement), doctests, `xtask check`, `cargo doc -D warnings`, `cargo deny`, dashboard typecheck/lint/test/build, release `engine` + `tool-api`; read-only network tests 5/5 (mainnet + devnet simulate, devnet RPC, Jito tip floor, testnet bundle parse). Report: `docs/phases/03-09-completion.md` §0.

## Operational validation (2026-09-22)

Procedure: [validation.md](validation.md). Results, defects fixed and the
provider requirements that remain: [validation-report.md](validation-report.md).
Not production-ready: no Yellowstone provider, no funded devnet/testnet run,
no system install on a real host; funded mainnet stays disabled.
