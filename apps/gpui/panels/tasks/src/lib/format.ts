// Number, duration, date and time text, matching the native panel (`conn-orbit/src/format.rs`,
// `panels/tasks/format.rs`) and so Conn's JavaScript output.

const TOKEN_SUFFIXES = ["K", "M", "B", "T"] as const;
const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

export const DASH = "–";

/** `Math.round` without the `-0` that would print as "-0". */
export function jsRound(value: number): number {
  const rounded = Math.round(value);
  return rounded === 0 ? 0 : rounded;
}

/** An integer in en-US grouping, such as `1,234`. */
export function groupInteger(value: number): string {
  const rounded = jsRound(value);
  const digits = Math.abs(rounded).toFixed(0);
  const grouped = digits.replace(/\B(?=(\d{3})+(?!\d))/g, ",");
  return rounded < 0 ? `-${grouped}` : grouped;
}

/** `toLocaleString()` in en-US: grouped, with up to three fraction digits. */
export function localeNumber(value: number): string {
  return value.toLocaleString("en-US", { maximumFractionDigits: 3 });
}

/** Fixed digits by size (two below 10, one below 100, none above), with a trailing `.0…` cut. */
function trimScaled(value: number): string {
  const abs = Math.abs(value);
  const digits = abs >= 100 ? 0 : abs >= 10 ? 1 : 2;
  const text = value.toFixed(digits);
  const [whole, fraction] = text.split(".");
  return fraction !== undefined && /^0+$/.test(fraction) ? whole! : text;
}

/** Token counts as Conn shows them: `950`, `12.5K`, `1.41M`, `1.03B`. */
export function formatTokens(value: number): string {
  if (Math.abs(jsRound(value)) < 1e3) return groupInteger(value);
  let scaled = value / 1e3;
  let unit = 0;
  // Choose the unit after rounding, so 999,999 reads 1M rather than 1000K.
  while (Math.abs(Number.parseFloat(trimScaled(scaled))) >= 1e3 && unit < TOKEN_SUFFIXES.length - 1) {
    scaled /= 1e3;
    unit += 1;
  }
  return `${trimScaled(scaled)}${TOKEN_SUFFIXES[unit]}`;
}

/** A working duration: `42s`, `38m`, `24h 24m`. */
export function formatDuration(elapsedMs: number): string {
  const seconds = Number.isFinite(elapsedMs) ? Math.max(0, Math.floor(elapsedMs / 1000)) : 0;
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m`;
  return `${Math.floor(minutes / 60)}h ${minutes % 60}m`;
}

/** Diff line counts in en-US grouping (`formatDiffCount`). */
export function formatDiffCount(value: number): string {
  return groupInteger(Math.max(0, value));
}

/**
 * Milliseconds since the epoch for the date shapes Orbit sends: `YYYY-MM-DD`, or an ISO date-time
 * with an optional fraction and a `Z` or `±HH:MM` offset. A date-time without an offset reads as
 * UTC, as in the native parser. `null` for anything else.
 */
export function parseDateMs(text: unknown): number | null {
  if (typeof text !== "string" || !text) return null;
  const trimmed = text.trim();
  if (!/^\d{4}-\d{2}-\d{2}(T\d{2}:\d{2}(:\d{2}(\.\d+)?)?(Z|[+-]\d{2}:\d{2})?)?$/.test(trimmed)) {
    return null;
  }
  const withZone =
    trimmed.includes("T") && !/(Z|[+-]\d{2}:\d{2})$/.test(trimmed) ? `${trimmed}Z` : trimmed;
  const ms = Date.parse(withZone);
  return Number.isFinite(ms) ? ms : null;
}

/** `new Date(ms).toISOString()`. */
export function formatIsoMs(ms: number): string {
  return new Date(ms).toISOString();
}

/** Relative label (`formatRelativeTimeLabel`): just now, `12m ago`, `5h ago`, `2d ago`. */
export function formatRelativeTimeLabel(iso: unknown, nowMs: number): string {
  const atMs = parseDateMs(iso);
  if (atMs === null) return "";
  const seconds = Math.floor(Math.max(0, nowMs - atMs) / 1000);
  if (seconds < 60) return "just now";
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h ago`;
  return `${Math.floor(hours / 24)}d ago`;
}

/** Short axis / tooltip label: `YYYY-MM-DD` → `18 Nov`, ISO timestamp → `10:00`. */
export function formatChartDateLabel(date: unknown): string {
  if (typeof date !== "string") return "";
  const tIndex = date.indexOf("T");
  if (tIndex >= 0) {
    const hhmm = date.slice(tIndex + 1, tIndex + 6);
    return /^\d{2}:\d{2}$/.test(hhmm) ? hhmm : date;
  }
  const parts = date.split("-");
  const month = Number.parseInt(parts[1] ?? "", 10);
  const day = Number.parseInt(parts[2] ?? "", 10);
  const name = MONTHS[month - 1];
  if (!name || !Number.isFinite(day)) return date;
  return `${day} ${name}`;
}
