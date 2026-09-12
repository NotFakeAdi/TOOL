# Strategy framework

Amendment from the architecture review (items 8 and 9). The framework must
cleanly support seven strategy families, and arbitrage must have its
interfaces reserved now and implemented later.

---

## 1. The shape that makes seven families fit

The insight is that these seven are not seven of the same thing. Some
**produce signals**; some **execute**. Splitting them is what keeps the
framework from becoming a pile of special cases.

```mermaid
flowchart LR
  EV[normalized events] --> SP[signal producers]
  EV --> EX[executors]
  SP -->|Signal| SB[(internal signal bus)]
  SB --> EX
  EX -->|SwapIntent| PL[pipeline: risk → build → sign → submit]
```

| Family | Role | Trigger | Certainty needed | Latency class |
|---|---|---|---|---|
| Launch intelligence | Producer | Pool/launch events | Processed | Low |
| Whale / flow | Producer | Large swaps, wallet flows | Processed | Low |
| Wallet-following | Producer | Tracked wallet activity | Processed | Medium |
| Sniper | Executor | Launch signal | Processed | **Critical** |
| Copy trading | Executor | Leader swap | Processed | High |
| Momentum | Executor | Derived price/volume signal | Confirmed | Medium |
| Arbitrage | Executor | Price divergence | Processed | **Critical** |

Producers never emit intents. Executors never subscribe to raw protocol
detail. Both are strategies in the crate-dependency sense: neither can reach a
signer, a submitter, an RPC client, or a wallet secret (review item 2).

---

## 2. Strategy interface

```rust
pub trait Strategy: Send {
    fn spec(&self) -> StrategySpec;
    fn on_start(&mut self, ctx: &StartCtx) -> Vec<Subscription>;
    fn on_event(&mut self, ev: &MarketEvent, view: &MarketView) -> StrategyOutput;
    fn on_signal(&mut self, sig: &Signal, view: &MarketView) -> StrategyOutput;
    fn on_fill(&mut self, fill: &FillEvent);
    fn on_tick(&mut self, slot: Slot, view: &MarketView) -> StrategyOutput;  // slot-driven, not wall clock
    fn on_control(&mut self, cmd: &StrategyControl);
}

pub struct StrategyOutput {
    pub intents: Vec<SwapIntent>,   // empty for producers
    pub signals: Vec<Signal>,       // empty for most executors
    pub subscriptions: SubscriptionDelta,
}

pub struct StrategySpec {
    pub id: StrategyId,
    pub kind: StrategyKind,
    pub min_certainty: Certainty,
    pub required_capabilities: SourceCapabilities,
    pub wallets: Vec<WalletId>,
    pub limits: StrategyLimits,
    pub mode: Mode,                 // off | paper | live
}
```

**Determinism rules** (what makes replay and backtesting possible at all):
no I/O, no `SystemTime`, no `rand` — time comes from an injected `Clock` that
is slot-driven, randomness from an injected `Rng` seeded per run. A strategy
that breaks these fails its replay-determinism test.

**Dynamic subscriptions** matter for wallet-following and copy trading, whose
watch lists change as intel updates. `SubscriptionDelta` lets a strategy add
or drop watched accounts at runtime; the engine recomputes the ingest filters.

---

## 3. Shared building blocks

Written once, in `strategy/common`, so seven families do not produce seven
subtly different implementations of the same thing:

| Block | Purpose |
|---|---|
| `PositionBook` | Read-only view of open positions and lots |
| `SizingPolicy` | Intent size from signal strength, caps and balances |
| `ExitPolicy` | TP / SL / trailing / time-stop, expressed in slots |
| `Cooldown` / `Debounce` | Prevents retrigger storms on repeated events |
| `Filters` | Token safety, liquidity floor, creator score, denylists |
| `SignalBus` | In-process, typed, bounded; producers → executors |
| `Scheduler` | Slot-based timers for `on_tick` |

---

## 4. Arbitrage: reserved interfaces (not implemented)

Review item 9. These traits are defined and compiled in Phase 0 with
`unimplemented!()` bodies behind a disabled feature — never a stub that
returns a plausible number.

```rust
/// 1. Spot a potential divergence. Cheap, runs on every relevant event.
pub trait OpportunityDetector: Send + Sync {
    fn detect(&self, ev: &MarketEvent, view: &MarketView) -> SmallVec<[RawOpportunity; 2]>;
}

/// 2. Turn a divergence into concrete executable routes.
pub trait RouteGenerator: Send + Sync {
    fn routes(&self, opp: &RawOpportunity, view: &MarketView) -> Vec<Route>; // legs: venue, pool, direction
}

/// 3. Exact gross profit. Integer math, per-leg adapter quotes, no estimation.
pub trait ProfitCalculator: Send + Sync {
    fn gross(&self, route: &Route, size: Amount, view: &MarketView) -> Result<GrossProfit, QuoteError>;
}

/// 4. Total execution cost, everything that leaves the wallet.
pub trait ExecutionCostModel: Send + Sync {
    fn cost(&self, route: &Route, plan: &ExecPlan) -> CostEstimate;
}

/// 5. Can this execute atomically? Size, CU, lock conflicts, bundle need.
pub trait AtomicityValidator: Send + Sync {
    fn validate(&self, route: &Route, plan: &ExecPlan) -> AtomicityVerdict;
}

/// 6. The gate. Nothing becomes an intent without passing.
pub trait NetProfitGate: Send + Sync {
    fn evaluate(&self, gross: &GrossProfit, cost: &CostEstimate, cfg: &ArbConfig) -> GateDecision;
}
```

```rust
pub struct CostEstimate {
    pub base_fee: Lamports,              // 5,000 per signature ✅
    pub priority_fee: Lamports,          // on the REQUESTED cu limit ✅
    pub tip: Lamports,
    pub ata_rent: Lamports,              // recoverable, tracked separately
    pub token_transfer_fees: Vec<(Mint, Amount)>,  // Token-2022 ✅
    pub slippage_buffer: Amount,
}
```

**Mandatory ordering**: detect → routes → gross → cost → atomicity → net gate
→ intent. No stage may be skipped, and `NetProfitGate` is the only path to an
intent. `min_net_profit` is configured per route class and is denominated in
the input asset, in base units.

**Atomicity rule**: if `AtomicityVerdict` says a route cannot execute in one
transaction, it must execute as a bundle, or it does not execute. Multi-leg
arbitrage split across non-atomic transactions is not permitted, because a
half-executed cycle is an unhedged position nobody chose.

**Status: interfaces only.** Implementation is Phase 6 at the earliest, after
the pipeline and ledger are proven.

---

## 5. Family-specific notes worth recording now

**Sniper** — critical latency; local validation (ADR-010); entry via bundle;
pre-built exit path; honeypot sell-simulation after entry.

**Copy trading** — structurally ≥1 slot behind; skip if price moved past a
threshold; mirror sells only for held positions; dedupe on leader signature.

**Momentum** — needs derived series (price, volume, slot windows) built by a
producer, not by each executor; `Confirmed` certainty, because acting on
unconfirmed momentum is acting on noise.

**Wallet-following** — differs from copy trading: it *watches and scores*
rather than mirroring immediately, feeding leader lists that copy trading
consumes.

**Launch intelligence** — producer over pool creation, creator history and
token safety; its signal is consumed by the sniper as a filter, which is how
"which launches are worth it" stays out of the sniper's decision loop.

**Whale / flow** — producer over large swaps and wallet flows; consumed by
momentum and by alerts.

---

## 6. Testing every family the same way

1. **Golden replay**: scripted event sequence → expected intents/signals,
   byte-compared. Re-run on every change.
2. **Determinism**: the same fixture twice produces identical output.
3. **Negative cases**: the tokens, leaders and conditions that *should* be
   skipped, are — with the rejection reason recorded.
4. **Cost realism**: paper results include tips and priority fees ✅, or the
   result is not reported.
5. **Isolation**: the crate-dependency check proves the strategy cannot reach
   a signer, submitter or RPC client.
