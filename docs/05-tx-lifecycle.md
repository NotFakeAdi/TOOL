# Transaction lifecycle, failure, retry and idempotency

This is the core safety document. Everything that can cost money twice is
decided here.

---

## 1. State machine

```mermaid
stateDiagram-v2
  [*] --> Draft: strategy emits SwapIntent
  Draft --> Built: adapter instructions + ATA + tip
  Draft --> Rejected: duplicate intent_id / no route
  Built --> Validated: simulate OR local validation
  Built --> Rejected: static check failed (size, allowlist, signer set)
  Validated --> Rejected: simulation error
  Validated --> RiskApproved: limits + reservation granted
  Validated --> Rejected: limit breach / kill switch
  RiskApproved --> Priced: CU limit, CU price, tip
  Priced --> Journaled: WAL entry fsynced
  Journaled --> Signed: policy passed
  Journaled --> Rejected: signer policy refused
  Signed --> PaperComplete: mode = paper (terminal)
  Signed --> Submitted: mode = live
  Submitted --> Pending: accepted by at least one route
  Submitted --> SubmitFailed: all routes refused (429, transport)
  SubmitFailed --> Pending: bytes may still be live → treat as pending
  Pending --> Pending: rebroadcast identical bytes
  Pending --> LandedOk: signature seen, err = null
  Pending --> LandedFailed: signature seen, err != null
  Pending --> Expired: block_height > last_valid_block_height
  LandedOk --> Reconciled
  LandedFailed --> Reconciled
  Expired --> Released
  Reconciled --> [*]
  Released --> [*]
  PaperComplete --> [*]
  Rejected --> [*]
```

**One-way door.** `Journaled` is the point of no return: after it, the intent
may have a signature in the world, so recovery must track it rather than
recreate it.

**`SubmitFailed` goes to `Pending`, not to a retry.** If a transport error
occurred after the bytes reached a server, the transaction may still land.
Treating it as "definitely not sent" is how double fills happen.

---

## 2. Stage contracts

| Stage | Input | Output | Must not |
|---|---|---|---|
| Build | `SwapIntent`, `PoolState` | unsigned message, `LockSet`, `Guard` | Read the clock or network |
| Validate | message | `unitsConsumed`, expected deltas, `err` | Mutate the intent |
| Risk | expected deltas | `Approved(reservation)` or `Reject(reason)` | Be skipped in any mode, including paper |
| Fees | `unitsConsumed`, tip floor | CU limit, CU price, tip | Exceed configured caps |
| Journal | final plan | durable record | Return before fsync completes |
| Sign | final message + approved plan | signature | Sign a message that differs from the plan beyond compute-budget and tip instructions |
| Submit | signed bytes | route receipts | Alter bytes per route |
| Confirm | signature, `last_valid_block_height` | terminal outcome | Use wall-clock time to declare expiry |
| Reconcile | transaction meta | ledger entries, `FillEvent` | Use quoted numbers instead of on-chain deltas |

**Paper mode** runs every stage through Journal, then terminates at
`PaperComplete` (ADR-017). Risk and fees run for real, so paper results
include the costs that make a strategy unprofitable.

---

## 3. Idempotency

**Intent identity.**
`intent_id = blake3(strategy_id ‖ trigger_id ‖ leg_index ‖ config_epoch)`
where `trigger_id` is the source transaction signature (or, for time-based
exits, `position_id ‖ rule_id ‖ slot_bucket`).

| Duplicate source | Defence |
|---|---|
| Stream redelivery after reconnect (`from_slot` replay ✅) | Same `trigger_id` → same `intent_id` → journal unique constraint rejects |
| Two strategies reacting to the same event | Different `strategy_id` → different intents, both sized by risk; deliberate |
| Crash after signing, before recording | Impossible: journal fsync precedes signing (ADR-007) |
| Crash after recording, before submitting | Recovery finds a `Journaled`/`Signed` attempt and resumes tracking; it re-submits the **same bytes**, which is safe ✅ |
| Operator double-click in the dashboard | Every command is idempotent in effect (state-setting commands; `flatten` skips positions whose exit is pending), commands are rate-limited per operator, and the dashboard confirms first. There is no `Idempotency-Key` ([09-api-and-dashboard.md](09-api-and-dashboard.md) §0) |
| Config reload mid-flight | `config_epoch` in the hash prevents an old trigger from re-firing under new config |

**At-least-once bus delivery.** Every consumer (`ledger`, `intel`) is
idempotent on `event_id`; ledger writes are upserts keyed by
`(signature, entry_index)`.

---

## 4. Retry policy

| Situation | Retry? | How |
|---|---|---|
| Transport error, 429, provider 5xx before acceptance | Yes | Re-send identical bytes with backoff, within the blockhash window ✅ |
| No confirmation yet, blockhash still valid | Yes | Rebroadcast identical bytes (the documented approach ✅) |
| `Expired` | Only by a **new decision** | The strategy re-evaluates; a fresh intent, new id, new risk check |
| `LandedFailed` with `SlippageExceeded` / `PoolStateChanged` | Only by a new decision | The world moved; re-quote first |
| `LandedFailed` with `TokenRestriction` | No | Block the mint, alert |
| `LandedFailed` with `InsufficientFunds` | No | Balance/reservation bug — pause the wallet and alarm |
| `ComputeBudgetExceeded` | New decision with a higher CU limit | And record it, since the fee is charged on the requested limit ✅ |
| Unknown error | No | Never auto-retry something we cannot explain |

**Retry budget.** Per intent: a maximum number of *decisions* (default 1 for
the sniper's entry, higher for exits), and a maximum total fee spend. Exits get
more retries than entries — failing to enter costs an opportunity, failing to
exit costs money.

---

## 5. The double-execution rules, stated plainly

1. A signature is created only after a durable journal entry exists.
2. The same signed bytes may be sent to as many routes and as many times as
   we like; the network accepts it at most once.
3. A **second signature** for the same intent may only exist after the first
   attempt is past `last_valid_block_height` ✅, measured by streamed block
   height.
4. Until an attempt reaches a terminal state, its worst-case exposure stays
   reserved, so even a bug that produced a second attempt cannot exceed risk
   limits.
5. Restart never re-decides. It re-tracks.

---

## 6. Failure taxonomy and cost

| Outcome | Fee | Tip | Position | Ledger effect |
|---|---|---|---|---|
| `LandedOk` | charged | charged | changed | Full fill entries from meta deltas |
| `LandedFailed` (standalone tx) | charged | reverts with the tx (tip is inside it, ADR-006) | unchanged | Fee entries only |
| `LandedFailed` (inside a bundle) | not charged — a bundle commits only if every transaction succeeds ✅ | not charged | unchanged | No entries; attempt recorded |
| `Expired` | none | none | unchanged | No entries; attempt recorded |
| `Rejected` pre-signing | none | none | unchanged | Reason recorded for strategy analysis |

Rejections are recorded as carefully as fills. A strategy that is silently
rejected 90% of the time looks fine in PnL and is actually broken.

---

## 7. Recovery and reorg handling

**Startup recovery**
1. Read the local journal; find attempts without terminal outcomes.
2. For each: re-derive the signature, query status (RPC + bundle status ✅),
   and re-enter `Pending` with its original `last_valid_block_height`.
3. Rebuild reservations from non-terminal attempts **before** any strategy is
   allowed to emit a new intent.
4. Reconcile wallet balances against the chain; any drift halts that wallet.
5. Only then enable strategies, and only in their configured mode.

**Reorg / commitment downgrade.** Ledger entries written at `confirmed` are
provisional and promoted at `finalized`. If a provisional transaction fails to
finalize, the ledger writes reversal entries rather than editing history, and
the position monitor re-derives state from the corrected balances.

**Clock independence.** Nothing in this document depends on wall-clock time
except metrics and human-facing timestamps. Expiry, ordering and recovery are
all decided by slot and block height.
