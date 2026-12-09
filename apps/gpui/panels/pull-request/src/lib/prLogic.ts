import type {
  IssueReactionContent,
  PullRequestAction,
  PullRequestCheck,
  PullRequestDetail,
  PullRequestMergeMethod,
  PullRequestReviewThread,
  PullRequestReviewVerdict,
  PullRequestUpdateMethod,
  ResolvedPullRequestTarget,
  ThreadProjectionResponse,
  ThreadPullRequestLink,
} from "@/types";

export interface ParsedPullRequestUrl {
  host: string;
  repository: string;
  number: number;
}

function parsePositiveIntSegment(segment: string | undefined): number | null {
  if (!segment || !/^\d+$/.test(segment)) return null;
  const num = Number.parseInt(segment, 10);
  return Number.isSafeInteger(num) && num > 0 ? num : null;
}

export function isSafeExternalUrl(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  // Reject ASCII control characters and embedded whitespace (matching web_host_bridge).
  if (/[\u0000-\u001f\u007f\s]/.test(trimmed)) return null;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (!parsed.hostname) return null;
    return trimmed;
  } catch {
    return null;
  }
}

export function isSafeMarkdownImageUrl(raw: unknown): string | null {
  const safe = isSafeExternalUrl(raw);
  if (!safe) return null;
  try {
    const parsed = new URL(safe);
    const host = parsed.hostname.toLowerCase();
    if (
      host === "localhost" ||
      host.endsWith(".localhost") ||
      host === "127.0.0.1" ||
      host.startsWith("127.") ||
      host === "0.0.0.0" ||
      host === "::" ||
      host === "[::]" ||
      host === "::1" ||
      host === "[::1]" ||
      host.startsWith("[::ffff:7f") ||
      host.startsWith("[::ffff:127.") ||
      host === "[::ffff:0:0]" ||
      host === "[::ffff:0.0.0.0]"
    ) {
      return null;
    }
    return safe;
  } catch {
    return null;
  }
}

function hostFromUrl(raw: string | undefined | null): string | undefined {
  if (!raw) return undefined;
  try {
    const parsed = new URL(raw.trim());
    if (!parsed.hostname) return undefined;
    return parsed.port
      ? `${parsed.hostname.toLowerCase()}:${parsed.port}`
      : parsed.hostname.toLowerCase();
  } catch {
    return undefined;
  }
}

export function parsePullRequestUrl(raw: string): ParsedPullRequestUrl | null {
  try {
    const parsed = new URL(raw.trim());
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (!parsed.hostname) return null;
    const host = parsed.port
      ? `${parsed.hostname.toLowerCase()}:${parsed.port}`
      : parsed.hostname.toLowerCase();
    const segments = parsed.pathname.split("/").filter(Boolean);

    // GitLab: /{group...}/{repo}/-/merge_requests/{number} (or without /-/)
    const mrIdx = segments.indexOf("merge_requests");
    if (mrIdx >= 2) {
      const number = parsePositiveIntSegment(segments[mrIdx + 1]);
      const repoEnd = segments[mrIdx - 1] === "-" ? mrIdx - 1 : mrIdx;
      const repository = segments.slice(0, repoEnd).join("/");
      if (repository && number !== null) {
        return { host, repository, number };
      }
    }

    // Azure DevOps: /{org}/{project}/_git/{repo}/pullrequest/{number}
    const adoIdx = segments.indexOf("pullrequest");
    if (adoIdx >= 4 && segments[adoIdx - 2] === "_git") {
      const number = parsePositiveIntSegment(segments[adoIdx + 1]);
      const repository = segments.slice(0, adoIdx).join("/");
      if (repository && number !== null) {
        return { host, repository, number };
      }
    }

    // GitHub / Forgejo / Gitea / Bitbucket: /{owner...}/{repo}/{pull|pulls|pr|pull-requests}/{number}
    for (const marker of ["pull", "pulls", "pr", "pull-requests"]) {
      const idx = segments.indexOf(marker);
      if (idx >= 2) {
        const number = parsePositiveIntSegment(segments[idx + 1]);
        const repository = segments.slice(0, idx).join("/");
        if (repository && number !== null) {
          return { host, repository, number };
        }
      }
    }
  } catch {
    return null;
  }
  return null;
}

function linkRecencyMs(item: ThreadPullRequestLink): number {
  for (const iso of [item.snapshot?.updatedAt, item.snapshot?.syncedAt, item.linkedAt]) {
    if (!iso) continue;
    const ms = Date.parse(iso);
    if (Number.isFinite(ms)) return ms;
  }
  return 0;
}

function isLinkOpen(item: ThreadPullRequestLink): boolean {
  const state = item.snapshot?.state;
  return !state || state === "open";
}

function toResolvedTarget(
  item: ThreadPullRequestLink,
  fallbackProjectId: string,
): ResolvedPullRequestTarget | null {
  const repository = item.repository?.trim();
  if (!repository || !Number.isSafeInteger(item.number) || item.number <= 0) return null;
  const parsedHost =
    (typeof item.host === "string" && item.host.trim().toLowerCase()) ||
    parsePullRequestUrl(item.url ?? "")?.host ||
    hostFromUrl(item.url);
  const projectId = item.projectId?.trim() || fallbackProjectId.trim();
  return {
    reference: {
      projectId,
      host: parsedHost || undefined,
      repository,
      number: item.number,
    },
    url: isSafeExternalUrl(item.url) ?? undefined,
  };
}

export function resolveThreadPullRequestTarget(
  thread: ThreadProjectionResponse["thread"],
): ResolvedPullRequestTarget | null {
  const visibleLinked = (thread.pullRequests ?? [])
    .filter((item) => item && item.source !== "stack-dismissed")
    .filter((item) => Boolean(item.repository?.trim()) && item.number > 0);

  if (visibleLinked.length > 0) {
    // Prefer open PRs over closed/merged PRs, and most recently linked/updated within each tier.
    const ranked = visibleLinked
      .map((item, idx) => ({ item, idx, open: isLinkOpen(item), ms: linkRecencyMs(item) }))
      .sort((a, b) => {
        if (a.open !== b.open) return a.open ? -1 : 1;
        if (a.ms !== b.ms) return b.ms - a.ms;
        return b.idx - a.idx;
      });
    for (const entry of ranked) {
      const target = toResolvedTarget(entry.item, thread.projectId);
      if (target) return target;
    }
  }

  for (const fallback of [thread.linkedPullRequest, thread.branchPullRequest]) {
    if (!fallback || fallback.source === "stack-dismissed") continue;
    const target = toResolvedTarget(fallback, thread.projectId);
    if (target) return target;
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
    (detail.capabilities.review.verdicts ?? []).filter(
      (v): v is PullRequestReviewVerdict => v !== null,
    ),
  );
  const perms = (detail.viewerPermissions.verdicts ?? []).filter(
    (v): v is PullRequestReviewVerdict => v !== null,
  );
  return perms.filter((v) => cap.has(v));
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
  return cap.filter((method) => {
    if (method === "merge") return detail.mergeCapabilities.merge;
    if (method === "squash") return detail.mergeCapabilities.squash;
    if (method === "rebase") return detail.mergeCapabilities.rebase;
    if (method === "fast-forward") return Boolean(detail.mergeCapabilities["fast-forward"]);
    return false;
  });
}

export function availableUpdateMethods(detail: PullRequestDetail): PullRequestUpdateMethod[] {
  const cap = new Set(
    (detail.capabilities.updateMethods ?? []).filter(
      (m): m is PullRequestUpdateMethod => m !== null,
    ),
  );
  const perms = (detail.viewerPermissions.updateMethods ?? []).filter(
    (m): m is PullRequestUpdateMethod => m !== null,
  );
  return perms.filter((m) => cap.has(m));
}

export function canSubmitReview(
  verdict: PullRequestReviewVerdict,
  body: string,
  provider: string,
): boolean {
  const trimmed = body.trim();
  if (verdict === "approve") return true;
  if (verdict === "comment") return trimmed.length > 0;
  // GitHub, Forgejo, and Gitea require a review comment body when requesting changes.
  const lower = provider.toLowerCase();
  if (lower.includes("github") || lower.includes("forgejo") || lower.includes("gitea")) {
    return trimmed.length > 0;
  }
  return true;
}

export function buildFixFailingChecksPrompt(
  detail: PullRequestDetail,
  failingChecks: PullRequestCheck[],
): string {
  const names = failingChecks
    .map((c) => `- ${c.name}${c.description ? `: ${c.description}` : ""}`)
    .join("\n");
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

export const REACTION_OPTIONS: Array<{ content: IssueReactionContent; emoji: string; label: string }> =
  [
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
