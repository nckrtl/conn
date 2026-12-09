import { describe, expect, test } from "bun:test";
import {
  findProjectForLink,
  formatDiffCount,
  formatFooterSummary,
  formatRelativeTime,
  parseChangeRequestUrl,
  parseServerCapabilities,
  pullRequestListLines,
  resolveLinkPullRequestInput,
  resolveThreadPullRequestChains,
  visibleThreadPullRequests,
} from "../src/lib/linkedItems";
import type { ProjectRepoInfo, ThreadPullRequestLink } from "../src/types";

function makePr(
  number: number,
  source: ThreadPullRequestLink["source"],
  headBranch: string,
  baseBranch: string,
  updatedAt: string,
): ThreadPullRequestLink {
  return {
    host: "github.com",
    repository: "nckrtl/conn",
    number,
    url: `https://github.com/nckrtl/conn/pull/${number}`,
    source,
    linkedAt: updatedAt,
    snapshot: {
      state: "open",
      title: `PR #${number}`,
      headBranch,
      baseBranch,
      updatedAt,
      syncedAt: updatedAt,
      additions: 12,
      deletions: 3,
      changedFiles: 2,
    },
  };
}

describe("linkedItems domain logic", () => {
  test("filters stack-dismissed tombstones", () => {
    const links = [
      makePr(1, "manual", "feat/a", "main", "2026-11-20T10:00:00Z"),
      makePr(2, "stack-dismissed", "feat/b", "feat/a", "2026-11-20T11:00:00Z"),
      makePr(3, "agent", "feat/c", "main", "2026-11-20T12:00:00Z"),
    ];
    expect(visibleThreadPullRequests(links).map((l) => l.number)).toEqual([1, 3]);
  });

  test("resolves derived branch stacks and sorts newest chain first", () => {
    const base = makePr(10, "created", "feat/base", "main", "2026-11-20T10:00:00Z");
    const top = makePr(11, "stack", "feat/top", "feat/base", "2026-11-20T12:00:00Z");
    const solo = makePr(9, "manual", "fix/other", "main", "2026-11-20T11:00:00Z");
    const lines = pullRequestListLines(resolveThreadPullRequestChains([solo, top, base]));
    expect(lines.map((l) => [l.link.number, l.depth, l.stack?.size ?? null])).toEqual([
      [10, 0, 2],
      [11, 1, null],
      [9, 0, null],
    ]);
  });

  test("resolves native stacks by layer order", () => {
    const a = makePr(21, "stack", "stack/2", "stack/1", "2026-11-20T10:00:00Z");
    const b = makePr(20, "stack", "stack/1", "main", "2026-11-20T09:00:00Z");
    const stack = {
      kind: "native" as const,
      id: "stk-1",
      number: 1,
      url: "https://example.com/stack/1",
      base: "main",
      layers: [
        { number: 20, headBranch: "stack/1", state: "open" as const },
        { number: 21, headBranch: "stack/2", state: "open" as const },
      ],
    };
    a.stack = stack;
    b.stack = stack;
    const lines = pullRequestListLines(resolveThreadPullRequestChains([a, b]));
    expect(lines.map((l) => [l.link.number, l.depth, l.stack?.kind ?? null])).toEqual([
      [20, 0, "native"],
      [21, 1, null],
    ]);
  });

  test("parses forge URLs and resolves #number against project repo", () => {
    expect(parseChangeRequestUrl("https://github.com/nckrtl/conn/pull/123/files")).toEqual({
      host: "github.com",
      repository: "nckrtl/conn",
      number: 123,
      url: "https://github.com/nckrtl/conn/pull/123",
    });
    expect(
      parseChangeRequestUrl("https://gitlab.com/org/sub/repo/-/merge_requests/77"),
    ).toEqual({
      host: "gitlab.com",
      repository: "org/sub/repo",
      number: 77,
      url: "https://gitlab.com/org/sub/repo/-/merge_requests/77",
    });
    expect(
      parseChangeRequestUrl("https://dev.azure.com/org/proj/_git/repo/pullrequest/9"),
    ).toEqual({
      host: "dev.azure.com",
      repository: "org/proj/_git/repo",
      number: 9,
      url: "https://dev.azure.com/org/proj/_git/repo/pullrequest/9",
    });
    expect(parseChangeRequestUrl("javascript:alert(1)")).toBeNull();

    const project: ProjectRepoInfo = {
      id: "p1",
      workspaceRoot: "/tmp/repo",
      host: "github.com",
      repository: "nckrtl/conn",
      webUrl: "https://github.com/nckrtl/conn",
      provider: "github",
    };
    expect(resolveLinkPullRequestInput("#42", project)).toEqual({
      kind: "resolved",
      parsed: {
        host: "github.com",
        repository: "nckrtl/conn",
        number: 42,
        url: "https://github.com/nckrtl/conn/pull/42",
      },
    });
    expect(resolveLinkPullRequestInput("42", null).kind).toBe("error");
    expect(findProjectForLink([project], null, { host: "github.com", repository: "nckrtl/conn" })).toBe(
      "p1",
    );
  });

  test("formats relative times, diff counts, footer summary, and capabilities", () => {
    const now = Date.parse("2026-11-21T12:00:00Z");
    expect(formatDiffCount(1234)).toBe("1,234");
    expect(formatRelativeTime("2026-11-21T11:59:30Z", now)).toBe("just now");
    expect(formatRelativeTime("2026-11-21T11:55:00Z", now)).toBe("5m ago");
    expect(formatRelativeTime("2026-11-21T09:00:00Z", now)).toBe("3h ago");
    expect(formatRelativeTime("2026-11-19T12:00:00Z", now)).toBe("2d ago");
    expect(formatFooterSummary(2, 3, "2026-11-21T11:55:00Z", now)).toBe(
      "2 open · 3 linked · synced 5m ago",
    );
    expect(
      parseServerCapabilities({
        environment: {
          capabilities: {
            pullRequests: true,
            threadPullRequestLinking: true,
            threadPullRequestWatch: false,
            issues: true,
          },
        },
      }),
    ).toEqual({
      pullRequests: true,
      threadPullRequestLinking: true,
      threadPullRequestWatch: false,
      issues: true,
    });
  });
});
