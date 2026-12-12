// The board's insight numbers: values, changes against the period before, trend lines, the
// provider split, chart scales and their text. Port of the native `conn-orbit/src/insights.rs`
// and `panels/tasks/{format,insights}.rs`. A number Orbit does not report is `null` and shows a
// dash, never zero.

import type {
  InsightId,
  InsightsBreakdownRow,
  InsightsBucket,
  InsightsPeriod,
  InsightsSummary,
  InsightsWeek,
  ProjectTaskInsights,
  TaskInsights,
} from "@/types";
import { formatDuration, formatIsoMs, formatTokens, jsRound, parseDateMs } from "./format";
import { decodeOmegaInsights } from "./omega";

export type InsightUnit = "percent" | "points" | "raw";
export type InsightBetter = "lower" | "higher" | "neutral";

export interface InsightSpec {
  id: InsightId;
  label: string;
  unit: InsightUnit;
  better: InsightBetter;
}

/** Two rows: output and tokens, then speed and quality. */
export const INSIGHTS: readonly InsightSpec[] = [
  { id: "completed", label: "Tasks completed", unit: "percent", better: "higher" },
  { id: "spent", label: "Tokens spent", unit: "percent", better: "neutral" },
  { id: "tokens", label: "Tokens per task", unit: "percent", better: "lower" },
  { id: "wasted", label: "Wasted tokens", unit: "points", better: "lower" },
  { id: "delivery", label: "Delivery time", unit: "percent", better: "lower" },
  { id: "firstPass", label: "PR first pass", unit: "points", better: "higher" },
  { id: "mergeWait", label: "Merge wait", unit: "percent", better: "lower" },
  { id: "reviewRounds", label: "Review rounds", unit: "raw", better: "lower" },
];

export const INSIGHT_PERIODS: readonly InsightsPeriod[] = ["24h", "7d", "30d"];

export function isInsightsPeriod(value: unknown): value is InsightsPeriod {
  return value === "24h" || value === "7d" || value === "30d";
}

export function insightSpec(id: InsightId): InsightSpec {
  return INSIGHTS.find((spec) => spec.id === id) ?? INSIGHTS[0]!;
}

function num(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

/** The raw number behind an insight. Shares are 0–1, durations in milliseconds. */
export function rawInsightValue(summary: InsightsSummary | undefined, id: InsightId): number | null {
  if (!summary) return null;
  switch (id) {
    case "completed":
      return num(summary.completed) ?? num(summary.merged);
    case "spent":
      return num(summary.tokens);
    case "tokens":
      return num(summary.tokens_per_merged_pr);
    case "wasted":
      return num(summary.wasted_share);
    case "delivery":
      // Ready to deployed once Orbit stamps deploys; ready to merged until then.
      return num(summary.delivery_time_ms) ?? num(summary.lead_time_ms);
    case "firstPass":
      return num(summary.pr_first_pass);
    case "mergeWait":
      return num(summary.pr_merge_wait_ms);
    case "reviewRounds":
      return num(summary.review_rounds);
  }
}

/** Short text for a raw value, for the cards, the axis and the legend. */
export function formatInsightValue(id: InsightId, value: number): string {
  switch (id) {
    case "completed":
      return String(jsRound(value));
    case "spent":
    case "tokens":
      return formatTokens(value);
    case "delivery":
    case "mergeWait":
      return formatDuration(value);
    case "reviewRounds":
      return value.toFixed(1);
    case "wasted":
    case "firstPass":
      return `${jsRound(value * 100)}%`;
  }
}

export interface InsightResult {
  value: number | null;
  /** Against the period before, in the insight's unit; `null` when either period has no value. */
  change: number | null;
}

function changeOf(spec: InsightSpec, now: number | null, before: number | null): number | null {
  if (now === null || before === null) return null;
  switch (spec.unit) {
    case "points":
      return jsRound((now - before) * 100);
    case "raw":
      return jsRound((now - before) * 10) / 10;
    case "percent":
      return before === 0 ? null : jsRound(((now - before) / before) * 100);
  }
}

/** One insight's number and change. A failed or missing read gives dashes, never zeros. */
export function insightResult(insights: TaskInsights | null, id: InsightId): InsightResult {
  const now = insights ? rawInsightValue(insights.current, id) : null;
  const before = insights ? rawInsightValue(insights.previous, id) : null;
  return { value: now, change: changeOf(insightSpec(id), now, before) };
}

export type ChangeTone = "good" | "bad" | "neutral";

/** Whether a change is good, bad, or neither (no change, or a neutral number). */
export function insightChangeTone(spec: InsightSpec, change: number | null): ChangeTone {
  if (change === null || change === 0 || spec.better === "neutral") return "neutral";
  return change < 0 === (spec.better === "lower") ? "good" : "bad";
}

/**
 * The change line of a card: `+359%`, `−12%`, `±0%`, `+39 pts`, `−0.2`, or "No earlier data".
 * `null` when the card has no value (the card shows nothing there).
 */
export function insightChangeText(spec: InsightSpec, result: InsightResult): string | null {
  if (result.value === null) return null;
  if (result.change === null) return "No earlier data";
  const change = result.change;
  const sign = change > 0 ? "+" : change < 0 ? "−" : "±";
  const unit = spec.unit === "points" ? " pts" : spec.unit === "percent" ? "%" : "";
  return `${sign}${Math.abs(change)}${unit}`;
}

/** Which arrow leads the change: `null` for no change, `true` for down. */
export function insightChangeTrend(change: number | null): boolean | null {
  return change === null || change === 0 ? null : change < 0;
}

export interface TrendPoint {
  /** The last day the point covers, `YYYY-MM-DD`, or the start of its last hour (ISO). */
  date: string;
  value: number;
}

const HOUR_MS = 3_600_000;
const DAY_MS = 24 * HOUR_MS;

/**
 * The period's buckets with every missing day or hour added as an empty one, up to the newest
 * bucket and back over the whole period, so a chart runs as one line.
 */
function everyBucket(buckets: readonly InsightsBucket[], period: InsightsPeriod): InsightsBucket[] {
  const [slots, step] = period === "24h" ? [24, HOUR_MS] : period === "7d" ? [7, DAY_MS] : [30, DAY_MS];
  const times = buckets.map((bucket) => parseDateMs(bucket.date));
  if (times.some((t) => t === null) || times.length === 0) return [...buckets];
  const known = times as number[];
  const end = Math.max(...known);
  const first = Math.min(...known);
  const start = Math.min(first, end - (slots - 1) * step);
  const byTime = (time: number): InsightsBucket | null => {
    // A later bucket at the same time wins, as with a JavaScript Map.
    const index = known.lastIndexOf(time);
    return index >= 0 ? buckets[index]! : null;
  };
  const filled: InsightsBucket[] = [];
  for (let time = start; time <= end; time += step) {
    const iso = formatIsoMs(time);
    filled.push(
      byTime(time) ?? {
        date: period === "24h" ? `${iso.slice(0, 13)}:00:00+00:00` : iso.slice(0, 10),
        merged: 0,
        values: {},
      },
    );
  }
  return filled;
}

/**
 * Completed tasks summed over a trailing window of buckets, one point every `step`, ending at the
 * newest. A bucket without Orbit's `completed` counts its merges, as older Orbits report.
 */
function trailing(buckets: readonly InsightsBucket[], step: number, window: number): TrendPoint[] {
  const points: TrendPoint[] = [];
  let end = buckets.length;
  while (end > 0) {
    const last = end - 1;
    const span = buckets.slice(Math.max(0, last + 1 - window), last + 1);
    points.push({
      date: buckets[last]!.date,
      value: span.reduce((sum, bucket) => sum + (num(bucket.values.completed) ?? bucket.merged ?? 0), 0),
    });
    end = Math.max(0, end - step);
  }
  return points.reverse();
}

/**
 * The insight over time, one continuous line over the whole period: completed tasks summed over a trailing
 * window (7 days in 30d, 3 days or hours else); every other number per day, or per hour in 24h.
 * A bucket without a value charts as 0. Tokens per task falls back to weeks when no bucket has it.
 */
export function insightTrend(insights: TaskInsights | null, id: InsightId): TrendPoint[] | null {
  if (!insights) return null;
  const reported = insights.period === "24h" ? insights.hourly : insights.daily;
  if (reported.length === 0) return null;
  const buckets = everyBucket(reported, insights.period);
  if (id === "completed") {
    const [step, window] = insights.period === "30d" ? [2, 7] : [1, 3];
    return trailing(buckets, step, window);
  }
  const values = buckets.map((bucket) => rawInsightValue(bucket.values, id));
  if (id === "tokens" && values.every((v) => v === null) && insights.weekly.length > 1) {
    return insights.weekly.map((week) => ({
      date: week.week_start,
      value: num(week.tokens_per_merged_pr) ?? 0,
    }));
  }
  return buckets.map((bucket, index) => ({ date: bucket.date, value: values[index] ?? 0 }));
}

export type InsightProvider = "Codex" | "Claude" | "Gemini";
const PROVIDER_ORDER: readonly InsightProvider[] = ["Codex", "Claude", "Gemini"];

/** Orbit breaks insights down by model; the board names the provider behind it. */
export function providerOfModel(model: string): InsightProvider | null {
  const name = model.toLowerCase();
  if (["claude", "opus", "sonnet", "haiku"].some((n) => name.includes(n))) return "Claude";
  if (name.includes("gemini")) return "Gemini";
  const oSeries = /^o\d/.test(name);
  return name.includes("codex") || name.includes("gpt") || oSeries ? "Codex" : null;
}

export interface ProviderValue {
  provider: InsightProvider;
  value: number | null;
}

/**
 * The insight per provider, from Orbit's model breakdown, in a fixed provider order. Models of one
 * provider combine weighted by their merged tasks. Empty for numbers the breakdown lacks.
 */
export function insightByProvider(insights: TaskInsights | null, id: InsightId): ProviderValue[] {
  const field =
    id === "completed" ? "merged" : id === "tokens" ? "tokens_per_merged_pr" : id === "delivery" ? "lead_time_ms" : null;
  if (!field || !insights || insights.by_model.length === 0) return [];
  const out: ProviderValue[] = [];
  for (const provider of PROVIDER_ORDER) {
    const rows = insights.by_model.filter((row) => providerOfModel(row.key) === provider);
    if (rows.length === 0) continue;
    if (field === "merged") {
      out.push({ provider, value: rows.reduce((sum, row) => sum + (num(row.completed) ?? num(row.merged) ?? 0), 0) });
      continue;
    }
    let weight = 0;
    let total = 0;
    for (const row of rows) {
      const value = num(row[field]);
      const merged = num(row.merged);
      if (value === null || merged === null || merged === 0) continue;
      weight += merged;
      total += value * merged;
    }
    out.push({ provider, value: weight !== 0 ? total / weight : null });
  }
  return out;
}

/** The value range a line is drawn in: the data's range plus 12% padding. */
export function extent(values: readonly number[]): [number, number] {
  const min = Math.min(...values);
  const max = Math.max(...values);
  const or = (a: number, b: number) => (a === 0 || Number.isNaN(a) ? b : a);
  const pad = or(or((max - min) * 0.12, Math.abs(max) * 0.1), 1);
  return [min - pad, max + pad];
}

export interface NiceScale {
  low: number;
  high: number;
  ticks: number[];
}

/** An axis on round steps (1, 2, 2.5 or 5 × 10ⁿ) that covers the data in at most four gridlines. */
export function niceScale(min: number, max: number): NiceScale {
  const or = (a: number, b: number) => (a === 0 || Number.isNaN(a) ? b : a);
  const span = or(or(max - min, Math.abs(max)), 1);
  const power = 10 ** Math.floor(Math.log10(span / 3));
  const candidates = [1, 2, 2.5, 5, 10, 20, 25, 50].map((factor) => factor * power);
  const fits = (step: number) => Math.ceil(max / step) - Math.floor(min / step) <= 3;
  const step = candidates.find(fits) ?? candidates[candidates.length - 1]!;
  const low = Math.floor(min / step) * step;
  const high = Math.ceil(max / step) * step;
  const ticks: number[] = [];
  for (let tick = low; tick <= high + step / 2; tick += step) {
    ticks.push(jsRound(tick / step) * step);
  }
  return { low, high: high === low ? low + step : high, ticks };
}

/** Height the sparkline points are laid out for (`h-7`). */
export const SPARKLINE_BASE_HEIGHT_PX = 28;

/** The sparkline's points in a `width` × 28 box: x from 1 to width − 1, y with 3px margins. */
export function sparklinePoints(points: readonly TrendPoint[], width: number): Array<[number, number]> {
  if (points.length < 2 || width <= 0) return [];
  const [low, high] = extent(points.map((p) => p.value));
  const last = Math.max(points.length - 1, 1);
  return points.map((point, index) => [
    1 + (index / last) * (width - 2),
    SPARKLINE_BASE_HEIGHT_PX - 3 - ((point.value - low) / (high - low)) * (SPARKLINE_BASE_HEIGHT_PX - 6),
  ]);
}

/** Snaps a pointer x inside the chart plot to the nearest data point index. */
export function hoverIndexFromX(
  mouseX: number,
  plotLeft: number,
  plotWidth: number,
  count: number,
): number | null {
  if (count === 0 || plotWidth <= 0) return null;
  if (mouseX < plotLeft || mouseX > plotLeft + plotWidth) return null;
  if (count === 1) return 0;
  const ratio = Math.min(1, Math.max(0, (mouseX - plotLeft) / plotWidth));
  return Math.min(Math.round(ratio * (count - 1)), count - 1);
}

/** Axis label indices along the bottom edge: first, middle, last (deduplicated). */
export function xAxisIndices(count: number): number[] {
  if (count === 0) return [];
  const indices = [0];
  const mid = Math.floor((count - 1) / 2);
  if (!indices.includes(mid)) indices.push(mid);
  if (!indices.includes(count - 1)) indices.push(count - 1);
  return indices;
}

export interface InsightGridLayout {
  columns: number;
  rows: number;
  lastSpan: number;
}

/** Two-row insight strip geometry (`insightGrid`). */
export function insightGridLayout(count: number): InsightGridLayout {
  const columns = count <= 2 ? count : Math.ceil(count / 2);
  const rows = count <= 2 ? 1 : 2;
  const lastSpan = rows === 2 ? columns * 2 - count + 1 : 1;
  return { columns, rows, lastSpan };
}

/** How much taller the cards and the open chart are than before; only the charts take it. */
export const STAT_HEIGHT_SCALE = 1.25;
/** One insight card's height before it grew (border 1 + pad 10 + label 20 + gap 4 + value 24 + gap 4 + spark 32 + pad 8). */
const BASE_CARD_HEIGHT_PX = 103;
/** Height of one insight card. The strip's height is known, so the open chart takes the same. */
export const CARD_HEIGHT_PX = BASE_CARD_HEIGHT_PX * STAT_HEIGHT_SCALE;
/** Height a lone row of cards (and so the strip) had before it grew. */
const BASE_MIN_STRIP_HEIGHT_PX = 168;

/**
 * A single row stretches to 168px × the scale; two rows keep one card height each. Opening a
 * metric keeps that exact height so the task lanes stay in place.
 */
export function stripHeight(rows: number): number {
  return Math.max(rows * CARD_HEIGHT_PX, BASE_MIN_STRIP_HEIGHT_PX * STAT_HEIGHT_SCALE);
}

/** A card's sparkline keeps its old top edge; the card's extra height all goes to the chart. */
export function sparklineHeight(cardHeight: number): number {
  return SPARKLINE_BASE_HEIGHT_PX + (cardHeight - cardHeight / STAT_HEIGHT_SCALE);
}

/** The insights to show for the selected period: another period's numbers show as dashes. */
export function insightsShownFor(insights: TaskInsights | null, period: InsightsPeriod): TaskInsights | null {
  return insights && insights.period === period ? insights : null;
}

/** Period label in the Board settings menu. */
export function periodMenuLabel(period: InsightsPeriod): string {
  return period === "24h" ? "Last 24 hours" : period === "7d" ? "Last 7 days" : "Last 30 days";
}

/** The scope sentence appended to each card's hint. */
export function periodScope(period: InsightsPeriod, searching: boolean): string {
  const scope =
    period === "24h"
      ? "Last 24 hours against the 24 before."
      : period === "7d"
        ? "Last 7 days against the 7 before."
        : "Last 30 days against the 30 before.";
  return searching ? `${scope} The search does not narrow these numbers.` : scope;
}

/** Tooltip explanation for an insight metric (`useInsightHint`). */
export function insightHint(id: InsightId, insights: TaskInsights | null): string {
  switch (id) {
    case "completed":
      // Omega counts completed tasks, merged or not; the legacy answer counts merges.
      if ((insights?.projects?.length ?? 0) > 0 || num(insights?.current.completed) !== null) {
        return "Tasks that completed in the period, whether or not their PR merged.";
      }
      return insights?.period === "24h"
        ? "Tasks that merged in the period. The line counts the merges in the hours up to each point."
        : "Tasks that merged in the period. The line counts the merges in the days up to each point.";
    case "spent":
      return "All agent tokens of the tasks that ended, replaced threads included. More tasks spend more, so a change is neither good nor bad.";
    case "tokens":
      return "All agent tokens of ended tasks, divided by the tasks that merged (one task, one PR). The line shows each week.";
    case "wasted":
      return "Share of tokens spent on tasks that did not merge and on implementer threads that were replaced.";
    case "delivery":
      return num(insights?.current.delivery_time_ms) !== null
        ? "Median time from ready to deployed."
        : "Median time from ready to merged. Once Orbit records deploys per task, this runs to deployed.";
    case "firstPass":
      return "Merged tasks that needed no fixup subtask.";
    case "mergeWait":
      return num(insights?.current.pr_merge_wait_ms) !== null
        ? "Median time from PR opened to merged: CI, review and fixups."
        : "Median time from PR opened to merged. Orbit does not report it yet.";
    case "reviewRounds":
      return "Mean review verdicts per reviewed subtask.";
  }
}

/**
 * `GET /api/v1/task-insights`: Omega's per-Project rows first, else the legacy summary envelope.
 */
export function decodeTaskInsights(raw: unknown, period: InsightsPeriod): TaskInsights | null {
  // A `data` array is Omega's shape: when it does not decode, the answer is unreadable, not an
  // empty legacy summary.
  if (raw && typeof raw === "object" && Array.isArray((raw as { data?: unknown }).data)) {
    return decodeOmegaInsights(raw, period);
  }
  return decodeLegacyTaskInsights(raw, period);
}

/** The legacy summary envelope, decoded leniently: every number decodes on its own. */
export function decodeLegacyTaskInsights(raw: unknown, period: InsightsPeriod): TaskInsights | null {
  const root = raw && typeof raw === "object" && "data" in raw ? (raw as { data: unknown }).data : raw;
  if (!root || typeof root !== "object" || Array.isArray(root)) return null;
  const obj = root as Record<string, unknown>;
  // Like the native `decode_task_insights`, a summary needs both periods as objects.
  const isSummary = (value: unknown) => !!value && typeof value === "object" && !Array.isArray(value);
  if (!isSummary(obj.current) || !isSummary(obj.previous)) return null;
  const summary = (value: unknown): InsightsSummary =>
    value && typeof value === "object" ? (value as InsightsSummary) : {};
  const bucket = (key: "date" | "hour") => (entry: unknown): InsightsBucket | null => {
    if (!entry || typeof entry !== "object") return null;
    const b = entry as Record<string, unknown>;
    const date = typeof b[key] === "string" ? (b[key] as string) : typeof b.date === "string" ? b.date : null;
    if (!date) return null;
    const values = (b.values && typeof b.values === "object" ? b.values : b) as InsightsSummary;
    return { date, merged: num(b.merged) ?? num(values.merged) ?? 0, values };
  };
  const rows = <T>(value: unknown, map: (entry: unknown) => T | null): T[] =>
    Array.isArray(value) ? value.map(map).filter((x): x is T => x !== null) : [];
  const breakdowns = (obj.breakdowns && typeof obj.breakdowns === "object" ? obj.breakdowns : {}) as Record<
    string,
    unknown
  >;
  const decodedPeriod = isInsightsPeriod(obj.period) ? obj.period : period;
  // Omega's per-Project insights, kept only when the answer carries them.
  const projects = Array.isArray(obj.projects)
    ? rows(obj.projects, (entry) =>
        entry &&
        typeof entry === "object" &&
        typeof (entry as ProjectTaskInsights).project_id === "number" &&
        (entry as ProjectTaskInsights).throughput &&
        typeof (entry as ProjectTaskInsights).throughput === "object"
          ? (entry as ProjectTaskInsights)
          : null,
      )
    : undefined;
  return {
    period: decodedPeriod,
    current: summary(obj.current),
    previous: summary(obj.previous),
    weekly: rows(obj.weekly, (entry) =>
      entry && typeof entry === "object" && typeof (entry as InsightsWeek).week_start === "string"
        ? (entry as InsightsWeek)
        : null,
    ),
    daily: rows(obj.daily, bucket("date")),
    hourly: rows(obj.hourly, bucket("hour")),
    by_model: rows(breakdowns.model, (entry) =>
      entry && typeof entry === "object" && typeof (entry as InsightsBreakdownRow).key === "string"
        ? (entry as InsightsBreakdownRow)
        : null,
    ),
    ...(projects ? { projects } : {}),
  };
}
