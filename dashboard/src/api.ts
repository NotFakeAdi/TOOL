// API access. The bearer token lives in sessionStorage for the tab's life
// only, and is sent to this origin only.

import type { EngineStatus, TokenView, WalletIntelView } from "./types.ts";

const KEY = "tool.token";

export function token(): string | null {
  try {
    return sessionStorage.getItem(KEY);
  } catch {
    return null;
  }
}

export function setToken(value: string | null): void {
  try {
    if (value) sessionStorage.setItem(KEY, value);
    else sessionStorage.removeItem(KEY);
  } catch {
    // Storage blocked: the token lives only in memory for this page load.
  }
}

export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const headers = new Headers(init.headers);
  const t = token();
  if (t) headers.set("authorization", `Bearer ${t}`);
  const res = await fetch(path, { ...init, headers, credentials: "same-origin" });
  const text = await res.text();
  let body: unknown = null;
  try {
    body = text ? JSON.parse(text) : null;
  } catch {
    body = null;
  }
  if (!res.ok) {
    const message = body && typeof body === "object" && "error" in body ? String((body as { error: unknown }).error) : `HTTP ${res.status}`;
    throw new ApiError(res.status, message);
  }
  return body as T;
}

export const engines = () => request<{ id: string; status_age_ms: number | null }[]>("/api/engines");
export const status = (engine: string) => request<EngineStatus>(`/api/engines/${encodeURIComponent(engine)}/status`);
export const tokenIntel = (engine: string, mint: string) => request<TokenView>(`/api/engines/${encodeURIComponent(engine)}/token/${encodeURIComponent(mint)}`);
export const walletIntel = (engine: string, address: string) => request<WalletIntelView>(`/api/engines/${encodeURIComponent(engine)}/wallet/${encodeURIComponent(address)}`);

export function command(engine: string, body: Record<string, unknown>): Promise<{ ok: boolean; message: string }> {
  return request(`/api/engines/${encodeURIComponent(engine)}/commands`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
}
