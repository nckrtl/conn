import type { ReactNode } from "react";
import { Icon } from "./Icon";
import "./StatusDot.css";

export type DotState = "working" | "waiting" | "question" | "done" | "failed" | "limited" | "merged";

/** A 6pt dot with a 2pt ring in the surface colour behind it (apps/mobile StatusBadgeDot). */
export function StatusDot(props: {
  readonly state: DotState;
  readonly ring: string;
  readonly label?: string | undefined;
}) {
  return (
    <span
      className="m-dot"
      style={{ background: props.ring }}
      role={props.label ? "img" : undefined}
      aria-label={props.label}
      // oxlint-disable-next-line t3code/no-native-title-tooltip -- lab hover exposes the color-only status
      title={props.label}
    >
      <span className="m-dot-core" data-state={props.state} />
    </span>
  );
}

/** An icon with the status dot on its top-right corner; the ring takes the surface colour. */
export function WithStatusDot(props: {
  readonly state: DotState;
  readonly ring: string;
  readonly children: ReactNode;
  readonly label?: string | undefined;
}) {
  return (
    <span
      className="m-dot-host"
      // oxlint-disable-next-line t3code/no-native-title-tooltip -- lab hover exposes the status across the icon
      title={props.label}
    >
      {props.children}
      <span className="m-dot-corner">
        <StatusDot state={props.state} ring={props.ring} label={props.label} />
      </span>
    </span>
  );
}

// The desktop's 16/solid glyphs, so a status reads the same on both (lab-gpui `RowStatusBadge`).
const gpuiGlyphs = import.meta.glob<string>(
  "../../../../../apps/gpui/crates/conn-app/assets/icons/superhero/16/solid/{circle-dashed-dot,fast,pause,warning,check-circle,error-circle,clock,help,pin,agent}.svg",
  { eager: true, import: "default", query: "?raw" },
);
export const glyph = Object.fromEntries(
  Object.entries(gpuiGlyphs).map(([path, svg]) => [path.split("/").pop()!.slice(0, -4), svg]),
) as Record<string, string>;

export type GoalBadge =
  | "goal"
  | "goal-idle"
  | "goal-paused"
  | "goal-met"
  | "goal-blocked"
  | "goal-limit"
  | "goal-error";
export type BadgeState =
  | "working"
  | "waiting"
  | "approval"
  | "question"
  | "done"
  | "failed"
  | "disconnected"
  | GoalBadge;

/** Desktop's badge set (Recall `conn-goal-status-visuals-v2`): blue working, pink goal, green met,
 *  red failed or disconnected, amber question, grey waiting. Working and goal checking turn. */
const badges: Record<Exclude<BadgeState, "done">, { label: string; glyph: string }> = {
  working: { label: "Working", glyph: "circle-dashed-dot" },
  waiting: { label: "Waiting", glyph: "clock" },
  approval: { label: "Waiting on your approval", glyph: "clock" },
  question: { label: "Waiting on your answer", glyph: "help" },
  failed: { label: "Failed", glyph: "error-circle" },
  disconnected: { label: "Disconnected", glyph: "fast" },
  goal: { label: "Checking the goal", glyph: "circle-dashed-dot" },
  "goal-idle": { label: "Goal set", glyph: "circle-dashed-dot" },
  "goal-paused": { label: "Goal paused", glyph: "pause" },
  "goal-met": { label: "Goal met", glyph: "check-circle" },
  "goal-blocked": { label: "Goal blocked", glyph: "error-circle" },
  "goal-limit": { label: "Goal hit a limit", glyph: "warning" },
  "goal-error": { label: "Goal run failed", glyph: "error-circle" },
};

/** The corner badge threads, subagents and tasks share. Done shows nothing. */
export function StatusBadge({ state, label }: { state: BadgeState; label?: string }) {
  if (state === "done") return null;
  const badge = badges[state];
  return (
    <span
      className="m-subagent-badge"
      data-state={state}
      role="img"
      aria-label={label ?? badge.label}
      // oxlint-disable-next-line t3code/no-native-title-tooltip -- lab hover exposes the icon-only status
      title={label ?? badge.label}
      dangerouslySetInnerHTML={{ __html: glyph[badge.glyph]! }}
    />
  );
}

export const badgeLabel: Record<BadgeState, string> = {
  ...Object.fromEntries(Object.entries(badges).map(([k, v]) => [k, v.label])),
  done: "Done",
} as Record<BadgeState, string>;

// Motion freezes while the page is hidden, as the app does in the background.
if (typeof document !== "undefined") {
  document.addEventListener("visibilitychange", () =>
    document.documentElement.toggleAttribute("data-motion-paused", document.hidden),
  );
}
