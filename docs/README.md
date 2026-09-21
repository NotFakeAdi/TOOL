# Architecture documentation

Status: **implemented through Phase 9 as far as this environment allows (2026-09-22)**
— see [phases/03-09-completion.md](phases/03-09-completion.md) for what is
VERIFIED, PARTIAL and UNPROVEN. Live mainnet trading remains gated off.

Operations: [runbook.md](runbook.md) · deployment: [`deploy/README.md`](../deploy/README.md)
· working checkpoint: [BUILD-STATUS.md](BUILD-STATUS.md) · phase reports: [phases/](phases/).

Design claims about external systems were checked against current
documentation on 2026-09-11/12 and are marked ✅ with a source in
[03-providers-and-infra.md](03-providers-and-infra.md).

Repository: `E:\dev\TOOL` (WSL `/mnt/e/dev/TOOL`; moved from `C:\dev\TOOL` on 2026-09-21) → [NotFakeAdi/TOOL](https://github.com/NotFakeAdi/TOOL) (private).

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

## Approved amendments (2026-09-12) → where each is addressed

| Requirement | Where |
|---|---|
| 1. Keep the single-process hot path | [ARCHITECTURE.md](ARCHITECTURE.md) §2–§4, ADR-002 — unchanged |
| 2. Keep crate dependency enforcement; strategies emit intents only | [ARCHITECTURE.md](ARCHITECTURE.md) §5.1, [16-strategy-framework.md](16-strategy-framework.md) §1 |
| 3. Keep signer-side revalidation as a hard boundary | [06-keys-and-signing.md](06-keys-and-signing.md) §3 — unchanged |
| 4. Keep intent IDs, pre-signing WAL, reservations, no re-sign before expiry | [05-tx-lifecycle.md](05-tx-lifecycle.md) §3–§5 — unchanged |
| 5. Postgres as system of record, no Redis without a measured need | ADR-011 — unchanged |
| 6. Policy-driven bundling and tipping | **[14-execution-abstraction.md](14-execution-abstraction.md)** (new), ADR-021 |
| 7. DataSource ready for ShredStream without changing strategies | **[15-ingest-and-event-model.md](15-ingest-and-event-model.md)** (new), ADR-022 |
| 8. Framework supports seven strategy families | **[16-strategy-framework.md](16-strategy-framework.md)** (new), ADR-023 |
| 9. Arbitrage interfaces reserved, not implemented | [16-strategy-framework.md](16-strategy-framework.md) §4, ADR-024 |
| 10. Reserved modules for intel, graph, scanning, backtest, alerts, analytics | **[17-reserved-modules.md](17-reserved-modules.md)** (new), ADR-025 |
| 11. Protocol knowledge only in adapters; same adapter order | [04-protocol-adapters.md](04-protocol-adapters.md) — unchanged |
| 12. Paper, replay, devnet/testnet, mainnet-safe simulation as gates | [10-testing.md](10-testing.md) — unchanged |
| 13. Resolve the three environment choices | **[18-environment.md](18-environment.md)** (new), ADR-026 |
| 14. No Phase 1+ until Phase 0 passes | [13-plan.md](13-plan.md) Phase 0 |
| 15. Eight-section report at the end of every phase | **[19-phase-reporting.md](19-phase-reporting.md)** (new) |
| 16. FeePolicy format-agnostic; no v0 CU-price assumptions outside it | [14-execution-abstraction.md](14-execution-abstraction.md) §6, ADR-027, [07-risk.md](07-risk.md) §3 |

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
7. **No production-readiness claim** until the stated acceptance criteria have
   been demonstrated, in a report that also lists what was not run
   ([19-phase-reporting.md](19-phase-reporting.md)).
