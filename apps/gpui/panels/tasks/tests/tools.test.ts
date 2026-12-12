import { describe, expect, test } from "bun:test";
import manifest from "../conn-panel.json";
import { DEFAULT_BOARD_SETTINGS } from "../src/lib/board";
import { type TasksToolState, buildTasksTools } from "../src/lib/tools";
import type { BoardSettings, TaskInsights, TaskSummary } from "../src/types";

function task(id: number, status: TaskSummary["status"], title = `Task ${id}`): TaskSummary {
  return { id, status, title, project: { id: 1, slug: "conn", name: "Conn" } };
}

function harness(initial: Partial<TasksToolState> = {}) {
  const calls: string[] = [];
  let settings: BoardSettings = DEFAULT_BOARD_SETTINGS;
  let query = initial.query ?? "";
  const state = (): TasksToolState => ({
    tasks: initial.tasks ?? [task(1, "todo", "Write docs"), task(2, "running", "Fix bug"), task(3, "completed")],
    query,
    settings,
    insights: initial.insights ?? null,
  });
  const tools = buildTasksTools({
    state,
    openTask: (id) => calls.push(`open:${id}`),
    showBoard: () => calls.push("board"),
    setQuery: (q) => {
      query = q;
    },
    updateSettings: (updater) => {
      settings = updater(settings);
    },
    fetchInsights: async (period) => {
      calls.push(`fetch:${period}`);
      return null;
    },
  });
  const run = (name: string, input: Record<string, unknown> = {}) =>
    tools.find((t) => t.name === name)!.execute(input) as Promise<Record<string, unknown>>;
  return { tools, run, calls, settings: () => settings, query: () => query };
}

describe("WebMCP tools", () => {
  test("match the names, annotations and input schemas in conn-panel.json", () => {
    const { tools } = harness();
    expect(tools.map((t) => t.name)).toEqual(manifest.tools.map((t) => t.name));
    for (const declared of manifest.tools) {
      const tool = tools.find((t) => t.name === declared.name)!;
      expect(tool.inputSchema).toEqual(declared.inputSchema);
      expect(tool.annotations ?? null).toEqual((declared as { annotations?: unknown }).annotations ?? null);
    }
  });

  test("list_tasks filters by query and native lane", async () => {
    const { run } = harness();
    expect(await run("list_tasks")).toMatchObject({ total: 3 });
    const inProgress = await run("list_tasks", { lane: "in_progress" });
    expect((inProgress.tasks as TaskSummary[]).map((t) => t.id)).toEqual([2]);
    const searched = await run("list_tasks", { query: "docs" });
    expect(searched.total).toBe(1);
    // An unknown lane lists every matching task rather than none.
    expect((await run("list_tasks", { lane: "attention" })).tasks).toHaveLength(3);
  });

  test("open_task validates the id; close_task returns to the board", async () => {
    const { run, calls } = harness();
    await expect(run("open_task", { taskId: 0 })).rejects.toThrow("positive integer");
    await expect(run("open_task", { taskId: "abc" })).rejects.toThrow();
    expect(await run("open_task", { taskId: 42 })).toEqual({ ok: true, taskId: 42 });
    expect(await run("close_task")).toEqual({ ok: true });
    expect(calls).toEqual(["open:42", "board"]);
  });

  test("get_insights returns loaded insights for the period, else reads Orbit", async () => {
    const insights = { period: "30d" } as TaskInsights;
    const { run, calls } = harness({ insights });
    expect(await run("get_insights")).toEqual({ period: "30d", insights });
    expect(await run("get_insights", { period: "7d" })).toEqual({ period: "7d", insights: null });
    expect(calls).toEqual(["fetch:7d"]);
  });

  test("set_board_filters normalizes lanes, insights and period", async () => {
    const h = harness();
    await h.run("set_board_filters", {
      query: "orbit",
      hiddenLanes: ["backlog", "todo", "in_progress", "done", "review"],
      hiddenInsights: ["spent", "nope", "spent"],
      insightPeriod: "24h",
    });
    expect(h.query()).toBe("orbit");
    expect(h.settings()).toEqual({
      hiddenLanes: ["backlog", "todo", "in_progress"],
      hiddenInsights: ["spent"],
      insightPeriod: "24h",
    });
    await h.run("set_board_filters", { insightPeriod: "1y" });
    expect(h.settings().insightPeriod).toBe("24h");
  });
});
