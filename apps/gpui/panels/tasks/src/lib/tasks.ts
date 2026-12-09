import type {
  BoardSettings,
  InsightId,
  InsightsBucket,
  InsightsPeriod,
  InsightsSummary,
  TaskInsights,
  TaskLane,
  TaskSummary,
} from "@/types";

export const ALL_LANES: readonly { id: TaskLane; label: string }[] = [
  { id: "attention", label: "Needs attention" },
  { id: "in_progress", label: "In progress" },
  { id: "review", label: "In review" },
  { id: "backlog", label: "Backlog" },
  { id: "done", label: "Done" },
];

export interface InsightSpec {
  id: InsightId;
  label: string;
  unit: "percent" | "points" | "raw";
  better: "higher" | "lower" | "neutral";
}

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

export const DEFAULT_BOARD_SETTINGS: BoardSettings = {
  hiddenLanes: [],
  hiddenInsights: [],
  insightPeriod: "30d",
};

const STORAGE_KEY = "conn.tasks.boardSettings.v1";

export function loadBoardSettings(): BoardSettings {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (!raw) return DEFAULT_BOARD_SETTINGS;
    const parsed = JSON.parse(raw) as Partial<BoardSettings>;
    const validLanes = new Set(ALL_LANES.map((l) => l.id));
    const validInsights = new Set(INSIGHTS.map((i) => i.id));
    const period: InsightsPeriod =
      parsed.insightPeriod === "24h" ||
      parsed.insightPeriod === "7d" ||
      parsed.insightPeriod === "30d"
        ? parsed.insightPeriod
        : "30d";
    return {
      hiddenLanes: Array.isArray(parsed.hiddenLanes)
        ? parsed.hiddenLanes.filter((l): l is TaskLane => validLanes.has(l as TaskLane))
        : [],
      hiddenInsights: Array.isArray(parsed.hiddenInsights)
        ? parsed.hiddenInsights.filter((i): i is InsightId => validInsights.has(i as InsightId))
        : [],
      insightPeriod: period,
    };
  } catch {
    return DEFAULT_BOARD_SETTINGS;
  }
}

export function saveBoardSettings(settings: BoardSettings): void {
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(settings));
  } catch {
    // Ignore storage quota errors.
  }
}

export function extractTasksPage(body: unknown): {
  rows: TaskSummary[];
  nextCursor: string | null;
} {
  if (!body || typeof body !== "object") {
    return { rows: [], nextCursor: null };
  }
  const obj = body as {
    tasks?: unknown;
    data?: unknown;
    next_cursor?: unknown;
    meta?: { next_cursor?: unknown } | null;
  };
  const rows = Array.isArray(obj.tasks)
    ? (obj.tasks as TaskSummary[])
    : Array.isArray(obj.data)
      ? (obj.data as TaskSummary[])
      : [];
  const metaCursor =
    typeof obj.meta?.next_cursor === "string" && obj.meta.next_cursor.trim()
      ? obj.meta.next_cursor
      : null;
  const topCursor =
    typeof obj.next_cursor === "string" && obj.next_cursor.trim() ? obj.next_cursor : null;
  return { rows, nextCursor: metaCursor ?? topCursor };
}

export function laneForTask(task: TaskSummary): TaskLane {
  if (task.attention) return "attention";
  switch (task.status) {
    case "failed":
      return "attention";
    case "reserved":
    case "running":
    case "reviewing":
    case "settling":
      return "in_progress";
    case "waiting_for_review":
      return "review";
    case "backlog":
    case "todo":
      return "backlog";
    case "completed":
    case "cancelled":
      return "done";
    default:
      return "backlog";
  }
}

export function filterTasks(tasks: readonly TaskSummary[], query: string): TaskSummary[] {
  const q = query.trim().toLowerCase();
  if (!q) return [...tasks];
  return tasks.filter((task) => {
    const hay = [
      `#${task.id}`,
      String(task.id),
      task.title,
      task.project?.name,
      task.project?.slug,
      task.project?.code ?? "",
      task.workspace?.branch ?? "",
      task.workspace?.node?.name ?? "",
      task.status,
    ]
      .join(" ")
      .toLowerCase();
    return hay.includes(q);
  });
}

export function groupTasksByLane(
  tasks: readonly TaskSummary[],
): Record<TaskLane, TaskSummary[]> {
  const grouped: Record<TaskLane, TaskSummary[]> = {
    attention: [],
    in_progress: [],
    review: [],
    backlog: [],
    done: [],
  };
  for (const task of tasks) {
    grouped[laneForTask(task)].push(task);
  }
  return grouped;
}

export function rawInsightValue(summary: InsightsSummary | undefined, id: InsightId): number | null {
  if (!summary) return null;
  const pick = (v: number | null | undefined): number | null =>
    typeof v === "number" && Number.isFinite(v) ? v : null;
  switch (id) {
    case "completed":
      return pick(summary.merged);
    case "spent":
      return pick(summary.tokens);
    case "tokens":
      return pick(summary.tokens_per_merged_pr);
    case "wasted":
      return pick(summary.wasted_share);
    case "delivery":
      return pick(summary.delivery_time_ms) ?? pick(summary.lead_time_ms);
    case "firstPass":
      return pick(summary.pr_first_pass);
    case "mergeWait":
      return pick(summary.pr_merge_wait_ms);
    case "reviewRounds":
      return pick(summary.review_rounds);
  }
}

export function formatTokens(n: number): string {
  const abs = Math.abs(n);
  if (abs >= 1_000_000_000) return `${(n / 1_000_000_000).toFixed(1)}B`;
  if (abs >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (abs >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(Math.round(n));
}

export function formatDuration(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "—";
  const sec = Math.round(ms / 1000);
  if (sec < 60) return `${sec}s`;
  const min = Math.floor(sec / 60);
  if (min < 60) return `${min}m`;
  const hrs = Math.floor(min / 60);
  const remMin = min % 60;
  if (hrs < 24) return remMin > 0 ? `${hrs}h ${remMin}m` : `${hrs}h`;
  const days = Math.floor(hrs / 24);
  const remHrs = hrs % 24;
  return remHrs > 0 ? `${days}d ${remHrs}h` : `${days}d`;
}

export function formatInsightValue(id: InsightId, value: number | null): string {
  if (value === null) return "—";
  switch (id) {
    case "completed":
      return String(Math.round(value));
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
      return `${Math.round(value * 100)}%`;
  }
}

export function computeInsightChange(
  spec: InsightSpec,
  now: number | null,
  before: number | null,
): { delta: number; label: string; sentiment: "good" | "bad" | "neutral" } | null {
  if (now === null || before === null) return null;
  let delta: number;
  let label: string;
  if (spec.unit === "points") {
    delta = Math.round((now - before) * 100);
    label = `${delta > 0 ? "+" : ""}${delta}pp`;
  } else if (spec.unit === "raw") {
    delta = Math.round((now - before) * 10) / 10;
    label = `${delta > 0 ? "+" : ""}${delta.toFixed(1)}`;
  } else {
    if (before === 0) return null;
    delta = Math.round(((now - before) / before) * 100);
    label = `${delta > 0 ? "+" : ""}${delta}%`;
  }
  let sentiment: "good" | "bad" | "neutral" = "neutral";
  if (delta !== 0 && spec.better !== "neutral") {
    const wentUp = delta > 0;
    sentiment = (spec.better === "higher") === wentUp ? "good" : "bad";
  }
  return { delta, label, sentiment };
}

export function insightSeries(
  insights: TaskInsights | null,
  id: InsightId,
): Array<{ label: string; value: number | null }> {
  if (!insights) return [];
  const buckets: InsightsBucket[] =
    insights.period === "24h" ? insights.hourly : insights.daily;
  return buckets.map((bucket) => ({
    label: bucket.date,
    value: rawInsightValue(bucket.values, id),
  }));
}

export function formatRelativeTime(iso: string | null | undefined, nowMs: number): string | null {
  if (!iso) return null;
  const atMs = Date.parse(iso);
  if (!Number.isFinite(atMs)) return null;
  const sec = Math.max(0, Math.floor((nowMs - atMs) / 1000));
  if (sec < 60) return "just now";
  const min = Math.floor(sec / 60);
  if (min < 60) return `${min}m ago`;
  const hrs = Math.floor(min / 60);
  if (hrs < 24) return `${hrs}h ago`;
  return `${Math.floor(hrs / 24)}d ago`;
}

export function decodeTaskInsights(raw: unknown, period: InsightsPeriod): TaskInsights | null {
  const root =
    raw && typeof raw === "object" && "data" in raw
      ? (raw as { data: unknown }).data
      : raw;
  if (!root || typeof root !== "object") return null;
  const obj = root as Record<string, unknown>;
  const mapBucket = (entry: unknown): InsightsBucket | null => {
    if (!entry || typeof entry !== "object") return null;
    const b = entry as Record<string, unknown>;
    const date = typeof b.date === "string" ? b.date : typeof b.hour === "string" ? b.hour : "";
    if (!date) return null;
    const values = (b.values && typeof b.values === "object" ? b.values : b) as InsightsSummary;
    return { date, merged: typeof b.merged === "number" ? b.merged : undefined, values };
  };
  const daily = Array.isArray(obj.daily)
    ? obj.daily.map(mapBucket).filter((x): x is InsightsBucket => x !== null)
    : [];
  const hourly = Array.isArray(obj.hourly)
    ? obj.hourly.map(mapBucket).filter((x): x is InsightsBucket => x !== null)
    : [];
  const breakdowns = (obj.breakdowns ?? {}) as Record<string, unknown>;
  const by_model = Array.isArray(breakdowns.model)
    ? (breakdowns.model as TaskInsights["by_model"])
    : [];
  return {
    period,
    current: (obj.current && typeof obj.current === "object" ? obj.current : {}) as InsightsSummary,
    previous: (obj.previous && typeof obj.previous === "object" ? obj.previous : {}) as InsightsSummary,
    daily,
    hourly,
    by_model,
  };
}

export function parsePullRequestUrlParts(
  url: string,
): { host: string; repository: string; number: number; url: string } | null {
  try {
    const parsed = new URL(url.trim());
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    const host = (parsed.port ? `${parsed.hostname}:${parsed.port}` : parsed.hostname).toLowerCase();
    const segs = parsed.pathname.split("/").filter(Boolean);
    // GitLab: /<group...>/<repo>/-/merge_requests/<n>
    for (let i = 2; i < segs.length - 2; i++) {
      if (segs[i] === "-" && segs[i + 1] === "merge_requests") {
        const raw = segs[i + 2] ?? "";
        const num = Number.parseInt(raw, 10);
        if (Number.isInteger(num) && num > 0 && String(num) === raw) {
          return { host, repository: segs.slice(0, i).join("/"), number: num, url: parsed.toString() };
        }
      }
    }
    // Azure DevOps: /<org>/<project>/_git/<repo>/pullrequest/<n>
    const adoIdx = segs.indexOf("pullrequest");
    if (adoIdx >= 4 && segs[adoIdx - 2] === "_git") {
      const raw = segs[adoIdx + 1] ?? "";
      const num = Number.parseInt(raw, 10);
      if (Number.isInteger(num) && num > 0 && String(num) === raw) {
        return { host, repository: segs.slice(0, adoIdx).join("/"), number: num, url: parsed.toString() };
      }
    }
    // GitHub / Forgejo / Gitea / Bitbucket
    for (const marker of ["pull", "pulls", "pull-requests"]) {
      const idx = segs.indexOf(marker);
      if (idx >= 2 && segs[idx + 1]) {
        const raw = segs[idx + 1]!;
        const num = Number.parseInt(raw, 10);
        if (Number.isInteger(num) && num > 0 && String(num) === raw) {
          return { host, repository: segs.slice(0, idx).join("/"), number: num, url: parsed.toString() };
        }
      }
    }
    return null;
  } catch {
    return null;
  }
}
