import { describe, expect, test } from "bun:test";
import { extractOrbitErrorCode, extractOrbitErrorMessage } from "../src/bridge";
import {
  extractTasksPage,
  filterTasks,
  groupTasksByLane,
  laneForTask,
  normalizeHiddenLanes,
  parsePullRequestUrlParts,
  taskCardDetail,
  taskCardTimeLabel,
  taskProjectMonogram,
  taskStatusDot,
  tasksBoardLanes,
  tasksErrorNotice,
} from "../src/lib/board";
import { agentRowText, agentsFor, subtaskLead, subtaskStatusText, taskUsage } from "../src/lib/detail";
import { formatChartDateLabel, formatDuration, formatRelativeTimeLabel, formatTokens } from "../src/lib/format";
import {
  CARD_HEIGHT_PX,
  INSIGHTS,
  decodeTaskInsights,
  formatInsightValue,
  hoverIndexFromX,
  insightByProvider,
  insightChangeText,
  insightChangeTone,
  insightGridLayout,
  insightResult,
  insightTrend,
  niceScale,
  sparklineHeight,
  stripHeight,
  xAxisIndices,
} from "../src/lib/insights";
import type { TaskAgent, TaskDetail, TaskSummary } from "../src/types";

function makeTask(partial: Partial<TaskSummary> & { id: number; status: TaskSummary["status"] }): TaskSummary {
  return {
    title: `Task #${partial.id}`,
    project: { id: 1, slug: "conn", name: "Conn" },
    created_at: "2026-11-17T15:00:00+00:00",
    updated_at: "2026-11-17T15:00:00+00:00",
    ...partial,
  };
}

const spec = (id: string) => INSIGHTS.find((s) => s.id === id)!;

describe("board lanes and cards", () => {
  test("puts statuses in the four native lanes and unknown statuses in the backlog", () => {
    const status = (s: string) => laneForTask(makeTask({ id: 1, status: s as TaskSummary["status"] }));
    expect(status("backlog")).toBe("backlog");
    expect(status("todo")).toBe("todo");
    expect(status("reserved")).toBe("todo");
    expect(status("running")).toBe("in_progress");
    expect(status("waiting_for_review")).toBe("in_progress");
    expect(status("failed")).toBe("done");
    expect(status("cancelled")).toBe("done");
    expect(status("future_unknown_status")).toBe("backlog");
  });

  test("search matches title, project, task number with or without # and machine", () => {
    const tasks = [
      makeTask({
        id: 42,
        status: "running",
        title: "Extract conn-settings",
        workspace: { instance_id: 1, name: "w", status: "running", node: { id: 1, name: "beast" } },
      }),
      makeTask({ id: 99, status: "completed", title: "Fix CSS", project: { id: 2, slug: "orbit", name: "Orbit" } }),
    ];
    expect(filterTasks(tasks, "#42").map((t) => t.id)).toEqual([42]);
    expect(filterTasks(tasks, "42").map((t) => t.id)).toEqual([42]);
    expect(filterTasks(tasks, "orbit").map((t) => t.id)).toEqual([99]);
    expect(filterTasks(tasks, "BEAST").map((t) => t.id)).toEqual([42]);
    const lanes = tasksBoardLanes(tasks, "css", ["todo"]);
    expect(lanes.map((l) => l.id)).toEqual(["backlog", "in_progress", "done"]);
    expect(lanes.find((l) => l.id === "done")).toMatchObject({ total: 1 });
    expect(lanes.find((l) => l.id === "in_progress")).toMatchObject({ total: 1, tasks: [] });
  });

  test("never hides every lane", () => {
    expect(normalizeHiddenLanes(["backlog", "todo", "in_progress", "done"])).toHaveLength(3);
    expect(normalizeHiddenLanes(["attention", "todo", "todo"])).toEqual(["todo"]);
  });

  test("status dots and card time labels follow the native card", () => {
    const now = Date.parse("2026-11-17T16:11:09Z");
    const working = makeTask({ id: 1, status: "running", created_at: "2026-11-17T15:30:00+00:00" });
    const question = makeTask({ id: 2, status: "running", attention: { kind: "question", question: "Continue?" } });
    const blocked = makeTask({ id: 3, status: "running", attention: { kind: "failure", reason: "CI" } });
    const done = makeTask({ id: 4, status: "completed", last_activity_at: "2026-11-15T16:11:09+00:00" });
    expect(taskStatusDot(working)).toBe("working");
    expect(taskStatusDot(question)).toBe("waiting");
    expect(taskStatusDot(blocked)).toBe("failed");
    expect(taskStatusDot(done)).toBe("done");
    expect(taskStatusDot(makeTask({ id: 5, status: "cancelled" }))).toBeNull();
    expect(taskStatusDot(makeTask({ id: 6, status: "todo" }))).toBeNull();
    expect(taskCardTimeLabel(working, now)).toBe("41m");
    expect(taskCardTimeLabel(done, now)).toBe("2d ago");
  });

  test("card detail shows subtasks from two and the machine", () => {
    const counts = { total: 4, todo: 1, running: 1, completed: 2, failed: 0, cancelled: 0 };
    const task = makeTask({
      id: 1,
      status: "running",
      subtask_counts: counts,
      workspace: { instance_id: 1, name: "w", status: "running", node: { id: 1, name: "nick" } },
    });
    expect(taskCardDetail(task)).toBe("2/4 subtasks · nick");
    expect(taskCardDetail(makeTask({ id: 2, status: "todo", subtask_counts: { ...counts, total: 1 } }))).toBe("");
  });

  test("project monogram is the initial and a palette color from the slug", () => {
    const mono = taskProjectMonogram({ id: 78, slug: "orbit", name: "orbit" });
    expect(mono.letter).toBe("O");
    // "orbit" char codes sum to 544; 544 % 18 = 4 → yellow.
    expect(mono.color).toBe("yellow");
  });

  test("error notices use the native titles", () => {
    expect(tasksErrorNotice({ status: 403, code: "peer.identity_unknown" })).toEqual({
      title: "This device is not an Orbit Node",
      icon: "lock",
    });
    expect(tasksErrorNotice({ status: 409, code: "extension.disabled" }).title).toBe("Tasks are turned off in Orbit");
    expect(tasksErrorNotice({ status: 0, code: null })).toEqual({ title: "Tasks are unavailable", icon: "unplug" });
  });

  test("extracts meta.next_cursor pagination and skips rows off the contract", () => {
    const page = extractTasksPage({
      data: [makeTask({ id: 7, status: "todo" }), { id: "bad" }],
      meta: { next_cursor: "cursor-page-2" },
    });
    expect(page.rows.map((r) => r.id)).toEqual([7]);
    expect(page.nextCursor).toBe("cursor-page-2");
    expect(groupTasksByLane(page.rows).todo.map((t) => t.id)).toEqual([7]);
    expect(extractTasksPage({ data: [], meta: { next_cursor: null } }).nextCursor).toBeNull();
  });
});

describe("number and date text", () => {
  test("formats tokens and durations exactly like the native panel", () => {
    expect(formatTokens(0)).toBe("0");
    expect(formatTokens(999)).toBe("999");
    expect(formatTokens(999.6)).toBe("1K");
    expect(formatTokens(12_500)).toBe("12.5K");
    expect(formatTokens(999_999)).toBe("1M");
    expect(formatTokens(1_410_000)).toBe("1.41M");
    expect(formatTokens(2_000_000)).toBe("2M");
    expect(formatTokens(1_030_000_000)).toBe("1.03B");
    expect(formatTokens(941_600_000)).toBe("942M");
    expect(formatDuration(59_999)).toBe("59s");
    expect(formatDuration(38 * 60_000)).toBe("38m");
    expect(formatDuration((24 * 60 + 24) * 60_000)).toBe("24h 24m");
    expect(formatDuration(Number.NaN)).toBe("0s");
  });

  test("relative times and chart dates", () => {
    const now = Date.parse("2026-11-17T16:11:09Z");
    expect(formatRelativeTimeLabel("2026-11-17T16:10:40+00:00", now)).toBe("just now");
    expect(formatRelativeTimeLabel("2026-11-17T15:59:00+00:00", now)).toBe("12m ago");
    expect(formatRelativeTimeLabel("2026-11-17T11:11:09+00:00", now)).toBe("5h ago");
    expect(formatRelativeTimeLabel("invalid", now)).toBe("");
    expect(formatChartDateLabel("2026-11-18")).toBe("18 Nov");
    expect(formatChartDateLabel("2026-11-19T09:30:00+00:00")).toBe("09:30");
  });
});

describe("insights", () => {
  const raw = {
    data: {
      period: "30d",
      current: { merged: 12, tokens: 2_400_000, pr_first_pass: 0.75, lead_time_ms: 50_000 },
      previous: { merged: 10, tokens: 2_000_000, pr_first_pass: 0.65, lead_time_ms: 100_000 },
      daily: [
        { date: "2026-11-20", merged: 2 },
        { date: "2026-11-22", merged: 4, tokens: 1000 },
      ],
      breakdowns: {
        model: [
          { key: "gpt-5", label: "gpt-5", merged: 3, lead_time_ms: 100 },
          { key: "claude-opus", label: "claude-opus", merged: 1, lead_time_ms: 300 },
          { key: "claude-sonnet", label: "claude-sonnet", merged: 3, lead_time_ms: 100 },
        ],
      },
    },
  };

  test("values, changes, tones and change text, lower-is-better included", () => {
    const insights = decodeTaskInsights(raw, "30d")!;
    expect(insights.period).toBe("30d");
    const completed = insightResult(insights, "completed");
    expect(completed).toEqual({ value: 12, change: 20 });
    expect(insightChangeText(spec("completed"), completed)).toBe("+20%");
    expect(insightChangeTone(spec("completed"), completed.change)).toBe("good");
    const delivery = insightResult(insights, "delivery");
    expect(insightChangeText(spec("delivery"), delivery)).toBe("−50%");
    expect(insightChangeTone(spec("delivery"), delivery.change)).toBe("good");
    expect(insightChangeTone(spec("spent"), 20)).toBe("neutral");
    const firstPass = insightResult(insights, "firstPass");
    expect(insightChangeText(spec("firstPass"), firstPass)).toBe("+10 pts");
    expect(insightChangeText(spec("mergeWait"), insightResult(insights, "mergeWait"))).toBeNull();
    expect(insightChangeText(spec("tokens"), { value: 5, change: null })).toBe("No earlier data");
    expect(formatInsightValue("firstPass", 0.78)).toBe("78%");
    expect(formatInsightValue("reviewRounds", 1.44)).toBe("1.4");
  });

  test("trend lines run over the whole period with empty buckets as zero", () => {
    const insights = decodeTaskInsights(raw, "30d")!;
    const spent = insightTrend(insights, "spent")!;
    // 30 daily slots ending at the newest bucket.
    expect(spent).toHaveLength(30);
    expect(spent.at(-1)).toEqual({ date: "2026-11-22", value: 1000 });
    expect(spent.at(-2)).toEqual({ date: "2026-11-21", value: 0 });
    // Merges: a 7-day trailing sum every 2 days, ending at the newest bucket.
    const completed = insightTrend(insights, "completed")!;
    expect(completed.at(-1)).toEqual({ date: "2026-11-22", value: 6 });
    expect(insightTrend(null, "spent")).toBeNull();
  });

  test("provider breakdown sums merges and weights other numbers by merges", () => {
    const insights = decodeTaskInsights(raw, "30d")!;
    expect(insightByProvider(insights, "completed")).toEqual([
      { provider: "Codex", value: 3 },
      { provider: "Claude", value: 4 },
    ]);
    expect(insightByProvider(insights, "delivery")).toEqual([
      { provider: "Codex", value: 100 },
      { provider: "Claude", value: 150 },
    ]);
    expect(insightByProvider(insights, "spent")).toEqual([]);
  });

  test("strip geometry keeps the same height when a chart opens", () => {
    expect(insightGridLayout(8)).toEqual({ columns: 4, rows: 2, lastSpan: 1 });
    expect(insightGridLayout(7)).toEqual({ columns: 4, rows: 2, lastSpan: 2 });
    expect(insightGridLayout(2)).toEqual({ columns: 2, rows: 1, lastSpan: 1 });
    expect(CARD_HEIGHT_PX).toBe(103 * 1.25);
    expect(stripHeight(1)).toBe(168 * 1.25);
    expect(stripHeight(2)).toBe(206 * 1.25);
    expect(sparklineHeight(CARD_HEIGHT_PX)).toBe(28 + (128.75 - 103));
  });

  test("chart scales, axis indices and hover snapping", () => {
    expect(niceScale(2, 140)).toEqual({ low: 0, high: 150, ticks: [0, 50, 100, 150] });
    expect(xAxisIndices(7)).toEqual([0, 3, 6]);
    expect(xAxisIndices(1)).toEqual([0]);
    expect(hoverIndexFromX(10, 20, 100, 5)).toBeNull();
    expect(hoverIndexFromX(70, 20, 100, 5)).toBe(2);
    expect(hoverIndexFromX(120, 20, 100, 5)).toBe(4);
  });
});

describe("task detail", () => {
  const agent = (partial: Partial<TaskAgent> & { id: number }): TaskAgent => ({
    role: "implementer",
    current: true,
    attempt: 1,
    subtask_ids: [],
    ...partial,
  });
  const detail: TaskDetail = {
    ...makeTask({ id: 10, status: "running", title: "Ship it" }),
    brief: "Do it",
    execution: { implementer_mode: "per_subtask" },
    metrics: { duration_ms: 3_900_000, tokens: 1_410_000, lines_added: 1200, lines_deleted: 30 },
    subtasks: [
      { id: 1, position: 1, title: "Plan", brief: "", deliverables: [], status: "completed" },
      { id: 2, position: 2, title: "Build", brief: "", deliverables: [], status: "running", current_implementer_agent_id: 21 },
      { id: 3, position: 3, title: "Ship", brief: "", deliverables: [], status: "todo" },
    ],
    agents: [
      agent({ id: 20, subtask_ids: [1], current: false, attempt: 1, model: "gpt-5.5", provider: "codex" }),
      agent({ id: 21, subtask_ids: [2], state: "working", model: "claude-opus-5-5", provider: "claude", conn: { environment_id: "env", thread_id: "t" } }),
      agent({ id: 22, role: "reviewer", subtask_ids: [2], attempt: 2, state: "asking_for_input" }),
    ],
  };

  test("subtask leads and status text", () => {
    expect(subtaskLead(detail, detail.subtasks[1]!)).toMatchObject({ kind: "agent", tone: "info" });
    expect(subtaskLead(detail, detail.subtasks[2]!)).toEqual({ kind: "not_started" });
    expect(subtaskStatusText(detail.subtasks[1]!, detail)).toBe("In progress");
    expect(subtaskStatusText(detail.subtasks[2]!, detail)).toBe("Not started");
  });

  test("agents tab rows, earlier attempts and the host labels", () => {
    const model = agentsFor(detail, null);
    expect(model.current.map((r) => r.label)).toEqual(["Implementer · Build", "Reviewer · Build · attempt 2"]);
    expect(model.earlier.map((r) => r.label)).toEqual(["Implementer · Plan"]);
    expect(agentRowText(detail, null, model.current[0]!)).toEqual({ title: "Build", detail: "Implementer · claude-opus-5-5" });
    expect(model.current[0]!.conversation).toEqual({ environment_id: "env", thread_id: "t" });
    expect(agentsFor(detail, 3).current).toEqual([]);
  });

  test("usage row text", () => {
    const usage = taskUsage(detail.metrics);
    expect(usage.text).toBe("1h 5m · 1.41M tokens");
    expect(usage.lines).toEqual([1200, 30]);
    expect(usage.description).toContain("1,200 added, 30 removed.");
    expect(taskUsage(null).text).toBe("–");
  });
});

describe("bridge and pull requests", () => {
  test("decodes structured Orbit Gateway error envelopes", () => {
    const envelope = { error: { code: "peer.identity_unknown", message: "This machine is not linked." } };
    expect(extractOrbitErrorMessage(envelope, 403)).toBe("This machine is not linked.");
    expect(extractOrbitErrorCode(envelope)).toBe("peer.identity_unknown");
    expect(extractOrbitErrorMessage({ error: { code: "tasks.disabled" } }, 409)).toBe("tasks.disabled");
    expect(extractOrbitErrorMessage({ error: "plain failure" }, 500)).toBe("plain failure");
    expect(extractOrbitErrorCode({ error: "plain failure" })).toBeNull();
    expect(extractOrbitErrorMessage(null, 502)).toBe("Orbit Gateway returned 502");
  });

  test("parses GitHub, GitLab, Bitbucket, Forgejo, and Azure DevOps pull request URLs", () => {
    expect(parsePullRequestUrlParts("https://github.com/nckrtl/conn/pull/715")).toEqual({
      host: "github.com",
      repository: "nckrtl/conn",
      number: 715,
      url: "https://github.com/nckrtl/conn/pull/715",
    });
    expect(parsePullRequestUrlParts("https://gitlab.com/org/sub/repo/-/merge_requests/42")?.repository).toBe("org/sub/repo");
    expect(parsePullRequestUrlParts("https://bitbucket.org/team/repo/pull-requests/19")?.number).toBe(19);
    expect(parsePullRequestUrlParts("https://codeberg.org/org/repo/pulls/8")?.repository).toBe("org/repo");
    expect(parsePullRequestUrlParts("https://dev.azure.com/org/proj/_git/repo/pullrequest/31")?.repository).toBe(
      "org/proj/_git/repo",
    );
    expect(parsePullRequestUrlParts("https://example.com/docs")).toBeNull();
  });
});
