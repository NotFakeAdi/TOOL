# Execution abstraction: routes, bundles and tipping as policy

Amendment from the architecture review (item 6). The original design hardcoded
one execution shape: a single-transaction bundle, tip inside the trading
transaction, one region. That shape is now **the default policy, not the
architecture**.

---

## 1. Why this changed

Three forces make a hardcoded tip architecture wrong over time:

1. **Jito's own guidance can change**, and tip placement recommendations are
   operational advice, not protocol ✅.
2. **Multi-transaction bundles need a different shape.** A bundle spanning
   several wallets cannot put "the" tip inside "the" trading transaction —
   there are several.
3. **Tipping is an economic lever that must be experimented with.** Tip
   percentile versus land rate is measurable, and anything measurable should
   be configurable and recorded, not baked in.

Rejected: leaving it hardcoded (cheapest now, blocks experimentation); letting
each strategy choose its own tips (unbounded cost, strategies must not know
about execution); adaptive/ML tipping now (nothing to learn from yet).

---

## 2. Interfaces

```rust
/// A place a signed payload can be sent. Implementations: RpcRoute,
/// JitoBundleRoute, and later TpuRoute (staked connection).
pub trait ExecutionRoute: Send + Sync {
    fn id(&self) -> RouteId;
    fn capabilities(&self) -> RouteCapabilities; // atomic_bundles, revert_protection, max_txs, rate_limit
    async fn submit(&self, payload: &SignedPayload) -> Result<RouteReceipt, RouteError>;
    async fn status(&self, receipt: &RouteReceipt) -> Result<RouteStatus, RouteError>;
}

/// Groups attempts into bundles (or leaves them standalone).
pub trait BundlePlanner: Send + Sync {
    fn plan(&self, candidates: &[PendingAttempt], ctx: &PlanCtx) -> Result<Vec<BundlePlan>, PlanError>;
}

/// Decides whether to tip, how much, and where the tip instruction goes.
pub trait TipPolicy: Send + Sync {
    fn decide(&self, plan: &BundlePlan, ctx: &TipCtx) -> Result<TipDecision, TipError>;
}

pub enum TipPlacement { None, InTradeTx { tx_index: usize }, SeparateTx { position: BundlePosition } }

pub enum TipSource {
    Fixed(Lamports),
    TipFloorPercentile { percentile: u8 },     // from the tip floor API
    EdgeFraction { bps: u16, floor: Lamports },// a share of expected profit
    Adaptive { target_land_rate_bps: u16 },    // reserved; needs analytics first
}

/// Routes, fan-out, rebroadcast cadence, region choice, rate budget.
pub trait SubmissionPolicy: Send + Sync {
    fn routes_for(&self, plan: &BundlePlan) -> Vec<RouteId>;
    fn rebroadcast(&self, attempt: &Attempt, elapsed_blocks: u64) -> RebroadcastAction;
}

/// Compute budget and priority fee.
pub trait FeePolicy: Send + Sync {
    fn compute_budget(&self, measured_cu: Option<u32>, ctx: &FeeCtx) -> ComputeBudget;
    fn cu_price(&self, ctx: &FeeCtx) -> MicroLamports;
}
```

All four policies are selected by configuration, carry a `policy_id` and
version, and **the id is recorded on every attempt** so execution analytics
([17-reserved-modules.md](17-reserved-modules.md) §7) can compare them.

---

## 3. Invariants that hold under every policy

A policy can choose tactics; it cannot break these. They are enforced in the
bundle builder and re-checked in the signer, not left to the policy:

| Invariant | Source |
|---|---|
| ≤ 5 transactions per bundle | Jito ✅ |
| Each transaction ≤ 1232 bytes | Solana transaction size |
| If tipping: tip ≥ 1,000 lamports | Jito ✅ |
| Tip account comes from `getTipAccounts` ✅, chosen at random per submission | reduces contention ✅ |
| Tip account never inside an address lookup table | Jito ✅ |
| Tip ≤ `max_tip_per_tx` | [07-risk.md](07-risk.md) §3 |
| Priority fee computed on the **requested** CU limit | Solana ✅ |
| Identical signed bytes on every route | [05-tx-lifecycle.md](05-tx-lifecycle.md) §5 |
| No write-set conflict between bundle members unless explicitly intended | [02-dataflows.md](02-dataflows.md) §4 |
| Rate budget respected per route and region (Jito default 1 req/s/IP/region ✅) | provider limits |

A policy that would violate one of these fails closed: the attempt is
rejected and alerted, never silently adjusted.

---

## 4. Shipping defaults

`default-v1` reproduces the reviewed design exactly:

| Setting | Value |
|---|---|
| Planner | One attempt per bundle |
| Tip placement | `InTradeTx { tx_index: 0 }` |
| Tip source | `TipFloorPercentile { percentile: 50 }`, capped |
| Routes | Jito bundle for atomic strategies; RPC for everything else |
| Fan-out | Single route initially; identical bytes if widened |
| Rebroadcast | Same bytes, bounded cadence, only while the blockhash is valid ✅ |

`multi-wallet-v1` (reserved, unimplemented): several wallets in one bundle,
tip in a `SeparateTx { position: Last }`, used only when a strategy genuinely
needs cross-wallet atomicity.

---

## 5. What this does not change

Policies decide *how* a transaction reaches the chain. They never decide
whether it may: risk approval and signer policy sit upstream and are untouched
by any of this (items 2 and 3 of the review). A new tip policy cannot raise a
cap, widen an allowlist, or sign anything.
