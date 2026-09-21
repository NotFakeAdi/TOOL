# External dependencies, providers and infrastructure requirements

Everything marked ✅ was read from the cited source on 2026-09-11 or
2026-09-12. ⚠️ marks an assumption that must be verified before code depends
on it. **No pricing appears in this document**: provider prices change and I
have not verified any, so budget numbers must come from a current quote.

---

## 1. Verified external facts

| Fact | Value | Source |
|---|---|---|
| Blockhash validity | 150 blocks (~1m19s); `lastValidBlockHeight` marks the end ✅ | [Retrying transactions](https://solana.com/docs/core/transactions/retry) |
| Re-signing rule | "Before re-signing any transaction, it is very important to ensure that the initial transaction's blockhash has expired" ✅ | same |
| Rebroadcast rule | Rebroadcasting the same signed transaction is the supported retry ✅ | same |
| Base fee | 5,000 lamports per signature, 50% burned / 50% validator ✅ | [Fees](https://solana.com/docs/core/fees) |
| Priority fee | `ceil(compute_unit_price × compute_unit_limit / 1,000,000)` lamports — uses the **requested** limit, 100% to validator ✅ | same |
| CU defaults | 200,000 CU default per instruction; 1,400,000 CU max per transaction; builtins 3,000 CU ✅ | same |
| `simulateTransaction` | `sigVerify` and `replaceRecentBlockhash` are mutually exclusive; returns `err`, `logs`, `accounts`, `unitsConsumed`, `returnData`, `innerInstructions`, `context.slot` ✅ | [simulateTransaction](https://solana.com/docs/rpc/http/simulatetransaction) |
| `getRecentPrioritizationFees` | Optional array of up to 128 addresses; returns `{slot, prioritizationFee}`; cache covers up to 150 blocks ✅ | [getRecentPrioritizationFees](https://solana.com/docs/rpc/http/getrecentprioritizationfees) |
| Public RPC limits | 100 req/10s per IP; 40 req/10s per method; 40 concurrent connections; 100 MB/30s; "not intended for production applications" ✅ | [Clusters](https://solana.com/docs/references/clusters) |
| Yellowstone filters | accounts (account, owner, memcmp/datasize), slots, transactions (vote, failed, signature, account_include/exclude/required), blocks, blocks_meta, entry, deshred transactions ✅ | [yellowstone-grpc](https://github.com/rpcpool/yellowstone-grpc) |
| Yellowstone replay | `SubscribeRequest.from_slot` exists (`optional uint64`) ✅ | [geyser.proto](https://raw.githubusercontent.com/rpcpool/yellowstone-grpc/master/yellowstone-grpc-proto/proto/geyser.proto) |
| Yellowstone ordering | `SubscribeUpdateAccountInfo.write_version` and `SubscribeUpdateAccount.slot` both present ✅ | same |
| Yellowstone block meta | slot, blockhash, block_height, parent_slot, parent_blockhash, block_time, executed_transaction_count ✅ | same |
| Yellowstone keepalive | Server pings ~every 15s; client should reply ✅ | README |
| Jito bundles | Max 5 transactions, executed sequentially and atomically; "If any transaction in a bundle fails, none of the transactions in the bundle will be committed" ✅ | [Jito docs](https://docs.jito.wtf/lowlatencytxnsend/) |
| Jito endpoints | `/api/v1/bundles` (sendBundle), `/api/v1/transactions` (sendTransaction), `/api/v1/getBundleStatuses`, `/api/v1/getInflightBundleStatuses`, `/api/v1/getTipAccounts` ✅ | [jito-docs source](https://raw.githubusercontent.com/jito-labs/jito-docs/main/docs/source/lowlatencytxnsend.md) |
| Jito regions | mainnet: global, amsterdam, dublin, frankfurt, london, ny, slc, singapore, tokyo; testnet: global, dallas, ny. **Devnet is not supported** ✅ | same |
| Jito limits | 1 request/second per IP per region by default, 429 on excess; higher limits by request ✅ | same |
| Jito tips | Minimum 1,000 lamports; 8 tip accounts via `getTipAccounts`; tip inside the main transaction; do not put tip accounts in lookup tables; tip floor at `https://bundles.jito.wtf/api/v1/bundles/tip_floor` ✅ | same |
| Inflight status window | Last 5 minutes ✅ | same |
| Token-2022 extensions affecting sellability | NonTransferable, Pausable, TransferHook, PermanentDelegate, DefaultAccountState, TransferFeeConfig, CpiGuard, ConfidentialTransfer, ScaledUiAmount, InterestBearing ✅ | [Token extensions](https://solana.com/docs/tokens/extensions) |

### Crate versions ✅ (crates.io, 2026-09-11)

| Crate | Version | Note |
|---|---|---|
| `yellowstone-grpc-client` | 13.5.0 (2026-08-29) | tonic 0.14, tokio 1.47 |
| `yellowstone-grpc-proto` | 12.7.0 (2026-08-29) | build uses `protoc-bin-vendored` → **no system protoc needed**; only Solana dep is `solana-pubkey ^4` |
| `solana-rpc-client` | 4.2.2 stable (2026-08-28) | Agave 4.x, compatible with `solana-pubkey ^4` |
| `litesvm` | 0.16.0 (2026-08-24) | in-process SVM; loads `.so` via `add_program_from_file` |
| `jito-sdk-rust` | 0.3.2 (2025-06-21) | stale → **not used** (ADR-005) |
| dashboard: `typescript` / `eslint` / `typescript-eslint` | ^5.9 / ^9.39 / ^8.46 | dev dependencies only; the built dashboard has no runtime dependencies (the Next.js/React plan was not built) |

---

## 2. Provider list

| Need | Candidates | Status | Notes |
|---|---|---|---|
| Yellowstone gRPC | Triton One, Helius, QuickNode, Shyft, Chainstack, Solana Vibe Station | **Not provisioned — paid in practice** | No free production-grade endpoint found ⚠️. Selection criteria in §3.2 |
| Transaction RPC (send + simulate) | Same providers; public endpoint for dev only | Not provisioned | Public endpoint's limits ✅ make it dev-only |
| Staked connection / SWQoS | Provider add-on | Not provisioned ⚠️ | Affects landing rate under congestion; verify what the chosen provider actually offers |
| Bundle execution | Jito Block Engine | Available, no auth needed ✅ | Tips are the real cost |
| Low-latency shreds (later) | Jito ShredStream | Requires approved pubkey ⚠️ | Adds latency edge; no account state |
| Price reference (cross-check only) | Jupiter, GeckoTerminal, DexScreener | Optional | Never in the hot path; used to sanity-check our own quotes |
| Hosting | Any Linux VPS/bare metal in a Jito region ✅ | Not provisioned | §5 |

**Single points of failure.** The gRPC provider and the block engine region
are both single dependencies. Mitigation: the `DataSource` trait allows a
second provider as a hot standby, and the submitter can fan out to more than
one region. Neither is required for Phase 1, but both are cheap because of the
interfaces.

---

## 3. Requirements per dependency

### 3.1 RPC

| Requirement | Why |
|---|---|
| `simulateTransaction` with `innerInstructions` and `accounts` ✅ | Stage 2 validation and CU measurement |
| `sendTransaction` with `skipPreflight`, `maxRetries` ✅ | Controlled retry; we do our own rebroadcast |
| `getSignatureStatuses`, `getTransaction` | Confirmation fallback and history backfill |
| `getLatestBlockhash` | Fallback when the stream stalls |
| `getRecentPrioritizationFees` ✅ | Priority-fee estimation baseline |
| `getSignaturesForAddress` | Intel backfill (slow, rate-limited) |
| Separate endpoints for *send* and *read* | A rate-limited read must never delay a send |

### 3.2 Yellowstone gRPC

Subscriptions the engine opens:

| Stream | Filter | Commitment |
|---|---|---|
| Market transactions | `account_include` = adapter program ids, `vote=false`, `failed=false` | processed |
| Own wallets | `account_include` = our wallets, `failed=true` included | confirmed |
| Leader wallets | `account_include` = intel leader list (dynamic) | processed |
| Tracked pools | accounts by pubkey + owner/memcmp discovery | processed |
| Block meta | `blocks_meta` | confirmed |
| Slots | `slots` | processed |

Provider selection criteria, to be tested before committing: `from_slot`
retention depth ⚠️, maximum filter list sizes ⚠️, concurrent stream count,
ping behaviour ✅, measured p50/p99 delivery lag versus slot time, and
geographic proximity to the chosen Jito region.

### 3.3 Jito

Region pinned to the engine's host metro ✅. One token bucket per region at the
documented 1 req/s ✅, with 429 treated as a submission failure and never as a
reason to re-sign. Tip percentile taken from the tip floor API ✅, capped by
config, and both requested and actual tips recorded per attempt. Bundle status
polling uses `getInflightBundleStatuses` within its 5-minute window ✅ and
`getBundleStatuses` after.

### 3.4 Database

Postgres 16+. Sizing is small: the high-volume table is market events, and
those are *not* stored raw — only decoded events that intel or accounting
needs. Retention: attempts and ledger entries indefinitely, decoded market
events on a rolling window, raw stream captures only as fixtures on disk.
Backups: daily dump plus WAL archiving before any live trading, because the
ledger is the only record of cost basis.

### 3.5 Cache

**None** (ADR-011). Hot state is in-process; adding Redis would put a network
hop in front of memory. Revisit only if a second engine instance needs shared
derived state, which the wallet-partition model avoids.

### 3.6 Message bus

NATS with JetStream, single node initially, file-backed streams. Durable
consumers for `ledger` and `intel` so a restart replays rather than loses.
Streams are bounded by age and size, with the ledger's stream given the
longest retention.

---

## 4. Local development requirements

| Item | State | Needed for |
|---|---|---|
| Rust toolchain (rustup, stable, MSVC target) | **missing** | everything Rust |
| Visual Studio Build Tools (C++ linker + Windows SDK) | **missing** | linking on native Windows |
| *or* WSL2 Ubuntu instead of the two above | **not installed** | matches production; needs admin + reboot |
| `protoc` | not needed ✅ | — |
| Solana CLI (Agave) | missing | keygen, `program dump` for fixtures (replaceable by Rust code) |
| Postgres, NATS | missing | integration tests, ledger |
| Docker | missing | optional convenience for the two above |
| Disk | 35 GB free ⚠️ | Solana Rust builds commonly consume 10–20 GB of `target/` |
| OneDrive | repo is inside it ⚠️ | move the repo out, or set `CARGO_TARGET_DIR` outside OneDrive |

---

## 5. Production infrastructure

| Item | Requirement | Why |
|---|---|---|
| Host | Linux, bare metal or a dedicated-CPU VM, in the same metro as the chosen block engine region ✅ | Network distance dominates the latency budget |
| CPU | 8+ dedicated cores | Decode and simulation are CPU-bound bursts; shared vCPU adds jitter |
| RAM | 16–32 GB | Account cache and stream buffers |
| Disk | NVMe SSD | The journal fsyncs on the signing path (ADR-007) |
| Network | Stable low-latency transit to provider and block engine; firewall allowing only outbound plus an admin tunnel | The API is never exposed publicly |
| Clock | NTP/chrony | Latency measurements and log correlation |
| Process supervision | systemd with restart policy and resource limits | Crash recovery re-tracks in-flight attempts (ADR-007) |
| Secrets | Keystore file with strict permissions, passphrase supplied at start; no key material in env vars ✅ policy | [12-threat-model.md](12-threat-model.md) |

---

## 6. Monitoring requirements

| Signal | Threshold intent |
|---|---|
| Stream lag (slots behind head) | Alert when sustained; trading pauses beyond a configured bound |
| Decode-failure rate per adapter | Any rise means a protocol changed → pause that adapter |
| Attempts by outcome class | Landed-failed share rising means slippage/CU/tip settings are wrong |
| Expired share | Rising means blockhash freshness or submission path problems |
| Reservation age | A stuck `Pending` attempt indicates confirmation tracking failure |
| Reconciliation drift (ledger vs chain) | Any non-zero drift halts the wallet |
| Tip and fee spend per strategy | Cost control; feeds the strategy's real PnL |
| Kill-switch state, strategy modes | Must be visible at a glance |
| Keystore/journal disk health | fsync latency spikes delay signing |

Stack: Prometheus + Grafana + Alertmanager, self-hosted. Alert delivery to
whichever channel is already in use (Telegram is already in use elsewhere in
this environment ⚠️ — confirm before wiring).

---

## 7. What breaks without each dependency

| Dependency down | Effect | Designed response |
|---|---|---|
| Yellowstone | No triggers, no state updates | Engine pauses new intents, keeps tracking in-flight attempts via RPC fallback |
| RPC (send) | Cannot submit via RPC | Jito path continues; if both are down, intents are rejected, not queued |
| Jito | No bundles | Strategies requiring atomicity (arb) pause; others fall back to RPC if policy allows |
| Postgres | No durable writes | Engine keeps trading on its local journal; ledger/intel lag and catch up |
| NATS | No cross-process events | Engine keeps trading; ledger and dashboard go stale and say so |
| `api` | No remote control | File-flag kill switch still works |

---

## 8. Cost shape (no numbers verified)

Recurring: gRPC subscription, RPC plan, server, optional staked connection.
Per trade: base fee 5,000 lamports/signature ✅, priority fee on requested CU
✅, Jito tip (minimum 1,000 lamports ✅, competitive tips are set by the tip
floor ✅), ATA rent deposits (recoverable), Token-2022 transfer fees where
present ✅. **Get current quotes before committing**; the strategy-level
question is whether expected edge exceeds recurring plus per-trade cost, and
that cannot be answered from paper results that ignore tips.

---

## 9. Open decisions

1. **Toolchain**: native Windows (rustup + VS Build Tools, several GB) or WSL2
   (admin + reboot, matches production).
2. **Location**: this repo (personal site, uncommitted reset, inside OneDrive)
   or a new repo outside OneDrive.
3. **Provider and budget**: which Yellowstone endpoint, or run Phases 0–4 on
   replay plus free RPC and defer latency-sensitive strategies until an
   endpoint exists. Copy trading and intel remain viable on cheaper
   infrastructure; sniping and arbitrage do not.
