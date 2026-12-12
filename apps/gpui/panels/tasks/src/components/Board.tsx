// The Tasks board: search toolbar and Board settings menu, the insights strip, and horizontal
// lanes of task cards (native `panels/tasks/board.rs`, `TasksPanel.tsx`, `TaskCardButton.tsx`).

import { useEffect, useRef } from "react";
import {
  ALL_LANES,
  type BoardLane,
  taskCardDetail,
  taskCardTimeLabel,
  taskLabel,
  taskProjectMonogram,
  taskStatusDot,
  tasksBoardLanes,
} from "@/lib/board";
import { INSIGHTS, INSIGHT_PERIODS, periodMenuLabel } from "@/lib/insights";
import type {
  BoardSettings,
  InsightId,
  InsightsPeriod,
  PullRequestState,
  TaskInsights,
  TaskLane,
  TaskSummary,
  TasksLiveStatus,
} from "@/types";
import { InsightsStrip } from "./Insights";
import { IconButton, ProjectMonogram, StatusDotBadge, Tooltip } from "./chrome";
import { Icon, type IconName } from "./Icon";

/** Lane minimum width (`min-w-48`). */
const LANE_MIN_WIDTH_PX = 192;
/** Gap between lanes and outer board padding (`gap-2 p-2`). */
const LANE_GAP_PX = 8;
/** Lane corner radius (`rounded-xl`). */
const LANE_RADIUS_PX = 12;
/** Project monogram size on a task card (`size-4`). */
const CARD_PROJECT_ICON_PX = 16;
/** The toolbar's control height; the menu opens 4px under it. */
const CONTROL_HEIGHT_PX = 32;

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

export interface BoardProps {
  tasks: readonly TaskSummary[];
  insights: TaskInsights | null;
  query: string;
  settings: BoardSettings;
  settingsOpen: boolean;
  expandedInsight: InsightId | null;
  liveStatus: TasksLiveStatus;
  refreshing: boolean;
  nowMs: number;
  onQueryChange: (query: string) => void;
  onToggleSettings: () => void;
  onToggleLane: (lane: TaskLane) => void;
  onToggleInsight: (id: InsightId) => void;
  onSetPeriod: (period: InsightsPeriod) => void;
  onExpandInsight: (id: InsightId | null) => void;
  onOpenTask: (taskId: number) => void;
  onOpenPullRequest: (url: string) => void;
}

export function Board(props: BoardProps) {
  const searching = props.query.trim() !== "";
  const lanes = tasksBoardLanes(props.tasks, props.query, props.settings.hiddenLanes);
  const minLanesWidth = lanes.length * LANE_MIN_WIDTH_PX + Math.max(lanes.length - 1, 0) * LANE_GAP_PX;
  return (
    <div className="flex min-h-0 w-full flex-1 flex-col">
      <BoardToolbar {...props} />
      <div aria-label="Task board" role="region" className="flex min-h-0 w-full flex-1 flex-col overflow-y-auto">
        <InsightsStrip
          insights={props.insights}
          period={props.settings.insightPeriod}
          searching={searching}
          hidden={props.settings.hiddenInsights}
          expanded={props.expandedInsight}
          onExpand={props.onExpandInsight}
        />
        <div
          aria-label="Task lanes"
          role="group"
          className="flex min-h-64 w-full flex-1 overflow-x-auto"
          style={{ padding: LANE_GAP_PX }}
        >
          <div className="flex min-h-64 w-full flex-1 items-stretch" style={{ minWidth: minLanesWidth, gap: LANE_GAP_PX }}>
            {lanes.map((lane) => (
              <Lane
                key={lane.id}
                lane={lane}
                searching={searching}
                nowMs={props.nowMs}
                onOpenTask={props.onOpenTask}
                onOpenPullRequest={props.onOpenPullRequest}
              />
            ))}
          </div>
        </div>
      </div>
    </div>
  );
}

/** Search field + Board settings pill (`BoardToolbar`). */
function BoardToolbar(props: BoardProps) {
  const inputRef = useRef<HTMLInputElement | null>(null);
  const live = props.liveStatus;
  return (
    <div
      role="toolbar"
      aria-label="Tasks toolbar"
      className="flex w-full shrink-0 items-center gap-2 border-b border-shell-divider p-2"
    >
      <div
        className="flex h-8 min-w-0 flex-1 cursor-text items-center gap-1.5 rounded-full border border-shell-divider-header bg-shell-field pr-1.5 pl-2.5 text-ui hover:bg-shell-control"
        onMouseDown={(event) => {
          if (event.target !== inputRef.current) {
            event.preventDefault();
            inputRef.current?.focus();
          }
        }}
      >
        <Icon name="search" size={16} style={{ color: "color-mix(in srgb, var(--muted-foreground) 50%, transparent)" }} />
        <input
          ref={inputRef}
          type="text"
          aria-label="Search tasks"
          placeholder="Search tasks"
          value={props.query}
          spellCheck={false}
          autoComplete="off"
          onChange={(event) => props.onQueryChange(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === "Escape" && props.query) {
              event.stopPropagation();
              props.onQueryChange("");
            }
          }}
          className="h-full min-w-0 flex-1 bg-transparent text-ui text-foreground outline-none placeholder:text-muted-foreground/70 focus-visible:outline-none"
        />
        {props.query ? <IconButton icon="close" label="Clear search" onClick={() => props.onQueryChange("")} /> : null}
        <Tooltip text={props.refreshing ? "Refreshing tasks" : liveStatusLabel(live)}>
          <span
            role="status"
            aria-label={props.refreshing ? "Refreshing tasks" : liveStatusLabel(live)}
            className="flex size-6 shrink-0 items-center justify-center"
          >
            {props.refreshing ? (
              <Icon name="spinner" size={12} className="tasks-spin text-muted-foreground" />
            ) : (
              <span
                className="size-1.5 rounded-full"
                style={{
                  background:
                    live === "live"
                      ? "var(--success)"
                      : live === "connecting"
                        ? "var(--warning)"
                        : "color-mix(in srgb, var(--muted-foreground) 55%, transparent)",
                }}
              />
            )}
          </span>
        </Tooltip>
      </div>
      <div className="relative shrink-0" onMouseDown={(event) => event.stopPropagation()}>
        <Tooltip text={props.settingsOpen ? null : "Board settings"}>
          <button
            type="button"
            aria-label="Board settings"
            aria-expanded={props.settingsOpen}
            aria-haspopup="menu"
            onClick={props.onToggleSettings}
            className={`flex size-8 cursor-pointer items-center justify-center rounded-full border border-shell-divider-header hover:bg-shell-highlight ${
              props.settingsOpen ? "bg-shell-highlight text-foreground" : "bg-shell-control text-muted-foreground"
            }`}
          >
            <Icon name="adjust" size={16} />
          </button>
        </Tooltip>
        {props.settingsOpen ? <SettingsMenu {...props} /> : null}
      </div>
    </div>
  );
}

function MenuGroupLabel({ children }: { children: string }) {
  return <div className="px-2 py-1 text-xs font-medium text-muted-foreground">{children}</div>;
}

function MenuSeparator() {
  return <div role="separator" className="-mx-1 my-1 h-px" style={{ background: "color-mix(in srgb, var(--foreground) 8%, transparent)" }} />;
}

function MenuCheckRow({
  label,
  checked,
  disabled = false,
  role,
  onPress,
}: {
  label: string;
  checked: boolean;
  disabled?: boolean;
  role: "menuitemcheckbox" | "menuitemradio";
  onPress: () => void;
}) {
  return (
    <button
      type="button"
      role={role}
      aria-checked={checked}
      aria-disabled={disabled || undefined}
      disabled={disabled}
      onClick={(event) => {
        event.stopPropagation();
        if (!disabled) onPress();
      }}
      className={`flex min-h-7 w-full items-center gap-2 rounded-[5px] px-2 py-1 text-left text-ui text-foreground ${
        disabled ? "opacity-50" : "cursor-pointer hover:bg-shell-highlight"
      }`}
    >
      <span className="min-w-0 flex-1 truncate">{label}</span>
      <span className="flex size-4 shrink-0 items-center justify-center">{checked ? <Icon name="check" size={14} /> : null}</span>
    </button>
  );
}

/** Right-aligned `dropdown-glass` Board settings menu: Lanes, Insights, Insights period. */
function SettingsMenu(props: BoardProps) {
  const menuRef = useRef<HTMLDivElement | null>(null);
  useEffect(() => {
    menuRef.current?.querySelector<HTMLButtonElement>("button:not([disabled])")?.focus({ preventScroll: true });
  }, []);
  const hiddenCount = props.settings.hiddenLanes.length;
  return (
    <div
      ref={menuRef}
      role="menu"
      aria-label="Board settings menu"
      className="absolute right-0 z-30 flex w-[200px] flex-col overflow-y-auto rounded-[10px] bg-popover p-1 text-popover-foreground"
      style={{
        top: CONTROL_HEIGHT_PX + 4,
        maxHeight: "min(520px, calc(100vh - 52px))",
        border: "1px solid color-mix(in srgb, var(--foreground) 8%, transparent)",
        boxShadow: "var(--tasks-menu-shadow)",
      }}
    >
      <MenuGroupLabel>Lanes</MenuGroupLabel>
      {ALL_LANES.map((lane) => {
        const shown = !props.settings.hiddenLanes.includes(lane.id);
        return (
          <MenuCheckRow
            key={lane.id}
            role="menuitemcheckbox"
            label={lane.label}
            checked={shown}
            // The last lane on stays on.
            disabled={shown && hiddenCount === ALL_LANES.length - 1}
            onPress={() => props.onToggleLane(lane.id)}
          />
        );
      })}
      <MenuSeparator />
      <MenuGroupLabel>Insights</MenuGroupLabel>
      {INSIGHTS.map((spec) => (
        <MenuCheckRow
          key={spec.id}
          role="menuitemcheckbox"
          label={spec.label}
          checked={!props.settings.hiddenInsights.includes(spec.id)}
          onPress={() => props.onToggleInsight(spec.id)}
        />
      ))}
      <MenuSeparator />
      <MenuGroupLabel>Insights period</MenuGroupLabel>
      {INSIGHT_PERIODS.map((period) => (
        <MenuCheckRow
          key={period}
          role="menuitemradio"
          label={periodMenuLabel(period)}
          checked={props.settings.insightPeriod === period}
          onPress={() => props.onSetPeriod(period)}
        />
      ))}
    </div>
  );
}

/** One lane column (`Backlog`, `To do`, `In progress`, `Done`). */
function Lane({
  lane,
  searching,
  nowMs,
  onOpenTask,
  onOpenPullRequest,
}: {
  lane: BoardLane;
  searching: boolean;
  nowMs: number;
  onOpenTask: (taskId: number) => void;
  onOpenPullRequest: (url: string) => void;
}) {
  const count = searching ? `${lane.tasks.length} of ${lane.total}` : String(lane.tasks.length);
  return (
    <section
      aria-label={lane.label}
      className="flex min-h-0 flex-col bg-tasks-lane p-1.5"
      style={{ minWidth: LANE_MIN_WIDTH_PX, flex: "1 1 0px", borderRadius: LANE_RADIUS_PX }}
    >
      <header className="flex h-7 w-full shrink-0 items-center justify-between px-2 text-ui text-muted-foreground">
        <span className="font-medium">{lane.label}</span>
        <span className="tabular-nums">{count}</span>
      </header>
      <div role="list" aria-label={`${lane.label} tasks`} className="flex min-h-0 w-full flex-1 flex-col gap-1.5 overflow-y-auto">
        {lane.tasks.length === 0 ? (
          <div className="flex w-full justify-center px-1 py-2.5 text-xs text-muted-foreground">
            {searching && lane.total > 0 ? "No matches" : "Nothing here"}
          </div>
        ) : (
          lane.tasks.map((task) => (
            <TaskCard key={task.id} task={task} nowMs={nowMs} onOpen={onOpenTask} onOpenPullRequest={onOpenPullRequest} />
          ))
        )}
      </div>
    </section>
  );
}

/** One task card (`TaskCardButton.tsx`). */
function TaskCard({
  task,
  nowMs,
  onOpen,
  onOpenPullRequest,
}: {
  task: TaskSummary;
  nowMs: number;
  onOpen: (taskId: number) => void;
  onOpenPullRequest: (url: string) => void;
}) {
  const detail = taskCardDetail(task);
  const time = taskCardTimeLabel(task, nowMs);
  const monogram = taskProjectMonogram(task.project);
  const label = taskLabel(task.status, task.attention);
  const attentionText = task.attention?.question || task.attention?.reason || null;
  const pr = task.pull_request ?? null;
  const prLook = pr ? pullRequestPresentation(pr.state) : null;
  const hasFooter = detail !== "" || pr !== null;
  return (
    <Tooltip text={attentionText} maxWidth={300}>
      <div
        role="listitem"
        aria-label={`Task #${task.id}: ${task.title}${label ? ` (${label.label})` : ""}`}
        tabIndex={0}
        onClick={() => onOpen(task.id)}
        onKeyDown={(event) => {
          if (event.key === "Enter" || event.key === " ") {
            event.preventDefault();
            onOpen(task.id);
          }
        }}
        className="flex w-full shrink-0 cursor-pointer flex-col gap-1.5 rounded-lg bg-tasks-card px-2.5 py-2 shadow-[inset_0_1px_0_var(--tasks-card-edge),inset_0_0_0_1px_var(--tasks-card-ring)] transition-colors [--dot-ring:var(--tasks-card)] hover:bg-tasks-card-hover hover:[--dot-ring:var(--tasks-card-hover)]"
      >
        <div className="flex w-full items-center gap-1.5 text-xs">
          <StatusDotBadge state={taskStatusDot(task)} ring="var(--dot-ring)">
            <ProjectMonogram text={monogram.letter} color={monogram.color} size={CARD_PROJECT_ICON_PX} />
          </StatusDotBadge>
          <span className="min-w-0 flex-1 truncate text-muted-foreground tabular-nums">#{task.id}</span>
          {label ? <span className="sr-only">{label.label}</span> : null}
          <span className="shrink-0 tabular-nums" style={{ color: "color-mix(in srgb, var(--muted-foreground) 80%, transparent)" }}>
            {time}
          </span>
        </div>
        <div className="w-full text-sm text-foreground [overflow-wrap:anywhere]">{task.title}</div>
        {hasFooter ? (
          <div className="flex w-full items-center gap-2 text-xs text-muted-foreground tabular-nums">
            <span className="min-w-0 flex-1 truncate">{detail}</span>
            {pr && prLook ? (
              <button
                type="button"
                aria-label={`Open pull request #${pr.number}`}
                onMouseDown={(event) => event.stopPropagation()}
                onClick={(event) => {
                  event.stopPropagation();
                  onOpenPullRequest(pr.url);
                }}
                onKeyDown={(event) => event.stopPropagation()}
                className="flex shrink-0 cursor-pointer items-center gap-1 rounded text-ui leading-4 hover:underline"
                style={{ color: prLook.color }}
              >
                <Icon name={prLook.icon} size={14} />#{pr.number}
              </button>
            ) : null}
          </div>
        ) : null}
      </div>
    </Tooltip>
  );
}
