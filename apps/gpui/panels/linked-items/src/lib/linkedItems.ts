import type {
  LinkInputResolution,
  ParsedPullRequestRef,
  ProjectRepoInfo,
  PullRequestListLine,
  ServerCapabilities,
  ThreadIssueLink,
  ThreadLinkedData,
  ThreadPullRequestChain,
  ThreadPullRequestLink,
} from "@/types";

function nonEmptyString(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : null;
}

export function isSafeHttpUrl(raw: unknown): string | null {
  const trimmed = nonEmptyString(raw);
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

function hostFromUrl(rawUrl: string): string | null {
  try {
    const parsed = new URL(rawUrl);
    if (!parsed.hostname) return null;
    return parsed.port
      ? `${parsed.hostname.toLowerCase()}:${parsed.port}`
      : parsed.hostname.toLowerCase();
  } catch {
    return null;
  }
}

export function pullRequestKey(
  link: Pick<ThreadPullRequestLink, "host" | "repository" | "number">,
): string {
  return `${link.host.trim().toLowerCase()}/${link.repository.trim().toLowerCase()}#${link.number}`;
}

export function threadIssueKey(
  issue: Pick<ThreadIssueLink, "tracker" | "host" | "scope" | "key">,
): string {
  return `${issue.tracker.trim().toLowerCase()}:${issue.host.trim().toLowerCase()}:${issue.scope.trim().toLowerCase()}:${issue.key.trim().toLowerCase()}`;
}

export function visibleThreadPullRequests(
  links: readonly ThreadPullRequestLink[],
): ThreadPullRequestLink[] {
  return links.filter((link) => link.source !== "stack-dismissed");
}

export function parseServerCapabilities(configJson: unknown): ServerCapabilities {
  const env = (configJson as Record<string, unknown> | null)?.environment as
    | Record<string, unknown>
    | undefined;
  const caps = env?.capabilities as Record<string, unknown> | undefined;
  const flag = (name: string): boolean => caps?.[name] === true;
  return {
    pullRequests: flag("pullRequests"),
    threadPullRequestLinking: flag("threadPullRequestLinking"),
    threadPullRequestWatch: flag("threadPullRequestWatch"),
    issues: flag("issues"),
  };
}

export function parseProjectRepoInfo(raw: Record<string, unknown>): ProjectRepoInfo | null {
  const id = nonEmptyString(raw.id);
  const workspaceRoot = nonEmptyString(raw.workspaceRoot);
  if (!id || !workspaceRoot) return null;
  const identity = raw.repositoryIdentity as Record<string, unknown> | null | undefined;
  let host: string | null = null;
  let repository: string | null = null;
  let webUrl: string | null = null;
  let provider: string | null = null;
  if (identity && typeof identity === "object") {
    webUrl = isSafeHttpUrl(identity.webUrl);
    provider = nonEmptyString(identity.provider);

    const canonicalKey = nonEmptyString(identity.canonicalKey);
    if (canonicalKey) {
      const slash = canonicalKey.indexOf("/");
      if (slash > 0) {
        host = nonEmptyString(canonicalKey.slice(0, slash))?.toLowerCase() ?? null;
        repository = nonEmptyString(canonicalKey.slice(slash + 1));
      } else {
        host = canonicalKey.toLowerCase();
      }
    }

    if (!host && webUrl) {
      host = hostFromUrl(webUrl);
    }

    if (!repository) {
      const owner = nonEmptyString(identity.owner);
      const name = nonEmptyString(identity.name);
      if (owner && name) {
        repository = `${owner}/${name}`;
      } else {
        const displayName = nonEmptyString(identity.displayName);
        if (displayName) {
          if (host && displayName.toLowerCase().startsWith(`${host}/`)) {
            repository = nonEmptyString(displayName.slice(host.length + 1));
          } else {
            repository = displayName;
          }
        }
      }
    }
  }
  return { id, workspaceRoot, host, repository, webUrl, provider };
}

export function parseThreadLinkedData(threadJson: unknown): ThreadLinkedData {
  const obj = (threadJson && typeof threadJson === "object"
    ? threadJson
    : {}) as Record<string, unknown>;
  const projectId = nonEmptyString(obj.projectId);
  let pullRequests: ThreadPullRequestLink[] = [];
  if (Array.isArray(obj.pullRequests)) {
    pullRequests = obj.pullRequests.filter((item): item is ThreadPullRequestLink => {
      if (!item || typeof item !== "object") return false;
      const row = item as Record<string, unknown>;
      return Boolean(
        nonEmptyString(row.host) &&
          nonEmptyString(row.repository) &&
          typeof row.number === "number" &&
          Number.isSafeInteger(row.number) &&
          row.number >= 1 &&
          isSafeHttpUrl(row.url),
      );
    });
  } else if (obj.linkedPullRequest && typeof obj.linkedPullRequest === "object") {
    const legacy = obj.linkedPullRequest as Record<string, unknown>;
    const url = isSafeHttpUrl(legacy.url);
    const repository = nonEmptyString(legacy.repository);
    const number =
      typeof legacy.number === "number" && Number.isSafeInteger(legacy.number) && legacy.number >= 1
        ? legacy.number
        : null;
    if (url && repository && number !== null) {
      const host =
        parseChangeRequestUrl(url)?.host ??
        hostFromUrl(url) ??
        nonEmptyString(legacy.host)?.toLowerCase() ??
        null;
      if (host) {
        pullRequests = [
          {
            host,
            repository,
            number,
            url,
            source: "manual",
            linkedAt: typeof legacy.linkedAt === "string" ? legacy.linkedAt : "",
            snapshot: null,
          },
        ];
      }
    }
  }

  const issues: ThreadIssueLink[] = [];
  if (Array.isArray(obj.issues)) {
    for (const item of obj.issues) {
      if (!item || typeof item !== "object") continue;
      const row = item as Record<string, unknown>;
      const tracker = nonEmptyString(row.tracker);
      const host = nonEmptyString(row.host);
      const scope = nonEmptyString(row.scope);
      const key = nonEmptyString(row.key);
      const issueProjectId = nonEmptyString(row.projectId);
      const url = isSafeHttpUrl(row.url);
      const displayKey = nonEmptyString(row.displayKey);
      const title = nonEmptyString(row.title);
      if (tracker && host && scope && key && issueProjectId && url && displayKey && title) {
        issues.push({
          tracker,
          host,
          scope,
          key,
          projectId: issueProjectId,
          url,
          source: nonEmptyString(row.source) ?? "manual",
          linkedAt: typeof row.linkedAt === "string" ? row.linkedAt : "",
          displayKey,
          title,
        });
      }
    }
  }

  return { projectId, pullRequests, issues };
}

export function parseDateMs(iso: string | null | undefined): number | null {
  if (!iso) return null;
  const parsed = Date.parse(iso);
  return Number.isFinite(parsed) ? parsed : null;
}

function linkActivityMs(link: ThreadPullRequestLink): number {
  const snap = link.snapshot;
  const candidates = [snap?.updatedAt, snap?.syncedAt, link.linkedAt];
  for (const ts of candidates) {
    const ms = parseDateMs(ts);
    if (ms !== null) return ms;
  }
  return 0;
}

function repoKey(link: Pick<ThreadPullRequestLink, "host" | "repository">): string {
  return `${link.host.trim().toLowerCase()}/${link.repository.trim().toLowerCase()}`;
}

export function resolveThreadPullRequestChains(
  links: readonly ThreadPullRequestLink[],
): ThreadPullRequestChain[] {
  const visible = visibleThreadPullRequests(links);
  if (visible.length === 0) return [];

  const consumed = new Set<string>();
  const chains: ThreadPullRequestChain[] = [];

  // 1. Group native host stacks by (repo, stack.id).
  const nativeGroups = new Map<string, ThreadPullRequestLink[]>();
  for (const link of visible) {
    if (link.stack?.kind === "native" && link.stack.id) {
      const groupKey = `${repoKey(link)}::${link.stack.id}`;
      const list = nativeGroups.get(groupKey) ?? [];
      list.push(link);
      nativeGroups.set(groupKey, list);
    }
  }

  for (const group of nativeGroups.values()) {
    if (group.length < 2) continue;
    const groupNumbers = new Set(group.map((link) => link.number));
    let bestMember = group[0];
    let bestCoverage = -1;
    let bestLayerLen = -1;
    for (const member of group) {
      const layers = member.stack?.layers ?? [];
      const covered = new Set<number>();
      for (const layer of layers) {
        if (groupNumbers.has(layer.number)) {
          covered.add(layer.number);
        }
      }
      if (
        covered.size > bestCoverage ||
        (covered.size === bestCoverage && layers.length > bestLayerLen) ||
        (covered.size === bestCoverage &&
          layers.length === bestLayerLen &&
          bestMember &&
          member.number < bestMember.number)
      ) {
        bestMember = member;
        bestCoverage = covered.size;
        bestLayerLen = layers.length;
      }
    }

    const orderMap = new Map<number, number>();
    bestMember?.stack?.layers.forEach((layer, idx) => {
      if (!orderMap.has(layer.number)) {
        orderMap.set(layer.number, idx);
      }
    });
    const sorted = [...group].sort((a, b) => {
      const oa = orderMap.get(a.number) ?? Number.MAX_SAFE_INTEGER;
      const ob = orderMap.get(b.number) ?? Number.MAX_SAFE_INTEGER;
      if (oa !== ob) return oa - ob;
      return a.number - b.number;
    });
    for (const item of sorted) consumed.add(pullRequestKey(item));
    chains.push({
      kind: "native",
      layers: sorted,
      depths: sorted.map((_, idx) => idx),
    });
  }

  // 2. Derive branch stacks among remaining PRs within the same repository.
  const remaining = visible.filter((link) => !consumed.has(pullRequestKey(link)));
  const byRepo = new Map<string, ThreadPullRequestLink[]>();
  for (const link of remaining) {
    const rk = repoKey(link);
    const list = byRepo.get(rk) ?? [];
    list.push(link);
    byRepo.set(rk, list);
  }

  for (const repoLinks of byRepo.values()) {
    // Mark duplicate headBranches as ambiguous (`null`) so children never attach to an arbitrary PR.
    const byHead = new Map<string, ThreadPullRequestLink | null>();
    for (const link of repoLinks) {
      const head = link.snapshot?.headBranch?.trim();
      if (!head) continue;
      if (byHead.has(head)) {
        byHead.set(head, null);
      } else {
        byHead.set(head, link);
      }
    }

    const childrenByParent = new Map<string, ThreadPullRequestLink[]>();
    const parentOf = new Map<string, string>();
    for (const link of repoLinks) {
      const key = pullRequestKey(link);
      const base = link.snapshot?.baseBranch?.trim();
      const head = link.snapshot?.headBranch?.trim();
      if (!base || base === head) continue;
      const parent = byHead.get(base);
      if (!parent) continue;
      const parentKey = pullRequestKey(parent);
      if (parentKey === key) continue;
      parentOf.set(key, parentKey);
      const list = childrenByParent.get(parentKey) ?? [];
      list.push(link);
      childrenByParent.set(parentKey, list);
    }

    const visited = new Set<string>();
    const walkRoot = (root: ThreadPullRequestLink): void => {
      const layers: ThreadPullRequestLink[] = [];
      const depths: number[] = [];
      const dfs = (node: ThreadPullRequestLink, depth: number): void => {
        const key = pullRequestKey(node);
        if (visited.has(key)) return;
        visited.add(key);
        layers.push(node);
        depths.push(depth);
        const kids = (childrenByParent.get(key) ?? []).sort(
          (a, b) => linkActivityMs(b) - linkActivityMs(a) || a.number - b.number,
        );
        for (const kid of kids) dfs(kid, depth + 1);
      };
      dfs(root, 0);
      if (layers.length > 0) {
        chains.push({ kind: "derived", layers, depths });
      }
    };

    const roots = repoLinks.filter((link) => !parentOf.has(pullRequestKey(link)));
    for (const root of roots) walkRoot(root);
    // Cycle fallback: emit any unvisited nodes.
    for (const link of repoLinks) {
      if (!visited.has(pullRequestKey(link))) walkRoot(link);
    }
  }

  // Sort chains newest activity first.
  chains.sort((a, b) => {
    const maxA = Math.max(...a.layers.map(linkActivityMs));
    const maxB = Math.max(...b.layers.map(linkActivityMs));
    if (maxA !== maxB) return maxB - maxA;
    return (b.layers[0]?.number ?? 0) - (a.layers[0]?.number ?? 0);
  });

  return chains;
}

export function pullRequestListLines(
  chains: readonly ThreadPullRequestChain[],
): PullRequestListLine[] {
  const out: PullRequestListLine[] = [];
  for (const chain of chains) {
    const chainKey = chain.layers.map(pullRequestKey).join("|");
    const stackSummary =
      chain.layers.length > 1 ? { kind: chain.kind, size: chain.layers.length } : null;
    chain.layers.forEach((link, idx) => {
      out.push({
        link,
        depth: chain.depths[idx] ?? 0,
        chainKey,
        stack: idx === 0 ? stackSummary : null,
      });
    });
  }
  return out;
}

export function formatDiffCount(n: number): string {
  return Math.max(0, Math.trunc(n)).toLocaleString("en-US");
}

export function formatRelativeTime(iso: string | null | undefined, nowMs: number): string | null {
  const atMs = parseDateMs(iso);
  if (atMs === null) return null;
  const elapsedSec = Math.max(0, Math.floor((nowMs - atMs) / 1000));
  if (elapsedSec < 60) return "just now";
  const minutes = Math.floor(elapsedSec / 60);
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h ago`;
  return `${Math.floor(hours / 24)}d ago`;
}

export function formatFooterSummary(
  openCount: number,
  linkedCount: number,
  lastSyncedIso: string | null | undefined,
  nowMs: number,
): string {
  const parts = [`${openCount} open`, `${linkedCount} linked`];
  const rel = formatRelativeTime(lastSyncedIso, nowMs);
  if (rel) parts.push(`synced ${rel}`);
  return parts.join(" · ");
}

export function findProjectForLink(
  projects: readonly ProjectRepoInfo[],
  threadProjectId: string | null,
  link: Pick<ThreadPullRequestLink, "host" | "repository">,
): string | null {
  const targetHost = link.host.trim().toLowerCase();
  const targetRepo = link.repository.trim().toLowerCase();
  const match = projects.find(
    (p) =>
      p.host?.trim().toLowerCase() === targetHost &&
      p.repository?.trim().toLowerCase() === targetRepo,
  );
  return nonEmptyString(match?.id) ?? nonEmptyString(threadProjectId);
}

export function parseChangeRequestUrl(raw: string): ParsedPullRequestRef | null {
  const trimmed = raw.trim();
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
  const scheme = parsed.protocol.slice(0, -1);
  const host = parsed.port
    ? `${parsed.hostname.toLowerCase()}:${parsed.port}`
    : parsed.hostname.toLowerCase();
  if (!host) return null;
  const segments = parsed.pathname.split("/").filter(Boolean);

  // GitLab: /<group...>/<repo>/-/merge_requests/<n>
  for (let i = 2; i < segments.length - 2; i++) {
    if (segments[i] === "-" && segments[i + 1] === "merge_requests") {
      const num = Number.parseInt(segments[i + 2] ?? "", 10);
      if (Number.isInteger(num) && num > 0 && String(num) === segments[i + 2]) {
        const repository = segments.slice(0, i).join("/");
        return {
          host,
          repository,
          number: num,
          url: `${scheme}://${host}/${repository}/-/merge_requests/${num}`,
        };
      }
    }
  }

  // Azure DevOps: /<org>/<project>/_git/<repo>/pullrequest/<n>
  const adoIdx = segments.indexOf("pullrequest");
  if (adoIdx >= 4 && segments[adoIdx - 2] === "_git") {
    const rawNum = segments[adoIdx + 1] ?? "";
    const num = Number.parseInt(rawNum, 10);
    if (Number.isInteger(num) && num > 0 && String(num) === rawNum) {
      const repository = segments.slice(0, adoIdx).join("/");
      return {
        host,
        repository,
        number: num,
        url: `${scheme}://${host}/${repository}/pullrequest/${num}`,
      };
    }
  }

  // GitHub / Forgejo / Gitea / Bitbucket
  for (const marker of ["pull", "pulls", "pull-requests"]) {
    const idx = segments.indexOf(marker);
    if (idx >= 2) {
      const rawNum = segments[idx + 1] ?? "";
      const num = Number.parseInt(rawNum, 10);
      if (Number.isInteger(num) && num > 0 && String(num) === rawNum) {
        const repository = segments.slice(0, idx).join("/");
        return {
          host,
          repository,
          number: num,
          url: `${scheme}://${host}/${repository}/${marker}/${num}`,
        };
      }
    }
  }

  return null;
}

export function buildChangeRequestUrl(
  project: ProjectRepoInfo | null,
  host: string,
  repository: string,
  number: number,
): string {
  const safeWebUrl = isSafeHttpUrl(project?.webUrl);
  const base = (safeWebUrl ?? `https://${host}/${repository}`).replace(/\/+$/, "");
  switch (project?.provider?.toLowerCase()) {
    case "gitlab":
      return `${base}/-/merge_requests/${number}`;
    case "bitbucket":
      return `${base}/pull-requests/${number}`;
    case "azure-devops":
      return `${base}/pullrequest/${number}`;
    case "forgejo":
    case "gitea":
      return `${base}/pulls/${number}`;
    default:
      return `${base}/pull/${number}`;
  }
}

export function resolveLinkPullRequestInput(
  input: string,
  project: ProjectRepoInfo | null,
): LinkInputResolution {
  const trimmed = input.trim();
  if (!trimmed) return { kind: "empty" };
  const parsed = parseChangeRequestUrl(trimmed);
  if (parsed) return { kind: "resolved", parsed };
  const digits = trimmed.startsWith("#") ? trimmed.slice(1) : trimmed;
  if (/^\d+$/.test(digits)) {
    const num = Number.parseInt(digits, 10);
    if (Number.isSafeInteger(num) && num > 0) {
      if (!project || !project.host || !project.repository) {
        return {
          kind: "error",
          message:
            "Paste the full pull request URL; this thread has no repository to resolve the number against.",
        };
      }
      return {
        kind: "resolved",
        parsed: {
          host: project.host,
          repository: project.repository,
          number: num,
          url: buildChangeRequestUrl(project, project.host, project.repository, num),
        },
      };
    }
  }
  return {
    kind: "error",
    message: "Enter a pull request URL or number (e.g. #123).",
  };
}
