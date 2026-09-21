# Runbook

What to do, at 3am, for every alert the engine or Prometheus raises, and for
the routine operations around them. Every alert name below is checked by
`cargo run -p xtask -- check`: a Prometheus rule or engine alert without a
section here fails the build.

**First principle.** When in doubt, stop signing: `touch <data_dir>/KILL`
on the engine host. It works with the API, the bus and the database down,
is checked before every signature, and costs nothing but missed trades.
Nothing in this runbook requires deleting a journal, ledger or keystore
file — if a step seems to, stop and escalate.

Paths assume the deployment layout in [`deploy/README.md`](../deploy/README.md):
data in `/var/lib/tool`, config in `/etc/tool`, binaries in `/opt/tool/bin`.

---

## Operations

### Stop trading now (kill switch)

Three independent triggers; any one stops new signatures within one tick.

1. **Flag file (always works):** `sudo -u tool touch /var/lib/tool/KILL`.
   Remove it to resume: `sudo -u tool rm /var/lib/tool/KILL`.
2. **API command (operator token):** the dashboard's kill control, or
   `POST /api/engines/<id>/commands` with
   `{"command":"kill","scope":{"kind":"global"}}`. Audited with actor and
   result. An engaged kill is deliberately sticky: `resume` only undoes a
   `pause`, so clearing a kill takes a restart by a person.
3. **Automatic:** reconciliation drift, journal/ledger write failure and the
   daily loss stop engage without a person.

Verify: `tool_kill_switch_engaged == 1` (for the flag file, the signer
refuses and the log says so), and no new `signed` records appear in
`engine inspect --data-dir /var/lib/tool`.

### Get flat (flatten)

Flatten sells every open position of one wallet (or all), live and paper,
as ordinary exits: opportunity, risk, the journal and the signer treat them
like any other trade, so a kill switch that blocks exits blocks these too.

1. Stop new entries first with `{"command":"pause"}` (exits continue). Do
   not engage the global kill before flattening: it stops the signer, exits
   included.
2. `POST /api/engines/<id>/commands` with `{"command":"flatten","wallet":null}`
   (all wallets) or `"wallet":<id>`; or the dashboard's Flatten controls.
   The reply says how many exits were queued and how many queued entries of
   those wallets were dropped. Exits already queued or in flight are left
   alone rather than doubled; guard slippage is 10%.
3. Verify: `tool_events_total{kind="flatten_requests"}` rose, the attempts
   list shows `operator-flatten` exits landing, and the PnL page shows no
   open positions. A position with no tradable pool is logged
   (`flatten: no tradable pool for <mint>`) and needs a manual decision.

### Arm and disarm live trading

Live needs `allow_live_trading = true`, a live-mode strategy, an unexpired
arm file for the cluster the RPC endpoint proves (genesis hash) and, for
mainnet, a `mainnet-live` build. Arm for a bounded window only:
`engine arm --config /etc/tool/engine.toml --minutes 60`. Disarm:
`engine disarm --config /etc/tool/engine.toml`. Arming is never automated
and never restored from backup.

### Restart and crash recovery

`systemctl restart tool-engine`. On start the engine replays the journal:
attempts that were signed but not terminal are re-tracked with their exact
signed bytes (never re-signed), unsigned plans are abandoned, the ledger
replays lots and PnL, holdings are re-read from chain and reconciled. Check
`journal: ... N not terminal` in `engine inspect` before and after; the
count falls to zero as attempts land or expire. A torn tail (crash
mid-append) is cut off and reported as a warning in the engine log.

### Backup and restore

Hourly by `tool-backup.timer` (`deploy/scripts/backup.sh`): journal,
ledger, audit/alert logs, backfill store and the encrypted keystore, with a
SHA-256 manifest. Restore only into an empty directory with the engine
stopped: `deploy/scripts/restore.sh <archive> <new_dir> <keystore_dest>`,
then `engine inspect --data-dir <new_dir>`, point `data_dir` at it and start.
The restore refuses a non-empty target and any archive whose manifest does
not verify. The arm file is not in backups: re-arm deliberately.

### Rotate a trading key

1. Kill switch (flag file), wait for `N not terminal` to reach zero.
2. `TOOL_KEYSTORE_PASSPHRASE=… engine keys new --keystore <file> --label <new>`.
3. Move funds from the old address to the new one with a wallet you control
   outside the engine (the engine never transfers to non-allowlisted
   addresses).
4. Point the wallet's `key.entry_id` and `address` at the new key, restart,
   check reconciliation shows no drift, remove the flag file.

### Upgrade

Build and test (`cargo test --workspace`, `xtask check`), stop with the flag
file set, back up, replace `/opt/tool/bin/*`, `engine check --config …`,
start, verify metrics and `engine inspect`, remove the flag file.

---

## Prometheus alerts

### ToolEngineDown

The metrics endpoint is unreachable. Check `systemctl status tool-engine`
and `journalctl -u tool-engine -n 200`. If it crash-loops, set the flag
file, leave it stopped, and read the last error: a journal or ledger that
refuses to open means corruption before the tail (see ToolJournalFailure),
never something to delete. Restart once the cause is understood; recovery
re-tracks in-flight attempts without re-signing.

### ToolStreamLag

Ingest is behind the cluster; strategies' stream-lag guards already refuse
new entries, so no trades are lost to stale data. Check the provider's
status and the host's network. If the provider is down for more than a few
minutes, set the flag file (exits also need fresh state) and wait; do not
switch to free public RPC for ingest.

### ToolStreamLagUnmeasured

Lag cannot be computed: no ingested slot or no cluster slot. Usually right
after start, or the source disconnected. If it persists past 2 minutes,
treat as ToolStreamLag.

### ToolDecodeFailureSpike

More than 0.5% of transactions touching our programs fail to decode: a
program upgrade or layout change. Adapters fail closed (an undecodable
trade is skipped, never guessed), so the risk is blindness, not bad trades.
Set strategies trading the affected protocol to `off`, check the program's
upgrade authority activity, and re-record fixtures before re-enabling.

### ToolReconciliationDrift

The ledger and the chain disagree for a wallet; that wallet is halted.
Do not un-halt blindly. Compare `engine inspect` ledger totals with the
wallet's chain history for the drift window: common causes are an external
deposit or withdrawal, a transaction the engine could not read, or a
Token-2022 fee. Once explained, restart the engine (holdings are re-read
from chain; the ledger keeps lots and PnL).

### ToolDriftHalt

A wallet was halted for drift in the last ten minutes. Same procedure as
ToolReconciliationDrift.

### ToolDailyLossApproach

Realized loss is at 80% of the daily stop. No action is required (the stop
itself is automatic), but look at which strategy is losing
(dashboard strategies page, `live_pnl`) and consider setting it to paper.

### ToolDailyLossStop

The daily stop is reached: new entries are refused until the day rolls,
exits continue. Review the day's attempts before the next day starts. Do
not raise the limit at night.

### ToolKillSwitchEngaged

Nothing is being signed. If a person engaged it, nothing to do. If it
engaged itself, the engine log names the trigger (journal failure, ledger
failure, unreadable landed transaction): resolve that first. Clearing: an
engaged kill never clears itself and `resume` does not clear it; remove the
flag file if that was the trigger, then `systemctl restart tool-engine`
once the cause is fixed.

### ToolJournalFailure

A journal or ledger write or fsync failed, so the engine engaged the global
kill. Check disk space (`df -h /var/lib/tool`), filesystem errors
(`dmesg`), and permissions. Never delete or truncate the files. Restart
after fixing; if a file refuses to open with "corrupt before the tail",
restore the latest backup into a new directory and compare with
`engine inspect`.

### ToolTransportErrors

RPC or block-engine calls are failing. Rebroadcasts keep identical bytes
and a 429 never causes a re-sign, so this degrades landing, not safety.
Check the provider and Jito status pages; if one region is failing, move
`jito_url` to another region and restart. If the block engine keeps
refusing, `[execution] policy = "fallback-v1"` also sends *single-
transaction* bundles over RPC (the identical signed bytes, so at most one
copy lands; the tip is inside the transaction) at the cost of the block
engine's privacy. Multi-transaction bundles never fall back.

### ToolLandRateLow

Fewer than half of attempts land. Usually fees or tips below the market or
a congested leader schedule. Check `tool_stage_latency_nanos`, the tip floor
and the attempts page; raise fee urgency or tips only within the risk caps.

### ToolStuckReservations

Risk reservations are older than the stuck threshold: an attempt never
reached a terminal state. Check `engine inspect` for non-terminal attempts
and the attempts page. The reservation still counts against exposure, which
is the safe direction; restart re-tracks it.

### ToolDiskHigh

The data volume is over 85%. The journal and ledger must be able to grow:
free space (old backups, logs), then move backups off-host. At 100% the
journal fails and the kill switch engages.

### ToolDiskUnmeasured

The engine measures its data directory's filesystem with `df` every 30 s
off the event loop; `tool_disk_used_bps` is -1 when that fails. Check that
`df -B1 --output=avail,size /var/lib/tool` runs as the `tool` user and that
the data directory exists. Until it is measured, ToolDiskHigh cannot fire.

### ToolWalletUnhealthy

`tool_wallet_healthy{wallet="N"}` is 0: the wallet was isolated (repeated
failures, an unreadable landed transaction, reconciliation drift) or
killed. It starts nothing until a person looks. Read the engine log for
the reason (`wallet N isolated`, `wallet N halted: drift`, `landed transaction
... unreadable`, `ledger could not account`), compare `engine inspect` with the
chain, and restart the engine once the cause is understood; isolation does
not clear itself.

### ToolEngineAlertsFiring

The engine's own alert rules report firing alerts (below). Read
`/var/lib/tool/alerts.jsonl` or the dashboard alerts page.

---

## Engine alerts

Keys as they appear in `alerts.jsonl` and on the dashboard.

### stream_lag

As ToolStreamLag.

### stream_lag_unmeasured

As ToolStreamLagUnmeasured.

### decode_failures

As ToolDecodeFailureSpike.

### drift_wallet

`drift_wallet_<id>`: as ToolReconciliationDrift, for that wallet.

### stuck_reservations

As ToolStuckReservations.

### daily_loss_near

As ToolDailyLossApproach.

### daily_loss_stop

As ToolDailyLossStop.

### balance_floor_wallet

`balance_floor_wallet_<id>`: the wallet's SOL is below its floor (reserve
for exits and rent). Entries from it are refused. Top it up from the
treasury by hand; the engine never moves funds between wallets.

### disk

As ToolDiskHigh.

### disk_unmeasured

The data volume's usage could not be read. Check the engine has
permission to stat its data directory.

### kill_switch

As ToolKillSwitchEngaged.

### execution_degraded

As ToolLandRateLow.

### transport_errors

As ToolTransportErrors.

### journal

As ToolJournalFailure.
