import { describe, expect, test } from "bun:test";
import {
  buildChangeRequestUrl,
  findProjectForLink,
  formatDiffCount,
  formatFooterSummary,
  formatRelativeTime,
  parseChangeRequestUrl,
  parseProjectRepoInfo,
  parseServerCapabilities,
  parseThreadLinkedData,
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

  test("marks ambiguous duplicate headBranch invalid in derived stacks", () => {
    const dupA = makePr(10, "manual", "feat/shared", "main", "2026-11-20T10:00:00Z");
    const dupB = makePr(11, "manual", "feat/shared", "main", "2026-11-20T10:05:00Z");
    const child = makePr(12, "manual", "feat/child", "feat/shared", "2026-11-20T11:00:00Z");
    const chains = resolveThreadPullRequestChains([dupA, dupB, child]);
    expect(chains.length).toBe(3);
    expect(chains.every((c) => c.layers.length === 1)).toBe(true);
  });

  test("resolves native stacks using the member with highest coverage of group members", () => {
    const a = makePr(22, "stack", "stack/3", "stack/2", "2026-11-20T10:00:00Z");
    const b = makePr(20, "stack", "stack/1", "main", "2026-11-20T09:00:00Z");
    const c = makePr(21, "stack", "stack/2", "stack/1", "2026-11-20T09:30:00Z");
    // Member `a` has a stale/partial layer list; member `b` has full coverage of [20, 21, 22].
    a.stack = {
      kind: "native",
      id: "stk-1",
      number: 1,
      url: "https://example.com/stack/1",
      base: "main",
      layers: [{ number: 22, headBranch: "stack/3", state: "open" }],
    };
    b.stack = {
      kind: "native",
      id: "stk-1",
      number: 1,
      url: "https://example.com/stack/1",
      base: "main",
      layers: [
        { number: 20, headBranch: "stack/1", state: "open" },
        { number: 21, headBranch: "stack/2", state: "open" },
        { number: 22, headBranch: "stack/3", state: "open" },
      ],
    };
    c.stack = {
      kind: "native",
      id: "stk-1",
      number: 1,
      url: "https://example.com/stack/1",
      base: "main",
      layers: [
        { number: 21, headBranch: "stack/2", state: "open" },
        { number: 22, headBranch: "stack/3", state: "open" },
      ],
    };
    const lines = pullRequestListLines(resolveThreadPullRequestChains([a, c, b]));
    expect(lines.map((l) => [l.link.number, l.depth, l.stack?.kind ?? null])).toEqual([
      [20, 0, "native"],
      [21, 1, null],
      [22, 2, null],
    ]);
  });

  test("parses project repository identities with fallbacks and safe URLs", () => {
    expect(
      parseProjectRepoInfo({
        id: "p-canonical",
        workspaceRoot: "/tmp/a",
        repositoryIdentity: {
          canonicalKey: "GitHub.COM/Nckrtl/Conn",
          webUrl: "https://github.com/nckrtl/conn",
          provider: "github",
        },
      }),
    ).toEqual({
      id: "p-canonical",
      workspaceRoot: "/tmp/a",
      host: "github.com",
      repository: "Nckrtl/Conn",
      webUrl: "https://github.com/nckrtl/conn",
      provider: "github",
    });

    expect(
      parseProjectRepoInfo({
        id: "p-owner-name",
        workspaceRoot: "/tmp/b",
        repositoryIdentity: {
          canonicalKey: "GitLab.com",
          owner: "org/sub",
          name: "service",
          webUrl: "javascript:alert(1)",
          provider: "gitlab",
        },
      }),
    ).toEqual({
      id: "p-owner-name",
      workspaceRoot: "/tmp/b",
      host: "gitlab.com",
      repository: "org/sub/service",
      webUrl: null,
      provider: "gitlab",
    });

    expect(
      parseProjectRepoInfo({
        id: "p-display",
        workspaceRoot: "/tmp/c",
        repositoryIdentity: {
          canonicalKey: "bitbucket.org",
          displayName: "bitbucket.org/team/app",
          webUrl: "https://bitbucket.org/team/app",
          provider: "bitbucket",
        },
      }),
    ).toEqual({
      id: "p-display",
      workspaceRoot: "/tmp/c",
      host: "bitbucket.org",
      repository: "team/app",
      webUrl: "https://bitbucket.org/team/app",
      provider: "bitbucket",
    });
  });

  test("parses thread linked data including legacy linkedPullRequest and drops malformed rows", () => {
    const legacy = parseThreadLinkedData({
      projectId: "   ",
      linkedPullRequest: {
        projectId: "proj-1",
        repository: "org/sub/repo",
        number: 77,
        url: "https://gitlab.com/org/sub/repo/-/merge_requests/77",
      },
      issues: [
        {
          tracker: "github",
          host: "github.com",
          scope: "nckrtl/conn",
          key: "42",
          projectId: "proj-1",
          url: "https://github.com/nckrtl/conn/issues/42",
          displayKey: "#42",
          title: "Valid issue",
        },
        {
          // Missing tracker/host/scope -> must be filtered out rather than throwing later.
          key: "99",
          url: "https://github.com/nckrtl/conn/issues/99",
        },
        {
          tracker: "github",
          host: "github.com",
          scope: "nckrtl/conn",
          key: "100",
          projectId: "proj-1",
          url: "javascript:alert(1)",
          displayKey: "#100",
          title: "Bad URL",
        },
      ],
    });

    expect(legacy.projectId).toBeNull();
    expect(legacy.pullRequests).toEqual([
      {
        host: "gitlab.com",
        repository: "org/sub/repo",
        number: 77,
        url: "https://gitlab.com/org/sub/repo/-/merge_requests/77",
        source: "manual",
        linkedAt: "",
        snapshot: null,
      },
    ]);
    expect(legacy.issues).toEqual([
      {
        tracker: "github",
        host: "github.com",
        scope: "nckrtl/conn",
        key: "42",
        projectId: "proj-1",
        url: "https://github.com/nckrtl/conn/issues/42",
        source: "manual",
        linkedAt: "",
        displayKey: "#42",
        title: "Valid issue",
      },
    ]);

    const filteredPrs = parseThreadLinkedData({
      projectId: " proj-2 ",
      pullRequests: [
        makePr(5, "manual", "feat/ok", "main", "2026-11-20T10:00:00Z"),
        { host: "github.com", repository: "a/b", number: 6 }, // missing url
        { host: "github.com", repository: "a/b", number: 0, url: "https://github.com/a/b/pull/0" },
        { host: "github.com", repository: "a/b", number: 7, url: "file:///etc/passwd" },
      ],
    });
    expect(filteredPrs.projectId).toBe("proj-2");
    expect(filteredPrs.pullRequests.map((p) => p.number)).toEqual([5]);
  });

  test("parses forge URLs, resolves #number, builds provider URLs, and trims empty projectId", () => {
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
    const gitlabProject: ProjectRepoInfo = {
      id: "p2",
      workspaceRoot: "/tmp/gl",
      host: "gitlab.com",
      repository: "org/sub/repo",
      webUrl: "javascript:bad",
      provider: "gitlab",
    };
    expect(buildChangeRequestUrl(gitlabProject, "gitlab.com", "org/sub/repo", 8)).toBe(
      "https://gitlab.com/org/sub/repo/-/merge_requests/8",
    );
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
    expect(
      findProjectForLink([project], null, { host: "github.com", repository: "nckrtl/conn" }),
    ).toBe("p1");
    expect(
      findProjectForLink([], "   ", { host: "github.com", repository: "other/repo" }),
    ).toBeNull();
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
