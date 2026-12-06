// The badge GPUI draws over a sidebar row's mark (`status_badge` in `sidebar/thread_list.rs`).
import type { RowStatus, Subagent, Thread } from "./fixtures";
import { Icon } from "./Icon";

export type GoalBadge =
  | "goal-idle"
  | "goal-paused"
  | "goal-met"
  | "goal-blocked"
  | "goal-limit"
  | "goal-error";
export type BadgeStatus =
  | Exclude<RowStatus, "done">
  | "question"
  | "disconnected"
  | GoalBadge;

const badges: Record<BadgeStatus, { label: string; glyph: string }> = {
  working: { label: "Working", glyph: "circle-dashed-dot" },
  goal: { label: "Goal", glyph: "circle-dashed-dot" },
  disconnected: { label: "Disconnected", glyph: "fast" },
  waiting: { label: "Waiting", glyph: "clock" },
  approval: { label: "Waiting", glyph: "clock" },
  question: { label: "Question", glyph: "help" },
  failed: { label: "Failed", glyph: "error-circle" },
  // The goal's own state on its row (lab design, Nick 2026-12-06).
  "goal-idle": { label: "Goal set", glyph: "circle-dashed-dot" },
  "goal-paused": { label: "Goal paused", glyph: "pause" },
  "goal-met": { label: "Goal met", glyph: "check-circle" },
  "goal-blocked": { label: "Goal blocked", glyph: "error-circle" },
  "goal-limit": { label: "Goal hit a limit", glyph: "warning" },
  "goal-error": { label: "Goal run failed", glyph: "error-circle" },
};

/** The goal strip's state as the row shows it; `null` for no goal or a cleared one. */
export function goalBadge(state: string): BadgeStatus | null {
  switch (state) {
    case "active":
      return "goal-idle";
    case "checking":
      return "goal";
    case "paused":
      return "goal-paused";
    case "met":
      return "goal-met";
    case "blocked":
      return "goal-blocked";
    case "usage limit":
    case "budget limit":
      return "goal-limit";
    case "error":
      return "goal-error";
    default:
      return null;
  }
}

/** `thread_status`: a question, approval or failure wins; otherwise a working subagent turns the
 *  row Waiting, except on a thread that pursues a goal. `done` draws nothing. */
export function rowStatus(
  thread: Thread,
  active: Subagent[],
  disconnected = false,
  /** The goal's badge; `null` when its goal is gone, `undefined` to go by the fixture. */
  goal?: BadgeStatus | null,
): BadgeStatus | null {
  // Lab design (Nick, 2026-12-06): a disconnected server makes every other status stale.
  if (disconnected || thread.disconnected) return "disconnected";
  if (thread.question) return "question";
  // A cleared goal leaves a plain working run.
  const own = goal === null && thread.status === "goal" ? "working" : thread.status;
  if (own === "approval") return own;
  // The goal's state wins over the run's: a blocked goal reads blocked in the list.
  if (goal) return goal;
  if (own === "failed") return own;
  if (own !== "goal" && active.some((a) => a.status === "working")) return "waiting";
  return own && own !== "done" ? own : null;
}

export function RowStatusBadge({ status, title }: { status: BadgeStatus; title?: string }) {
  const badge = badges[status];
  return (
    <span className="status-badge" data-status={status} title={title ?? badge.label}>
      <Icon name={badge.glyph} />
    </span>
  );
}
