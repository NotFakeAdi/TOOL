# Database schema and event model

Money columns are `NUMERIC(39,0)` holding **base units** as integers, always
paired with a `decimals` column or a mint reference. No floating point exists
in the schema (ADR-015).

---

## 1. Schema overview

```mermaid
erDiagram
  WALLETS ||--o{ ATTEMPTS : signs
  STRATEGIES ||--o{ INTENTS : emits
  INTENTS ||--o{ ATTEMPTS : "1..n"
  ATTEMPTS ||--o{ FILLS : produces
  ATTEMPTS }o--|| BUNDLES : "member of"
  FILLS ||--o{ LEDGER_ENTRIES : posts
  LOTS ||--o{ LEDGER_ENTRIES : "cost basis"
  MINTS ||--o{ FILLS : of
  WALLET_SCORES }o--|| MINTS : "traded"
```

## 2. Core tables

### `wallets`
`id` PK · `pubkey` UNIQUE · `role` (`trading|fee_payer|treasury`) · `label` ·
`keystore_id` (**reference only, never a secret**) · `status`
(`active|paused|retired`) · `created_at`

### `strategies`
`id` PK · `name` UNIQUE · `kind` (`sniper|copytrade|arb`) · `mode`
(`off|paper|live`) · `config` JSONB · `config_epoch` INT · `updated_at`

`config_epoch` increments on every config change and feeds `intent_id`
hashing, so a stale trigger cannot fire under new settings
([05-tx-lifecycle.md](05-tx-lifecycle.md) §3).

### `intents`
`intent_id` PK (32 bytes, deterministic) · `strategy_id` FK · `wallet_id` FK ·
`trigger_kind` · `trigger_id` (source signature) · `trigger_slot` · `mint` ·
`side` · `size_raw` NUMERIC(39,0) · `params` JSONB · `state` · `reject_reason`
· `created_at`

- UNIQUE (`intent_id`) — the duplicate-trigger defence.
- UNIQUE (`strategy_id`, `trigger_id`, `leg`) — the same defence, legible.
- INDEX (`strategy_id`, `created_at DESC`), INDEX (`mint`).

### `attempts`
`attempt_id` PK · `intent_id` FK · `wallet_id` FK · `signature` UNIQUE NULL ·
`blockhash` · `last_valid_block_height` BIGINT · `validation_mode`
(`rpc_sim|local|litesvm`) · `sim_units` INT · `sim_err` TEXT ·
`cu_limit` INT · `cu_price_micro` BIGINT · `tip_lamports` BIGINT ·
`routes` TEXT[] (`jito`,`rpc`) · `bundle_id` FK NULL · `journaled_at` ·
`signed_at` · `submitted_at` · `outcome`
(`pending|landed_ok|landed_failed|expired|rejected`) · `outcome_slot` ·
`error_class` · `error_raw` JSONB · `fee_lamports` BIGINT NULL ·
`reservation_id`

- UNIQUE (`signature`) — a signature can only ever belong to one attempt.
- INDEX (`outcome`, `last_valid_block_height`) — drives the expiry sweep.
- CHECK: `outcome != 'pending'` implies `outcome_slot IS NOT NULL`.

### `bundles`
`bundle_id` PK · `jito_uuid` · `region` · `tx_signatures` TEXT[] ·
`state` (`pending|landed|failed|invalid`) · `landed_slot` · `submitted_at`

### `fills`
`fill_id` PK · `attempt_id` FK · `signature` · `slot` · `mint` · `side` ·
`base_delta_raw` · `quote_delta_raw` · `price_num` / `price_den` (rational, no
float) · `commitment` (`confirmed|finalized`) · `created_at`

- UNIQUE (`signature`, `mint`, `side`) — idempotent re-processing.

### `ledger_entries` (double-entry)
`entry_id` PK · `journal_id` (= transaction signature) · `entry_index` ·
`slot` · `account` · `asset` (mint or `SOL`) · `delta_raw` NUMERIC(39,0) ·
`entry_type` · `wallet_id` NULL · `lot_id` NULL · `provisional` BOOL ·
`created_at`

- UNIQUE (`journal_id`, `entry_index`) — at-least-once bus delivery is safe.
- **Invariant**: for each (`journal_id`, `asset`), `SUM(delta_raw) = 0`.

Account names are a fixed vocabulary:
`wallet:<id>` · `market:<protocol>` · `fee:network` · `fee:priority` ·
`tip:jito` · `rent:ata` · `fee:token_transfer` · `external:<pubkey>`

That vocabulary is what makes "where did the money go" answerable. A trade
moves value from `wallet:1` to `market:pumpswap`; a fee moves it to
`fee:network`; nothing vanishes.

`entry_type`: `trade_in|trade_out|base_fee|priority_fee|tip|rent_deposit|
rent_refund|wsol_wrap|wsol_unwrap|token_transfer_fee|airdrop|external_transfer|
reversal`

### `lots` (FIFO cost basis)
`lot_id` PK · `wallet_id` · `mint` · `opened_slot` · `qty_raw` ·
`remaining_raw` · `cost_quote_raw` · `cost_asset` · `closed_at` NULL

- INDEX (`wallet_id`, `mint`, `opened_slot`) — FIFO consumption order.

### `positions` (derived, materialized)
`wallet_id` · `mint` · `qty_raw` · `avg_cost_raw` · `realized_pnl_raw` ·
`unrealized_pnl_raw` NULL · `mark_slot` NULL · `mark_source` NULL ·
`updated_at`

`unrealized_pnl_raw` is **NULL when unpriced**, never 0, and the mark carries
its source and slot so a stale mark is visible as stale.

### `marks`
`mint` · `slot` · `price_num` · `price_den` · `source_protocol` ·
`source_pool` · `created_at` — PK (`mint`, `slot`)

### `mints`
`mint` PK · `decimals` · `program` (`token|token2022`) · `mint_authority` ·
`freeze_authority` · `transfer_fee_bps` · `transfer_hook` ·
`permanent_delegate` · `flags` JSONB · `safety` (`yes|no|unknown`) ·
`first_seen_slot` · `checked_at`

### `wallet_scores` (intel)
`pubkey` PK · `score` · `components` JSONB · `sample_from_slot` ·
`sample_to_slot` · `trade_count` · `realized_pnl_raw` · `win_rate_bps` ·
`median_hold_slots` · `cluster_id` NULL · `computed_at`

`components` holds the explanation, so any score can say why it is what it is.

### `risk_limits`
`scope` (`global|strategy|wallet|mint`) · `scope_id` · `limit_key` ·
`limit_value` NUMERIC · `updated_by` · `updated_at` — PK (`scope`, `scope_id`,
`limit_key`)

### `audit_log`
`id` PK · `actor` · `action` · `payload` JSONB · `result` · `created_at`

Every control command, mode change, limit change, kill-switch toggle and
policy rejection lands here. Append-only; no updates or deletes.

### `market_events` (bounded retention)
`event_id` PK · `slot` · `signature` · `protocol` · `kind` · `mint` ·
`payload` JSONB · `created_at` — INDEX (`mint`, `slot`), INDEX (`slot`)

Decoded events only. Raw stream captures live on disk as fixtures, not in
Postgres.

---

## 3. Invariants enforced in the database

| Invariant | Mechanism |
|---|---|
| One attempt per signature | UNIQUE (`attempts.signature`) |
| One intent per trigger | UNIQUE (`intents.intent_id`) |
| Ledger balances per asset | CHECK via trigger or a verification job asserting `SUM(delta_raw)=0` per (`journal_id`, `asset`) |
| No negative lot remainder | CHECK (`remaining_raw >= 0`) |
| Terminal attempts have a slot | CHECK on `outcome`/`outcome_slot` |
| Audit is append-only | Revoked UPDATE/DELETE privileges for the application role |

---

## 4. Retention and growth

| Table | Growth | Retention |
|---|---|---|
| `market_events` | Highest | Rolling window (days), configurable |
| `attempts`, `intents` | Moderate | Indefinite |
| `ledger_entries`, `lots`, `fills` | Low | Indefinite, backed up |
| `marks` | Moderate | Downsampled after a window |
| `audit_log` | Low | Indefinite |

---

## 5. Event model

Transport: NATS JetStream. Encoding: protobuf from `proto/`. Every event
carries `event_id`, `schema_version`, `emitted_at`, `slot` where meaningful.

| Subject | Producer | Consumers | Delivery |
|---|---|---|---|
| `events.market.pool_created` | engine/ingest | intel, api | at-least-once |
| `events.market.swap` | engine/ingest | intel, api | at-least-once, may shed under load |
| `events.market.migration` | engine/ingest | intel, api | at-least-once |
| `trade.intent` | engine | api, ledger | at-least-once |
| `trade.attempt` | engine | api, ledger | at-least-once |
| `trade.fill` | engine/confirm | ledger, api, strategies | at-least-once, **durable** |
| `trade.rejected` | engine | api | at-least-once |
| `ledger.position_updated` | ledger | api | at-least-once |
| `intel.scores_updated` | intel | engine, api | at-least-once |
| `control.command` | api | engine | at-least-once, idempotent by command id |
| `control.ack` | engine | api | at-least-once |
| `alert.*` | any | api, alerting | at-least-once |

**Consumer rules**
1. Idempotent on `event_id`; ledger upserts on (`journal_id`, `entry_index`).
2. Unknown fields are ignored; unknown *subjects* are ignored, never fatal.
3. Schema changes are additive; field numbers are never reused; a breaking
   change gets a new subject version (`events.market.swap.v2`).
4. Consumers that fall behind replay from JetStream rather than skipping.
5. **The bus is never in the trading decision path.** It carries facts
   outward; only `control.command` flows inward, and its worst case is
   "trade less".
