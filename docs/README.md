# Architecture documentation

Status: **design gate — no implementation has started.** Last updated 2026-09-12.

Nothing here has been executed. Claims about external systems were checked
against current documentation on 2026-09-11/12 and are marked ✅ with a source
in [03-providers-and-infra.md](03-providers-and-infra.md). Anything unverified
is marked ⚠️ and carries the step that will verify it.

## Required review items → where they live

| # | Item | Document |
|---|------|----------|
| 1 | System architecture and service boundaries | [ARCHITECTURE.md](ARCHITECTURE.md) §2–§4 |
| 2 | Repository / module structure | [ARCHITECTURE.md](ARCHITECTURE.md) §5 |
| 3 | Data-flow diagrams (6) | [02-dataflows.md](02-dataflows.md) |
| 4 | External dependency / provider list | [03-providers-and-infra.md](03-providers-and-infra.md) §1–§2 |
| 5 | RPC, Yellowstone, Jito, DB, cache, infra, monitoring requirements | [03-providers-and-infra.md](03-providers-and-infra.md) §3–§8 |
| 6 | Protocol adapter interface + initial adapters | [04-protocol-adapters.md](04-protocol-adapters.md) |
| 7 | Transaction lifecycle / state machine | [05-tx-lifecycle.md](05-tx-lifecycle.md) §1–§3 |
| 8 | Wallet / signing / key management | [06-keys-and-signing.md](06-keys-and-signing.md) |
| 9 | Risk architecture and hard safety limits | [07-risk.md](07-risk.md) |
| 10 | Database schema and event model | [08-data-model.md](08-data-model.md) |
| 11 | API architecture | [09-api-and-dashboard.md](09-api-and-dashboard.md) §1–§5 |
| 12 | Dashboard architecture | [09-api-and-dashboard.md](09-api-and-dashboard.md) §6–§9 |
| 13 | Testing strategy (mocked, local validator, devnet, mainnet-safe) | [10-testing.md](10-testing.md) |
| 14 | Latency-sensitive components and bottlenecks | [11-latency.md](11-latency.md) |
| 15 | Failure / retry / idempotency strategy | [05-tx-lifecycle.md](05-tx-lifecycle.md) §4–§7 |
| 16 | Security threat model | [12-threat-model.md](12-threat-model.md) |
| 17 | Phased plan with acceptance criteria | [13-plan.md](13-plan.md) |
| — | Every decision, why, and what was rejected | [decisions.md](decisions.md) |

## Rules this design is held to

1. **No strategy bypasses the pipeline.** Risk → validation → signing →
   execution is the only route to the chain, enforced by crate dependency
   rules ([ARCHITECTURE.md](ARCHITECTURE.md) §5.1), not by convention.
2. **No plaintext private key** in the dashboard, API, logs, database,
   strategy code, environment variables, or error messages
   ([06-keys-and-signing.md](06-keys-and-signing.md)).
3. **Paper/dry-run and devnet come before real money**
   ([10-testing.md](10-testing.md) §7, [13-plan.md](13-plan.md) Phase 5–6).
4. **No mock labelled as production.** Test doubles live in `testkit` and are
   compiled out of release binaries. An unimplemented path is
   `unimplemented!()` or a typed `NotSupported` error — never a silent
   fallback, a hardcoded number, or an empty success.
5. **No fabricated data on screen.** Unknown is rendered as unknown, never as
   0 ([09-api-and-dashboard.md](09-api-and-dashboard.md) §9).
6. **Verify, don't assume.** Every external interface is checked against its
   current documentation before code is written against it, and re-checked
   when a decode-failure alarm fires.
