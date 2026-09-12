# Risk architecture and hard safety limits

Risk is a mandatory pipeline stage (ADR-003 makes bypass impossible), plus an
independent policy layer in the signer, plus a kill switch that works when
everything else is down.

---

## 1. Three layers

| Layer | Where | Question it answers | Fails safe by |
|---|---|---|---|
| Pre-trade risk | `risk` crate, in the pipeline, synchronous | Should this trade happen at this size right now? | Rejecting the intent |
| Signing policy | `signer` crate | Is this message the one that was approved, and within absolute caps? | Refusing the signature ([06-keys-and-signing.md](06-keys-and-signing.md) §3) |
| Post-trade monitor | `ledger` + engine | Has reality diverged from what we believe? | Halting the wallet |

Layers are independent on purpose: a bug in the first cannot disable the
second, and the third catches what both missed.

---

## 2. Pre-trade checks (in evaluation order)

1. **Kill switch** — global, per strategy, per wallet.
2. **Mode** — `off` rejects; `paper` continues but terminates before submit.
3. **Mint denylist / safety verdict** — `Unknown` sellability blocks.
4. **Per-transaction notional cap.**
5. **Per-wallet exposure**, including in-flight reservations.
6. **Per-strategy exposure** and **per-mint exposure** across wallets.
7. **Open-position count.**
8. **Daily realized-loss stop** and **daily fee/tip spend cap**.
9. **Rate limits** — trades per minute per strategy and per wallet.
10. **Balance floor** — never spend below a reserved SOL buffer for exits and
    rent.
11. **Cost sanity** — reject when expected cost (fee + tip + transfer fee)
    exceeds a configured fraction of trade size.
12. **Reservation grant** — the approval carries a `reservation_id` sized at
    worst case, released only on a terminal outcome (ADR-008).

**A rejection is data.** Every rejection records intent, rule and inputs, so
"the sniper never trades" is a query, not a mystery.

---

## 3. Hard safety limits (defaults, all configurable downward without restart)

These are starting defaults for the canary phase, deliberately small. They are
not recommendations about how much to risk — that is your call with real
numbers.

| Limit | Default | Rationale |
|---|---|---|
| `max_notional_per_tx` | 0.05 SOL | A single bug costs a coffee, not a week |
| `max_exposure_per_wallet` | 0.25 SOL | Bounds one wallet's worst case |
| `max_exposure_per_mint` | 0.10 SOL | One token cannot become the portfolio |
| `max_total_exposure` | 0.50 SOL | Bounds the whole automated system |
| `max_open_positions` | 5 | Keeps exits manageable |
| `daily_loss_stop` | 0.10 SOL realized | Stops a bad day from becoming a bad week |
| `daily_fee_tip_cap` | 0.05 SOL | Catches a loop that burns fees without trading |
| `max_tip_per_tx` | 0.002 SOL | Tip cannot silently exceed edge |
| `max_fee_per_tx` | 0.0005 SOL | Format-independent lamport cap on base + priority fee. The v0 CU-price ceiling is derived from it inside the format layer, never configured here (ADR-027) |
| `max_trades_per_minute` | 6 per strategy | Bounds runaway loops |
| `sol_balance_floor` | 0.05 SOL per wallet | Always able to pay for an exit |
| `max_slippage_bps` | 300 entry / 1000 exit | Exits tolerate more because being stuck is worse |
| `max_attempt_age` | 2 blockhash windows | Forces terminal resolution |
| `min_liquidity` | configured per adapter | No trading into a pool you cannot exit |

**Exit asymmetry is deliberate**: every limit that would block an *exit* is
looser than the one blocking an *entry*. The system should always be able to
get out.

---

## 4. Kill switch

Three independent triggers, any one of which stops trading:

1. **Control command** from the API (audited, authenticated).
2. **Local flag file** on the engine host — works when the bus, database and
   API are all down. Checked before every signature.
3. **Automatic triggers**:
   - reconciliation drift beyond threshold
   - daily loss stop hit
   - stream lag beyond bound (we are trading on stale state)
   - decode-failure rate spike (a protocol changed)
   - signer policy rejection (something upstream is wrong)
   - repeated `InsufficientFunds` (our balance model is wrong)

**Engaged means**: no new intents, no new signatures. In-flight attempts are
still *tracked* to terminal states, because abandoning them would corrupt
accounting. Optionally, an `exit_only` mode allows exits while blocking
entries — the setting most likely to be wanted in a real incident.

**Re-arming is manual.** Nothing un-kills itself automatically.

---

## 5. Post-trade monitoring

| Check | Cadence | Action on breach |
|---|---|---|
| Ledger vs on-chain balance per wallet | Every N slots and after every fill | Halt that wallet, alert |
| Reservation age | Continuous | Alert; investigate confirmation tracking |
| Realized PnL vs paper expectation | Daily | Review; a large gap means paper is not modelling costs |
| Fee/tip share of gross PnL | Daily | Strategy-level economics check |
| Position without a matching lot | On write | Ledger bug; halt |

---

## 6. What risk deliberately does not do

- **It does not predict.** No volatility models or position sizing based on
  forecasts. Limits are caps, not opinions.
- **It does not override strategies.** It rejects; it never resizes silently,
  because a silently resized trade is a trade you did not choose.
- **It does not manage drawdown across days.** A daily stop exists; longer
  horizons are an operator decision, since automating "stop trading for a
  week" tends to produce the wrong answer at the worst time.
