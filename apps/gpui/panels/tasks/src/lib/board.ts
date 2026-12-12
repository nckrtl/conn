// The Tasks board: lanes, search, card text, status dots, project monograms and board settings.
// Port of the native `conn-orbit/src/{board,tasks}.rs` and `panels/tasks/format.rs`.

import type {
  BoardSettings,
  InsightId,
  TaskLane,
  TaskStatus,
  TaskSummary,
  TaskAttention,
  TaskProject,
} from "@/types";
import { formatDuration, formatRelativeTimeLabel, parseDateMs } from "./format";
import { INSIGHTS, isInsightsPeriod } from "./insights";
import { decodeTasksPage } from "./omega";

/** Every lane in board order, with its label (native `TaskLane::ALL`). */
export const ALL_LANES: readonly { id: TaskLane; label: string }[] = [
  { id: "backlog", label: "Backlog" },
  { id: "todo", label: "To do" },
  { id: "in_progress", label: "In progress" },
  { id: "done", label: "Done" },
];

export function isTaskLane(value: unknown): value is TaskLane {
  return ALL_LANES.some((lane) => lane.id === value);
}

/** Board lanes are a view over Orbit's statuses, not a lifecycle of their own. */
export function laneOf(status: TaskStatus): TaskLane {
  switch (status) {
    case "backlog":
      return "backlog";
    case "todo":
    case "reserved":
      return "todo";
    case "running":
    case "reviewing":
    case "settling":
    case "waiting_for_review":
      return "in_progress";
    case "completed":
    case "failed":
    case "cancelled":
      return "done";
    default:
      // A status this panel does not know yet waits in the backlog rather than vanishing.
      return "backlog";
  }
}

export function laneForTask(task: TaskSummary): TaskLane {
  return laneOf(task.status);
}

export type TaskLabelTone = "info" | "warning" | "destructive" | "muted";

export interface TaskLabel {
  label: string;
  tone: TaskLabelTone;
}

/** The finer state a card names inside its lane, or `null` when the lane says enough. */
export function taskLabel(status: TaskStatus, attention: TaskAttention | null | undefined): TaskLabel | null {
  if (attention?.kind === "question") return { label: "Needs answer", tone: "warning" };
  if (status === "failed") return { label: "Failed", tone: "destructive" };
  if (status === "cancelled") return { label: "Cancelled", tone: "muted" };
  if (attention && attention.kind !== "observation") return { label: "Blocked", tone: "destructive" };
  if (status === "reviewing" || status === "waiting_for_review") return { label: "In review", tone: "info" };
  if (status === "running" || status === "settling") return { label: "Working", tone: "info" };
  return null;
}

/** Search matches the title, the project, the task number (with or without "#") and the machine. */
export function matchesTaskQuery(task: TaskSummary, query: string): boolean {
  const lowered = query.trim().toLowerCase();
  const needle = lowered.startsWith("#") ? lowered.slice(1) : lowered;
  if (!needle) return true;
  const machine = task.workspace?.node?.name ?? "";
  return [task.title, task.project?.name ?? "", String(task.id), machine]
    .join(" ")
    .toLowerCase()
    .includes(needle);
}

export function filterTasks(tasks: readonly TaskSummary[], query: string): TaskSummary[] {
  return tasks.filter((task) => matchesTaskQuery(task, query));
}

export function groupTasksByLane(tasks: readonly TaskSummary[]): Record<TaskLane, TaskSummary[]> {
  const grouped: Record<TaskLane, TaskSummary[]> = { backlog: [], todo: [], in_progress: [], done: [] };
  for (const task of tasks) grouped[laneForTask(task)].push(task);
  return grouped;
}

export interface BoardLane {
  id: TaskLane;
  label: string;
  /** The tasks that match the search. */
  tasks: TaskSummary[];
  /** The lane's full count. */
  total: number;
}

/** The lanes the user keeps on, in board order, keeping Orbit's task order inside each lane. */
export function tasksBoardLanes(
  tasks: readonly TaskSummary[],
  query: string,
  hiddenLanes: readonly TaskLane[],
): BoardLane[] {
  const grouped = groupTasksByLane(tasks);
  return ALL_LANES.filter((lane) => !hiddenLanes.includes(lane.id)).map((lane) => ({
    id: lane.id,
    label: lane.label,
    total: grouped[lane.id].length,
    tasks: grouped[lane.id].filter((task) => matchesTaskQuery(task, query)),
  }));
}

/**
 * The card's quiet line: subtask progress and the machine the task runs on. A task with one
 * subtask is just the task, so the count shows from two subtasks. Empty when there is neither.
 */
export function taskCardDetail(task: TaskSummary): string {
  const parts: string[] = [];
  const counts = task.subtask_counts;
  if (counts && counts.total >= 2) parts.push(`${counts.completed}/${counts.total} subtasks`);
  const node = task.workspace?.node?.name;
  if (node) parts.push(node);
  return parts.join(" · ");
}

export type StatusDot = "working" | "waiting" | "done" | "failed";

/** The dot on the card's leading icon. Cancelled and unstarted tasks have none. */
export function taskStatusDot(task: TaskSummary): StatusDot | null {
  if (task.attention?.kind === "question") return "waiting";
  if (taskLabel(task.status, task.attention)?.tone === "destructive") return "failed";
  if (task.status === "cancelled") return null;
  if (task.status === "completed") return "done";
  return laneForTask(task) === "in_progress" ? "working" : null;
}

/**
 * Time text at a card's top right. Working cards show the elapsed duration since `created_at`;
 * all others show the relative last activity.
 */
export function taskCardTimeLabel(task: TaskSummary, nowMs: number): string {
  if (taskStatusDot(task) === "working") {
    const created = parseDateMs(task.created_at);
    return formatDuration(created === null ? 0 : Math.max(0, nowMs - created));
  }
  return formatRelativeTimeLabel(task.last_activity_at ?? task.updated_at ?? task.created_at, nowMs);
}

/** Conn's 18-color project icon palette order. */
export const PROJECT_ICON_COLORS = [
  "gray",
  "red",
  "orange",
  "amber",
  "yellow",
  "lime",
  "green",
  "emerald",
  "teal",
  "cyan",
  "sky",
  "blue",
  "indigo",
  "violet",
  "purple",
  "fuchsia",
  "pink",
  "rose",
] as const;

export type ProjectIconColor = (typeof PROJECT_ICON_COLORS)[number];

/** Theme-derived CSS color for a project icon color (native `project_icon_color`). */
export function projectIconCssColor(color: ProjectIconColor): string {
  const mix = (a: string, pa: number, b: string) => `color-mix(in srgb, var(${a}) ${pa}%, var(${b}))`;
  switch (color) {
    case "gray":
      return "var(--muted-foreground)";
    case "red":
      return "var(--destructive)";
    case "rose":
      return mix("--destructive", 78, "--foreground");
    case "pink":
      return mix("--destructive", 70, "--info-foreground");
    case "orange":
      return mix("--warning", 65, "--destructive");
    case "amber":
      return "var(--warning)";
    case "yellow":
      return "var(--warning-foreground)";
    case "lime":
      return mix("--success-foreground", 60, "--warning-foreground");
    case "green":
    case "emerald":
      return "var(--success-foreground)";
    case "teal":
      return mix("--success-foreground", 55, "--info-foreground");
    case "cyan":
      return mix("--info-foreground", 65, "--success-foreground");
    case "sky":
    case "blue":
      return "var(--info-foreground)";
    case "indigo":
      return mix("--info-foreground", 72, "--destructive");
    case "violet":
    case "purple":
      return mix("--info-foreground", 52, "--destructive");
    case "fuchsia":
      return mix("--destructive", 60, "--info-foreground");
  }
}

/** Project badge letter and deterministic palette color (`TaskProjectIcon`). */
export function taskProjectMonogram(project: TaskProject | null | undefined): {
  letter: string;
  color: ProjectIconColor;
} {
  const slug = project?.slug ?? "";
  let hash = 0;
  for (let i = 0; i < slug.length; i++) hash += slug.charCodeAt(i);
  const first = [...(project?.name ?? "")][0];
  return {
    letter: first ? first.toUpperCase() : "?",
    color: PROJECT_ICON_COLORS[hash % PROJECT_ICON_COLORS.length]!,
  };
}

export const DEFAULT_BOARD_SETTINGS: BoardSettings = {
  hiddenLanes: [],
  hiddenInsights: [],
  insightPeriod: "30d",
};

const STORAGE_KEY = "conn.tasks.boardSettings.v2";
/** Settings saved before the board had the native lanes; its lane ids no longer exist. */
const LEGACY_STORAGE_KEY = "conn.tasks.boardSettings.v1";

/** Keeps at least one lane on: the board never hides every lane. */
export function normalizeHiddenLanes(lanes: readonly unknown[]): TaskLane[] {
  const valid = [...new Set(lanes.filter(isTaskLane))];
  return valid.length >= ALL_LANES.length ? valid.slice(0, ALL_LANES.length - 1) : valid;
}

export function normalizeHiddenInsights(ids: readonly unknown[]): InsightId[] {
  const known = new Set<string>(INSIGHTS.map((spec) => spec.id));
  return [...new Set(ids.filter((id): id is InsightId => typeof id === "string" && known.has(id)))];
}

export function loadBoardSettings(): BoardSettings {
  try {
    // Hidden insights and the period carry over from the old key; unknown lane ids drop out.
    const raw = localStorage.getItem(STORAGE_KEY) ?? localStorage.getItem(LEGACY_STORAGE_KEY);
    if (!raw) return DEFAULT_BOARD_SETTINGS;
    const parsed = JSON.parse(raw) as Partial<BoardSettings>;
    return {
      hiddenLanes: Array.isArray(parsed.hiddenLanes) ? normalizeHiddenLanes(parsed.hiddenLanes) : [],
      hiddenInsights: Array.isArray(parsed.hiddenInsights) ? normalizeHiddenInsights(parsed.hiddenInsights) : [],
      insightPeriod: isInsightsPeriod(parsed.insightPeriod) ? parsed.insightPeriod : "30d",
    };
  } catch {
    return DEFAULT_BOARD_SETTINGS;
  }
}

export function saveBoardSettings(settings: BoardSettings): void {
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(settings));
  } catch {
    // Storage can be unavailable or full; settings then last for this session only.
  }
}

/**
 * One page of `GET /api/v1/tasks`: rows off the contract (such as an unknown status) are left out.
 * An envelope that is not `{ data: [...] }` reads as an empty page.
 */
export function extractTasksPage(body: unknown): { rows: TaskSummary[]; nextCursor: string | null } {
  const page = decodeTasksPage(body);
  return page ? { rows: page.rows, nextCursor: page.nextCursor } : { rows: [], nextCursor: null };
}

export interface TasksError {
  message: string;
  status: number;
  code: string | null;
}

export interface ErrorNotice {
  title: string;
  icon: "lock" | "unplug";
}

/**
 * What the panel says when Orbit cannot be read (native `tasks_error_notice`). Access problems
 * and a disabled Tasks extension show a lock; the rest show an unplugged cable.
 */
export function tasksErrorNotice(error: Pick<TasksError, "status" | "code">): ErrorNotice {
  if (error.status === 403 && error.code === "peer.identity_unknown") {
    return { title: "This device is not an Orbit Node", icon: "lock" };
  }
  if (error.status === 403 && error.code === "node_access.required") {
    return { title: "No access to Orbit", icon: "lock" };
  }
  if (error.status === 409 && error.code === "extension.disabled") {
    return { title: "Tasks are turned off in Orbit", icon: "lock" };
  }
  if (error.status === 404) return { title: "Task not found", icon: "unplug" };
  return { title: "Tasks are unavailable", icon: "unplug" };
}

/** Gateway error codes that say the answer will not change by asking again. */
const PERMANENT_ERROR_CODES: ReadonlySet<string> = new Set([
  "peer.identity_unknown",
  "node_access.required",
  "extension.disabled",
  "http.404",
  "not_found",
  "forbidden",
  "unauthorized",
]);

/**
 * Whether a failed read is permanent: access was revoked, Tasks were turned off, or the task is
 * gone (401, 403, 404, 410, or 409 `extension.disabled`, and the native client's error codes).
 * A permanent error replaces what the panel shows, so revoked or deleted tasks never stay
 * visible. Network failures, timeouts, 429, 5xx and unreadable answers are transient: a quiet
 * refresh keeps the board it shows, as the native `TaskObserver` keeps a shown task.
 */
export function isPermanentTasksError(error: Pick<TasksError, "status" | "code">): boolean {
  if (error.code && PERMANENT_ERROR_CODES.has(error.code)) return true;
  if (error.status === 409) return error.code === "extension.disabled";
  return error.status === 401 || error.status === 403 || error.status === 404 || error.status === 410;
}

export function parsePullRequestUrlParts(
  url: string,
): { host: string; repository: string; number: number; url: string } | null {
  try {
    const parsed = new URL(url.trim());
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    const host = (parsed.port ? `${parsed.hostname}:${parsed.port}` : parsed.hostname).toLowerCase();
    const segs = parsed.pathname.split("/").filter(Boolean);
    const positive = (raw: string | undefined): number | null => {
      const value = Number.parseInt(raw ?? "", 10);
      return Number.isInteger(value) && value > 0 && String(value) === raw ? value : null;
    };
    // GitLab: /<group...>/<repo>/-/merge_requests/<n>
    for (let i = 2; i < segs.length - 2; i++) {
      if (segs[i] === "-" && segs[i + 1] === "merge_requests") {
        const n = positive(segs[i + 2]);
        if (n !== null) return { host, repository: segs.slice(0, i).join("/"), number: n, url: parsed.toString() };
      }
    }
    // Azure DevOps: /<org>/<project>/_git/<repo>/pullrequest/<n>
    const adoIdx = segs.indexOf("pullrequest");
    if (adoIdx >= 4 && segs[adoIdx - 2] === "_git") {
      const n = positive(segs[adoIdx + 1]);
      if (n !== null) return { host, repository: segs.slice(0, adoIdx).join("/"), number: n, url: parsed.toString() };
    }
    // GitHub / Forgejo / Gitea / Bitbucket
    for (const marker of ["pull", "pulls", "pull-requests"]) {
      const idx = segs.indexOf(marker);
      if (idx >= 2) {
        const n = positive(segs[idx + 1]);
        if (n !== null) return { host, repository: segs.slice(0, idx).join("/"), number: n, url: parsed.toString() };
      }
    }
    return null;
  } catch {
    return null;
  }
}
