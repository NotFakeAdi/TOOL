import assert from "node:assert/strict";
import { test } from "node:test";

import { bps, metric, short, sol, UNKNOWN } from "../src/format.ts";
import * as m from "../src/models.ts";
import type { EngineStatus } from "../src/types.ts";

test("lamports format exactly, including beyond 2^53, and unknown stays unknown", () => {
  assert.equal(sol(1_500_000_000), "1.500000000 SOL");
  assert.equal(sol("-5000"), "-0.000005000 SOL");
  assert.equal(sol("123456789012345678901"), "123456789012.345678901 SOL");
  assert.equal(sol(null), UNKNOWN);
  assert.equal(sol("not a number"), UNKNOWN);
  assert.equal(bps(6666), "66.66%");
  assert.equal(bps(-50), "-0.50%");
  assert.equal(bps(null), UNKNOWN);
  assert.equal(short("So11111111111111111111111111111111111111112"), "So11…1112");
  assert.equal(metric('a 1\ntool_events_total{kind="x"} 7\n', 'tool_events_total{kind="x"}'), "7");
  assert.equal(metric("", "missing"), UNKNOWN);
});

const pnl = { realized: "0", fees: "0", tips: "0", transfer_fees: "0", rent_deposited: "0", net_realized: "0", unpriced: [] };

function status(): EngineStatus {
  return {
    engine_id: "e1",
    slot: 10,
    stream_lag_slots: null,
    cluster: "devnet",
    live_gate: "not armed",
    kill: "Armed",
    decode: { transactions: 0, failures: 0, events: 0 },
    pools: 0,
    strategies: [{ id: "s", kind: "Sniper", configured: "Paper", effective: "Paper", wallets: [1], diagnostics: [["skip.Stale", "2"]] }],
    wallets: [],
    attempts: [
      { intent: "i", attempt: 0, strategy: "s", wallet: 1, legs: 1, mode: "live", route: "jito-bundle", outcome: "landed_ok", fee: 5000, tip: 1000, slot: 9, signature: "sig" },
      { intent: "j", attempt: 0, strategy: "s", wallet: 1, legs: 1, mode: "paper", route: "none", outcome: "paper_complete", fee: 5000, tip: 0, slot: 8, signature: null },
    ],
    live_pnl: pnl,
    paper_pnl: { ...pnl, unpriced: [["Mint1111111111111111111111111111111111111", "100", "5000"]] },
    limits: [["max_fee_per_tx", "500000"]],
    open_reservations: 0,
    total_exposure: 0,
    alerts_firing: [],
    alerts_history: [],
    log: [],
    audit: [],
    analytics: [],
    metrics: "",
    feed: [],
    launches: [],
    top_pools: [],
    unresolved_pools: 3,
    config: [],
  };
}

test("every page id has a title and the overview reports unmeasured lag as unknown", () => {
  assert.equal(new Set(m.PAGES.map(([id]) => id)).size, 18);
  const o = m.overview(status());
  const lag = o.cards.find((c) => c.label.startsWith("Stream lag"));
  assert.equal(lag?.value, UNKNOWN);
  assert.equal(lag?.tone, "warn");
});

test("analytics without terminal attempts says so instead of showing a zero rate", () => {
  const a = m.analytics(status());
  assert.equal(a.tables[0]?.table.rows.length, 0);
  assert.match(a.tables[0]?.table.empty ?? "", /no rate is shown/);
});

test("bundles filter by route and positions are listed unpriced", () => {
  const bundles = m.attempts(status(), (x) => x.route === "jito-bundle");
  assert.equal(bundles.rows.length, 1);
  assert.equal(bundles.rows[0]?.[4], "jito-bundle");
  const p = m.positions(status());
  assert.equal(p.tables[1]?.table.rows.length, 1);
  assert.match(p.notes[0] ?? "", /not shown rather than shown as zero/);
});

test("strategy pages show diagnostics or say none is configured", () => {
  assert.equal(m.strategiesOf(status(), "Sniper", "Sniper").tables[0]?.table.rows[0]?.[0], "skip.Stale");
  assert.match(m.strategiesOf(status(), "CopyTrade", "Copy").notes[0] ?? "", /No CopyTrade/);
});

test("token and wallet intel keep unknown facts unknown", () => {
  const t = m.token({ mint: "M", creator: null, launched_slot: null, observed_holders: null, creator_prior_launches: null, creator_prior_migrations: null, buys: null, sells: null, top_holders: null, pools: [] });
  assert.ok(t.cards.every((c) => c.value.includes(UNKNOWN)));
  const w = m.wallet({ wallet: "W", trades: 3, closed: 0, wins: 0, realized_pnl_lamports: null, win_rate_bps: null, roi_bps: null, mean_hold_slots: null, last_trade_slot: 5, class: "Undetermined", protocols: [], median_entry_market_cap: null, funded_by: [], cluster: null });
  assert.equal(w.cards.find((c) => c.label === "Realized PnL")?.value, UNKNOWN);
});
