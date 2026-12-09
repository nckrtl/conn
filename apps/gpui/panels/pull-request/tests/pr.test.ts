import { describe, expect, test } from "bun:test";
import {
  buildUnifiedDiffFromContents,
  extractFilesFromDiffPage,
  mergeCodeFiles,
  parseUnifiedDiff,
  unquoteGitPath,
} from "../src/lib/diff";
import {
  buildFixFailingChecksPrompt,
  buildFixReviewThreadsPrompt,
  canSubmitReview,
  parsePullRequestUrl,
  resolveThreadPullRequestTarget,
  summarizeChecks,
} from "../src/lib/prLogic";
import type { PullRequestDetail } from "../src/types";

describe("git diff parsing and host merge", () => {
  test("unquotes octal UTF-8 and escaped git paths", () => {
    expect(unquoteGitPath(String.raw`"caf\303\251.rs"`)).toBe("café.rs");
    expect(unquoteGitPath(String.raw`"a space \"quoted\"\\name\t.txt"`)).toBe(
      'a space "quoted"\\name\t.txt',
    );
    expect(unquoteGitPath("plain/path.ts")).toBe("plain/path.ts");
  });

  test("extracts normal and withheld files preserving host counts", () => {
    const patch = [
      "diff --git a/one.rs b/one.rs",
      "--- a/one.rs",
      "+++ b/one.rs",
      "@@ -1 +1 @@",
      "-old",
      "+new",
      String.raw`diff --git "a/caf\303\251.rs" "b/caf\303\251.rs"`,
      String.raw`--- "a/caf\303\251.rs"`,
      String.raw`+++ "b/caf\303\251.rs"`,
      "",
    ].join("\n");
    const files = extractFilesFromDiffPage({
      patch,
      omittedFileStats: [{ path: "café.rs", additions: 2, deletions: 2 }],
      truncated: true,
      nextCursor: null,
    });
    expect(files).toHaveLength(2);
    expect(files[0].path).toBe("one.rs");
    expect(files[0].patch?.hunks).toHaveLength(1);
    expect(files[1].path).toBe("café.rs");
    expect(files[1].additions).toBe(2);
    expect(files[1].deletions).toBe(2);
    expect(files[1].patch).toBeNull();
  });

  test("merges viewed files, host diff files, and review thread paths without duplicates", () => {
    const parsed = extractFilesFromDiffPage({
      patch: "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1 +1 @@\n-a\n+b\n",
      truncated: false,
      nextCursor: null,
    });
    const merged = mergeCodeFiles(
      [{ path: "src/a.ts", state: "viewed" }],
      parsed,
      ["src/a.ts", "src/commented.ts"],
    );
    expect(merged.files.map((f) => f.path)).toEqual(["src/a.ts", "src/commented.ts"]);
    expect(merged.viewedMap["src/a.ts"]).toBe("viewed");
    expect(merged.files[0].patch?.additions).toBe(1);
    expect(merged.files[1].patch).toBeNull();
  });

  test("builds exact and approximate diffs from file contents", () => {
    const exact = buildUnifiedDiffFromContents("a.txt", "a.txt", "one\ntwo\nthree\n", "one\nTWO\nthree\n");
    expect(exact.approximate).toBe(false);
    expect(exact.additions).toBe(1);
    expect(exact.deletions).toBe(1);

    const middle = "unchanged\n".repeat(1200);
    const approx = buildUnifiedDiffFromContents(
      "big.txt",
      "big.txt",
      `old first\n${middle}old last\n`,
      `new first\n${middle}new last\n`,
    );
    expect(approx.approximate).toBe(true);
    expect(approx.hunks).toHaveLength(1);
    expect(parseUnifiedDiff("").length).toBe(0);
  });
});

describe("pull request URL, target resolution, and logic", () => {
  test("parses GitHub, GitLab, and Bitbucket PR URLs", () => {
    expect(parsePullRequestUrl("https://github.com/nckrtl/conn/pull/709")).toEqual({
      host: "github.com",
      repository: "nckrtl/conn",
      number: 709,
    });
    expect(parsePullRequestUrl("https://gitlab.com/org/team/repo/-/merge_requests/42")).toEqual({
      host: "gitlab.com",
      repository: "org/team/repo",
      number: 42,
    });
    expect(parsePullRequestUrl("https://bitbucket.org/ws/repo/pull-requests/15")).toEqual({
      host: "bitbucket.org",
      repository: "ws/repo",
      number: 15,
    });
    expect(parsePullRequestUrl("javascript:alert(1)")).toBeNull();
  });

  test("resolves thread PR target in priority order", () => {
    const resolved = resolveThreadPullRequestTarget({
      id: "t1",
      projectId: "proj-1",
      pullRequests: [
        {
          host: "github.com",
          repository: "nckrtl/conn",
          number: 709,
          url: "https://github.com/nckrtl/conn/pull/709",
        },
      ],
    });
    expect(resolved).toEqual({
      reference: {
        projectId: "proj-1",
        host: "github.com",
        repository: "nckrtl/conn",
        number: 709,
      },
      url: "https://github.com/nckrtl/conn/pull/709",
    });
  });

  test("summarizes checks, validates reviews, and builds fix prompts", () => {
    const summary = summarizeChecks([
      { name: "clippy", status: "success", required: true },
      { name: "tests", status: "failure", required: true, description: "2 failed" },
      { name: "deploy", status: "pending" },
      { name: "lint", status: "skipped" },
    ]);
    expect(summary).toEqual({
      total: 4,
      passing: 1,
      failing: 1,
      pending: 1,
      neutral: 1,
      requiredFailing: 1,
    });

    expect(canSubmitReview("approve", "", "github")).toBe(true);
    expect(canSubmitReview("request-changes", "", "github")).toBe(false);
    expect(canSubmitReview("request-changes", "Please fix null check", "github")).toBe(true);

    const sampleDetail = {
      repository: "nckrtl/conn",
      number: 709,
      headBranch: "feat/webmcp",
    } as PullRequestDetail;
    expect(
      buildFixFailingChecksPrompt(sampleDetail, [
        { name: "tests", status: "failure", description: "2 failed" },
      ]),
    ).toContain("tests: 2 failed");
    expect(
      buildFixReviewThreadsPrompt(sampleDetail, [
        {
          id: "th-1",
          path: "src/app.ts",
          line: 42,
          side: "right",
          isResolved: false,
          isOutdated: false,
          comments: [
            {
              id: "c1",
              author: { login: "nick" },
              body: "Handle empty state here",
              createdAt: "2026-01-01T00:00:00Z",
            },
          ],
        },
      ]),
    ).toContain("src/app.ts:42 (@nick): Handle empty state here");
  });
});
