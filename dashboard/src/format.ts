// Formatting. Integer arithmetic on strings and bigints: amounts are never
// passed through floating point, and unknown values render as "unknown".

export const UNKNOWN = "unknown";

/** Lamports (number, bigint-safe string, or null) as SOL with 9 decimals. */
export function sol(lamports: number | string | null | undefined): string {
  if (lamports === null || lamports === undefined) return UNKNOWN;
  let value: bigint;
  try {
    value = BigInt(lamports);
  } catch {
    return UNKNOWN;
  }
  const negative = value < 0n;
  const abs = negative ? -value : value;
  const whole = abs / 1_000_000_000n;
  const frac = (abs % 1_000_000_000n).toString().padStart(9, "0");
  return `${negative ? "-" : ""}${whole.toString()}.${frac} SOL`;
}

/** Basis points as a percentage with two decimals. */
export function bps(value: number | null | undefined): string {
  if (value === null || value === undefined) return UNKNOWN;
  const sign = value < 0 ? "-" : "";
  const abs = Math.abs(Math.trunc(value));
  return `${sign}${Math.trunc(abs / 100)}.${(abs % 100).toString().padStart(2, "0")}%`;
}

/** A base58 address shortened for tables; the full value stays in the title. */
export function short(address: string | null | undefined): string {
  if (!address) return UNKNOWN;
  return address.length <= 12 ? address : `${address.slice(0, 4)}…${address.slice(-4)}`;
}

/** Any optional value. */
export function known(value: string | number | boolean | null | undefined): string {
  return value === null || value === undefined ? UNKNOWN : String(value);
}

/** Pick one Prometheus sample by exact series name. */
export function metric(exposition: string, series: string): string {
  for (const line of exposition.split("\n")) {
    if (line.startsWith("#")) continue;
    const at = line.lastIndexOf(" ");
    if (at > 0 && line.slice(0, at) === series) return line.slice(at + 1);
  }
  return UNKNOWN;
}
