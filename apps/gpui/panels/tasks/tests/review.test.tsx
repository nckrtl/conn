// Regression tests for the PR #756 review: subtask and timestamp decoding, permanent Gateway
// errors, insights period and Omega fallback, the repeated-cursor guard, and cold-boot
// `list_tasks`.
import { describe, expect, test } from "bun:test";
import { renderToStaticMarkup } from "react-dom/server";
import { TaskDetailView, type TaskDetailViewProps } from "../src/components/TaskDetailView";
import { DEFAULT_BOARD_SETTINGS, extractTasksPage, isPermanentTasksError } from "../src/lib/board";
import { normalizeTaskDetail } from "../src/lib/detail";
import { formatChartDateLabel, formatRelativeTimeLabel, parseDateMs } from "../src/lib/format";
import { decodeTaskInsights, insightHint, insightsShownFor } from "../src/lib/insights";
import {
  type GatewayAnswer,
  type ListSnapshot,
  failedListReadEffect,
  failedReadEffect,
  publishListRead,
  readTaskList,
} from "../src/lib/loading";
import { decodeTasksPage } from "../src/lib/omega";
import { buildTasksTools } from "../src/lib/tools";
import type { TaskDetail, TaskInsights, TaskSummary } from "../src/types";

const project = { id: 7, slug: "demo", name: "Demo" };
const row = (id: number, extra: Record<string, unknown> = {}) => ({ id, title: `Task ${id}`, status: "running", project, ...extra });

describe("subtask and timestamp decoding", () => {
  test("a missing, null or non-string subtask brief reads as empty, as Rust null_default does", () => {
    const detail = normalizeTaskDetail({
      data: row(1, {
        brief: null,
        subtasks: [
          { id: 11, position: 1, title: "No brief", status: "running" },
          { id: 12, position: 2, title: "Null brief", brief: null, deliverables: null, status: "todo" },
          { id: 13, position: 3, title: "Number brief", brief: 42, status: "completed" },
        ],
      }),
    })!;
    expect(detail.brief).toBe("");
    expect(detail.subtasks.map((s) => s.brief)).toEqual(["", "", ""]);
    expect(detail.subtasks[1]!.deliverables).toEqual([]);
  });

  test("subtasks off the contract fail the detail like try_decode_task_detail; unknown states read as unknown", () => {
    expect(normalizeTaskDetail({ data: row(1, { subtasks: [{ id: 11, position: 1, status: "todo" }] }) })).toBeNull();
    expect(
      normalizeTaskDetail({
        data: row(1, { subtasks: [{ id: 11, position: 1, title: "x", status: "todo", deliverables: [{ id: "d" }] }] }),
      }),
    ).toBeNull();
    const detail = normalizeTaskDetail({
      data: row(1, {
        subtasks: [
          { id: 11, position: 2, title: "Future", status: "paused" },
          { id: 12, position: 1, title: "Odd attention", status: "running", attention: { kind: "mystery" } },
        ],
      }),
    })!;
    expect(detail.subtasks.map((s) => [s.id, s.status, s.attention])).toEqual([
      [12, "unknown", null],
      [11, "unknown", null],
    ]);
  });

  test("subtask line counts are dropped: Orbit records no per-subtask line delta", () => {
    const detail = normalizeTaskDetail({
      data: row(1, {
        subtasks: [
          {
            id: 11,
            position: 1,
            title: "Done",
            status: "completed",
            metrics: { duration_ms: 60_000, tokens: 5000, lines_added: 12, lines_deleted: 3 },
          },
        ],
      }),
    })!;
    expect(detail.subtasks[0]!.metrics).toEqual({ duration_ms: 60_000, tokens: 5000, lines_added: null, lines_deleted: null });
  });

  test("expanding a subtask without a brief renders instead of throwing", () => {
    const detail = {
      ...row(1),
      brief: undefined,
      subtasks: [{ id: 11, position: 1, title: "Briefless", status: "running", deliverables: [], brief: undefined }],
      agents: [],
    } as unknown as TaskDetail;
    const props: TaskDetailViewProps = {
      navigation: { taskId: 1, subtaskId: null, tab: "subtasks" },
      detail,
      error: null,
      listTitle: null,
      liveStatus: "live",
      notice: null,
      expandedSubtasks: new Set([11]),
      onBack: () => {},
      onRetry: () => {},
      onOpenSubtask: () => {},
      onSetTab: () => {},
      onToggleSubtask: () => {},
      onOpenPullRequest: () => {},
      onOpenAgent: () => {},
    };
    const html = renderToStaticMarkup(<TaskDetailView {...props} />);
    expect(html).toContain("Briefless");
    expect(html).toContain("Open subtask");
    // The brief tab of the same task renders its "No brief." placeholder too.
    expect(renderToStaticMarkup(<TaskDetailView {...props} navigation={{ ...props.navigation, tab: "brief" }} />)).toContain(
      "No brief.",
    );
  });

  test("rows with a non-string timestamp are off the contract; null or absent timestamps are fine", () => {
    const page = decodeTasksPage({
      data: [
        row(1, { created_at: null, updated_at: null, last_activity_at: null }),
        row(2),
        row(3, { created_at: 1765540000 }),
        row(4, { last_activity_at: { at: "x" } }),
        row(5, { updated_at: ["2026-12-12"] }),
      ],
    })!;
    expect(page.rows.map((t) => t.id)).toEqual([1, 2]);
    expect(page.skipped).toBe(3);
    expect(normalizeTaskDetail({ data: row(3, { created_at: 1765540000 }) })).toBeNull();
  });

  test("date formatting never throws on malformed input", () => {
    const now = Date.parse("2026-12-12T12:00:00Z");
    for (const bad of [123, {}, [], true, "not a date", "", null, undefined]) {
      expect(parseDateMs(bad)).toBeNull();
      expect(formatRelativeTimeLabel(bad, now)).toBe("");
    }
    expect(formatChartDateLabel(5)).toBe("");
    expect(formatChartDateLabel(null)).toBe("");
  });
});

describe("permanent Gateway errors", () => {
  test("revoked access, disabled Tasks and deleted tasks are permanent; outages are transient", () => {
    for (const permanent of [
      { status: 401, code: null },
      { status: 403, code: "peer.identity_unknown" },
      { status: 403, code: "node_access.required" },
      { status: 404, code: "http.404" },
      { status: 404, code: null },
      { status: 410, code: null },
      { status: 409, code: "extension.disabled" },
      { status: 400, code: "forbidden" },
    ]) {
      expect(isPermanentTasksError(permanent)).toBe(true);
    }
    for (const transient of [
      { status: 0, code: null },
      { status: 408, code: null },
      { status: 429, code: "rate_limited" },
      { status: 500, code: "server.error" },
      { status: 502, code: null },
      { status: 503, code: null },
      { status: 409, code: "conflict" },
    ]) {
      expect(isPermanentTasksError(transient)).toBe(false);
    }
  });

  test("a quiet refresh keeps the board through an outage but clears it on a permanent error", () => {
    expect(failedReadEffect({ status: 503, code: null }, { quiet: true, hasData: true })).toEqual({
      showError: false,
      clearData: false,
    });
    expect(failedReadEffect({ status: 403, code: "node_access.required" }, { quiet: true, hasData: true })).toEqual({
      showError: true,
      clearData: true,
    });
    expect(failedReadEffect({ status: 404, code: "http.404" }, { quiet: true, hasData: true })).toEqual({
      showError: true,
      clearData: true,
    });
    // Nothing shown yet, or a visible reload: the error shows either way.
    expect(failedReadEffect({ status: 0, code: null }, { quiet: true, hasData: false }).showError).toBe(true);
    expect(failedReadEffect({ status: 500, code: null }, { quiet: false, hasData: true }).showError).toBe(true);
  });

  test("a revoked board read surfaces the error code the panel needs", async () => {
    const result = await readTaskList(async () => ({
      status: 403,
      body: null,
      error: "This Node has no access.",
      code: "node_access.required",
    }));
    expect(result).toEqual({
      ok: false,
      error: { message: "This Node has no access.", status: 403, code: "node_access.required" },
    });
    const thrown = await readTaskList(async () => {
      throw new Error("offline");
    });
    expect(thrown.ok).toBe(false);
    if (!thrown.ok) expect(isPermanentTasksError(thrown.error)).toBe(false);
  });
});

describe("insights period and Omega fallback", () => {
  test("another period's numbers never show under the selected period", () => {
    const week = { period: "7d" } as TaskInsights;
    expect(insightsShownFor(week, "7d")).toBe(week);
    expect(insightsShownFor(week, "30d")).toBeNull();
    expect(insightsShownFor(null, "30d")).toBeNull();
  });

  test("an Omega data array that does not decode is unreadable, not an empty legacy summary", () => {
    expect(decodeTaskInsights({ data: [{ project_id: 7, throughput: { completed: "3" } }] }, "30d")).toBeNull();
    expect(decodeTaskInsights({ data: [null] }, "30d")).toBeNull();
    // The legacy envelope needs both periods, as the native decoder does.
    expect(decodeTaskInsights({ data: { period: "30d", current: {} } }, "30d")).toBeNull();
    expect(decodeTaskInsights({ data: { period: "30d", current: { merged: 1 }, previous: {} } }, "30d")?.current.merged).toBe(1);
  });

  test("the Tasks completed hint follows what Orbit counts", () => {
    const omega = decodeTaskInsights(
      {
        data: [
          {
            project_id: 1,
            throughput: { completed: 2, failed: 0, merged: 0 },
            cycle_time_seconds: { samples: 0, p50: null, p90: null, p95: null },
            review_rounds: 0,
            failure_causes: {},
          },
        ],
      },
      "30d",
    );
    expect(insightHint("completed", omega)).toBe("Tasks that completed in the period, whether or not their PR merged.");
    const legacy = decodeTaskInsights({ data: { period: "30d", current: { merged: 4 }, previous: {} } }, "30d");
    expect(insightHint("completed", legacy)).toContain("merged");
  });
});

describe("board pagination", () => {
  test("a repeating cursor stops the read without duplicating cards", async () => {
    const paths: string[] = [];
    const pages: Record<string, unknown> = {
      "/tasks?limit=100": { data: [row(1), row(2)], meta: { next_cursor: "c1" } },
      "/tasks?limit=100&cursor=c1": { data: [row(3)], meta: { next_cursor: "c1" } },
    };
    const result = await readTaskList(async (path): Promise<GatewayAnswer> => {
      paths.push(path);
      return { status: 200, body: pages[path], error: null, code: null };
    });
    expect(paths).toEqual(["/tasks?limit=100", "/tasks?limit=100&cursor=c1"]);
    expect(result.ok && result.tasks.map((t) => t.id)).toEqual([1, 2, 3]);
  });

  test("an unreadable page fails the read", async () => {
    const result = await readTaskList(async () => ({ status: 200, body: { tasks: [] }, error: null, code: null }));
    expect(result.ok).toBe(false);
    expect(extractTasksPage({ tasks: [] })).toEqual({ rows: [], nextCursor: null });
  });
});

describe("cold-boot list_tasks", () => {
  /**
   * Models the App: `rendered` is React state, which reaches the snapshot the tools read
   * (`stateRef.current`) only when React renders, a macrotask later. The first board read
   * publishes to the snapshot itself before it wakes the waiting tool call.
   */
  function coldBoot() {
    const snapshot: ListSnapshot & { query: string; settings: typeof DEFAULT_BOARD_SETTINGS; insights: null } = {
      tasks: [],
      listLoaded: false,
      query: "",
      settings: DEFAULT_BOARD_SETTINGS,
      insights: null,
    };
    let rendered: TaskSummary[] = [];
    let wake!: () => void;
    const listReady = new Promise<void>((done) => {
      wake = done;
    });
    const tools = buildTasksTools({
      state: () => snapshot,
      whenListReady: () => listReady,
      openTask: () => {},
      showBoard: () => {},
      setQuery: () => {},
      updateSettings: () => {},
      fetchInsights: async () => null,
    });
    const finishRead = (tasks: TaskSummary[] | null) => {
      // setTasks: React renders later and only then copies its state into the snapshot.
      if (tasks) rendered = tasks;
      setTimeout(() => {
        snapshot.tasks = rendered;
      }, 0);
      publishListRead(snapshot, tasks, wake);
    };
    const listTasks = (input: Record<string, unknown> = {}) =>
      tools.find((t) => t.name === "list_tasks")!.execute(input) as Promise<{ total: number; tasks: TaskSummary[] }>;
    return { snapshot, finishRead, listTasks };
  }

  test("waits for the first board read and sees it before React renders", async () => {
    const boot = coldBoot();
    const pending = boot.listTasks();
    let settled = false;
    void pending.then(() => {
      settled = true;
    });
    await Promise.resolve();
    expect(settled).toBe(false);
    boot.finishRead(decodeTasksPage({ data: [row(1), row(2)] })!.rows);
    const answer = await pending;
    expect(answer.total).toBe(2);
    expect(boot.snapshot.listLoaded).toBe(true);
  });

  test("a permanent failure on the first read publishes an empty board, not stale tasks", async () => {
    const boot = coldBoot();
    boot.snapshot.tasks = decodeTasksPage({ data: [row(9)] })!.rows;
    const pending = boot.listTasks();
    const effect = failedListReadEffect({ status: 403, code: "node_access.required" }, { quiet: true, hasData: true });
    boot.finishRead(effect.clearTasks ? [] : null);
    expect((await pending).total).toBe(0);
  });

  test("a transient failure keeps the board the snapshot already has", async () => {
    const boot = coldBoot();
    boot.snapshot.tasks = decodeTasksPage({ data: [row(9)] })!.rows;
    const pending = boot.listTasks();
    const effect = failedListReadEffect({ status: 503, code: null }, { quiet: true, hasData: true });
    boot.finishRead(effect.clearTasks ? [] : null);
    expect((await pending).total).toBe(1);
  });
});

describe("permanent board errors close the open task", () => {
  test("revoked access, disabled Tasks or a lost Node clear the board and the open task", () => {
    for (const error of [
      { status: 401, code: null },
      { status: 403, code: "peer.identity_unknown" },
      { status: 403, code: "node_access.required" },
      { status: 409, code: "extension.disabled" },
    ]) {
      expect(failedListReadEffect(error, { quiet: true, hasData: true })).toEqual({
        showError: true,
        clearTasks: true,
        clearOpenTask: true,
      });
    }
    expect(failedListReadEffect({ status: 502, code: null }, { quiet: true, hasData: true })).toEqual({
      showError: false,
      clearTasks: false,
      clearOpenTask: false,
    });
  });
});
