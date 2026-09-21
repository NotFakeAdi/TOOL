# Operational validation procedure

How to validate a TOOL deployment short of funded mainnet trading. Funded
mainnet stays disabled throughout: this build has no `mainnet-live`
feature, so `engine arm` refuses mainnet and the live gate returns
`MainnetDisabled` whatever the configuration says. Results of the run on
2026-09-22 are in [validation-report.md](validation-report.md).

## Requirements

| Item | Needed for | Notes |
|---|---|---|
| Linux x86-64 host with systemd | steps 3, 10 | NVMe for the journal (every append is an fdatasync); 4+ cores; 20 GB for data and backups. Building on the host needs about 60 GB more for the build cache. |
| Rust stable ≥ 1.98, Node ≥ 20 | build | Node only builds the dashboard (dev dependencies; nothing at runtime). |
| `nats-server` on localhost | API ↔ engine | `apt install nats-server` |
| Solana RPC, mainnet | steps 4, 6 | Public `api.mainnet-beta` serves read/simulate but rate-limits (see report). A paid endpoint for anything sustained. |
| Yellowstone gRPC endpoint + x-token | steps 6, 7 | Nothing measures stream latency without it. |
| Jito block engine | step 9 | Mainnet endpoint for tip accounts and tip floor (read-only); testnet endpoint for bundle landing. |
| Devnet and testnet RPC | steps 8, 9 | Public endpoints suffice. |
| Throwaway wallets | steps 8, 9 | Devnet ≥ 1 SOL, testnet ≥ 0.5 SOL, keys created by `engine keys new` for this purpose only; never another project's keys. |

**Secrets.** `/etc/tool/engine.env` (root:tool, 0640) holds
`TOOL_KEYSTORE_PASSPHRASE`, `YELLOWSTONE_X_TOKEN` and any provider URL that
carries an API key. Configuration refers to such a URL as
`rpc_url = "env:TOOL_RPC_URL"` (likewise `jito_url`, `source.endpoint`). A
named but unset variable stops startup. `engine check` lists where each
provider setting comes from, never its value. Nothing secret goes on a
command line: load it from the env file (`sh -c 'set -a; . /etc/tool/engine.env; exec …'`).

## Steps

Each step has a command and a pass criterion. Record the outputs.

1. **CI and tests.** On the commit being deployed: `cargo fmt --all -- --check`,
   `cargo clippy --workspace --all-targets -- -D warnings`,
   `cargo test --workspace --all-targets`, `cargo test --workspace --doc`,
   `cargo run -p xtask -- check`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`,
   `cargo deny check`, and in `dashboard/`: `npm run typecheck && npm run lint && npm test && npm run build`.
   *Pass:* all succeed, and GitHub Actions is green on that commit.
2. **Artifacts.** `cargo build --release -p tool-engine -p tool-api`.
   *Pass:* `engine` and `tool-api` exist; `ldd` shows only libc, libm and
   libgcc_s; record their sha256.
3. **Deployment files.** `deploy/scripts/install.sh --root /tmp/tool-stage`,
   copy `/usr/lib/systemd/system` into the stage, then
   `systemd-analyze verify --root=/tmp/tool-stage /tmp/tool-stage/etc/systemd/system/tool-*.{service,timer}`
   and `systemd-analyze security --offline=yes --root=/tmp/tool-stage <unit>`.
   *Pass:* verify exits 0 with no warnings; exposure ≤ 2.0 for engine and
   API, ≤ 1.0 for backup. Then install for real (`sudo deploy/scripts/install.sh`,
   [deploy/README.md](../deploy/README.md)) and `systemctl start tool-engine`.
   *Pass:* the unit is active and `/metrics` answers on 127.0.0.1:9464.
4. **Providers.** Fill `engine.env`; run `engine check` as `tool` with the
   env file loaded. *Pass:* every provider line says where it comes from,
   and unsetting a named variable makes check (and startup) fail naming it.
5. **Secrets out of source and logs.** `cargo run -p xtask -- check`
   (secret scan); on the host,
   `journalctl -u tool-engine -u tool-api | grep -cF "$YELLOWSTONE_X_TOKEN"` and the same for
   each provider URL. *Pass:* 0 matches; no secret in the repository.
6. **Mainnet read / paper / shadow.**
   - Without Yellowstone:
     `TOOL_SESSION_SECS=600 cargo test --release -p tool-engine --test devnet mainnet_read_paper_session -- --ignored --nocapture`.
     *Pass:* transactions processed, 0 decode failures, paper attempts only.
     Then `mainnet_simulate_mode_builds_what_the_live_program_accepts` at least 5 times.
     *Pass:* `simulated_ok` in each run, except where the logged reason is
     state movement between read and simulation (see the report).
   - With Yellowstone: `source.kind = "yellowstone"`, strategies in `paper`
     (or `simulate`), `allow_live_trading = false`; run the unit for at least 7 days.
     *Pass:* no crash loop, `tool_stream_lag_slots` within the strategy
     bound, no unexplained alerts, and paper PnL reviewed.
7. **Measurements.** From `/metrics` during step 6:
   `tool_stage_latency_nanos{stage=…,quantile=…}` for normalize, dispatch,
   decode (adapter), state_apply, strategy, opportunity, risk, build,
   simulate, sign, journal, submit, land and confirm; `tool_stream_lag_slots`;
   stream latency as receive time minus block time. Record p50, p95 and p99.
   Submission, landing and confirmation exist only where execution is
   enabled (steps 8 and 9).
8. **Devnet execution.** Fund the devnet throwaway, then
   `TOOL_DEVNET=1 cargo test --release -p tool-engine --test devnet devnet_buy_then_sell_through_the_whole_engine -- --ignored --nocapture`.
   *Pass:* buy and sell land, the ledger matches chain balances, no drift.
9. **Jito bundles.** Fund the testnet throwaway, then
   `cargo test -p tool-rpc --test testnet_bundle -- --ignored --nocapture`.
   *Pass:* the bundle lands and its tip is recorded.
10. **Restart and failure drills.** In-process drills run in step 1 (names
    in the report). On the host, during a devnet session:
    - restart after signing and after submission: `systemctl kill -s SIGKILL tool-engine`,
      restart; *pass:* `engine inspect` shows every attempt terminal, no
      transaction signed twice, and the ledger matches the chain;
    - kill switch: `touch /var/lib/tool/KILL`; *pass:* no new `signed`
      records, and `tool_kill_switch_engaged` is 1;
    - reconciliation mismatch: move SOL out of the throwaway wallet by hand;
      *pass:* the wallet halts and ToolDriftHalt fires;
    - Yellowstone reconnect: block the provider port for 60 s;
      *pass:* `tool_events_total{kind="reconnects"}` rises, the stream
      resumes from its last slot, and no event is processed twice;
    - RPC failure: point `TOOL_RPC_URL` at a dead address; *pass:* startup
      fails at once, naming the endpoint error (never the URL's secret).
11. **Mainnet stays off.** `engine arm` against mainnet. *Pass:* refused,
    and no ARM file is written.
12. **Report.** Record each item as VERIFIED, PARTIALLY VERIFIED or UNPROVEN,
    with its evidence.
