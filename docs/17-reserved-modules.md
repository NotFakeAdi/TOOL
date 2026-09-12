# Reserved modules

Amendment from the architecture review (item 10). These get **interfaces and a
crate boundary now, implementations later.** Reserving the boundary is cheap;
retrofitting one after strategies have grown their own private versions is
not.

**Rule for every module here**: the crate exists, the trait compiles, the
implementation is absent. No stub returns a plausible value. An unimplemented
path is `unimplemented!()` or a typed `NotSupported` error, so a premature
call fails loudly instead of quietly returning zeros that look like data.

---

## 1. `token-intel`

**Purpose.** Everything knowable about a mint: authorities, Token-2022
extensions ✅, holder distribution, creator history, liquidity depth, age.

```rust
pub trait TokenIntel: Send + Sync {
    fn assess(&self, mint: &Pubkey, view: &MarketView) -> TokenAssessment;
}
pub struct TokenAssessment {
    pub safety: SafetyVerdict,          // already used by the sniper today
    pub holder_concentration: Option<Bps>,
    pub creator: Option<CreatorHistory>,
    pub liquidity: Option<Amount>,
    pub confidence: Confidence,         // Unknown is a value, never a zero
}
```

**Deferred because** the sniper's immediate need is the safety verdict, which
already exists in the adapters layer. **Build when** launch intelligence needs
scoring beyond safe/unsafe.

---

## 2. `wallet-graph`

**Purpose.** Funding edges, clusters, co-trading and sybil detection.

```rust
pub trait WalletGraph: Send + Sync {
    fn cluster_of(&self, w: &Pubkey) -> Option<ClusterId>;
    fn funders(&self, w: &Pubkey) -> Vec<FundingEdge>;
    fn co_traders(&self, w: &Pubkey, window: SlotRange) -> Vec<(Pubkey, CoTradeStats)>;
}
```

**Deferred because** it needs history that only accumulates once ingest runs.
**Build when** copy trading needs to know that five "independent" leaders are
one person.

---

## 3. `scanner`

**Purpose.** Periodic market sweeps — pools by liquidity, age, volume,
volatility — as opposed to event-driven triggers.

```rust
pub trait MarketScanner: Send + Sync {
    fn scan(&self, criteria: &ScanCriteria, view: &MarketView) -> Vec<ScanHit>;
}
```

**Deferred because** event-driven strategies need no sweep. **Build when**
momentum or arbitrage need a candidate universe rather than a trigger.

---

## 4. `opportunity`

**Purpose.** Rank and deduplicate candidate actions across strategies, so two
strategies do not fight over the same wallet, mint or pool in the same slot.

```rust
pub trait OpportunityRanker: Send + Sync {
    fn rank(&self, candidates: &[Candidate], ctx: &RankCtx) -> Vec<Ranked>;
}
```

**Deferred because** with one live strategy there is nothing to rank.
**Build when** a second executor goes live — this is the module that stops
them competing for the same capital.

---

## 5. `backtest`

**Purpose.** Run strategies over recorded streams and score them, using the
same code as live (this is why strategy determinism is mandatory,
[16-strategy-framework.md](16-strategy-framework.md) §2).

```rust
pub trait Backtester: Send + Sync {
    fn run(&self, strategy: &mut dyn Strategy, fixture: &Fixture, cfg: &BacktestCfg) -> BacktestReport;
}
```

**Honesty constraint, stated now**: a backtest cannot model queue position,
competition, or whether our transaction would actually have landed. It can
model decisions and costs. Reports must say which of the two they are, or they
will be read as promises.

**Deferred because** the replay infrastructure it depends on lands in Phase 1.
**Build when** a strategy needs tuning over historical data rather than days
of paper.

---

## 6. `alerts`

**Purpose.** Rules over events and metrics → notification sinks.

```rust
pub trait AlertSink: Send + Sync {
    async fn send(&self, alert: &Alert) -> Result<(), AlertError>;
}
pub trait AlertRule: Send + Sync {
    fn evaluate(&self, ev: &SystemEvent) -> Option<Alert>;
}
```

**Note.** Telegram is already the notification channel in your other project,
so a Telegram sink is the likely first implementation ⚠️ — confirm before
wiring. Operational alerts (kill switch, drift, decode failures) matter more
than trade alerts and ship first.

**Deferred because** Phase 9 owns alerting; Prometheus covers the interim.

---

## 7. `exec-analytics`

**Purpose.** Close the loop on execution policy
([14-execution-abstraction.md](14-execution-abstraction.md)): land rate by tip
percentile, latency versus outcome, cost per strategy, rejection reasons over
time.

```rust
pub trait ExecutionAnalytics: Send + Sync {
    fn land_rate(&self, q: &PolicyQuery) -> LandRateReport;     // by policy_id, tip percentile, region
    fn latency_vs_outcome(&self, q: &PolicyQuery) -> LatencyReport;
    fn cost_attribution(&self, q: &PolicyQuery) -> CostReport;  // fees, tips, rent, transfer fees
}
```

**This is the module that tells you whether tipping more is worth it** — the
question every tip policy setting implies. The data it needs is already being
recorded from Phase 3 (`policy_id`, tip, CU, latency timestamps, outcome on
every attempt), so building it later costs nothing in lost history.

**Deferred because** it needs attempts to analyse. **Build when** there are
enough live attempts for the numbers to mean anything.

---

## 8. Dependency rules for reserved modules

| Rule | Reason |
|---|---|
| None of these may depend on `signer`, `submit`, or `wallets` | Same boundary as strategies (review item 2) |
| Strategies consume them through traits and the signal bus, never by importing an implementation | Keeps strategies testable in isolation |
| `backtest` may depend on `strategy` and `testkit`; nothing may depend on `backtest` | Test tooling never reaches production paths |
| `exec-analytics` reads the database; it never writes trading state | Analytics cannot influence execution |

These are added to the CI dependency check when the crates are created, so the
boundary is enforced from the first commit rather than asserted in prose.
