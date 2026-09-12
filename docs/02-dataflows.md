# Data-flow diagrams

Six flows, each with its failure branches. Participants map 1:1 onto the
crates in [ARCHITECTURE.md](ARCHITECTURE.md) §5.

---

## 1. New token / market detection

```mermaid
sequenceDiagram
  participant YG as Yellowstone
  participant IN as ingest
  participant AD as adapters
  participant CS as chain-state
  participant SF as safety checks
  participant ST as strategies
  participant BUS as NATS

  YG->>IN: SubscribeUpdateTransaction (account_include = adapter programs)
  Note over IN: stamp t_recv, dedupe by signature,<br/>drop if slot older than seen
  IN->>AD: TxView
  AD->>AD: decode_tx → MarketEvent::PoolCreated / Swap / Migration
  alt decode fails
    AD-->>IN: DecodeError (counted; alarm if rate rises)
  end
  AD->>CS: upsert PoolState if (slot, write_version) newer
  AD->>SF: mint, authorities, Token-2022 extensions
  SF-->>AD: SafetyVerdict{ sellable, fee_bps, hook_program }
  AD->>ST: MarketEvent + SafetyVerdict + MarketView
  AD->>BUS: events.market.* (for intel + dashboard)
```

**Detection sources, in order of trust.** A pool-created *transaction* decoded
by an adapter is the primary trigger. An *account* update for a new pool is
the cross-check: if an account appears that no transaction announced, the
stream dropped something and that is an alert, not a silent gap.

**Safety verdict is a gate, not a label.** `unknown` behaves as `unsellable`.
A token whose mint carries `NonTransferable`, `Pausable`, a `TransferHook`, a
`PermanentDelegate`, `DefaultAccountState(frozen)` or a `TransferFeeConfig` ✅
is either blocked or size-limited by policy, and the fee is applied to the
quote rather than ignored.

---

## 2. Sniper execution

```mermaid
sequenceDiagram
  participant ST as sniper
  participant WA as wallet actor
  participant PL as pipeline
  participant RK as risk
  participant SG as signer
  participant JT as Jito
  participant CF as confirm

  ST->>ST: filters: safety, creator score, liquidity, max slot delay
  ST->>WA: SwapIntent{ intent_id, mint, side=Buy, size, max_slippage }
  Note over WA: dedupe by intent_id; queue if lock set conflicts
  WA->>PL: spawn attempt
  PL->>PL: 1 build (adapter ixs + ATA idempotent + tip ix)
  PL->>PL: 2 validate (local mode: adapter math + static checks)
  PL->>RK: 3 expected deltas + reservation request
  alt limit breached or kill switch
    RK-->>PL: Reject(reason) → attempt ends, reason recorded
  end
  RK-->>PL: Approved(reservation_id)
  PL->>PL: 4 fees: CU limit, CU price, tip from floor percentile
  PL->>PL: 5 journal write + fsync
  PL->>SG: sign(message, approved_plan)
  SG->>SG: policy: allowlist, outflow cap, tip cap, rate, kill switch,<br/>message diff vs approved plan
  SG-->>PL: signature
  PL->>JT: 6 sendBundle [tx] (tip inside tx)
  JT-->>PL: bundle_id
  PL->>CF: track(signature, last_valid_block_height)
```

**Why the sniper uses local validation.** An RPC simulation round trip does
not fit the budget (ADR-010). Protection comes from the on-chain `max_sol_cost`
/ `min_sol_output` guard ✅, the risk cap, and the signer's outflow cap — three
independent limits, none of which needs the network.

**Exit path.** A position monitor subscribes to the same feed and issues sell
intents on TP/SL/trailing/time-stop. Immediately after a buy confirms, a sell
is *simulated* (not sent) to detect a honeypot early; failure raises an alert
and blocks the mint.

---

## 3. Copy trading

```mermaid
sequenceDiagram
  participant IN as ingest
  participant AD as adapters
  participant CT as copytrade
  participant IT as intel (leader list)
  participant WA as wallet actor
  participant PL as pipeline

  IN->>AD: leader tx (account_include = leader wallets)
  AD->>CT: MarketEvent::Swap{ leader, mint, side, amount, pool, slot }
  CT->>CT: dedupe by leader signature (TTL set)
  CT->>IT: is leader active? size multiplier?
  alt leader stale / unscored
    IT-->>CT: skip (recorded with reason)
  end
  CT->>CT: price moved since leader fill > threshold? → skip
  CT->>CT: sell mirrored only if we hold the position
  CT->>WA: SwapIntent (size = f(leader size, caps))
  WA->>PL: attempt → same 8 stages as every other trade
```

**Structural truth.** We observe the leader's swap only once it has landed, so
we are at least one slot behind and will fill worse. The strategy is sized and
filtered for that, and the evaluation metric is *our* realized PnL, never the
leader's.

**Redelivery.** A reconnect with `from_slot` ✅ replays transactions we may
have seen. The dedupe set plus deterministic `intent_id` (ADR-007) makes
replay harmless.

---

## 4. Bundle creation

```mermaid
flowchart TB
  A[Attempts ready to submit] --> B{Bundle candidate?}
  B -->|single trade| C[1-tx bundle, tip inside tx]
  B -->|arb cycle| D[1 atomic tx, all legs, tip inside]
  B -->|multi-wallet same launch| E[group up to 5 txs]
  E --> F{write-set conflict between txs?}
  F -->|yes, unintended| G[split into separate bundles]
  F -->|no, or intended ordering| H[order txs deterministically]
  C --> I[tip = percentile of tip floor, capped]
  D --> I
  H --> I
  I --> J[size check: each tx ≤ 1232 B, ≤ 5 txs]
  J --> K[sendBundle to region endpoint]
  K --> L[record bundle_id + member signatures]
  L --> M[getInflightBundleStatuses / getBundleStatuses]
```

**Atomicity is the point.** A bundle commits only if every transaction
succeeds ✅, so a failed arbitrage attempt costs nothing. That property is why
arbitrage submits as a bundle rather than a bare transaction.

**Tip placement** is inside the trading transaction, never a standalone tip
transaction, and the tip account is never in a lookup table ✅ (ADR-006).

**Rate limit.** The default is 1 request/second per IP per region ✅. The
submitter holds a per-region token bucket and treats a 429 as a submission
failure with backoff — never as a reason to re-sign.

---

## 5. Normal transaction execution (non-latency-critical)

```mermaid
sequenceDiagram
  participant OP as operator / strategy exit / treasury
  participant PL as pipeline
  participant RPC as RPC
  participant RK as risk
  participant SG as signer
  participant CF as confirm

  OP->>PL: SwapIntent / TransferIntent
  PL->>PL: build
  PL->>RPC: simulateTransaction (sigVerify=false, replaceRecentBlockhash=false)
  RPC-->>PL: err, logs, unitsConsumed, accounts, innerInstructions
  alt err != null
    PL-->>OP: rejected with decoded program error (no funds moved)
  end
  PL->>RK: expected deltas from simulated pre/post balances
  RK-->>PL: approved + reservation
  PL->>PL: CU limit = unitsConsumed × margin; CU price; tip
  PL->>SG: journal → sign
  SG-->>PL: signature
  PL->>RPC: sendTransaction (skipPreflight=false, maxRetries bounded)
  PL->>CF: track(signature, last_valid_block_height)
```

**Why simulation runs with `sigVerify=false`.** The two options conflict ✅,
and we need a real blockhash in the message so the compute measurement matches
what will execute. Signature verification adds nothing here because the signer
has not run yet.

**Fee correctness.** The prioritization fee is charged on the **requested** CU
limit ✅, so an inflated limit is a real cost, not a free safety margin. The
margin over measured usage is a configured percentage, and both numbers are
recorded per attempt.

---

## 6. Confirmation, failure and reconciliation

```mermaid
stateDiagram-v2
  [*] --> Submitted
  Submitted --> Pending: accepted by route
  Pending --> LandedOk: signature seen, meta.err = null
  Pending --> LandedFailed: signature seen, meta.err != null
  Pending --> Expired: block_height > last_valid_block_height
  Pending --> Pending: rebroadcast same bytes (safe)
  LandedOk --> Reconciled: deltas → ledger
  LandedFailed --> Reconciled: fees → ledger, reservation released
  Expired --> Released: no cost, reservation released
  Reconciled --> [*]
  Released --> [*]
```

```mermaid
sequenceDiagram
  participant CF as confirm
  participant IN as ingest (own-wallet stream)
  participant BH as blockhash
  participant WA as wallet actor
  participant LG as ledger

  par primary
    IN->>CF: own-wallet tx (failed=true included) with meta
  and fallback
    CF->>CF: poll getSignatureStatuses / getBundleStatuses
  end
  BH->>CF: current block height (confirmed)
  alt signature seen
    CF->>WA: outcome LandedOk | LandedFailed
    CF->>LG: FillEvent + fee/tip entries from meta deltas
  else height > last_valid_block_height
    CF->>WA: outcome Expired (no cost)
  end
  WA->>WA: release reservation, unblock lock-set queue
  LG->>LG: provisional at confirmed → promoted at finalized
```

**The rule that prevents double execution.** `Pending` is not a timeout state.
The only transition that permits a *new signature* for the same intent is
`Expired`, decided by streamed block height, never by wall clock ✅ (ADR-008).
While an attempt is `Pending`, its worst-case exposure stays reserved.

**Failed-but-landed still costs money.** Base fee plus prioritization fee are
charged; a tip inside the same transaction reverts with it. Those entries go
to the ledger, so a strategy that fails often shows the drag in its PnL rather
than looking free.
