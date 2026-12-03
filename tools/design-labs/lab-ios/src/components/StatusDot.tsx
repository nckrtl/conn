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

export type BadgeState = "working" | "waiting" | "question" | "done" | "failed";

/** The corner badge threads, subagents and tasks share: a ring with a dot while working, a clock while
 *  waiting (grey), a question circle while waiting on your answer (amber is reserved for
 *  questions) and an exclamation circle when failed. Done shows nothing. */
export function StatusBadge({ state, label }: { state: BadgeState; label: string }) {
  // Done needs no mark: a finished row shows no badge at all.
  if (state === "done") return null;
  return (
    <span
      className="m-subagent-badge"
      data-state={state}
      role="img"
      aria-label={label}
      // oxlint-disable-next-line t3code/no-native-title-tooltip -- lab hover exposes the icon-only status
      title={label}
    >
      {state === "working" && <Icon name="circle-dot" size={12} />}
      {state === "waiting" && <Icon name="clock" size={12} />}
      {state === "question" && <Icon name="help" size={12} />}
      {state === "failed" && <Icon name="error-circle" size={12} />}
    </span>
  );
}

export const badgeLabel: Record<BadgeState, string> = {
  working: "Working",
  waiting: "Waiting",
  question: "Waiting on your answer",
  done: "Done",
  failed: "Failed",
};
