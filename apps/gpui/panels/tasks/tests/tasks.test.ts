import { describe, expect, test } from "bun:test";
import { extractOrbitErrorMessage } from "../src/bridge";
import {
  INSIGHTS,
  computeInsightChange,
  decodeTaskInsights,
  extractTasksPage,
  filterTasks,
  formatDuration,
  formatInsightValue,
  formatTokens,
  groupTasksByLane,
  laneForTask,
  parsePullRequestUrlParts,
} from "../src/lib/tasks";
import type { TaskSummary } from "../src/types";

function makeTask(partial: Partial<TaskSummary> & { id: number; status: TaskSummary["status"] }): TaskSummary {
  return {
    title: `Task #${partial.id}`,
    project: { id: 1, slug: "conn", name: "Conn" },
    ...partial,
  };
}

describe("tasks panel domain logic", () => {
  test("assigns tasks to lanes with attention taking precedence", () => {
    const t1 = makeTask({ id: 1, status: "running", attention: { kind: "question", question: "Continue?" } });
    const t2 = makeTask({ id: 2, status: "running" });
    const t3 = makeTask({ id: 3, status: "waiting_for_review" });
    const t4 = makeTask({ id: 4, status: "todo" });
    const t5 = makeTask({ id: 5, status: "completed" });
    expect(laneForTask(t1)).toBe("attention");
    const grouped = groupTasksByLane([t1, t2, t3, t4, t5]);
    expect(grouped.attention.map((t) => t.id)).toEqual([1]);
    expect(grouped.in_progress.map((t) => t.id)).toEqual([2]);
    expect(grouped.review.map((t) => t.id)).toEqual([3]);
    expect(grouped.backlog.map((t) => t.id)).toEqual([4]);
    expect(grouped.done.map((t) => t.id)).toEqual([5]);
  });

  test("filters tasks by id, title, project, and branch", () => {
    const tasks = [
      makeTask({ id: 42, status: "running", title: "Extract conn-settings", workspace: { instance_id: 1, name: "w", status: "running", branch: "feat/settings" } }),
      makeTask({ id: 99, status: "completed", title: "Fix CSS", project: { id: 2, slug: "orbit", name: "Orbit" } }),
    ];
    expect(filterTasks(tasks, "#42").map((t) => t.id)).toEqual([42]);
    expect(filterTasks(tasks, "orbit").map((t) => t.id)).toEqual([99]);
    expect(filterTasks(tasks, "feat/settings").map((t) => t.id)).toEqual([42]);
  });

  test("formats durations, tokens, insight values, and directional deltas", () => {
    expect(formatTokens(1_500_000)).toBe("1.5M");
    expect(formatTokens(42_300)).toBe("42.3k");
    expect(formatDuration(90_000)).toBe("1m");
    expect(formatDuration(3_900_000)).toBe("1h 5m");
    expect(formatInsightValue("firstPass", 0.78)).toBe("78%");
    expect(formatInsightValue("reviewRounds", 1.44)).toBe("1.4");
    expect(formatInsightValue("completed", null)).toBe("—");

    const deliverySpec = INSIGHTS.find((i) => i.id === "delivery")!;
    const faster = computeInsightChange(deliverySpec, 50_000, 100_000);
    expect(faster).toEqual({ delta: -50, label: "-50%", sentiment: "good" });

    const decoded = decodeTaskInsights(
      {
        data: {
          current: { merged: 12, tokens: 2_400_000, pr_first_pass: 0.75 },
          previous: { merged: 10, tokens: 2_000_000, pr_first_pass: 0.65 },
          daily: [{ date: "2026-12-01", values: { merged: 4 } }],
        },
      },
      "7d",
    );
    expect(decoded?.current.merged).toBe(12);
    expect(decoded?.daily).toHaveLength(1);
  });

  test("decodes structured Orbit Gateway error envelopes as plain strings", () => {
    expect(
      extractOrbitErrorMessage(
        { error: { code: "peer.identity_unknown", message: "This machine is not linked." } },
        403,
      ),
    ).toBe("This machine is not linked.");
    expect(extractOrbitErrorMessage({ error: { code: "tasks.disabled" } }, 409)).toBe(
      "tasks.disabled",
    );
    expect(extractOrbitErrorMessage({ error: "plain failure" }, 500)).toBe("plain failure");
    expect(extractOrbitErrorMessage(null, 502)).toBe("Orbit Gateway returned 502");
  });

  test("extracts meta.next_cursor pagination and falls back unknown statuses to backlog", () => {
    const page = extractTasksPage({
      data: [makeTask({ id: 7, status: "future_unknown_status" as TaskSummary["status"] })],
      meta: { next_cursor: "cursor-page-2" },
    });
    expect(page.rows).toHaveLength(1);
    expect(page.nextCursor).toBe("cursor-page-2");
    expect(laneForTask(page.rows[0]!)).toBe("backlog");
    expect(groupTasksByLane(page.rows).backlog.map((t) => t.id)).toEqual([7]);
  });

  test("parses GitHub, GitLab, Bitbucket, Forgejo, and Azure DevOps pull request URLs", () => {
    expect(parsePullRequestUrlParts("https://github.com/nckrtl/conn/pull/715")).toEqual({
      host: "github.com",
      repository: "nckrtl/conn",
      number: 715,
      url: "https://github.com/nckrtl/conn/pull/715",
    });
    expect(parsePullRequestUrlParts("https://gitlab.com/org/sub/repo/-/merge_requests/42")).toEqual({
      host: "gitlab.com",
      repository: "org/sub/repo",
      number: 42,
      url: "https://gitlab.com/org/sub/repo/-/merge_requests/42",
    });
    expect(parsePullRequestUrlParts("https://bitbucket.org/team/repo/pull-requests/19")).toEqual({
      host: "bitbucket.org",
      repository: "team/repo",
      number: 19,
      url: "https://bitbucket.org/team/repo/pull-requests/19",
    });
    expect(parsePullRequestUrlParts("https://codeberg.org/org/repo/pulls/8")).toEqual({
      host: "codeberg.org",
      repository: "org/repo",
      number: 8,
      url: "https://codeberg.org/org/repo/pulls/8",
    });
    expect(
      parsePullRequestUrlParts("https://dev.azure.com/org/proj/_git/repo/pullrequest/31"),
    ).toEqual({
      host: "dev.azure.com",
      repository: "org/proj/_git/repo",
      number: 31,
      url: "https://dev.azure.com/org/proj/_git/repo/pullrequest/31",
    });
    expect(parsePullRequestUrlParts("https://example.com/docs")).toBeNull();
  });
});
