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
