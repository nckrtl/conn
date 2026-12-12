// Presentation helpers shared by the board and the detail view.

import type { IconName } from "@/components/Icon";
import type { PullRequestState, TasksLiveStatus } from "@/types";

/** PR icon concept and semantic tone (`pullRequestIcons.tsx`). */
export function pullRequestPresentation(state: PullRequestState | null | undefined): { icon: IconName; color: string } {
  switch (state) {
    case "open":
      return { icon: "pull-request", color: "var(--success-foreground)" };
    case "merged":
      return { icon: "merge", color: "var(--tasks-merged)" };
    case "closed":
      return { icon: "pull-request-closed", color: "var(--destructive-foreground)" };
    default:
      return { icon: "pull-request", color: "var(--muted-foreground)" };
  }
}

const LIVE_STATUS_TEXT: Record<TasksLiveStatus, string> = {
  live: "Live",
  polling: "Updates every 30s",
  connecting: "Connecting updates",
};

export function liveStatusLabel(status: TasksLiveStatus): string {
  return LIVE_STATUS_TEXT[status];
}
