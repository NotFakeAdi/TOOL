// Pure view models: status in, tables and cards out. Every page is built
// from these, so what a page claims is testable without a browser.

import { bps, known, metric, short, sol, UNKNOWN } from "./format.ts";
import type { EngineStatus, FeedEntry, PoolRow, TokenView, WalletIntelView } from "./types.ts";

export interface Table {
  columns: string[];
  rows: string[][];
  empty: string;
}

export interface Card {
  label: string;
  value: string;
  tone?: "ok" | "warn" | "bad";
}

export interface Page {
  title: string;
  cards: Card[];
  tables: { caption: string; table: Table }[];
  notes: string[];
}

export const PAGES = [
  ["overview", "Overview"],
  ["market", "Live market"],
  ["launches", "Launch feed"],
  ["sniper", "Sniper controls"],
  ["positions", "Positions"],
  ["attempts", "Orders & attempts"],
  ["bundles", "Bundles"],
  ["wallets", "Wallets"],
  ["copy", "Copy trading"],
  ["token", "Token intel"],
  ["wallet-intel", "Wallet intel"],
  ["pnl", "PnL"],
  ["analytics", "Execution analytics"],
  ["risk", "Risk & limits"],
  ["alerts", "Alerts"],
  ["health", "System health"],
  ["logs", "Logs & events"],
  ["config", "Configuration"],
] as const;

export type PageId = (typeof PAGES)[number][0];

function pairs(caption: string, rows: [string, string][], empty: string) {
  return { caption, table: { columns: ["Name", "Value"], rows: rows.map(([k, v]) => [k, v]), empty } };
}

function poolTable(pools: PoolRow[]): Table {
  return {
    columns: ["Pool", "Protocol", "Mint", "Quote reserve", "Market cap", "Swaps", "Volume", "Tradable", "Sellable", "Transfer fee", "Token program"],
    rows: pools.map((p) => [
      short(p.pool),
      p.protocol,
      short(p.base_mint),
      sol(p.quote_reserve),
      p.market_cap === null ? UNKNOWN : sol(p.market_cap),
      String(p.swaps),
      sol(p.volume),
      p.tradable ? "yes" : "no",
      p.sellable,
      bps(p.transfer_fee_bps),
      p.token_2022 ? "Token-2022" : "SPL Token",
    ]),
    empty: "No pool has resolved state yet.",
  };
}

function feedTable(entries: FeedEntry[], empty: string): Table {
  return {
    columns: ["Slot", "Kind", "Protocol", "Pool", "Mint", "Actor", "Side", "Base", "Quote"],
    rows: entries.map((e) => [
      String(e.slot),
      e.kind,
      e.protocol,
      short(e.pool),
      short(e.mint),
      short(e.actor),
      known(e.side),
      known(e.base),
      e.quote === null ? UNKNOWN : String(e.quote),
    ]),
    empty,
  };
}

export function overview(s: EngineStatus): Page {
  const killTone = s.kill === "Armed" ? "ok" : "bad";
  return {
    title: "Overview",
    cards: [
      { label: "Engine", value: s.engine_id },
      { label: "Cluster", value: s.cluster },
      { label: "Slot", value: String(s.slot) },
      { label: "Stream lag (slots)", value: known(s.stream_lag_slots), tone: s.stream_lag_slots === null ? "warn" : s.stream_lag_slots > 10 ? "bad" : "ok" },
      { label: "Kill switch", value: s.kill, tone: killTone },
      { label: "Live gate", value: s.live_gate === null ? "open" : `closed: ${s.live_gate}`, tone: s.live_gate === null ? "warn" : "ok" },
      { label: "Open reservations", value: String(s.open_reservations) },
      { label: "Reserved exposure", value: sol(s.total_exposure) },
      { label: "Alerts firing", value: String(s.alerts_firing.length), tone: s.alerts_firing.length ? "bad" : "ok" },
      { label: "Live net realized", value: sol(s.live_pnl.net_realized) },
      { label: "Paper net realized (estimated costs)", value: sol(s.paper_pnl.net_realized) },
    ],
    tables: [
      {
        caption: "Strategies",
        table: {
          columns: ["Id", "Family", "Configured", "Effective", "Wallets"],
          rows: s.strategies.map((x) => [x.id, x.kind, x.configured, x.effective, x.wallets.join(", ")]),
          empty: "No strategies configured.",
        },
      },
    ],
    notes: [],
  };
}

export function market(s: EngineStatus): Page {
  return {
    title: "Live market",
    cards: [
      { label: "Registered pools", value: String(s.pools) },
      { label: "Active pools without state", value: String(s.unresolved_pools), tone: s.unresolved_pools ? "warn" : "ok" },
    ],
    tables: [
      { caption: "Most active pools (window)", table: poolTable(s.top_pools) },
      { caption: "Recent swaps", table: feedTable(s.feed.filter((f) => f.kind === "swap"), "No swaps observed yet.") },
    ],
    notes: ["Amounts are raw base units as decoded from chain; reserves and caps are from resolved account state at its slot."],
  };
}

export function launches(s: EngineStatus): Page {
  return { title: "Launch feed", cards: [], tables: [{ caption: "Pools created", table: feedTable(s.launches, "No launches observed yet.") }], notes: [] };
}

export function strategiesOf(s: EngineStatus, kind: string, title: string): Page {
  const matching = s.strategies.filter((x) => x.kind === kind);
  return {
    title,
    cards: [],
    tables: matching.map((x) => pairs(`${x.id} — ${x.effective} (configured ${x.configured})`, x.diagnostics, "No diagnostics yet.")),
    notes: matching.length ? [] : [`No ${kind} strategy is configured.`],
  };
}

export function positions(s: EngineStatus): Page {
  const table = (rows: [string, string, string][]) => ({
    columns: ["Mint", "Units (raw)", "Cost basis"],
    rows: rows.map(([m, u, c]) => [short(m), u, sol(c)]),
    empty: "No open positions.",
  });
  return {
    title: "Positions",
    cards: [],
    tables: [
      { caption: "Live positions", table: table(s.live_pnl.unpriced) },
      { caption: "Paper positions", table: table(s.paper_pnl.unpriced) },
    ],
    notes: ["Positions are listed without a mark: no price feed values them, so unrealized PnL is not shown rather than shown as zero."],
  };
}

export function attempts(s: EngineStatus, filter?: (a: EngineStatus["attempts"][number]) => boolean): Table {
  const list = filter ? s.attempts.filter(filter) : s.attempts;
  return {
    columns: ["Slot", "Strategy", "Wallet", "Mode", "Route", "Legs", "Outcome", "Fee", "Tip", "Attempt", "Signature"],
    rows: list.map((a) => [String(a.slot), a.strategy, String(a.wallet), a.mode, a.route, String(a.legs), a.outcome, sol(a.fee), sol(a.tip), String(a.attempt), short(a.signature)]),
    empty: "No attempts yet.",
  };
}

export function pnl(s: EngineStatus): Page {
  const rows = (p: EngineStatus["live_pnl"]): [string, string][] => [
    ["Realized trade PnL", sol(p.realized)],
    ["Fees (base + priority)", sol(p.fees)],
    ["Tips", sol(p.tips)],
    ["Token-2022 transfer fees", sol(p.transfer_fees)],
    ["Rent deposited (refundable)", sol(p.rent_deposited)],
    ["Net realized", sol(p.net_realized)],
    ["Unpriced open positions", String(p.unpriced.length)],
  ];
  return {
    title: "PnL",
    cards: [],
    tables: [pairs("Live (chain truth)", rows(s.live_pnl), ""), pairs("Paper (quoted fills, estimated costs)", rows(s.paper_pnl), "")],
    notes: [],
  };
}

export function analytics(s: EngineStatus): Page {
  return {
    title: "Execution analytics",
    cards: [],
    tables: [
      {
        caption: "By route",
        table: {
          columns: ["Route", "Attempts", "Landed", "Succeeded", "Expired", "Land rate", "Slots to land p50/p95/max", "Sends/attempt", "Fees (ok)", "Tips (ok)", "Wasted on failures"],
          rows: s.analytics.map((r) => [
            r.route,
            String(r.attempts),
            String(r.landed),
            String(r.succeeded),
            String(r.expired),
            bps(r.land_rate_bps),
            r.slots_to_land ? r.slots_to_land.join(" / ") : UNKNOWN,
            (r.sends_per_attempt_x100 / 100).toFixed(2),
            sol(r.fees_succeeded),
            sol(r.tips_succeeded),
            sol(r.wasted_on_failures),
          ]),
          empty: "No live attempt has reached a terminal outcome; no rate is shown rather than a zero.",
        },
      },
    ],
    notes: [],
  };
}

export function health(s: EngineStatus): Page {
  const failureRate = s.decode.transactions === 0 ? null : Math.round((s.decode.failures * 10000) / s.decode.transactions);
  return {
    title: "System health",
    cards: [
      { label: "Transactions decoded", value: String(s.decode.transactions) },
      { label: "Decode failure rate", value: bps(failureRate), tone: failureRate === null ? "warn" : failureRate > 50 ? "bad" : "ok" },
      { label: "Events produced", value: String(s.decode.events) },
      { label: "Journal writable", value: metric(s.metrics, "tool_journal_ok") === "1" ? "yes" : metric(s.metrics, "tool_journal_ok") },
      { label: "Transport errors", value: metric(s.metrics, 'tool_events_total{kind="transport_errors"}') },
      { label: "Drift halts", value: metric(s.metrics, 'tool_events_total{kind="drift_halts"}') },
    ],
    tables: [],
    notes: [],
  };
}

export function token(t: TokenView): Page {
  return {
    title: `Token ${short(t.mint)}`,
    cards: [
      { label: "Creator", value: short(t.creator) },
      { label: "Launched slot", value: known(t.launched_slot) },
      { label: "Observed holders", value: known(t.observed_holders) },
      { label: "Creator prior launches", value: known(t.creator_prior_launches) },
      { label: "…of which migrated", value: known(t.creator_prior_migrations) },
      { label: "Buys / sells observed", value: `${known(t.buys)} / ${known(t.sells)}` },
      { label: "Top-10 share of observed balances", value: t.top_holders ? bps(t.top_holders[1]) : UNKNOWN },
      { label: "Top-10 share of supply (pools excluded)", value: bps(t.top_holders_supply_bps) },
      { label: "Creator share of supply", value: bps(t.creator_supply_bps) },
    ],
    tables: [
      { caption: "Pools", table: poolTable(t.pools) },
      {
        caption: "Top observed holders",
        table: { columns: ["Holder", "Amount (raw)"], rows: (t.top_holders?.[0] ?? []).map(([h, a]) => [short(h), String(a)]), empty: "No balances observed." },
      },
    ],
    notes: ["Counts cover what this engine observed since it started, not the token's life."],
  };
}

export function wallet(w: WalletIntelView): Page {
  return {
    title: `Wallet ${short(w.wallet)}`,
    cards: [
      { label: "Trades observed", value: String(w.trades) },
      { label: "Closed round trips", value: String(w.closed) },
      { label: "Win rate", value: bps(w.win_rate_bps) },
      { label: "Realized PnL", value: sol(w.realized_pnl_lamports) },
      { label: "ROI", value: bps(w.roi_bps) },
      { label: "Mean hold (slots)", value: known(w.mean_hold_slots) },
      { label: "Class (inferred)", value: w.class },
      { label: "Cluster (inferred)", value: known(w.cluster) },
      { label: "Median entry market cap", value: w.median_entry_market_cap === null ? UNKNOWN : sol(w.median_entry_market_cap) },
    ],
    tables: [
      { caption: "Protocols", table: { columns: ["Protocol", "Trades"], rows: w.protocols.map(([p, n]) => [p, String(n)]), empty: "None." } },
      { caption: "Observed funding", table: { columns: ["From", "Amount", "Slot"], rows: w.funded_by.map(([f, a, sl]) => [short(f), sol(a), String(sl)]), empty: "No funding transfers observed." } },
    ],
    notes: ["Funding edges are observed on chain; clusters and classes are inferred from them by stated rules."],
  };
}
