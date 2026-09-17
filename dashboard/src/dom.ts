// DOM helpers. Text only: nothing from the engine is ever parsed as HTML.

import type { Card, Page, Table } from "./models.ts";

export function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  attrs: Record<string, string> = {},
  ...children: (Node | string)[]
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) node.setAttribute(k, v);
  for (const c of children) node.append(typeof c === "string" ? document.createTextNode(c) : c);
  return node;
}

export function table(t: Table, caption?: string): HTMLElement {
  const wrap = el("section", { class: "table" });
  if (caption) wrap.append(el("h3", {}, caption));
  if (t.rows.length === 0) {
    wrap.append(el("p", { class: "empty" }, t.empty));
    return wrap;
  }
  const head = el("tr", {}, ...t.columns.map((c) => el("th", { scope: "col" }, c)));
  const body = el("tbody", {}, ...t.rows.map((r) => el("tr", {}, ...r.map((v) => el("td", {}, v)))));
  wrap.append(el("div", { class: "scroll" }, el("table", {}, el("thead", {}, head), body)));
  return wrap;
}

export function cards(list: Card[]): HTMLElement {
  return el(
    "div",
    { class: "cards" },
    ...list.map((c) => el("div", { class: `card ${c.tone ?? ""}` }, el("span", { class: "label" }, c.label), el("span", { class: "value" }, c.value))),
  );
}

export function page(p: Page): HTMLElement {
  const root = el("div", {}, el("h2", {}, p.title));
  if (p.cards.length) root.append(cards(p.cards));
  for (const t of p.tables) root.append(table(t.table, t.caption));
  for (const n of p.notes) root.append(el("p", { class: "note" }, n));
  return root;
}
