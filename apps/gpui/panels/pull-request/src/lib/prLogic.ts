import type {
  IssueReactionContent,
  PullRequestAction,
  PullRequestCheck,
  PullRequestDetail,
  PullRequestMergeMethod,
  PullRequestReviewThread,
  PullRequestReviewVerdict,
  ResolvedPullRequestTarget,
  ThreadProjectionResponse,
} from "@/types";

export interface ParsedPullRequestUrl {
  host: string;
  repository: string;
  number: number;
}

export function parsePullRequestUrl(raw: string): ParsedPullRequestUrl | null {
  try {
    const parsed = new URL(raw.trim());
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    const host = parsed.host;
    if (!host) return null;
    const segments = parsed.pathname.split("/").filter(Boolean);
    // GitHub / Gitea: /{owner}/{repo}/pull/{number} or /pulls/{number}
    if (segments.length >= 4 && (segments[2] === "pull" || segments[2] === "pulls")) {
      const number = Number.parseInt(segments[3], 10);
      if (Number.isInteger(number) && number > 0) {
        return { host, repository: `${segments[0]}/${segments[1]}`, number };
      }
    }
    // GitLab: /{group...}/{repo}/-/merge_requests/{number}
    const mrIdx = segments.indexOf("merge_requests");
    if (mrIdx >= 2 && segments[mrIdx + 1]) {
      const number = Number.parseInt(segments[mrIdx + 1], 10);
      const repoEnd = segments[mrIdx - 1] === "-" ? mrIdx - 1 : mrIdx;
      const repository = segments.slice(0, repoEnd).join("/");
      if (repository && Number.isInteger(number) && number > 0) {
        return { host, repository, number };
      }
    }
    // Bitbucket: /{workspace}/{repo}/pull-requests/{number}
    const bbIdx = segments.indexOf("pull-requests");
    if (bbIdx >= 2 && segments[bbIdx + 1]) {
      const number = Number.parseInt(segments[bbIdx + 1], 10);
      const repository = segments.slice(0, bbIdx).join("/");
      if (repository && Number.isInteger(number) && number > 0) {
        return { host, repository, number };
      }
    }
  } catch {
    return null;
  }
  return null;
}

export function resolveThreadPullRequestTarget(
  thread: ThreadProjectionResponse["thread"],
): ResolvedPullRequestTarget | null {
  const candidates = [
    ...(thread.pullRequests ?? []),
    ...(thread.linkedPullRequest ? [thread.linkedPullRequest] : []),
    ...(thread.branchPullRequest ? [thread.branchPullRequest] : []),
  ];
  for (const item of candidates) {
    if (!item.repository || !item.number || item.number <= 0) continue;
    return {
      reference: {
        projectId: item.projectId ?? thread.projectId,
        host: item.host || undefined,
        repository: item.repository,
        number: item.number,
      },
      url: item.url || undefined,
    };
  }
  return null;
}

export interface ChecksSummary {
  total: number;
  passing: number;
  failing: number;
  pending: number;
  neutral: number;
  requiredFailing: number;
}

export function summarizeChecks(checks: PullRequestCheck[]): ChecksSummary {
  const summary: ChecksSummary = {
    total: checks.length,
    passing: 0,
    failing: 0,
    pending: 0,
    neutral: 0,
    requiredFailing: 0,
  };
  for (const check of checks) {
    switch (check.status) {
      case "success":
        summary.passing++;
        break;
      case "failure":
      case "action-required":
      case "cancelled":
        summary.failing++;
        if (check.required) summary.requiredFailing++;
        break;
      case "pending":
        summary.pending++;
        break;
      default:
        summary.neutral++;
        break;
    }
  }
  return summary;
}

export function availableReviewVerdicts(detail: PullRequestDetail): PullRequestReviewVerdict[] {
  const cap = new Set(
    (detail.capabilities.review.verdicts ?? []).filter((v): v is PullRequestReviewVerdict => v !== null),
  );
  const perms = (detail.viewerPermissions.verdicts ?? []).filter(
    (v): v is PullRequestReviewVerdict => v !== null,
  );
  if (perms.length > 0) {
    return perms.filter((v) => cap.size === 0 || cap.has(v));
  }
  return Array.from(cap);
}

export function availableActions(detail: PullRequestDetail): Set<PullRequestAction> {
  const cap = new Set(
    (detail.capabilities.actions ?? []).filter((a): a is PullRequestAction => a !== null),
  );
  const perms = (detail.viewerPermissions.actions ?? []).filter(
    (a): a is PullRequestAction => a !== null,
  );
  return new Set(perms.filter((a) => cap.has(a)));
}

export function availableMergeMethods(detail: PullRequestDetail): PullRequestMergeMethod[] {
  const cap = (detail.capabilities.mergeMethods ?? []).filter(
    (m): m is PullRequestMergeMethod => m !== null,
  );
  const allowed = cap.filter((method) => {
    if (method === "merge") return detail.mergeCapabilities.merge;
    if (method === "squash") return detail.mergeCapabilities.squash;
    if (method === "rebase") return detail.mergeCapabilities.rebase;
    if (method === "fast-forward") return Boolean(detail.mergeCapabilities["fast-forward"]);
    return false;
  });
  return allowed.length > 0 ? allowed : cap;
}

export function canSubmitReview(
  verdict: PullRequestReviewVerdict,
  body: string,
  provider: string,
): boolean {
  const trimmed = body.trim();
  if (verdict === "approve") return true;
  if (verdict === "comment") return trimmed.length > 0;
  // GitHub requires a review comment body when requesting changes.
  if (provider.toLowerCase().includes("github")) {
    return trimmed.length > 0;
  }
  return true;
}

export function buildFixFailingChecksPrompt(
  detail: PullRequestDetail,
  failingChecks: PullRequestCheck[],
): string {
  const names = failingChecks.map((c) => `- ${c.name}${c.description ? `: ${c.description}` : ""}`).join("\n");
  return `Fix the failing CI checks on pull request #${detail.number} (${detail.repository}, branch \`${detail.headBranch}\`):\n\n${names}\n\nInspect the check failures, fix the root cause, verify locally, and report back.`;
}

export function buildFixReviewThreadsPrompt(
  detail: PullRequestDetail,
  threads: PullRequestReviewThread[],
): string {
  const unresolved = threads.filter((t) => !t.isResolved);
  const summary = unresolved
    .slice(0, 12)
    .map((t) => {
      const first = t.comments[0];
      const author = first?.author?.login ?? "reviewer";
      const loc = t.line ? `${t.path}:${t.line}` : t.path;
      const snippet = (first?.body ?? "").replace(/\s+/g, " ").trim().slice(0, 180);
      return `- ${loc} (@${author}): ${snippet}`;
    })
    .join("\n");
  return `Address the unresolved review comments on pull request #${detail.number} (${detail.repository}):\n\n${summary}\n\nImplement the requested fixes, run relevant checks, and summarize each addressed comment.`;
}

export const REACTION_OPTIONS: Array<{ content: IssueReactionContent; emoji: string; label: string }> = [
  { content: "thumbs-up", emoji: "👍", label: "Thumbs up" },
  { content: "thumbs-down", emoji: "👎", label: "Thumbs down" },
  { content: "laugh", emoji: "😄", label: "Laugh" },
  { content: "hooray", emoji: "🎉", label: "Hooray" },
  { content: "confused", emoji: "😕", label: "Confused" },
  { content: "heart", emoji: "❤️", label: "Heart" },
  { content: "rocket", emoji: "🚀", label: "Rocket" },
  { content: "eyes", emoji: "👀", label: "Eyes" },
];

export function reactionEmoji(content: IssueReactionContent): string {
  return REACTION_OPTIONS.find((item) => item.content === content)?.emoji ?? "👍";
}

export function formatRelativeTime(iso: string | null | undefined, nowMs = Date.now()): string {
  if (!iso) return "";
  const ts = Date.parse(iso);
  if (Number.isNaN(ts)) return "";
  const diffSec = Math.max(0, Math.floor((nowMs - ts) / 1000));
  if (diffSec < 60) return "just now";
  const mins = Math.floor(diffSec / 60);
  if (mins < 60) return `${mins}m ago`;
  const hours = Math.floor(mins / 60);
  if (hours < 24) return `${hours}h ago`;
  const days = Math.floor(hours / 24);
  if (days < 30) return `${days}d ago`;
  const months = Math.floor(days / 30);
  return `${months}mo ago`;
}
