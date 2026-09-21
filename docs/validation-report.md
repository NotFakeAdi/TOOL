# Operational validation report — 2026-09-22

This follows the procedure in [validation.md](validation.md). It does **not**
establish production readiness. Everything below ran on a development
machine against public endpoints, with no Yellowstone provider and no funded
test wallets. Funded mainnet stayed disabled throughout.

**Environment**: WSL2 Ubuntu 24.04.4 (kernel 6.18.33.2-microsoft-standard-WSL2,
systemd 255 as PID 1), AMD Ryzen 5 7600X (12 threads), rustc 1.98.1. The
virtual disk is ext4 on an NTFS host drive. Endpoints: `api.mainnet-beta`,
`api.devnet` and `api.testnet.solana.com`, plus the Jito mainnet and testnet
block engines. About 70 ms round trip to each.

## Defects found and fixed during validation

| Defect | Effect | Fix |
|---|---|---|
| Docs promised a client `Idempotency-Key` and a Fastify API with a Next.js dashboard | operators would expect retry deduplication that does not exist | [09-api-and-dashboard.md](09-api-and-dashboard.md) §0 documents the real routes and retry semantics (every command is idempotent in effect) |
| The documented install could not work | it copied `target/release/api` (the build makes `tool-api`); never created `/opt/tool/bin` or `/etc/tool`; never installed the configs, dashboard, backup script or runbook the units use; and put the passphrase on a command line | `deploy/scripts/install.sh` (supports `--root` staging) |
| `StartLimitIntervalSec` in `[Service]` | systemd ignored it: a crash loop would never stop | moved to `[Unit]` |
| `tool-backup.service` unsandboxed | exposure 8.3 "EXPOSED" | hardened to 0.6 "SAFE"; backup verified inside that sandbox |
| API-keyed provider URLs had to sit in the config file; an unset token variable connected anonymously | secret in config; silent misconfiguration | `env:NAME` for `rpc_url`, `jito_url` and `source.endpoint`; unset variable stops startup; `engine check` prints origins only |
| `engine arm` against mainnet printed "armed" and wrote an ARM file | misleading, although the gate refused anyway | refused outright, and nothing is written |
| The simulate path did not time the build | build missing from simulate measurements | recorded |

## VERIFIED

- **CI and tests.** 574 passed, 0 failed, 9 ignored (8 network, 1
  measurement). fmt, clippy `-D warnings`, doctests, `xtask check` (122
  dependency edges, vocabulary, 17 alerts consistent, 2 232 files
  secret-scanned), `cargo doc -D warnings` and `cargo deny` all pass. The
  dashboard passes typecheck, lint, 7 tests and build. GitHub Actions was
  green on `4c97be6` (10 min).
- **Artifacts.** `engine` is 16.6 MB and `tool-api` 8.6 MB, both PIE
  x86-64. Their only dynamic dependencies are libc, libm and libgcc_s.
  Without arguments both print usage and exit 2.
- **Deployment files.**
  - Staged install layout complete; a re-run keeps edited configs; refused
    without root or `--root`.
  - `systemd-analyze verify`: exit 0, no warnings.
  - Exposure: engine 1.7 and API 1.7 ("OK"), backup 0.6 ("SAFE").
  - The installed engine ran under user systemd with the unit's hardening
    (`NoNewPrivileges`, `MemoryDenyWriteExecute`, `SystemCallFilter=@system-service`,
    `RestrictAddressFamilies`, `UMask=0077`). It replayed 50 events, served
    `/metrics` and stopped on SIGINT with exit 0. Data files were mode 0600.
  - `backup.sh` ran inside the backup unit's sandbox: the archive manifest
    verified and the restored journal was byte-identical.
- **Providers and secrets.** A missing token or endpoint variable fails at
  check and at startup, naming the variable. `engine check` printed 0
  secret values. Transport errors never carry the endpoint's query, path or
  userinfo (test). No secrets are in the repository.
- **Mainnet read and simulate.**
  - Simulation: 8 of 8 runs `simulated_ok` on live pump curves found at run
    time, 86 494–107 080 compute units, with the live program as judge.
    Nothing was signed; the payer was borrowed for simulation only.
  - Read/paper session (124 s): 47 confirmed pump transactions, 32 market
    events, 0 decode failures, 17 new pools resolved over RPC, and 2 paper
    fills built from live curve state. 93 RPC errors, from public-endpoint
    rate limiting.
- **Drills on the local chain** (LiteSVM running the real pump program,
  signatures and blockhashes checked):
  - crash after plan, sign, submit, and between terminal and settlement;
  - full disk before and after signing;
  - RPC outage across submission and confirmation (same bytes resent,
    settled once, never re-signed);
  - duplicated launch event (one trade);
  - stale stream blockhash falls back to RPC (pipeline test);
  - expiry, then retry;
  - reconciliation mismatch halts the wallet;
  - kill file stops signing within one tick;
  - flatten on chain.
- **Drills with the real release binary:**
  - a second engine on the same data directory is refused (wallet lease);
  - SIGKILL, then restart: files intact, torn tail 0, lease re-acquired,
    graceful stop exit 0;
  - an unreachable RPC fails in 6 ms, without the URL;
  - the wrong cluster (devnet endpoint where mainnet was expected) is refused.
- **Mainnet stays off.** With `allow_live_trading = true` against the real
  mainnet genesis, `engine arm` is refused, and the gate check returns
  `MainnetDisabled`.

## PARTIALLY VERIFIED

- **Deployment on a systemd host.**
  - Done: units verified, and their hardening exercised as user services.
  - Not done: installed as system services (no root on this machine), so
    the `tool`/`tool-api` users, ownership, `nats-server`,
    Prometheus/Alertmanager/Grafana and the API behind a tunnel were not
    exercised.
- **Yellowstone reconnect.** A real gRPC client against a local server
  reconnects from its last slot and answers pings. Not tested against a
  provider.
- **Mainnet shadow session.** It is RPC polling, not a stream: paper only,
  with simulation exercised in separate runs rather than per paper trade.
- **Latency.** Local compute stages were measured on real mainnet data.
  Network stages were measured against public endpoints from a development
  machine, not the production host.

## UNPROVEN

- **Yellowstone stream latency and lag:** no provider or credentials.
- **Devnet funded execution** (buy→sell through the whole engine): the
  faucets refused (devnet `-32603`, then `429 airdrop limit`).
- **Jito bundle landing on testnet:** the testnet faucet refused. Bundle
  *parsing* by the testnet block engine passes.
- **Network submission, landing and confirmation latency:** nothing is
  executed on any network without funds.
- **Local agave validator:** not installed, since that means downloading a
  third-party release.
- **Beyond this machine:** a 7-day paper run on a live stream, latency on
  the production host, the phone kill drill over a tunnel, and NATS in
  production.
- **Funded mainnet trading:** disabled by design.

## Measured results

"Real data" means mainnet transactions and accounts fetched during the
session. Local stages are CPU cost on the machine above.

| Measure | Source | n | p50 | p95 | p99 |
|---|---|---|---|---|---|
| Stream latency, stream lag (Yellowstone) | — | — | UNPROVEN | | |
| Delivery delay, block time → decode (RPC polling) | public mainnet | 47 | 3 s | 6 s | 7 s |
| Slot lag, endpoint head − tx slot (RPC polling) | public mainnet | 47 | 2 | 2 | 2 |
| Normalization, protobuf → event | synthetic updates | 200 000 | 81 ns | 587 ns | 831 ns |
| Dispatch | synthetic updates | 200 000 | 61 ns | 111 ns | 446 ns |
| Adapter decode | real mainnet txs | 47 | 23.9 µs | 37.8 µs | 70.5 µs |
| State apply | real mainnet accounts | 1 171 | 0.4 µs | 0.8 µs | 7.9 µs |
| Strategy | real data | 55 | 13.5 µs | 67.5 µs | 98.0 µs |
| Opportunity | real data | 7 | 25–40 µs | | |
| Risk | real data | 7 | 1.7–3.5 µs | | |
| Transaction construction (build) | live curve state | 5 | 122–196 µs | | |
| Simulation, round trip | public mainnet RPC | 8 | 182 ms | 222 ms (max) | |
| Journal append (fdatasync) | WSL ext4 | 4 | 0.89 ms | 15.7 ms | |
| Signing (plan check + ed25519) | local | 50 | 36.7 µs | 58.6 µs | 61.2 µs |
| Submission / landing / confirmation (network) | — | — | UNPROVEN | | |
| `getTransaction` round trip | public mainnet | 47 | 186 ms | 208 ms | 512 ms |

Simulation round trips: 160.7, 170.5, 170.8, 179.4, 184.4, 189.9, 206.8
and 221.6 ms.

**Observations.**
- The public mainnet endpoint rate-limits at about 4 requests per second
  (93 errors in 124 s), so sustained reads need a paid endpoint.
- Journal fsync on this virtual disk reached a p95 of 15.7 ms. The journal
  sits on the path before signing, so measure it on the production NVMe.
- `/tmp` in WSL is cleared when the VM restarts; production data lives in
  `/var/lib/tool`.

## Provider and environment requirements to close the UNPROVEN items

1. **A Yellowstone gRPC endpoint and x-token** (paid provider), plus a
   **paid mainnet RPC**, both colocated with the host. Pick the region with
   `cargo run -p xtask -- region <rpc>:443 <grpc>:443` on that host.
2. **A Linux host with root:** systemd, NVMe, `nats-server`, and optionally
   Prometheus/Alertmanager/Grafana. Operator access over SSH or WireGuard.
3. **Funding for the throwaway wallets:** devnet
   `Ax8spz2XgK1gG7PTF45dFZj4BmefmhEt1LSTN84xU9fs` (≥ 1 SOL) and testnet
   `B2aLxpVkPgK6cGypomxaisCts71FJoXkRsDX4vfyvrZG` (≥ 0.5 SOL). The public
   faucets refuse this machine; the web faucet needs a sign-in.
4. **Approval to install the agave `solana-test-validator`** release, if
   local-validator evidence is wanted.
5. **Then:** steps 6 (with Yellowstone), 7, 8, 9 and the host drills in 10
   of [validation.md](validation.md), and the 7-day paper run.
