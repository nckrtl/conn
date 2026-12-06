// The `/goal` strip above the composer (GPUI `chat/goal_banner.rs`, #658). Only Claude and Codex
// threads show it; Codex goals can also pause and resume.
import { useState } from "react";
import { Icon } from "./Icon";
import { useLabChoice } from "./labState";

const STATES = [
  "none",
  "active",
  "checking",
  "paused",
  "met",
  "cleared",
  "blocked",
  "usage limit",
  "budget limit",
  "error",
] as const;
type State = (typeof STATES)[number];

const chip: Record<State, string> = {
  none: "",
  active: "Active",
  checking: "Checking",
  paused: "Paused",
  met: "Met",
  cleared: "Cleared",
  blocked: "Blocked",
  "usage limit": "Usage limit",
  "budget limit": "Budget limit",
  error: "Error",
};
// Icon and tone per status (`render_goal_banner`).
const look: Record<State, { glyph: string; tone: string }> = {
  none: { glyph: "circle-dashed-dot", tone: "goal" },
  active: { glyph: "circle-dashed-dot", tone: "goal" },
  checking: { glyph: "circle-dashed-dot", tone: "goal" },
  paused: { glyph: "pause", tone: "muted" },
  met: { glyph: "check-circle", tone: "success" },
  cleared: { glyph: "clear-circle", tone: "muted" },
  blocked: { glyph: "error-circle", tone: "destructive" },
  error: { glyph: "error-circle", tone: "destructive" },
  "usage limit": { glyph: "error-circle", tone: "warning" },
  "budget limit": { glyph: "error-circle", tone: "warning" },
};

const OBJECTIVE = "Make the GPUI build green and keep every sidebar test passing";

/** The open thread's goal state, from the State inspector; the sidebar row reads it too. Each
 *  thread keeps its own, so a state set on one thread never shows on another. */
export function useGoalState(threadId: string, hasGoal: boolean) {
  return useLabChoice(
    "Goal",
    "strip-" + threadId,
    "Strip",
    STATES,
    hasGoal ? "checking" : "none",
  ) as State;
}

export function GoalStrip({ threadId, hasGoal }: { threadId: string; hasGoal: boolean }) {
  const state = useGoalState(threadId, hasGoal);
  const provider = useLabChoice("Goal", "provider", "Provider", ["claude", "codex"]);
  const [dismissed, setDismissed] = useState<string | null>(null);
  const [objective, setObjective] = useState(OBJECTIVE);
  // Editing sends `/goal <text>`, which replaces the goal and restarts goal work.
  const [draft, setDraft] = useState<string | null>(null);
  const key = threadId + ":" + state;
  if (state === "none" || dismissed === key) return null;

  const settled = state === "met" || state === "cleared";
  const editing = draft !== null && !settled;
  const codex = provider === "codex";
  const meta = codex ? "12.4k of 50k tokens · 3m 5s" : "3 checks";
  const title = state === "met" ? "Goal met" : state === "cleared" ? "Goal cleared" : "Goal";
  const pause =
    codex && (state === "active" || state === "checking")
      ? { glyph: "pause", label: "Pause" }
      : codex && state === "paused"
        ? { glyph: "play", label: "Resume" }
        : null;
  const { glyph, tone } = look[state];
  const save = () => {
    const next = draft?.trim();
    if (next) setObjective(next);
    setDraft(null);
  };

  // One line only (Nick, 2026-12-06): no last-check row; saving says what it does in its tip.

  // Lab design (Nick, 2026-12-06): the goal tucks under the composer's bottom edge, in the queue
  // tray's style, instead of a separate strip above it.
  return (
    <div
      className="queue-tray goal-strip"
      role="status"
      aria-label="Goal"
      data-state={state}
      data-settled={settled || undefined}
      data-editing={editing || undefined}
    >
      <div className="queue-rows">
        <div className="queue-band">
          <div className="queue-row goal-row">
            <span className="goal-strip-icon" data-tone={tone}>
              <Icon name={glyph} />
            </span>
            <strong className="goal-strip-title">{title}</strong>
            {!settled && !editing && (
              <span className="goal-strip-chip" data-tone={tone}>
                {chip[state]}
              </span>
            )}
            {editing ? (
              <input
                className="goal-strip-input"
                aria-label="Goal"
                autoFocus
                value={draft}
                onChange={(e) => setDraft(e.target.value)}
                onFocus={(e) => e.currentTarget.select()}
                onKeyDown={(e) => {
                  if (e.key === "Enter") save();
                  else if (e.key === "Escape") setDraft(null);
                }}
              />
            ) : (
              <span className="queue-text goal-strip-objective">{objective}</span>
            )}
            {!settled && !editing && <span className="goal-strip-meta">{meta}</span>}
            <span className="queue-actions">
              {settled ? (
                <button type="button" className="queue-button" aria-label="Dismiss goal" data-tip="Dismiss" onClick={() => setDismissed(key)}>
                  <Icon name="close" />
                </button>
              ) : editing ? (
                <>
                  <button type="button" className="queue-button" aria-label="Cancel" data-tip="Cancel" onClick={() => setDraft(null)}>
                    <Icon name="close" />
                  </button>
                  <button type="button" className="queue-button" aria-label="Save goal"
                    data-tip={state === "checking" ? "Save and restart the current run" : "Save"}
                    onClick={save}
                  >
                    <Icon name="check" />
                  </button>
                </>
              ) : (
                <>
                  {pause && (
                    <button type="button" className="queue-button" aria-label={pause.label + " goal"} data-tip={pause.label}>
                      <Icon name={pause.glyph} />
                    </button>
                  )}
                  <button type="button" className="queue-button" aria-label="Edit goal" data-tip="Edit" onClick={() => setDraft(objective)}>
                    <Icon name="edit" />
                  </button>
                  <button type="button" className="queue-button" aria-label="Clear goal" data-tip="Clear" onClick={() => setDismissed(key)}>
                    <Icon name="delete" />
                  </button>
                </>
              )}
            </span>
          </div>
        </div>
      </div>
    </div>
  );
}
