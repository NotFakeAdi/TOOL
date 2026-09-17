# Phase 2 — Protocol adapters

**Status**: complete, with **one acceptance criterion not met by operator
decision** (§4, criterion 8: devnet round trip — Phase 2 was non-executing)
and two criteria **partially met** as written (§4, criteria 6 and 7).
**Date**: 2026-09-17
**Commits**: `29cbd72` (implementation, fixtures, docs), `a1e98be` (fixture
the `.gitignore` had hidden — see §3.2), and this report.
**Previous phase**: `9f1f8d2`.

**Nothing executed on any chain.** No key was created, loaded or used; no
transaction was signed or submitted. Mainnet was read only, through the free
public RPC, to record fixtures.

---

## 1. Files changed

`29cbd72`: 2 030 files, dominated by recorded fixtures.

| Crate / path | Status | What it does | Lines (src / tests) |
|---|---|---|---|
| `tool-chain-tx` | **new** | The normalized transaction: legacy, v0 and SIMD-0385 v1 wire decoding; invocation tree with stack heights; log frames aligned to invocations and verified; Anchor CPI and log events; balance changes; RPC `getTransaction` conversion | 1 877 (unit tests inline) |
| `tool-adapters` | **new** | `ProtocolAdapter` trait, shared types, PDA/ATA derivation, integer maths, and four adapters: `pump`, `pumpswap`, `raydium_cpmm`, `raydium_amm_v4` (layouts, pricing, builders, decoding, error mapping) | 8 371 / 2 578 |
| `tool-token-safety` | **new** | SPL and Token-2022 mint decoding, transfer-fee maths, sellability verdicts | 749 |
| `tool-adapter-conformance` | **new, test-only** | LiteSVM harness and execution tests against dumped mainnet programs | 7 / 2 096 |
| `tool-fixture-recorder` | **new, test-only binary** | Records transactions, account snapshots and program dumps with provenance manifests and storage limits | 779 |
| `tool-storage-guard` | **new** | Free-space and tree-size measurement, warn/refuse floors | 307 |
| `xtask` | extended | `storage` command; dependency rules and a vocabulary rule for the new crates | +105 |
| `fixtures/` | **new** | 1 968 files, 36.8 MiB (§2.3) | — |
| `.gitattributes` | **new** | Fixtures stored byte for byte (`-text`), `.so` binary | — |
| docs | updated | `04-protocol-adapters.md` §5 (as built, established facts), `13-plan.md`, `18-environment.md` §5, `decisions.md` ADR-028–031 | — |

`a1e98be`: `.gitignore` exemption and the one fixture it had hidden.

**New dependencies.** Shipping: `base64` 0.22, `curve25519-dalek` 4 (no
default features; off-curve check for PDA derivation), `sha2` 0.10. Recorder
only: `ureq` 3. Test-only (conformance crate): `litesvm` 0.16 and the Solana
SDK crates it needs (`solana-account`, `-address`, `-instruction`,
`-message`, `-signature`, `-clock`, `-transaction-error`, `-rent`,
`-transaction`). `solana-keypair` and `solana-signer` were added during the
phase and **removed** before commit so no crate can create key material.
`cargo tree -e normal` shows zero `litesvm`, `solana-*`, `agave` or `ureq`
packages under `tool-adapters`, `tool-chain-tx`, `tool-token-safety`,
`tool-storage-guard`, `tool-strategy` and `tool-signer`.

### 1.1 Adapters implemented

| Adapter | Program | Decodes | Quotes | Builds |
|---|---|---|---|---|
| pump.fun bonding curve | `6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P` | `buy`, `sell`, `buy_exact_sol_in`, `buy_v2`, `sell_v2`, `buy_exact_quote_in_v2`; create and migration events | exact tokens in/out, exact quote in; SOL- and token-quoted curves | v2 instructions |
| PumpSwap AMM | `pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA` | `buy`, `sell`, `buy_exact_quote_in`, `boost_buy_and_burn`; pool creation | exact base in/out, exact quote in, with boost reserves | `buy`, `sell`, `buy_exact_quote_in` |
| Raydium CPMM | `CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C` | `swap_base_input`, `swap_base_output` | both, with Token-2022 transfer fees | both |
| Raydium AMM v4 | `675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8` | `swap_base_in`, `swap_base_out`, and their v2 forms | both | v2 forms (8 accounts) |

---

## 2. Tests executed

### 2.1 Commands

Final gate before `a1e98be`, in WSL2 Ubuntu 24.04, with
`RUSTFLAGS=-D warnings` as CI sets it:

```
test -z "$(git ls-files --others --ignored --exclude-standard fixtures)"
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo test --workspace --doc
cargo run -p xtask -- check
cargo doc --workspace --no-deps
```

Every step exited 0. (The first command was added after CI found the hidden
fixture, §3.2.)

### 2.2 What the Phase 2 suites do

| Suite | Tests | What it proves |
|---|---|---|
| `adapters/tests/pump_corpus.rs` | 2 | Every recorded pump trade reconstructs to the base unit against its event and against balance changes; migrations decode on both sides |
| `adapters/tests/pumpswap_corpus.rs` | 3 | Same for PumpSwap trades; boosts reconstruct; the `pool_v2` trailer rule matches every recorded trade |
| `adapters/tests/raydium_cpmm_corpus.rs` | 2 | Recorded pools, configs and mints decode; every swap exact on event and vault deltas |
| `adapters/tests/raydium_amm_v4_corpus.rs` | 2 | Recorded AMMs decode; every swap exact on `ray_log` and vault deltas |
| `adapters/tests/decode_mutations.rs` | 1 | 12 real swaps per adapter, each broken 5 ways (program replaced, 3 accounts, data truncated, unknown selector, marked failed): never decodes as the original; the unreadable cases are errors |
| `adapters/tests/quote_edges.rs` | 9 (2 proptests, 64 cases) | All four adapters: zero amounts, slippage > 100 %, guard rounding and decimals, unsuppliable outputs, `u64::MAX` without panics, blocked tokens, untradable pools, another protocol's snapshot (quote and build), monotonic outputs and costs |
| `adapters` unit tests | 50 | Layout boundaries, discriminators, hostile bytes (proptests), rounding directions, PDA derivation against published addresses, status bits |
| `adapter-conformance/tests/pump_litesvm.rs` | 8 | Two curves (SOL- and token-quoted): account order vs recorded instruction; `buy_v2`, `buy_exact_quote_in_v2`, `sell_v2` exact fills and lock sets; stale quote → 6002; buying past real reserves refused like the program (6021) |
| `adapter-conformance/tests/pumpswap_litesvm.rs` | 6 | Two pools (token/WSOL with `pool_v2`, WSOL-base without): account order; `buy`, `buy_exact_quote_in`, `sell` exact fills and lock sets; stale quote → 6004 |
| `adapter-conformance/tests/raydium_cpmm_litesvm.rs` | 3 | `swap_base_input` sell and `swap_base_output` buy exact fills and lock sets; stale quote → 6005 |
| `adapter-conformance/tests/raydium_amm_v4_litesvm.rs` | 3 | `swap_base_in_v2` sell and `swap_base_out_v2` buy exact fills and lock sets; stale quote → 30 |
| `adapter-conformance/tests/smoke.rs` | 1 | LiteSVM starts |
| `chain-tx` unit tests | 26 | Wire formats incl. v1, bounds checks and proptests, log framing, event extraction, RPC conversion |
| `token-safety` unit tests | 12 | Extension decoding, blocking policy, transfer-fee maths (proptests) |
| `storage-guard` unit tests | 7 | `df`/`du` parsing, floor verdicts |

### 2.3 Fixtures and provenance

All recorded from `https://api.mainnet-beta.solana.com` at `finalized`
commitment, 2026-09-16/17. Transactions via `getSignaturesForAddress` (paged)
then `getTransaction` (`encoding: base64`, `maxSupportedTransactionVersion:
1`). Every file is listed in its manifest with a blake3 hash; tests refuse
unlisted or changed files.

| Corpus | Files | Slots | Selection |
|---|---|---|---|
| `pump/sample` | 200 | 447 348 203–204 | newest 200 signatures |
| `pump/successful` | 120 | 447 351 990–996 | RPC `err == null` |
| `pump/failing` | 50 | 447 443 009–010 | failed and invoked the program |
| `pump/failing-code` | 30 | 447 444 307–531 | failed with a pump custom code and invoked it |
| `pump/migrations` | 12 | 447 442 037–443 989 | successful, from the migration authority `39azUYFW…` |
| `pumpswap/sample` | 200 | 447 349 169 | newest 200 |
| `pumpswap/successful` | 100 | 447 352 510 | RPC `err == null` |
| `pumpswap/invoking` | 120 | 447 438 917–918 | succeeded and invoked |
| `pumpswap/failing` | 50 | 447 443 728–736 | failed and invoked |
| `raydium-cpmm/sample` | 200 | 447 350 062–075 | newest 200 |
| `raydium-cpmm/successful` | 100 | 447 352 934–936 | RPC `err == null` |
| `raydium-cpmm/invoking` | 140 | 447 439 674–784 | succeeded and invoked |
| `raydium-cpmm/failing` | 50 | 447 443 952–966 | failed and invoked |
| `raydium-cpmm/failing-code` | 30 | 447 444 581–732 | failed with a CPMM code |
| `raydium-amm-v4/sample` | 200 | 447 350 911–917 | newest 200 |
| `raydium-amm-v4/successful` | 100 | 447 353 358–368 | RPC `err == null` |
| `raydium-amm-v4/invoking` | 140 | 447 441 483–590 | succeeded and invoked |
| `raydium-amm-v4/failing` | 50 | 447 444 529–551 | failed and invoked |
| `raydium-amm-v4/failing-code` | 30 | 447 444 529–445 096 | failed with an AMM code |

Account snapshots, each one `getMultipleAccounts` call at one slot:

| File | Accounts | Slot | Source list |
|---|---|---|---|
| `raydium-cpmm/accounts/pools.json` | 81 | 447 442 175 | pools seen in the corpus |
| `raydium-cpmm/accounts/configs-and-mints-{1,2}.json` | 90 + 32 | 447 442 247/249 | their configs and mints |
| `raydium-amm-v4/accounts/amms.json` | 52 | 447 443 695 | AMMs seen in the corpus |
| `raydium-cpmm/litesvm/snapshot.json` | 13 | 447 445 595 | accounts of a recorded swap |
| `raydium-amm-v4/litesvm/snapshot.json` | 8 | 447 445 597 | accounts of a recorded v2 swap |
| `pump/litesvm/snapshot.json` | 49 | 447 692 684 | recorded `buy_v2` (token-quoted curve) + all 24 `Global` recipient wallets |
| `pump/litesvm/snapshot-sol.json` | 49 | 447 692 683 | recorded `buy_v2` `4Xtk6oXd…` (SOL curve) + recipient wallets |
| `pumpswap/litesvm/snapshot.json` | 26 | 447 697 799 | recorded `buy` `5QyxJve7…`, pool `F6Y6bNKw…` |
| `pumpswap/litesvm/snapshot-wsol-base.json` | 25 | 447 697 800 | recorded `buy` `45DDhF8g…`, pool `3kFAPLCT…` |

Program dumps (`fixtures/programs/`, `getAccountInfo` on the program then its
program data, 45-byte header stripped, trimmed to the ELF section-header
table):

| Program | Bytes | Fetched at slot | Last deploy slot |
|---|---|---|---|
| pump | 1 642 768 | 447 445 209 | 447 228 373 |
| pump-amm | 1 041 896 | 447 445 230 | 446 462 733 |
| pump-fees | 847 544 | 447 445 252 | 446 465 969 |
| raydium-cpmm | 689 024 | 447 445 263 | 445 763 504 |
| raydium-amm-v4 | 308 616 | 447 445 275 | 445 763 204 |

Because the pump and PumpSwap snapshots were re-recorded after the dumps, the
deploy slots were re-read at slot ~447 696 780: pump, pump-fees and pump-amm
were unchanged, so the dumps are the programs that were live when the
snapshots were taken.

---

## 3. Tests passed / failed

### 3.1 Final results

Final local gate (before `a1e98be`): **404 passed, 0 failed, 0 ignored**
across 75 test binaries; 0 doc tests exist. Of the 404, Phase 2 adds
**135**: `tool-adapters` 69, `tool-adapter-conformance` 21, `tool-chain-tx`
26, `tool-token-safety` 12, `tool-storage-guard` 7. `tool-fixture-recorder`
has no tests (a recording tool, exercised by recording).

| Adapter | Recorded transactions | Swaps reconstructed exactly | Program-attributed failures, all mapped by name |
|---|---|---|---|
| pump.fun | 412 (168 ok, 244 failed) | 101/101 quotable, on event **and** balance changes; plus 14 privileged mayhem-agent trades decoded and balance-checked (§5) | 32: `BuySlippageBelowMinTokensOut` 13, `TooMuchSolRequired` 12, `NotEnoughTokensToSell` 5, `TooLittleSolReceived` 1, `Overflow` 1 (→ `Unknown`) |
| PumpSwap | 470 (343 ok, 127 failed) | 260/260 on event; 184 also on balance changes (76 shared a pool with another trade in the same transaction); 128 on boosted pools; 1/1 boost | 51 in the program: `ExceededSlippage` 33, `BuySlippageBelowMinBaseAmountOut` 11, Anchor account errors 7; plus 12 token-program `InsufficientFunds` |
| Raydium CPMM | 520 (406 ok, 114 failed) | 183/183 on event and vault deltas (181 base-input, 2 base-output); 225 events with non-zero Token-2022 transfer fees, all exact | 19: `ExceededSlippage` |
| Raydium AMM v4 | 520 (381 ok, 139 failed) | 193/193 on `ray_log`; 191 also on vault deltas (2 not isolated) | 30: `ExceededSlippage` 28, `InsufficientFunds` 2 |

Mismatches: **0** in every corpus. 8 pump → PumpSwap migrations decode on both
sides. 73 CPMM swaps involve mints the safety policy blocks (pausable,
confidential transfer); the adapter refuses to quote them, and their
arithmetic is verified with the gate lifted.

### 3.2 Every failure discovered, and what was wrong

"Adapter wrong" means the implementation was changed; "test wrong" means the
expectation was, with the evidence. No assertion was loosened to make code
pass.

| # | Failure | What was wrong | Evidence and fix |
|---|---|---|---|
| 1 | `a_huge_length_prefix_does_not_allocate` | test | Its bytes were routed as a version prefix and never reached the length check; rewritten with a 65 535 key count → `Truncated` |
| 2 | `getTransaction` rejected transactions (-32015) | recorder | v1 transactions are live on mainnet; request version 1 |
| 3 | pump sample held 21 swaps in 200 transactions | corpus design | Added `successful` selection |
| 4 | pump test required no pump error to be `Unknown` | test | `Overflow` is genuinely unclassifiable; the criterion became "known by name" (still fails on any unmapped code) |
| 5 | Successful 26-byte pump `buy` rejected | adapter | Program accepts trailing bytes (24/25/26 all succeed on chain); reads two `u64` |
| 6 | 21 pump exact-quote-in buys mismatched | adapter | Followed the client helper; chain uses the formula in 04 §5.2; all 21 exact |
| 7 | 14 pump trades never reconstructed | neither | Fee-free trades by the mayhem agent program; decoded and balance-checked, not quotable |
| 8 | Creator vault received more than the fee once | neither | 650 240-lamport rent top-up for a new vault; test requires all top-ups identical |
| 9 | A script built a 104 MB `target/` on C: | process | Scripts must set `CARGO_TARGET_DIR`; removed |
| 10 | 50–79 % of signatures only reference the program | corpus design | Added `invoking` / `failing` / `failing-code` selections |
| 11 | PumpSwap `buy_exact_quote_in` fields disagreed | expectation | `quote_amount` / `user_quote_amount` swap meaning for this instruction (71/71); test checks both |
| 12 | PumpSwap trailing accounts not where expected | adapter assumption | 3–7 extras; roles no longer assigned by position |
| 13 | PumpSwap corpus test did not compile | test code | Borrow-after-move and double mutable borrow |
| 14 | CPMM decode draft had incoherent side logic | adapter | Replaced by the shared `orient` |
| 15 | 73 CPMM swaps refused a quote | neither | Safety policy blocks those mints; arithmetic verified separately |
| 16 | pump failing corpus mostly failed elsewhere | corpus design | Added `failing-code` |
| 17 | Program dumps were 24 MB of mostly padding | recorder | Trimmed at the ELF section-header table |
| 18 | AMM v4 code did not compile | adapter code | Missing dependency, moved value, types |
| 19 | CPMM LiteSVM `NotApproved` (6000) | harness | Clock at 0 < `open_time`; fixed clock |
| 20 | AMM v4 LiteSVM "AMM account written" failed | test | v2 swap only rewrites `recent_epoch`; asserts the vaults |
| 21 | PumpSwap LiteSVM `ConstraintTokenOwner` (2015) | test | Fabricated ATAs owned by themselves |
| 22 | PumpSwap LiteSVM `ConstraintRentExempt` (2005) | harness | SDK rent 6 960 lamports/byte; mainnet 5 080 (derived from a recorded 650 240 top-up) |
| 23 | PumpSwap LiteSVM `BuybackFeeRecipientNotAuthorized` (6053) | **adapter** | Always passed `pool_v2`; WSOL-base pools must not (127/127 recorded omit it; execution confirmed) |
| 24 | `a_pool_decodes_at_every_known_length` | test | Synthetic pool had 7 keys; layout has 6 (211 = 8+1+2+6×32+8) |
| 25 | pump builder refused the recorded token-quoted curve | **adapter** | Generalised to any quote token program; recorded v2 trades use both |
| 26 | Harness airdrop `InsufficientFundsForRent` | harness | Rent installed after accounts; now first |
| 27 | pump SOL buy `InsufficientFundsForRent` at `5YxQ…` | snapshot | Buyback wallet not recorded; re-recorded with all recipients (not faked) |
| 28 | pump token-quoted buy `InvalidAccountData` | snapshot | Buyback quote ATA absent; the program creates the others but not this one; completed empty in the test, documented |
| 29 | Token-curve sell quote refused | neither | Curve held 66 quote units; sell executed after a buy in the same VM |
| 30 | Unknown selectors silently dropped real swaps | **adapter** | Fail closed (ADR-029) |
| 31 | Fail-closed check tripped on real tx `22xMxNJs…` | **adapter** | `boost_buy_and_burn` emits a `BuyEvent` and moves reserves; now decoded as a swap, reconstructs exactly |
| 32 | "normalized swaps == decoded trades" | test | Boosts are swaps too; now trades + boosts |
| 33 | A scripted edit corrupted an AMM v4 doc comment | process | `\|` in a `s|…|` pattern became alternation; repaired by exact edit |
| 34 | pump quote for more tokens than the curve holds succeeded | **adapter** | Capped "as on chain", unverified; `buy_v2` fails with 6021; now refused |
| 35 | Clippy: `collapsible_if` etc., `large_enum_variant`, `result_large_err` | code | Auto-fixes applied; CPMM snapshot variant boxed; one scoped allow on LiteSVM's own result type |
| 36 | PumpSwap buy `AccountNotInitialized` (3012) | snapshot | Snapshot came from a sell, without the global volume accumulator; recorded from buys instead |
| 37 | Re-recorded PumpSwap pool was drained | fixture | Pool `7gF9…` held 1 base unit; replaced by two pools chosen by live liquidity (the earlier snapshot was never committed) |
| 38 | Final gate attempt 1: `cargo fmt --check` | code | New tests unformatted; formatted, full gate re-run |
| 39 | **CI for `29cbd72` failed** in `decode_mutations` | repository | `.gitignore` `id*.json` (for key files) hid fixture `idkc3c3K…json`; exempted recorded transactions by path, key files still ignored; fixed in `a1e98be`; local gate now checks no fixture is ignored |

---

## 4. Acceptance criteria status

Criteria verbatim from [13-plan.md](../13-plan.md) Phase 2, per adapter.

| # | Criterion | pump.fun | PumpSwap | CPMM | AMM v4 | Evidence |
|---|---|---|---|---|---|---|
| 1 | ≥ 50 recorded mainnet transactions decode correctly, including a migration ✅ and a failed swap | met | met | met¹ | met¹ | §3.1 counts; `recorded_migrations_decode_on_both_sides` (8); failure tables in each corpus test |
| 2 | Quote equals actual on-chain output to the base unit on ≥ 50 recorded swaps | met (101) | met (260) | met (183) | met (193) | `every_recorded_*_reconstructs_to_the_base_unit`, 0 mismatches |
| 3 | `build_swap` output executes in LiteSVM ✅ and yields the quoted amount | met | met | met | met | `*_litesvm.rs`: every built instruction kind above, buys and sells, exact `(paid, received)` |
| 4 | A stale quote fails on-chain via the guard instead of filling badly | met (6002) | met (6004) | met (6005) | met (30) | `*stale_quote*` tests; trader balance unchanged |
| 5 | Fuzzed account data produces errors, zero panics | met | met | met | met | `hostile_bytes_never_panic`, `discriminator_prefixed_garbage_never_panics` / `corrupting_one_amm_byte_never_panics`, `arbitrary_bytes_never_panic`, `arbitrary_mint_bytes_never_panic`, `decode_mutations` |
| 6 | Computed lock set matches what the executed transaction actually wrote | partial² | partial² | partial² | partial² | `undeclared_writes` empty in every execution test |
| 7 | Known program errors map to `FailureClass`, verified from real failures | partial³ | partial³ | partial³ | partial³ | §3.1 failure tables |
| 8 | Devnet buy and sell round trip completes ✅ | **not met** | **not met** | **not met** | **not met** | Operator decision 10: no signing in Phase 2 |
| 9 | Token-2022 fee mints quote net of fee ✅; hook/non-transferable/pausable mints are blocked | met | met | met | n/a⁴ | CPMM: 225 transfer-fee events exact; `token-safety` blocking tests; 73 blocked CPMM swaps; `blocked_tokens_and_untradable_pools_are_refused` |

¹ Raydium pools are not a migration destination for pump.fun; no migration
applies. Both corpora include failed swaps.
² Proven in one direction: every account written was declared writable. Not
proven: that every declared-writable account is written (the program
requires some writable accounts it may not change, e.g. an AMM v4 account
whose only write is an unchanged `recent_epoch`).
³ Every program-attributed failure recorded maps to a named code and class.
Codes that never occurred in the corpus are mapped from the IDL or source
only.
⁴ AMM v4 trades only through the legacy SPL Token program.

---

## 5. Known limitations

**Unproven assumptions**

1. **Yellowstone → `ChainTransaction` does not exist.** Adapters are proven on
   RPC-sourced transactions only. The protobuf carries everything needed
   (including v1 config), but errors arrive as bincode and need full
   instruction/transaction error tables. Needed before live ingest can feed
   adapters.
2. **PumpSwap `pool_v2` rule is inferred**, not read from source: WSOL-base
   pools omit it (127/127), others pass it (131/133, and the other two show
   omission is also accepted). Both forms execute in LiteSVM. A pool type the
   rule does not describe would fail on chain, not silently.
3. **Boosts**: one recorded `boost_buy_and_burn`. It reconstructs exactly, but
   one sample is thin.
4. **Mayhem agent trades** (14 recorded, all by one signer through
   `MAyhSmzX…`) are fee-free and privileged; there is no published pricing, so
   they are decoded and balance-checked but not quotable.
5. **Legacy pump `buy`** past real reserves: the builder emits `buy_v2`, which
   refuses (6021, proven). Whether legacy `buy` caps instead is unverified;
   the corpus contains no such trade.
6. **Rent for accounts a trade creates** (creator vault, volume accumulators)
   is not in the quote. The execution tests account for it separately.
7. **Snapshot completion.** Tests create empty fee-recipient and creator-vault
   token accounts that rotate out of recorded snapshots; the program's seed
   constraints still check their addresses. One account per pump token-quoted
   test (the buyback quote ATA) is completed the same way.
8. **Error-code coverage** is limited to codes seen in the 624 failed recorded
   transactions (§4 criterion 7).
9. **Lock sets** are proven not to under-declare; over-declaration is not
   measured (§4 criterion 6).
10. **LiteSVM is not the validator.** Rent (5 080 lamports/byte) and the clock
    are set to mainnet-like values; compute budgets, fee markets and
    concurrency are not represented.
11. **Fixture freshness.** Protocols change; the corpus is from slots
    447.34M–447.70M. The fail-closed decoding (ADR-029) is the defence;
    periodic re-recording is not automated.
12. **CPMM `swap_base_output` and AMM v4 `swap_base_out`** have 2 and 3
    recorded swaps respectively; exactness on those rests on few samples plus
    one execution test each.

**Deferred**

- Devnet round trip (criterion 8) — to the first phase that permits signing.
- Criterion 4 of Phase 1 (live one-hour keepalive soak) remains a live-smoke
  item, as agreed.
- Yellowstone provider and conversion — see item 1.

---

## 6. Security review

- **Key exposure.** No key material exists in Phase 2 code or fixtures.
  LiteSVM transactions carry zero signatures with verification off.
  `solana-keypair` / `solana-signer` were removed from the workspace. A new
  vocabulary rule fails CI if `Keypair`, `solana_signer`, `sendTransaction`,
  `sendBundle`, `ureq`, `reqwest` or `TcpStream` appears in adapters,
  chain-tx, token-safety or the conformance crate (negative control run:
  a `Keypair` literal in `adapters/src/math.rs` failed the check).
- **Signer boundary.** Untouched. New rule: adapters, chain-tx and
  token-safety may not reach signer, execution, strategy, risk, bus, ingest
  or the recorder (negative control: adding `tool-signer` to `tool-adapters`
  failed the check). Chain-tx and token-safety may not reach adapters.
- **Test-only crates.** `tool-fixture-recorder` and
  `tool-adapter-conformance` join `TEST_ONLY_CRATES`.
- **Dependency rules**: `xtask check` passed — 57 internal edges, 90 files.
- **Input validation.** Every decoder is bounds-checked and fuzzed (§4
  criterion 5); unknown layouts and unrecognised trade instructions are
  errors, not guesses (ADR-029); unknown Token-2022 extensions block trading.
- **Fixtures** are public chain data. Provenance and hashes are checked on
  every test run (ADR-031). The `.gitignore` key-file rule was narrowed only
  for recorded transaction paths, and still ignores `id*.json` elsewhere
  (checked).

**Correctness checklist ([13-plan.md](../13-plan.md) §12).**
Race conditions: not applicable; adapters are pure. Signing: none. Stale
blockhash: not applicable. **Account locks**: lock sets derived from the
built instructions and checked against executed writes. **Failed
transactions**: never produce observations (mutation test); failures
classified per program. Duplicate execution: not applicable. PnL accounting:
not applicable; fee breakdowns are exact where the quote is.

---

## 7. Performance and storage

Latency: **not applicable** this phase. No latency claims are made; public RPC
timings are not evidence (operator decision 3).

Storage (`cargo run -p xtask -- storage`; host drive is the real ceiling):

| | Host `C:` free | Build dir (WSL) | Fixtures |
|---|---|---|---|
| Phase 2 start | 33.4 GiB | 2.2 GiB | — |
| Phase 2 end | 27.9 GiB | 11.5 GiB | 36.8 MiB (1 968 files; the 5 program dumps are 4.5 MB) |

Floors: warn < 15 GiB, refuse < 8 GiB — **not crossed**. The drop is almost
entirely the build directory: LiteSVM and the Solana runtime, built twice
(with and without `RUSTFLAGS=-D warnings`), plus clippy and docs. It lives in
WSL's virtual disk, which does **not** return deleted space to Windows
without compaction (`wsl --shutdown`, then compacting `ext4.vhdx`); I did not
do that. CI time grew with the runtime build (first run ~6 minutes).

---

## 8. Next-phase prerequisites

1. **Your review and approval of Phase 2.** Phase 3 has not been started.
2. **Decisions needed**
   - Whether Phase 3 permits devnet signing (to close criterion 8), and with
     what key-handling constraints.
   - Whether to build the Yellowstone → `ChainTransaction` conversion before
     the pipeline work, or when a provider is chosen.
   - Whether over-declared lock-set accounts (criterion 6, other direction)
     must be measured before execution work relies on lock sets.
3. **Housekeeping**: consider compacting the WSL virtual disk before Phase 3
   builds add more runtime crates.

---

## 9. CI

| Commit | Run | Result |
|---|---|---|
| `29cbd72` | 35180183564 | **failure** — `Tests`: `decode_mutations` could not open `raydium-cpmm/sample/tx/idkc3c3K…json`, hidden by `.gitignore` (§3.2 #39). Formatting and Clippy passed. |
| `a1e98be` | 35198496249 | **success** — Formatting, Clippy, Tests, Doc tests, Architecture rules and Docs build all passed; this is the verified CI result for the Phase 2 code. |
