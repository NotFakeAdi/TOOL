# Production readiness

What a TOOL deployment needs, how to install, watch, back up, stop and roll
it back, and what still has to be proven on real infrastructure.
**Status: not production-ready** until the tests in §14 pass. Funded
mainnet execution is impossible in this build: there is no `mainnet-live`
feature. On mainnet with `allow_live_trading = true`, or with a live
strategy, preflight and startup refuse, and `engine arm` refuses too.

## 1. Linux host

- **Machine.** x86-64 Linux with systemd ≥ 250, 4+ cores, 8 GB RAM.
- **Disk.** NVMe for `/var/lib/tool`, because every journal append is an
  fdatasync on the path before signing. At least 20 GB free there; the
  engine refuses to start below `engine.min_free_disk_bytes` (default 2 GiB).
- **Access.** Root for the install. Clock synchronised (chrony or
  systemd-timesyncd).
- **Location.** Colocated with the RPC and Yellowstone provider. Choose it
  with `cargo run -p xtask -- region <rpc-host>:443 <grpc-host>:443` run on
  the candidate host.
- **Network.** Everything listens on loopback: API 8080, metrics 9464,
  NATS 4222. Operators come in over SSH or WireGuard.

## 2. Solana RPC

A mainnet JSON-RPC endpoint, paid. The public `api.mainnet-beta`
rate-limits at about 4 requests per second. Methods used:

`getGenesisHash getLatestBlockhash getBlockHeight getMultipleAccounts
getBalance getTokenAccountsByOwner getMinimumBalanceForRentExemption
getRecentPrioritizationFees simulateTransaction sendTransaction
getSignatureStatuses getTransaction getSignaturesForAddress`

(`getSignaturesForAddress` is used by backfill.) The engine refuses to
start unless the endpoint reports `cluster.expected_genesis`. Devnet and
testnet endpoints are needed only for the tests in §14.

## 3. Yellowstone gRPC

- **Endpoint.** A provider endpoint over TLS; x-token auth through the
  variable named by `source.x_token_env`.
- **Subscriptions.** Accounts (registered pools, curves, mints, tracked
  accounts), transactions of the pump, PumpSwap and Raydium CPMM/AMM v4
  programs, the engine's own wallets (failed transactions included),
  slots, and block meta (block height for expiry).
- **Provider must support** `from_slot` (reconnect resumes where it left
  off; replayed events are deduplicated) and pings.

## 4. Jito block engine

- **Endpoint.** A mainnet block engine in the host's region (e.g.
  `https://mainnet.block-engine.jito.wtf` or a regional one), set as
  `cluster.jito_url`.
- **Methods used.** `getTipAccounts`, `sendBundle`, `getBundleStatuses`,
  `getInflightBundleStatuses`, and the tip-floor endpoint.
- **Pacing.** The client paces sends to 1 per second per region, the
  unauthenticated limit. No auth key is used.
- **Testnet.** The testnet block engine is needed only for the bundle test
  in §14. Without `jito_url`, bundle routes are refused.

## 5. NATS and Postgres

- **NATS.** Required for the API to reach the engine (status out, bounded
  commands in): `nats-server` on 127.0.0.1:4222, with no external
  listener. Without it the engine runs, but the API and dashboard are blind.
- **Postgres.** Not used. Durable state is the engine's append-only journal
  and ledger in `/var/lib/tool`; the API holds no state.

## 6. Environment variables

In `/etc/tool/engine.env` (root:tool, 0640). Never on a command line and
never in git; preflight and `engine check` print only where each comes from.

| Variable | Required when | Set by |
|---|---|---|
| `TOOL_KEYSTORE_PASSPHRASE` | any strategy is `live` (never on mainnet in this build) | name in `engine.keystore_passphrase_env` |
| `YELLOWSTONE_X_TOKEN` | the source is Yellowstone with a token | name in `source.x_token_env` |
| `TOOL_RPC_URL` | the RPC URL carries a key (`rpc_url = "env:TOOL_RPC_URL"`) | any name, via `env:NAME` |
| `TOOL_JITO_URL` | the block-engine URL carries a key | `jito_url = "env:…"` |
| `TOOL_YELLOWSTONE_URL` | the stream URL carries a key | `source.endpoint = "env:…"` |

Preflight refuses a literal provider URL with a query string or userinfo,
which is where providers put keys. The API needs no variables: its tokens
live in `api.toml` as blake3 hashes (`api hash-token`). The test-only
variables are `TOOL_MAINNET_RPC`, `TOOL_SESSION_SECS`, `TOOL_DEVNET` and
`TOOL_DEVNET_PASSPHRASE`.

## 7. Deployment

```sh
cargo build --release -p tool-engine -p tool-api        # never with --features mainnet-live
(cd dashboard && npm ci && npm run build)
sudo apt install nats-server
sudo deploy/scripts/install.sh                          # users, /opt/tool, /etc/tool, /var/lib/tool, units
sudoedit /etc/tool/engine.toml /etc/tool/engine.env /etc/tool/api.toml
sudo -u tool sh -c 'set -a; . /etc/tool/engine.env; exec /opt/tool/bin/engine preflight --config /etc/tool/engine.toml'
sudo systemctl daemon-reload
sudo systemctl enable --now nats-server tool-engine tool-api tool-backup.timer
```

A signing wallet (devnet only) also needs
`engine keys new --keystore /var/lib/tool/keystore/tool.keystore --label <label>`,
run the same way as preflight above, before `enable`.

Preflight exits 1 on any FAIL. It checks:
- configuration;
- funded-mainnet safety;
- provider settings and credentials;
- the data directory (exists, writable, 0700);
- signing keystores (exist, 0600);
- free disk;
- over the network: the cluster genesis, block-engine tip accounts,
  stream-endpoint reachability and NATS.

The unit runs the local subset before every start (`ExecStartPre`), and
the engine repeats those checks itself before touching the network or a key.

## 8. Rollback

`install.sh` keeps the binaries it replaces as `/opt/tool/bin/{engine,api}.prev`.

```sh
sudo systemctl stop tool-engine tool-api
sudo mv /opt/tool/bin/engine.prev /opt/tool/bin/engine
sudo mv /opt/tool/bin/api.prev /opt/tool/bin/api
sudo systemctl start tool-engine tool-api
```

The journal and ledger formats are append-only and unchanged in this
release line. If a release changes them, its notes say so, and rollback
then means restoring the backup taken before the upgrade (§10).
Configuration rollback: keep `/etc/tool` under version control on the host.

## 9. Monitoring

- **Prometheus** scrapes `127.0.0.1:9464/metrics`
  (`deploy/prometheus/prometheus.yml`). It exports stage latency
  p50/p90/p95/p99 per stage, ingest and execution counters, stream lag,
  reservations, wallet health/balance/drift, kill state, journal health,
  daily loss and spend, land rate, and disk use.
- **Alerts.** 17 rules in `deploy/prometheus/alerts.yml`, each with a
  runbook section in [runbook.md](runbook.md). The engine also writes its
  own alert log, `/var/lib/tool/alerts.jsonl`.
- **Grafana.** `deploy/grafana/tool-overview.json`.
- **Dashboard.** `http://127.0.0.1:8080` through the tunnel. Viewer tokens
  read; operator tokens may also send commands.
- **Audit.** Every command is audited in `/var/lib/tool/audit.jsonl` and
  the API's own audit log.

## 10. Backup and restore

- **Backups.** `tool-backup.timer` runs hourly (sandboxed, no network).
  Each run writes `/var/backups/tool/tool-<UTC>.tar.gz`: journal, ledger,
  logs and the encrypted keystore, with a SHA256SUMS manifest. The
  passphrase is never included. Copy backups off-host.
- **Restore.** `deploy/scripts/restore.sh <archive> <empty-data-dir> <keystore-path>`.
  It verifies the manifest before placing anything, and refuses a
  non-empty target and a tampered archive. Then `engine inspect --data-dir <dir>`.

## 11. Kill switch

Any one of these stops new signatures within one tick:
- **Flag file:** `touch /var/lib/tool/KILL`. Removing it resumes.
- **API:** `{"command":"kill","scope":{"kind":"global"}}`, or scoped to a
  strategy or wallet. Sticky: clearing it takes a restart by a person.
- **Automatic:** reconciliation drift, journal or ledger failure, or the
  daily loss stop.

To get flat: `pause`, then `flatten`. Exits pass risk like any trade
([runbook.md](runbook.md), "Get flat").

## 12. Failure drills

Run on the host during a devnet session (§14). Each has local evidence
already ([validation-report.md](validation-report.md)).

| Drill | How | Pass |
|---|---|---|
| Restart during journal, after signing, after submission | `systemctl kill -s SIGKILL tool-engine` at each point, then start | `engine inspect`: every attempt terminal; nothing signed twice; ledger = chain |
| Stale blockhash | stop the stream for > 32 slots mid-session | new attempts use the RPC blockhash; expired attempts retry with a new one |
| Duplicate event | restart the stream (reconnect replays from slot) | one trade per trigger |
| RPC failure | point `TOOL_RPC_URL` at a dead address; block it mid-session | startup refuses; mid-session, transport errors are counted and the same bytes resent |
| Yellowstone reconnect | block the provider port for 60 s | `reconnects` counter rises; resumes from slot |
| Reconciliation mismatch | move SOL out of the devnet wallet by hand | wallet halted; ToolDriftHalt fires |
| Kill switch | the three triggers in §11 | no new `signed` records |
| Full disk | fill the volume below the floor | engine refuses to start; mid-run, journal failure engages the kill |

## 13. Seven-day paper run

1. **Configure:** `expected_genesis` = mainnet, `allow_live_trading =
   false`, every strategy `paper` (or `simulate`), wallets `max_mode = "paper"`,
   Yellowstone source, paid RPC, NATS.
2. **Start:** `engine preflight` must show no FAIL, and live-safety must
   report "impossible in this build". Then start the units.
3. **Daily:**
   - no restarts beyond deploys (`systemctl show -p NRestarts tool-engine`);
   - `tool_stream_lag_slots` within the strategies' bound;
   - decode failures under 10 bps;
   - no unexplained alerts;
   - paper attempts, skips and PnL reviewed on the dashboard;
   - backups present and copied off-host;
   - disk trend.
4. **At the end:** stage latencies (p50/p95/p99) from `/metrics`, paper
   PnL by strategy with costs, alert history, and restart count. Written
   up as a report with VERIFIED / PARTIAL / UNPROVEN. Passing it permits a
   devnet canary decision, not mainnet.

## 14. Tests that need external infrastructure

| Test | Needs |
|---|---|
| Stream latency and lag; the 7-day paper run | Yellowstone endpoint + token, paid RPC, the host |
| Devnet execution (`devnet_buy_then_sell_through_the_whole_engine`) | devnet throwaway `Ax8spz2XgK1gG7PTF45dFZj4BmefmhEt1LSTN84xU9fs` funded ≥ 1 SOL |
| Jito bundle landing (`a_bundle_sent_to_the_testnet_block_engine_lands`) | testnet throwaway `B2aLxpVkPgK6cGypomxaisCts71FJoXkRsDX4vfyvrZG` funded ≥ 0.5 SOL |
| Network submission, landing and confirmation latency | the two above |
| System install, users, NATS, Prometheus/Grafana, drills on the host | a Linux host with root |
| Phone kill drill over the tunnel | the host plus WireGuard or SSH |
| Local-validator run | approval to install agave `solana-test-validator` |
