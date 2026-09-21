# API and dashboard architecture

The API is the only way in from outside, and the strongest thing it can do is
make the system trade less (ADR-013, [06-keys-and-signing.md](06-keys-and-signing.md) §5).

---

## 0. As built

Sections 1–6 are the Phase 0 design. This is what was implemented:

| Design | As built |
|---|---|
| Node + Fastify, TypeScript | Rust, Axum on tokio: `crates/api`, binary `tool-api` |
| Postgres read models, SSE stream | the engine publishes status snapshots on the bus (NATS, or in-process); the API keeps the latest per engine; the dashboard polls. No Postgres, no SSE |
| `/v1/...` routes | `GET /api/health` (no auth), `GET /api/engines`, `GET /api/engines/{id}/status`, `POST /api/engines/{id}/commands`, `GET /api/engines/{id}/token/{mint}`, `GET /api/engines/{id}/wallet/{address}`; `/` and static paths serve the dashboard |
| Next.js 16 dashboard | static TypeScript single-page app (`dashboard/`, compiled with `tsc`, no framework, no runtime dependencies), served by the API from the same origin |
| `Idempotency-Key` on control | not implemented (below) |

**Commands and retries.** The API reads no `Idempotency-Key` header. It
gives each command a server-side correlation id, used only to match the
engine's reply; audits every command it forwards or rate-limits, with
the engine's result; and limits each operator to `commands_per_minute`. A retried or
double-clicked command runs again. That is safe because every command is
idempotent in effect: `pause`, `resume`, `kill`, `set_mode` and
`reduce_limits` set state, so a second call changes nothing (and
`reduce_limits` refuses any raise); `flatten` skips every position whose
exit is already queued or in flight, so a repeat queues no second exit
(engine test `flatten_exits_every_paper_position_through_the_pipeline_once_and_is_audited`).
A `504` after `command_timeout_ms` means the reply was not seen, not that
the command was not applied: check the status or the audit log before
retrying.

## 1. Shape

- **Runtime** (design; as built see §0): Node, Fastify, TypeScript 7.
- **Transport**: HTTP/JSON for requests, SSE for the live stream.
- **Binding**: localhost on the engine host, reached over a VPN/SSH tunnel.
  Not exposed to the public internet, and not behind "just a password".
- **State**: reads from Postgres replicas of the read models; writes only
  `control.command` to NATS and rows to `audit_log`.

```mermaid
flowchart LR
  D[dashboard] -->|HTTPS over tunnel| A[api]
  A -->|SQL read| P[(Postgres)]
  A -->|ControlCommand| N[(NATS)]
  N --> E[engine]
  E -->|control.ack, events| N
  N --> A
  A -->|SSE| D
```

---

## 2. Authentication and authorization

| Stage | Mechanism |
|---|---|
| Phase 8 (single operator) | A long random bearer token in an OS keychain / secrets file, compared in constant time; TLS via the tunnel |
| Later | Session cookies with WebAuthn, if more than one person ever uses it |
| Every mutating request | Requires a second factor of intent: an explicit `confirm` field naming the exact target (e.g. `"confirm":"live:sniper"`) |
| Roles | `viewer` (read), `operator` (pause, lower limits, flatten), `admin` (raise limits, enable live) |

Rate limiting on all mutating endpoints. Every request is logged to
`audit_log` with actor, action, payload and result — including failures.

---

## 3. Endpoints

**Read**

| Method | Path | Returns |
|---|---|---|
| GET | `/v1/health` | process states, stream lag, last slot seen, kill-switch state |
| GET | `/v1/positions` | open positions with mark provenance and `null` where unpriced |
| GET | `/v1/pnl?window=` | realized/unrealized, fees, tips, per strategy |
| GET | `/v1/intents?strategy=&state=` | including rejections and their reasons |
| GET | `/v1/attempts/:id` | full lifecycle of one attempt |
| GET | `/v1/wallets` | public keys, balances, reservations, caps |
| GET | `/v1/strategies` | modes, limits, recent performance |
| GET | `/v1/intel/wallets?min_score=` | scores with their explanation components |
| GET | `/v1/risk/limits` | effective limits by scope |
| GET | `/v1/audit?since=` | audit log |

**Control** (design; as built see §0: audited, rate limited, idempotent in
effect, no `Idempotency-Key`)

| Method | Path | Effect |
|---|---|---|
| POST | `/v1/control/kill` | Engage kill switch (global / strategy / wallet) |
| POST | `/v1/control/mode` | Set `off|paper|live` for a strategy |
| POST | `/v1/control/limits` | Change a limit within config maxima |
| POST | `/v1/control/flatten` | Request exits — becomes intents in the pipeline |
| POST | `/v1/control/pause-adapter` | Pause a protocol adapter |

**Stream**

| Method | Path | Returns |
|---|---|---|
| GET | `/v1/stream` | SSE: fills, attempts, alerts, mode changes, heartbeats |

There is deliberately no endpoint that accepts instructions, transactions,
account lists or key material.

---

## 4. Contract and errors

- Request and response bodies validated with zod; unknown fields rejected on
  input.
- Types generated from `proto/` for anything that crosses from the engine, so
  the dashboard cannot drift from what the engine emits.
- Errors: `{ error: { code, message, details? } }` with stable codes. Messages
  never include internal paths, SQL, or key references.
- Every response carries the `as_of_slot` and `as_of_time` of the data, so the
  UI can show staleness rather than implying freshness.

---

## 5. Failure behaviour

| Failure | API behaviour |
|---|---|
| Engine down | Reads still work from Postgres, marked stale; control returns `503` with a clear message; the file-flag kill switch is documented in the UI as the fallback |
| NATS down | Control returns `503` rather than accepting a command it cannot deliver |
| Postgres down | Reads return `503`; no cached "last known" numbers presented as current |

The consistent rule: **never render an unavailable number as a real one.**

---

## 6. Dashboard

- **As built**: a static TypeScript single-page app served by the API
  (§0). The design below (Next.js 16 App Router, Server Components, SSE) was
  not built.
- **Next.js 16 App Router**, Server Components for reads, a thin client layer
  for the live stream.
- **Data path**: server components call the API (never the database directly,
  ADR-013), so authorization lives in one place.
- **Live updates**: one SSE connection, with the reconnect/backoff and a
  visible "connection lost" state.

### 6.1 Pages

| Page | Contents |
|---|---|
| Overview | One-sentence status, kill switch, today's PnL, open positions count, alerts |
| Positions | Per position: size, cost, mark with source, unrealized, time held |
| Activity | Intents and attempts, including rejections, with an outcome filter |
| Strategies | Mode, limits, recent fills, rejection reasons, cost breakdown |
| Wallets | Balances, reservations, caps, exclusivity/lock state |
| Intel | Leader wallets, scores with explanations, clusters |
| Risk | Effective limits, what is currently blocking, kill-switch history |
| Audit | Every control action |

### 6.2 Control UX

Dangerous actions (enable `live`, raise a limit) require typing the target
name to confirm, and show the current value beside the new one. The kill
switch is always visible, one click, no confirmation — stopping should be
easier than starting.

---

## 7. Performance

The dashboard is never in the trading path. It reads replicas and the event
stream; a slow query or a stuck page cannot delay a trade. Heavy aggregations
are precomputed by `ledger` into read models rather than run per page view.

---

## 8. Presentation rules

Three rules from how these screens get read — fast, on a phone, often while a
position is open:

1. **Conclusion first, working underneath.** "Up 0.12 SOL today across 4
   trades; 2 open" *then* the rows. Never a raw event list where a sentence
   plus an aggregate would do.
2. **One meaning per symbol.** If `×` means a multiple of returns on a screen,
   it never also means a count on that screen.
3. **Contrast is checked numerically**, not by eye; no grey-on-grey labels.

## 9. The no-fabrication rule

Unknown is rendered as unknown. A position with no mark shows `—` with an
"unpriced" tag, never `0`. A stale mark shows its age. A failed data fetch
shows an error state, not the last value silently. This is the same rule the
ledger enforces ([08-data-model.md](08-data-model.md) §2) carried to the
screen: **a dashboard that prints invented numbers is worse than one that
prints none.**
