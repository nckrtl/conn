import { describe, expect, test } from "bun:test";
import { extractTasksPage } from "../src/lib/board";
import { normalizeTaskDetail } from "../src/lib/detail";
import {
  decodeTaskInsights,
  insightByProvider,
  insightChangeText,
  insightHint,
  insightResult,
  insightTrend,
  INSIGHTS,
} from "../src/lib/insights";
import {
  decodeOmegaInsights,
  decodeTasksPage,
  hydrateTaskWorkspaces,
  hydrateWorkspaces,
  instancesQueryFor,
} from "../src/lib/omega";
import type { TaskSummary } from "../src/types";

// The Omega task view, as `crates/conn-orbit/src/client.rs` tests read it.
const omegaTask = {
  id: 42,
  instance_id: null,
  parent_id: null,
  project: { id: 7, slug: "demo", name: "Demo", code: "DMO" },
  title: "Fix the demo",
  brief: "Deliver it",
  status: "waiting_for_review",
  pull_request: { number: 19, url: "https://example.test/pull/19", commit: "0123456789" },
  needs_attention: true,
  attention: { reason: "agent_question", message: "Which report?", since: "2026-12-09T12:00:00Z" },
  deliverables: [{ id: "check", type: "command", description: "Run checks", command: "cargo test", directory: "." }],
  subtasks: [
    {
      id: 44,
      parent_id: 42,
      position: 2,
      title: "Fix it",
      brief: "",
      status: "todo",
    },
    {
      id: 43,
      parent_id: 42,
      position: 1,
      title: "Read the report",
      brief: "Read it",
      status: "reviewing",
      deliverables: [{ id: "report", type: "review", description: "Check the report" }],
    },
  ],
};

const instanceRow = {
  id: 3482,
  name: "task-482",
  status: "active",
  power: "awake",
  node: "beast",
  project: "conn",
  project_id: 78,
  branch: "fix/demo",
  conn: { environment_id: "env-1", url: "https://task-482.beast.orbit" },
};

function linked(id: number, instanceId: number | null, slug = "conn"): TaskSummary {
  return {
    id,
    title: `Task ${id}`,
    status: "running",
    instance_id: instanceId,
    workspace: null,
    project: { id: 78, slug, name: "Conn" },
  };
}

describe("Orbit Omega task list", () => {
  test("decodes a page: attention kind and question, subtask counts and the cursor", () => {
    const page = decodeTasksPage({ data: [omegaTask], meta: { next_cursor: "3432" } })!;
    expect(page.nextCursor).toBe("3432");
    expect(page.skipped).toBe(0);
    const task = page.rows[0]!;
    expect(task.attention).toMatchObject({ kind: "question", question: "Which report?" });
    expect(task.subtask_counts).toEqual({ total: 2, todo: 1, running: 1, completed: 0, failed: 0, cancelled: 0 });
    expect(task.pull_request?.number).toBe(19);
    expect(task.workspace ?? null).toBeNull();
  });

  test("maps approval to direction and any other reason to failure", () => {
    const row = (reason: string) => ({ ...omegaTask, attention: { reason, message: "x" } });
    const page = decodeTasksPage({ data: [row("approval"), row("check_failed")], meta: { next_cursor: null } })!;
    expect(page.rows.map((t) => t.attention?.kind)).toEqual(["direction", "failure"]);
    expect(page.rows[0]!.attention?.question).toBeUndefined();
    expect(page.nextCursor).toBeNull();
  });

  test("leaves out rows off the contract, not the page", () => {
    const page = decodeTasksPage({
      data: [
        omegaTask,
        { ...omegaTask, id: 43, status: "future_status" },
        { ...omegaTask, id: 44, pull_request: { number: 1, url: "u", state: "draft" } },
        { ...omegaTask, id: 45, attention: { kind: "mystery" } },
        { ...omegaTask, id: 46, project: null },
        { id: "47" },
        { ...omegaTask, id: 48, project: { id: 7, slug: null, name: null } },
      ],
    })!;
    expect(page.rows.map((t) => t.id)).toEqual([42, 48]);
    expect(page.skipped).toBe(5);
    expect(page.rows[1]!.project).toMatchObject({ slug: "", name: "" });
  });

  test("rejects an envelope that is not a list", () => {
    expect(decodeTasksPage({ tasks: [omegaTask] })).toBeNull();
    expect(decodeTasksPage({ data: [], meta: { next_cursor: 5 } })).toBeNull();
    expect(extractTasksPage({ data: {} })).toEqual({ rows: [], nextCursor: null });
  });
});

describe("Orbit Omega task detail", () => {
  test("decodes the detail with subtasks in position order", () => {
    const detail = normalizeTaskDetail({ data: omegaTask })!;
    expect(detail.id).toBe(42);
    expect(detail.subtasks.map((s) => s.id)).toEqual([43, 44]);
    expect(detail.subtasks[0]!.deliverables[0]!.id).toBe("report");
    expect(detail.subtasks[1]!.deliverables).toEqual([]);
    expect(detail.attention?.kind).toBe("question");
    expect(detail.agents).toEqual([]);
  });

  test("sets aside literals it does not name instead of failing", () => {
    const detail = normalizeTaskDetail({
      data: {
        ...omegaTask,
        attention: { kind: "mystery" },
        pull_request: { number: 19, url: "u", state: "draft" },
        workspace: { instance_id: 1, name: "w", status: "active", power_state: "hibernating" },
      },
    })!;
    expect(detail.attention).toBeNull();
    expect(detail.pull_request?.state).toBeNull();
    expect(detail.workspace?.power_state).toBeNull();
  });
});

describe("Orbit Omega workspace hydration", () => {
  test("gives tasks with an Instance and no workspace the Instance's workspace", () => {
    const [hydrated, untouched, noInstance] = hydrateWorkspaces(
      [linked(1, 3482), { ...linked(2, 3482), workspace: { instance_id: 9, name: "kept", status: "active" } }, linked(3, null)],
      [instanceRow, { id: "bad" }],
    );
    expect(hydrated!.workspace).toEqual({
      instance_id: 3482,
      name: "task-482",
      status: "active",
      power_state: "running",
      node: { id: 0, name: "beast" },
      branch: "fix/demo",
      conn_environment_id: "env-1",
    });
    expect(untouched!.workspace?.name).toBe("kept");
    expect(noInstance!.workspace).toBeNull();
  });

  test("maps destroying to removing and asleep to stopped", () => {
    const [task] = hydrateWorkspaces([linked(1, 5)], [{ id: 5, name: "x", status: "destroying", power: "asleep" }]);
    expect(task!.workspace).toMatchObject({ status: "removing", power_state: "stopped", node: null, branch: null });
  });

  test("asks for Instances only when needed, narrowed to a lone task's project", () => {
    expect(instancesQueryFor([linked(1, null)])).toBeNull();
    expect(instancesQueryFor([linked(1, 5, "demo")])?.toString()).toBe("limit=200&project=demo");
    expect(instancesQueryFor([linked(1, 5), linked(2, 6)])?.toString()).toBe("limit=200");
  });

  test("follows Instance pages and stays best-effort when they fail", async () => {
    const paths: string[] = [];
    const pages: Record<string, unknown> = {
      "/instances?limit=200": { data: [{ id: 6, name: "first" }], meta: { next_cursor: "p2" } },
      "/instances?limit=200&cursor=p2": { data: [instanceRow], meta: { next_cursor: null } },
    };
    const tasks = [linked(1, 6), linked(2, 3482)];
    const hydrated = await hydrateTaskWorkspaces(tasks, async (path) => {
      paths.push(path);
      return pages[path];
    });
    expect(paths).toEqual(["/instances?limit=200", "/instances?limit=200&cursor=p2"]);
    expect(hydrated.map((t) => t.workspace?.name)).toEqual(["first", "task-482"]);

    const failed = await hydrateTaskWorkspaces(tasks, async () => {
      throw new Error("node_access.required");
    });
    expect(failed.map((t) => t.workspace)).toEqual([null, null]);

    // A cursor seen twice stops the read instead of looping.
    const looping = await hydrateTaskWorkspaces(tasks, async () => ({ data: [], meta: { next_cursor: "same" } }));
    expect(looping.map((t) => t.workspace)).toEqual([null, null]);

    let called = false;
    await hydrateTaskWorkspaces([linked(1, null)], async () => {
      called = true;
      return null;
    });
    expect(called).toBe(false);
  });
});

describe("Orbit Omega insights", () => {
  const omegaInsights = {
    data: [
      {
        project_id: 7,
        throughput: { completed: 3, failed: 1, merged: 2 },
        cycle_time_seconds: { samples: 3, p50: 60, p90: 100, p95: 100 },
        review_rounds: 4,
        failure_causes: { check_failed: 1 },
      },
      {
        project_id: 8,
        throughput: { completed: 5, failed: 0, merged: 5 },
        cycle_time_seconds: { samples: 0, p50: null, p90: null, p95: null },
        review_rounds: 2,
        failure_causes: {},
      },
    ],
  };

  test("sums per-Project throughput and review rounds", () => {
    const insights = decodeOmegaInsights(omegaInsights, "7d")!;
    expect(insights.period).toBe("7d");
    expect(insights.current).toEqual({ tasks: 9, completed: 8, merged: 7, review_rounds: 6 });
    expect(insights.previous).toEqual({});
    expect(insights.daily).toEqual([]);
    expect(insights.projects?.[0]?.cycle_time_seconds.p50).toBe(60);
    expect(insights.projects?.[0]?.failure_causes.check_failed).toBe(1);
  });

  test("the board reads completed tasks and shows no change without an earlier period", () => {
    const insights = decodeTaskInsights(omegaInsights, "30d")!;
    const completed = insightResult(insights, "completed");
    expect(completed).toEqual({ value: 8, change: null });
    expect(insightChangeText(INSIGHTS[0]!, completed)).toBe("No earlier data");
    expect(insightResult(insights, "spent").value).toBeNull();
  });

  test("falls back to the legacy envelope when the answer is not Omega's", () => {
    expect(decodeOmegaInsights({ data: [{ project_id: 7 }] }, "7d")).toBeNull();
    expect(decodeOmegaInsights({ data: { current: {} } }, "7d")).toBeNull();
    const legacy = decodeTaskInsights(
      { data: { period: "7d", current: { merged: 12 }, previous: { merged: 10 }, daily: [] } },
      "7d",
    )!;
    expect(insightResult(legacy, "completed")).toEqual({ value: 12, change: 20 });
    expect(legacy.projects).toBeUndefined();
  });

  test("an empty Omega answer is zeros, not dashes", () => {
    const insights = decodeOmegaInsights({ data: [] }, "24h")!;
    expect(insights.current).toEqual({ tasks: 0, completed: 0, merged: 0, review_rounds: 0 });
  });
});

// Orbit PR #113: Omega counts completed tasks that have not merged yet.
describe("completed tasks that have not merged yet", () => {
  const project = {
    project_id: 7,
    throughput: { completed: 2, failed: 0, merged: 0 },
    cycle_time_seconds: { samples: 2, p50: 60, p90: 90, p95: 95 },
    review_rounds: 1,
    failure_causes: {},
  };
  const bucket = (key: "date" | "hour", at: string, completed: number) => ({
    [key]: at,
    tasks: completed,
    completed,
    merged: 0,
  });
  const wire = (period: "7d" | "24h", daily: unknown[], hourly: unknown[]) => ({
    data: {
      period,
      current: { tasks: 2, completed: 2, merged: 0 },
      previous: { tasks: 0, completed: 0, merged: 0 },
      weekly: [],
      daily,
      hourly,
      breakdowns: {
        model: [
          { key: "claude-opus-5-5", label: "Opus", tasks: 1, completed: 1, merged: 0 },
          { key: "gpt-5.5-codex", label: "Codex", tasks: 1, completed: 1, merged: 0 },
        ],
      },
      projects: [project],
    },
  });
  const cases = [
    wire("7d", [bucket("date", "2026-11-18", 0), bucket("date", "2026-11-19", 2)], []),
    wire("24h", [], [bucket("hour", "2026-11-19T10:00:00+00:00", 1), bucket("hour", "2026-11-19T11:00:00+00:00", 1)]),
  ];

  for (const raw of cases) {
    test(`the headline, sparkline and provider split agree (${raw.data.period})`, () => {
      const insights = decodeTaskInsights(raw, raw.data.period)!;
      expect(insights.projects?.[0]?.throughput.completed).toBe(2);
      expect(insightResult(insights, "completed").value).toBe(2);
      expect(insightTrend(insights, "completed")!.at(-1)!.value).toBe(2);
      expect(insightByProvider(insights, "completed")).toEqual([
        { provider: "Codex", value: 1 },
        { provider: "Claude", value: 1 },
      ]);
      // Merge-based numbers still read merges.
      expect(insightByProvider(insights, "tokens")).toEqual([
        { provider: "Codex", value: null },
        { provider: "Claude", value: null },
      ]);
      expect(insightHint("completed", insights)).toBe(
        "Tasks that completed in the period, whether or not their PR merged.",
      );
    });
  }
});

describe("summary envelope edge cases match the native decoder", () => {
  const wire = (projects: unknown, daily: unknown[] = []) => ({
    data: { period: "7d", current: { tasks: 2, merged: 0 }, previous: {}, daily, projects },
  });
  const goodProject = {
    project_id: 8,
    throughput: { completed: 2, failed: 0, merged: 0 },
    cycle_time_seconds: { samples: 0, p50: null, p90: null, p95: null },
    review_rounds: 0,
    failure_causes: {},
  };

  test("drops malformed project rows and keeps the merges hint", () => {
    const insights = decodeTaskInsights(wire([{ project_id: 7, throughput: {} }]), "7d")!;
    expect(insights.projects).toEqual([]);
    expect(insightHint("completed", insights)).toStartWith("Tasks that merged in the period.");
    const mixed = decodeTaskInsights(wire([{ project_id: 7, throughput: {} }, goodProject]), "7d")!;
    expect(mixed.projects?.map((p) => p.project_id)).toEqual([8]);
  });

  test("ignores projects that are not an array", () => {
    for (const projects of [7, "seven", { project_id: 7 }]) {
      const insights = decodeTaskInsights(wire(projects), "7d")!;
      expect(insights).not.toBeNull();
      expect(insights.projects).toBeUndefined();
    }
  });

  test("keeps buckets with completed but no merged, drops buckets with neither", () => {
    const insights = decodeTaskInsights(
      wire(undefined, [
        { date: "2026-11-17", completed: 2 },
        { date: "2026-11-18", completed: 1, merged: null },
        { date: "2026-11-19", merged: 3 },
        { date: "2026-11-20", tasks: 4 },
      ]),
      "7d",
    )!;
    expect(insights.daily.map((b) => [b.date, b.merged, b.values.completed ?? null])).toEqual([
      ["2026-11-17", 0, 2],
      ["2026-11-18", 0, 1],
      ["2026-11-19", 3, null],
    ]);
  });
});
