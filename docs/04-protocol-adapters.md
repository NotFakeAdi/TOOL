# Protocol adapter interface and initial adapters

Protocol knowledge lives only here (ADR-018). Strategies see `MarketEvent`,
`Quote` and `SwapIntent` and cannot name a protocol.

---

## 1. The interface

```rust
pub trait ProtocolAdapter: Send + Sync {
    fn id(&self) -> ProtocolId;

    /// Program ids this adapter needs in the ingest filter.
    fn program_ids(&self) -> &[Pubkey];

    /// Decode a transaction into market events. Pure; no I/O.
    fn decode_tx(&self, tx: &TxView) -> Result<SmallVec<[MarketEvent; 2]>, DecodeError>;

    /// Decode an account into pool state. Returns None if not ours.
    fn decode_pool(&self, acct: &AccountView) -> Result<Option<PoolState>, DecodeError>;

    /// Deterministic pricing. Same inputs → same output, always.
    fn quote(&self, pool: &PoolState, req: &QuoteRequest) -> Result<Quote, QuoteError>;

    /// Instructions for a swap, including the on-chain slippage guard.
    fn build_swap(&self, pool: &PoolState, q: &Quote, ctx: &BuildCtx)
        -> Result<SwapIxs, BuildError>;

    /// Accounts this swap reads and writes, for lock-conflict analysis.
    fn lock_set(&self, pool: &PoolState, ctx: &BuildCtx) -> LockSet;

    /// Map a program error to a class the pipeline can act on.
    fn classify_error(&self, err: &TransactionError, logs: &[String]) -> FailureClass;

    /// Which account layout versions this build understands.
    fn supported_layouts(&self) -> &[LayoutVersion];
}
```

**Invariants every adapter must hold**

1. `quote` is pure and deterministic — no clock, no network, no global state.
2. `quote` and `build_swap` agree: the guard in the built instruction is
   derived from the same numbers the quote returned.
3. All arithmetic is integer, in base units, and mirrors the on-chain program's
   rounding direction. Rounding the wrong way produces quotes that are right
   99% of the time and wrong exactly when it matters.
4. `decode_*` never panics on hostile input. A malformed or adversarial
   account returns `DecodeError`, counted and alarmed.
5. An unknown layout version is a `DecodeError`, never a best-effort parse.

### 1.1 Supporting types

```rust
pub struct PoolState {
    pub protocol: ProtocolId,
    pub pool: Pubkey,
    pub base_mint: Pubkey,
    pub quote_mint: Pubkey,
    pub reserves: Reserves,          // protocol-specific, integer
    pub fees: FeeSchedule,           // lp/protocol/creator bps
    pub layout: LayoutVersion,
    pub slot: Slot,                  // provenance
    pub write_version: u64,
}

pub struct Quote {
    pub amount_in: Amount,
    pub amount_out: Amount,          // exact expected, integer
    pub guard: Guard,                // min_out or max_in as the program expects
    pub fee_breakdown: FeeBreakdown,
    pub price: Price,                // rational, not float
    pub pool_slot: Slot,             // the state this quote was computed from
}

pub enum FailureClass {
    SlippageExceeded,     // retryable with a fresh decision
    InsufficientFunds,    // not retryable; risk/balance problem
    PoolStateChanged,     // retryable
    AccountMissing,       // build bug or ATA not created
    TokenRestriction,     // frozen, hook rejected, paused → block the mint
    ComputeBudgetExceeded,// raise CU limit and re-decide
    ProgramUpgraded,      // pause the adapter, alarm
    Unknown,              // never auto-retried
}
```

### 1.2 Token safety, shared across adapters

A separate `token_safety` module (not per adapter) returns:

```rust
pub struct SafetyVerdict {
    pub sellable: Tristate,          // Yes | No | Unknown  (Unknown blocks)
    pub mint_authority: Option<Pubkey>,
    pub freeze_authority: Option<Pubkey>,
    pub transfer_fee_bps: Option<u16>,
    pub transfer_hook: Option<Pubkey>,
    pub permanent_delegate: Option<Pubkey>,
    pub flags: SafetyFlags,          // non_transferable, pausable, default_frozen, cpi_guard, scaled_ui
}
```

All of these Token-2022 extensions affect whether or how much can be sold ✅.
`transfer_fee_bps` is applied to quotes rather than ignored; `Unknown` behaves
as `No`.

---

## 2. Initial adapters

Program addresses below were read from official sources on 2026-09-12 ✅ and
are re-verified at adapter implementation time against a live account fetch.

| Adapter | Mainnet program id | Devnet | Source |
|---|---|---|---|
| pump.fun bonding curve | `6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P` | same ✅ | [pump-public-docs](https://github.com/pump-fun/pump-public-docs/blob/main/docs/PUMP_PROGRAM_README.md) |
| PumpSwap AMM | `pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA` | same ✅ | [PUMP_SWAP_README](https://github.com/pump-fun/pump-public-docs/blob/main/docs/PUMP_SWAP_README.md) |
| Raydium AMM v4 | `675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8` | `DRaya7Kj3aMWQSy19kSjvmuwq9docCHofyP9kanQGaav` | [Raydium docs](https://docs.raydium.io/reference/program-addresses) |
| Raydium CPMM | `CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C` | `DRaycpLY18LhpbydsBWbVJtxpNv9oXPgjRSfpF2bWpYb` | same |
| Raydium CLMM (later) | `CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK` | `DRayAUgENGQBKVaX8owNhgzkEDyoHTGVEGHVJT1E9pfH` | same |
| Raydium LaunchLab (later) | `LanMV9sAd7wArD4vJFi2qDdfnVhFxYSUg6eADduJ3uj` | `DRay6fNdQ5J82H7xV6uq2aV3mNrUZ1J4PgSKsWgptcm6` | same |
| Meteora DBC / DAMM v2 / DLMM (later) | ⚠️ not yet verified | ⚠️ | verify at implementation |
| Orca Whirlpool (later) | ⚠️ not yet verified | ⚠️ | verify at implementation |

**Build order and why.** pump.fun first: it is where launches originate, and
its documented `buy(amount, max_sol_cost)` / `sell(amount, min_sol_output)`
shape ✅ makes the guard contract explicit. PumpSwap second, because a
completed curve migrates there ✅ and a position opened on the curve must be
exitable after migration. Raydium CPMM and AMM v4 third, for breadth and for
arbitrage pairs. CLMM, LaunchLab, Meteora and Orca after, since concentrated
liquidity needs tick/bin array handling that doubles the decode surface.

### 2.1 Protocol details already confirmed

**pump.fun** ✅: global account `4wTV1YmiEkRvAtNtsSGPtUrqRYQMe5SKy2uB4Jjaxnjf`
(seed `["global"]`); bonding curve PDA seed `["bonding-curve", mint]`; the
curve is complete when `real_token_reserves == 0` after a buy; `migrate` is
permissionless and idempotent and moves liquidity to PumpSwap, burning the LP
tokens.

**PumpSwap** ✅: pool PDA seeds `["pool", index, creator, baseMint,
quoteMint]`; `buy(pool, user, baseOut, maxQuoteIn)` and `sell(pool, user,
baseIn, minQuoteOut)`; LP fee 20 bps, protocol fee 5 bps, plus creator fees;
pricing uses `effective_quote_reserves = pool_quote_token_account.amount +
virtual_quote_reserves`.

That last line is exactly the kind of detail that makes a naive
constant-product quote wrong, and it is why §3 acceptance requires base-unit
equality against real swaps rather than "close enough".

---

## 3. Acceptance criteria per adapter

An adapter is done when all of these pass:

1. **Decode.** ≥ 50 recorded mainnet transactions decode into the expected
   events, including at least one migration and one failed swap.
2. **Quote exactness.** For ≥ 50 recorded swaps, `quote()` computed from the
   pre-swap account state equals the actual on-chain output **to the base
   unit**. Not approximately.
3. **Execution.** The instructions from `build_swap` execute in LiteSVM
   against the dumped program and account snapshot, producing the quoted
   amount.
4. **Guard.** A deliberately stale quote produces an on-chain failure
   (slippage), not a bad fill.
5. **Hostile input.** Fuzzed/truncated account data returns `DecodeError` with
   no panic.
6. **Lock set.** The computed writable set matches the accounts the executed
   transaction actually wrote.
7. **Error mapping.** Each known program error code maps to a `FailureClass`,
   verified from real failed transactions.
8. **Devnet round trip.** Where the protocol has a devnet deployment ✅, a real
   buy and sell completes end to end.

---

## 4. Handling protocol upgrades

Protocols change layouts without warning. Three defences:

1. **Layout versioning.** Each adapter declares `supported_layouts()`. An
   unrecognised discriminator or size is a `DecodeError`, never a guess.
2. **Decode-failure alarm.** A rise above baseline pauses that adapter
   automatically — the strategies lose one venue instead of trading on
   misparsed state.
3. **Fixture re-run.** Fixtures are re-recorded periodically; a diff against
   stored expectations is the early warning that something moved.

A paused adapter still allows *exits* through a different venue if one exists,
because being unable to sell is worse than being unable to buy.

---

## 5. As built in Phase 2

### 5.1 The interface, as implemented

`crates/adapters` implements the §1 contract with these differences, each for
a reason found while building it:

| §1 sketch | As built | Why |
|---|---|---|
| `decode_tx(&TxView)` | `decode_transaction(&ChainTransaction) -> Vec<Observed>` | Ingest's `TransactionView` carries no instructions, data or logs; adapters need the full normalized transaction (ADR-028) |
| `PoolState` with generic reserves | `PoolSnapshot` enum, one exact snapshot type per protocol | Each program prices from different state (virtual reserves, boost, accrued fees, `need_take_pnl`, transfer-fee schedules); a generic shape would lose exactness |
| `lock_set(pool, ctx)` | `LockSet` returned with `build_swap`'s instructions | The lock set is derived from the exact accounts built, so it cannot drift from them |
| `classify_error(err, logs)` | `classify_failure(&ChainTransaction)` | Attribution needs the failing invocation, not just the error |
| `SafetyVerdict` fields | `sellable`, `blocks`, `unknown`, `risks` | Extensions are listed as found; any unknown extension makes the verdict `Unknown`, which blocks |

`quote` is pure and integer-only; `Quote::derive_guard` floors a minimum
output and ceils a maximum input. `build_swap` refuses a quote from another
snapshot (pool and slot must match) and another protocol's snapshot.

### 5.2 Facts established from recorded transactions and execution

Each item below is held by a test; none is taken from documentation alone.

**Chain format.** Mainnet carries SIMD-0385 v1 transactions; `getTransaction`
needs `maxSupportedTransactionVersion: 1` or it rejects them. Rent follows
SIMD-0194 at 5 080 lamports/byte: a newly created zero-byte creator vault was
topped up to 650 240 = 128 × 5 080 lamports.

**pump.fun.**
- Fees: protocol and creator fees are ceiled on the quote amount; the buyback
  share is `floor(protocol × buyback_bps / 10⁴)` and is part of the protocol
  fee.
- `buy_exact_sol_in` / `buy_exact_quote_in_v2`: `net = floor(spend × 10⁴ /
  (10⁴ + bps))`, fees ceiled on `net` with any excess shaved from `net`, tokens
  priced from `net − 1`. This contradicts the published client helper; the
  chain agrees with this form on all 21 recorded cases.
- `buy_v2` for more tokens than `real_token_reserves` fails with
  `NotEnoughTokensToBuy` (6021); the adapter refuses such a quote.
- Trades by the mayhem agent program are fee-free and privileged; they are
  decoded and balance-checked but not quotable.
- v2 instructions are built for SOL-quoted curves (wrapped SOL, SPL Token,
  native lamports moved) and token-quoted curves alike; the built account list
  equals the recorded mainnet instruction at every non-rotating position.

**PumpSwap.**
- Events carry **pre-trade** reserves; effective quote reserve = vault +
  `virtual_quote_reserves` (boost). LP, protocol and creator fees are each
  ceiled; the LP fee stays in the pool.
- For `buy_exact_quote_in`, `quote_amount` is the gross spend and
  `user_quote_amount` the net — the reverse of `buy`/`sell` (71/71 recorded).
- Trailing accounts: `pool_v2` is passed only for pools whose base mint is not
  wrapped SOL, then a buyback recipient and its quote ATA. Evidence: 127/127
  recorded WSOL-base trades omit it and 131/133 others pass it; both forms
  execute in LiteSVM; and during development, passing it on a WSOL-base pool
  failed with `BuybackFeeRecipientNotAuthorized` (6053) — the program read it
  as the buyback recipient. The program's own rule is not public.
- `boost_buy_and_burn` is a fee-free buy by the boost vault authority that
  moves reserves; it is observed as a swap.

**Raydium CPMM.** Trade fee ceiled, protocol/fund shares floored, creator fee
on input or output per pool; reserves are vault balances minus accrued
protocol, fund and creator fees; Token-2022 transfer fees apply to input
before the curve and are withheld from output (225 recorded events with
non-zero transfer fees, all exact).

**Raydium AMM v4.** `fee = ceil(in × num / den)`; `out = floor((in − fee) ×
R_out / (R_in + in − fee))`; exact-output grosses up with two ceilings. The
v2 swap (8 accounts) rewrites only `recent_epoch` on the AMM account, so the
vaults, not the AMM account, show the write.

### 5.3 Status of the §3 criteria

See [phases/02-protocol-adapters.md](phases/02-protocol-adapters.md) §4.
Criterion 8 (devnet round trip) is not met: Phase 2 was non-executing by
operator decision.
