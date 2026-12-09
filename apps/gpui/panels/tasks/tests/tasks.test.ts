import { describe, expect, test } from "bun:test";
import {
  INSIGHTS,
  computeInsightChange,
  decodeTaskInsights,
  filterTasks,
  formatDuration,
  formatInsightValue,
  formatTokens,
  groupTasksByLane,
  laneForTask,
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
});
