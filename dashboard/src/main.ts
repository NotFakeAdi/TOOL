// The dashboard shell: navigation, polling, pages and operator commands.

import * as api from "./api.ts";
import { el, page, table } from "./dom.ts";
import { short, sol } from "./format.ts";
import * as m from "./models.ts";
import type { EngineStatus } from "./types.ts";

const MODES = ["off", "paper", "simulate", "live"] as const;

interface State {
  engine: string | null;
  status: EngineStatus | null;
  error: string | null;
  age: number | null;
}

const state: State = { engine: null, status: null, error: null, age: null };

function current(): m.PageId {
  const id = location.hash.slice(1);
  return (m.PAGES.find(([p]) => p === id)?.[0] ?? "overview") as m.PageId;
}

function notice(text: string, tone: "ok" | "bad"): void {
  const box = document.getElementById("notice");
  if (!box) return;
  box.textContent = text;
  box.className = `notice ${tone}`;
}

async function send(body: Record<string, unknown>, confirmText: string): Promise<void> {
  if (!state.engine) return;
  if (!confirm(confirmText)) return;
  try {
    const r = await api.command(state.engine, body);
    notice(`${r.ok ? "Accepted" : "Refused"}: ${r.message}`, r.ok ? "ok" : "bad");
  } catch (e) {
    notice(e instanceof Error ? e.message : String(e), "bad");
  }
  await refresh();
}

function button(label: string, onClick: () => void, danger = false): HTMLButtonElement {
  const b = el("button", { type: "button", class: danger ? "danger" : "" }, label);
  b.addEventListener("click", onClick);
  return b;
}

function strategyControls(s: EngineStatus, kinds: string[]): HTMLElement {
  const box = el("section", { class: "controls" }, el("h3", {}, "Controls"));
  for (const x of s.strategies.filter((v) => kinds.includes(v.kind))) {
    const row = el("div", { class: "row" }, el("strong", {}, `${x.id} (${x.effective})`));
    for (const mode of MODES) {
      row.append(button(`Set ${mode}`, () => void send({ command: "set_mode", strategy: x.id, mode }, `Set ${x.id} to ${mode}? Modes above the configured ${x.configured} are refused by the engine.`)));
    }
    row.append(button("Kill strategy", () => void send({ command: "kill", scope: { kind: "strategy", id: x.id } }, `Engage the kill switch for ${x.id}? Clearing it requires a restart.`), true));
    box.append(row);
  }
  return box;
}

function lookup(kind: "token" | "wallet"): HTMLElement {
  const input = el("input", { type: "text", placeholder: kind === "token" ? "Mint address" : "Wallet address", maxlength: "64", "aria-label": "Address" });
  const out = el("div");
  const form = el("form", { class: "row" }, input, el("button", { type: "submit" }, "Look up"));
  form.addEventListener("submit", (ev) => {
    ev.preventDefault();
    const key = input.value.trim();
    if (!state.engine || !key) return;
    out.textContent = "Loading…";
    const engine = state.engine;
    void (async () => {
      try {
        const view = kind === "token" ? m.token(await api.tokenIntel(engine, key)) : m.wallet(await api.walletIntel(engine, key));
        out.replaceChildren(page(view));
      } catch (e) {
        out.textContent = e instanceof api.ApiError && e.status === 404 ? "Nothing observed for this address." : e instanceof Error ? e.message : String(e);
      }
    })();
  });
  return el("div", {}, form, out);
}

function render(): void {
  const main = document.getElementById("main");
  if (!main) return;
  const nav = document.getElementById("nav");
  if (nav) {
    nav.replaceChildren(
      ...m.PAGES.map(([id, label]) => el("a", { href: `#${id}`, class: id === current() ? "active" : "" }, label)),
    );
  }
  const head = document.getElementById("freshness");
  if (head) head.textContent = state.age === null ? "no status" : `status ${state.age} ms old`;
  if (!api.token()) {
    main.replaceChildren(loginForm());
    return;
  }
  const s = state.status;
  if (!s) {
    main.replaceChildren(el("p", { class: "empty" }, state.error ?? "Waiting for engine status…"));
    return;
  }
  const id = current();
  let view: HTMLElement;
  switch (id) {
    case "overview": {
      view = page(m.overview(s));
      view.append(
        el(
          "section",
          { class: "controls" },
          el("h3", {}, "Engine controls"),
          el(
            "div",
            { class: "row" },
            button("Pause entries", () => void send({ command: "pause" }, "Pause all entries? Exits continue.")),
            button("Resume", () => void send({ command: "resume" }, "Resume entries after a pause?")),
            button("Flatten all positions", () => void send({ command: "flatten", wallet: null }, "Request exits for every open position, live and paper? Queued entries are dropped; each exit still passes risk."), true),
            button("GLOBAL KILL", () => void send({ command: "kill", scope: { kind: "global" } }, "Engage the global kill switch? Trading stops and it cannot be cleared remotely."), true),
          ),
        ),
      );
      break;
    }
    case "market":
      view = page(m.market(s));
      break;
    case "launches":
      view = page(m.launches(s));
      break;
    case "sniper":
      view = page(m.strategiesOf(s, "Sniper", "Sniper controls"));
      view.append(strategyControls(s, ["Sniper"]));
      break;
    case "positions":
      view = page(m.positions(s));
      break;
    case "attempts":
      view = el("div", {}, el("h2", {}, "Orders & attempts"), table(m.attempts(s)));
      break;
    case "bundles":
      view = el(
        "div",
        {},
        el("h2", {}, "Bundles"),
        table(m.attempts(s, (a) => a.route === "jito-bundle")),
        el("p", { class: "note" }, "Bundles are all-or-nothing; a partially landed bundle is an anomaly and halts its wallet."),
      );
      break;
    case "wallets": {
      view = el(
        "div",
        {},
        el("h2", {}, "Wallets"),
        table({
          columns: ["Id", "Label", "Address", "Health", "In flight", "Queued", "Live SOL", "Paper SOL", "Reserved"],
          rows: s.wallets.map((w) => [String(w.id), w.label, short(w.address), w.health, w.inflight ?? "none", String(w.queued), sol(w.live_sol), sol(w.paper_sol), sol(w.exposure)]),
          empty: "No wallets loaded.",
        }),
      );
      const controls = el("section", { class: "controls" }, el("h3", {}, "Wallet controls"));
      for (const w of s.wallets) {
        controls.append(
          el(
            "div",
            { class: "row" },
            el("strong", {}, w.label),
            button("Flatten", () => void send({ command: "flatten", wallet: w.id }, `Request exits for ${w.label}?`)),
            button("Kill wallet", () => void send({ command: "kill", scope: { kind: "wallet", id: w.id } }, `Engage the kill switch for ${w.label}?`), true),
          ),
        );
      }
      view.append(controls);
      break;
    }
    case "copy":
      view = page(m.strategiesOf(s, "CopyTrade", "Copy trading"));
      view.append(strategyControls(s, ["CopyTrade"]));
      break;
    case "token":
      view = el("div", {}, el("h2", {}, "Token intel"), lookup("token"));
      break;
    case "wallet-intel":
      view = el("div", {}, el("h2", {}, "Wallet intel"), lookup("wallet"));
      break;
    case "pnl":
      view = page(m.pnl(s));
      break;
    case "analytics":
      view = page(m.analytics(s));
      break;
    case "risk": {
      view = el("div", {}, el("h2", {}, "Risk & limits"), table({ columns: ["Limit", "Value"], rows: s.limits.map(([k, v]) => [k, v]), empty: "" }));
      const form = el("form", { class: "row" });
      const select = el("select", { "aria-label": "Limit" }, ...["max_notional_per_tx", "max_total_exposure", "max_fee_per_tx", "max_tip_per_tx", "daily_loss_stop", "max_open_positions"].map((k) => el("option", { value: k }, k)));
      const value = el("input", { type: "number", min: "0", step: "1", "aria-label": "New value" });
      form.append(select, value, el("button", { type: "submit" }, "Lower limit"));
      form.addEventListener("submit", (ev) => {
        ev.preventDefault();
        const body: Record<string, unknown> = { command: "reduce_limits", max_notional_per_tx: null, max_total_exposure: null, max_fee_per_tx: null, max_tip_per_tx: null, daily_loss_stop: null, max_open_positions: null };
        const n = Number.parseInt(value.value, 10);
        if (!Number.isSafeInteger(n) || n < 0) return notice("Enter a whole number.", "bad");
        body[select.value] = n;
        void send(body, `Lower ${select.value} to ${n}? Raising limits is local configuration only.`);
      });
      view.append(el("section", { class: "controls" }, el("h3", {}, "Lower a limit"), form));
      break;
    }
    case "alerts":
      view = el(
        "div",
        {},
        el("h2", {}, "Alerts"),
        table({ columns: ["Firing"], rows: s.alerts_firing.map((a) => [a]), empty: "Nothing firing." }),
        table({ columns: ["Transitions"], rows: s.alerts_history.map((a) => [a]), empty: "No transitions." }),
      );
      break;
    case "health":
      view = page(m.health(s));
      view.append(el("details", {}, el("summary", {}, "Prometheus exposition"), el("pre", {}, s.metrics)));
      break;
    case "logs":
      view = el("div", {}, el("h2", {}, "Logs & events"), table({ columns: ["Slot", "Level", "Message"], rows: s.log.map((l) => [String(l.slot), l.level, l.message]), empty: "No log entries." }));
      break;
    case "config":
      view = el(
        "div",
        {},
        el("h2", {}, "Configuration"),
        table({ columns: ["Key", "Value"], rows: s.config.map(([k, v]) => [k, v]), empty: "No summary published." }),
        table({ columns: ["When", "Actor", "Command", "Result"], rows: s.audit.map((a) => [new Date(a.unix * 1000).toISOString(), a.actor, JSON.stringify(a.command), a.result]), empty: "No commands audited." }, "Audit"),
        el("p", { class: "note" }, "The summary contains no secrets and no key locations. Configuration is changed locally, never from here."),
      );
      break;
  }
  main.replaceChildren(view);
}

function loginForm(): HTMLElement {
  const input = el("input", { type: "password", placeholder: "API token", autocomplete: "off", "aria-label": "API token" });
  const form = el("form", { class: "row" }, input, el("button", { type: "submit" }, "Sign in"));
  form.addEventListener("submit", (ev) => {
    ev.preventDefault();
    api.setToken(input.value.trim() || null);
    void start();
  });
  return el("div", {}, el("h2", {}, "Sign in"), form);
}

async function refresh(): Promise<void> {
  if (!state.engine || !api.token()) return;
  const started = performance.now();
  try {
    state.status = await api.status(state.engine);
    state.age = Math.round(performance.now() - started);
    state.error = null;
  } catch (e) {
    if (e instanceof api.ApiError && e.status === 401) api.setToken(null);
    state.error = e instanceof Error ? e.message : String(e);
  }
  render();
}

async function start(): Promise<void> {
  render();
  if (!api.token()) return;
  try {
    const list = await api.engines();
    const select = document.getElementById("engine") as HTMLSelectElement | null;
    if (select) {
      select.replaceChildren(...list.map((e) => el("option", { value: e.id }, e.id)));
      select.onchange = () => {
        state.engine = select.value;
        void refresh();
      };
    }
    state.engine = list[0]?.id ?? null;
    await refresh();
  } catch (e) {
    state.error = e instanceof Error ? e.message : String(e);
    render();
  }
}

window.addEventListener("hashchange", render);
document.getElementById("signout")?.addEventListener("click", () => {
  api.setToken(null);
  state.status = null;
  render();
});
setInterval(() => void refresh(), 2000);
void start();
