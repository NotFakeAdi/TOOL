// The engine status as `tool_protocol::status::EngineStatus` serializes it.
// Lamport amounts wider than 53 bits arrive as strings and stay strings.

export type Pair = [string, string];

export interface LogEntry {
  slot: number;
  level: string;
  message: string;
}

export interface StrategyView {
  id: string;
  kind: string;
  configured: string;
  effective: string;
  wallets: number[];
  diagnostics: Pair[];
}

export interface WalletView {
  id: number;
  label: string;
  address: string;
  health: string;
  inflight: string | null;
  queued: number;
  live_sol: number | null;
  paper_sol: number | null;
  exposure: number;
}

export interface AttemptView {
  intent: string;
  attempt: number;
  strategy: string;
  wallet: number;
  legs: number;
  mode: string;
  route: string;
  outcome: string;
  fee: number;
  tip: number;
  slot: number;
  signature: string | null;
}

export interface PnlView {
  realized: string;
  fees: string;
  tips: string;
  transfer_fees: string;
  rent_deposited: string;
  net_realized: string;
  unpriced: [string, string, string][];
}

export interface FeedEntry {
  slot: number;
  kind: string;
  protocol: string;
  pool: string | null;
  mint: string | null;
  actor: string | null;
  side: string | null;
  base: number | null;
  quote: number | null;
  signature: string;
}

export interface PoolRow {
  pool: string;
  protocol: string;
  base_mint: string;
  quote_reserve: number;
  base_reserve: number;
  market_cap: string | null;
  swaps: number;
  volume: string;
  tradable: boolean;
  sellable: string;
  transfer_fee_bps: number | null;
  token_2022: boolean;
}

export interface RouteAnalytics {
  route: string;
  attempts: number;
  landed: number;
  succeeded: number;
  expired: number;
  land_rate_bps: number;
  slots_to_land: [number, number, number] | null;
  sends_per_attempt_x100: number;
  fees_succeeded: string;
  tips_succeeded: string;
  wasted_on_failures: string;
}

export interface AuditEntry {
  unix: number;
  actor: string;
  command: Record<string, unknown>;
  result: string;
}

export interface EngineStatus {
  engine_id: string;
  slot: number;
  stream_lag_slots: number | null;
  cluster: string;
  live_gate: string | null;
  kill: string;
  decode: { transactions: number; failures: number; events: number };
  pools: number;
  strategies: StrategyView[];
  wallets: WalletView[];
  attempts: AttemptView[];
  live_pnl: PnlView;
  paper_pnl: PnlView;
  limits: Pair[];
  open_reservations: number;
  total_exposure: number;
  alerts_firing: string[];
  alerts_history: string[];
  log: LogEntry[];
  audit: AuditEntry[];
  analytics: RouteAnalytics[];
  metrics: string;
  feed: FeedEntry[];
  launches: FeedEntry[];
  top_pools: PoolRow[];
  unresolved_pools: number;
  config: Pair[];
}

export interface TokenView {
  mint: string;
  creator: string | null;
  launched_slot: number | null;
  observed_holders: number | null;
  creator_prior_launches: number | null;
  creator_prior_migrations: number | null;
  buys: number | null;
  sells: number | null;
  top_holders: [[string, number][], number] | null;
  top_holders_supply_bps: number | null;
  creator_supply_bps: number | null;
  pools: PoolRow[];
}

export interface WalletIntelView {
  wallet: string;
  trades: number;
  closed: number;
  wins: number;
  realized_pnl_lamports: string | null;
  win_rate_bps: number | null;
  roi_bps: number | null;
  mean_hold_slots: number | null;
  last_trade_slot: number | null;
  class: string;
  protocols: [string, number][];
  median_entry_market_cap: string | null;
  funded_by: [string, number, number][];
  cluster: number | null;
}
