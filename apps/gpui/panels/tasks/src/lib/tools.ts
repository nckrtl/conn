// The panel's WebMCP tools. Their names and input schemas match `conn-panel.json`, which the host
// reads before the panel loads.

import type { BoardSettings, InsightsPeriod, TaskInsights, TaskSummary, WebMcpTool } from "@/types";
import {
  ALL_LANES,
  filterTasks,
  groupTasksByLane,
  isTaskLane,
  normalizeHiddenInsights,
  normalizeHiddenLanes,
} from "./board";
import { INSIGHT_PERIODS, isInsightsPeriod } from "./insights";

export interface TasksToolState {
  tasks: readonly TaskSummary[];
  query: string;
  settings: BoardSettings;
  insights: TaskInsights | null;
}

export interface TasksToolDeps {
  /** The panel's current state, read when a tool runs. */
  state: () => TasksToolState;
  /**
   * Settles once the first board read has finished (or given up). A `list_tasks` during cold
   * boot waits for it rather than answering with an empty board.
   */
  whenListReady?: () => Promise<void>;
  openTask: (taskId: number) => void;
  showBoard: () => void;
  setQuery: (query: string) => void;
  updateSettings: (updater: (prev: BoardSettings) => BoardSettings) => void;
  /** Reads one period's insights from Orbit, or `null` without a bridge or on failure. */
  fetchInsights: (period: InsightsPeriod) => Promise<TaskInsights | null>;
}

export function buildTasksTools(deps: TasksToolDeps): WebMcpTool[] {
  const periods = [...INSIGHT_PERIODS];
  return [
    {
      name: "list_tasks",
      description: "List Orbit tasks on the board, optionally filtered by search query or lane.",
      annotations: { readOnlyHint: true, idempotentHint: true },
      inputSchema: {
        type: "object",
        properties: {
          query: { type: "string" },
          lane: { type: "string", enum: ALL_LANES.map((lane) => lane.id) },
        },
      },
      execute: async (input) => {
        await deps.whenListReady?.();
        const state = deps.state();
        const query = typeof input.query === "string" ? input.query : state.query;
        const filtered = filterTasks(state.tasks, query);
        const lane = isTaskLane(input.lane) ? input.lane : null;
        return { total: filtered.length, tasks: lane ? groupTasksByLane(filtered)[lane] : filtered };
      },
    },
    {
      name: "open_task",
      description: "Open the detail view for a specific Orbit task by numeric ID.",
      inputSchema: {
        type: "object",
        properties: { taskId: { type: "integer", minimum: 1 } },
        required: ["taskId"],
      },
      execute: async (input) => {
        const taskId = Number(input.taskId);
        if (!Number.isInteger(taskId) || taskId <= 0) throw new Error("taskId must be a positive integer");
        deps.openTask(taskId);
        return { ok: true, taskId };
      },
    },
    {
      name: "close_task",
      description: "Return from a task detail view back to the Tasks board.",
      inputSchema: { type: "object", properties: {} },
      execute: async () => {
        deps.showBoard();
        return { ok: true };
      },
    },
    {
      name: "get_insights",
      description: "Read Orbit task delivery and token insights for a time period.",
      annotations: { readOnlyHint: true, idempotentHint: true },
      inputSchema: {
        type: "object",
        properties: { period: { type: "string", enum: periods } },
      },
      execute: async (input) => {
        const state = deps.state();
        const period = isInsightsPeriod(input.period) ? input.period : state.settings.insightPeriod;
        if (state.insights?.period === period) return { period, insights: state.insights };
        return { period, insights: await deps.fetchInsights(period) };
      },
    },
    {
      name: "set_board_filters",
      description: "Update board search query, hidden lanes, hidden insights, or insight period.",
      inputSchema: {
        type: "object",
        properties: {
          query: { type: "string" },
          hiddenLanes: { type: "array", items: { type: "string" } },
          hiddenInsights: { type: "array", items: { type: "string" } },
          insightPeriod: { type: "string", enum: periods },
        },
      },
      execute: async (input) => {
        if (typeof input.query === "string") deps.setQuery(input.query);
        deps.updateSettings((prev) => ({
          hiddenLanes: Array.isArray(input.hiddenLanes) ? normalizeHiddenLanes(input.hiddenLanes) : prev.hiddenLanes,
          hiddenInsights: Array.isArray(input.hiddenInsights)
            ? normalizeHiddenInsights(input.hiddenInsights)
            : prev.hiddenInsights,
          insightPeriod: isInsightsPeriod(input.insightPeriod) ? input.insightPeriod : prev.insightPeriod,
        }));
        return { ok: true };
      },
    },
  ];
}
