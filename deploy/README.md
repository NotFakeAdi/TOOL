# Deployment

One Linux host runs the whole system: the engine (the entire hot path, one
process), the operator API, NATS (control plane only), Prometheus,
Alertmanager and Grafana. There is no Redis and no database server: the
engine's durable state is its append-only journal and ledger, and the API
holds no state at all.

```text
  Yellowstone gRPC ──► engine ──► RPC / Jito block engine
                        │  ▲
          /metrics ◄────┘  └──── NATS (status out, bounded commands in) ◄── api ◄── operator (tunnel)
```

## Layout

| Path | Owner | What |
|---|---|---|
| `/opt/tool/bin/{engine,api}` | root, 0755 | release binaries |
| `/opt/tool/dashboard` | root | `dashboard/dist` + `index.html`, `styles.css` |
| `/etc/tool/engine.toml` | root:tool 0640 | from [`config/engine.example.toml`](config/engine.example.toml) |
| `/etc/tool/engine.env` | root:tool 0640 | secrets, from [`config/engine.env.example`](config/engine.env.example) |
| `/etc/tool/api.toml` | root:tool-api 0640 | from [`config/api.example.toml`](config/api.example.toml) |
| `/var/lib/tool` | tool 0700 | journal, ledger, audit/alert logs, backfill, `KILL` flag |
| `/var/lib/tool/keystore/tool.keystore` | tool 0600 | encrypted keystore (argon2id + ChaCha20-Poly1305) |
| `/var/lib/tool-api` | tool-api 0700 | API audit log |
| `/var/backups/tool` | tool 0700 | hourly backups; copy off-host |

Two users: `tool` runs the engine and alone can read the keystore;
`tool-api` runs the API, which systemd prevents from even seeing
`/var/lib/tool` (`InaccessiblePaths`). Ports: API `127.0.0.1:8080`, engine
metrics `127.0.0.1:9464`, NATS `127.0.0.1:4222`; nothing listens publicly.
Operator access is over an SSH or WireGuard tunnel.

## Install

```sh
cargo build --release -p tool-engine -p tool-api
(cd dashboard && npm ci && npm run build)
sudo apt install nats-server          # the control-plane bus (localhost only)
sudo deploy/scripts/install.sh        # users, layout above, units, examples
# edit /etc/tool/{engine.toml,engine.env,api.toml}; secrets stay in
# engine.env and are read from it, never typed on a command line:
sudo -u tool sh -c 'set -a; . /etc/tool/engine.env; exec /opt/tool/bin/engine keys new --keystore /var/lib/tool/keystore/tool.keystore --label devnet-1'
sudo -u tool sh -c 'set -a; . /etc/tool/engine.env; exec /opt/tool/bin/engine preflight --config /etc/tool/engine.toml'
sudo systemctl daemon-reload
sudo systemctl enable --now tool-engine tool-api tool-backup.timer
```

The release build names the API binary `tool-api`; the installer places it
at `/opt/tool/bin/api`, the path the unit uses. `install.sh --root DIR`
stages the same layout without root (no users, no ownership) for checking:
`systemd-analyze verify --root=DIR` then validates the installed units.

Import [`grafana/tool-overview.json`](grafana/tool-overview.json) into Grafana
with the Prometheus data source.

## Before choosing a host

`cargo run -p xtask -- region <rpc-host>:443 <grpc-host>:443` prints the TCP
handshake round trip from *that* host to every Jito block-engine region and
to the providers. Co-locate with the lowest pair; the measurement from the
development machine is recorded in `docs/phases/03-09-completion.md`, but
only a measurement from the production host decides.

## Verified here, and not

Verified in this repository: the unit files and configs parse where tests
cover them (`engine.example.toml`, `api.example.toml`); the Prometheus rules
and dashboard reference only exported metrics and every alert has a runbook
section (`xtask check`); backup and restore were performed on real engine
state (journal, ledger, logs, keystore) with byte-identical results, and a
tampered archive and a non-empty target were refused.

Not verified: a deployment on a real Linux server with systemd, the
Prometheus/Alertmanager/Grafana stack running against a live engine, the
phone kill-switch drill over a tunnel, and NATS in production. See the
completion report.
