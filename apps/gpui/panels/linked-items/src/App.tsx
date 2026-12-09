import {
  AlertTriangle,
  Check,
  CheckCircle2,
  CircleDot,
  Clock,
  Copy,
  ExternalLink,
  Eye,
  EyeOff,
  GitMerge,
  GitPullRequest,
  GitPullRequestClosed,
  GitPullRequestDraft,
  Layers,
  Link2,
  MessageSquare,
  MoreHorizontal,
  Plus,
  RefreshCw,
  Unlink,
  X,
  XCircle,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { bootstrapConnPanel, connRpc, dispatchHostAction, subscribeConnEvents } from "@/bridge";
import {
  findProjectForLink,
  formatDiffCount,
  formatFooterSummary,
  formatRelativeTime,
  parseProjectRepoInfo,
  parseServerCapabilities,
  parseThreadLinkedData,
  pullRequestKey,
  pullRequestListLines,
  resolveLinkPullRequestInput,
  resolveThreadPullRequestChains,
  threadIssueKey,
  visibleThreadPullRequests,
} from "@/lib/linkedItems";
import type {
  ChangeBreakdown,
  ConnPanelBridgeConfig,
  ConnPanelContext,
  IssueDetailSummary,
  ProjectRepoInfo,
  ServerCapabilities,
  ThreadIssueLink,
  ThreadLinkedData,
  ThreadPullRequestLink,
  WebMcpTool,
} from "@/types";

type LoadState =
  | { kind: "loading" }
  | { kind: "ready"; data: ThreadLinkedData }
  | { kind: "error"; message: string };

type BreakdownState =
  | { kind: "loading" }
  | { kind: "ready"; data: ChangeBreakdown | null }
  | { kind: "error"; message: string };

const DEFAULT_CAPABILITIES: ServerCapabilities = {
  pullRequests: true,
  threadPullRequestLinking: true,
  threadPullRequestWatch: true,
  issues: true,
};

function PullRequestStateIcon({ link }: { link: ThreadPullRequestLink }) {
  const snap = link.snapshot;
  if (!snap) return <GitPullRequest className="h-4 w-4 text-muted-foreground shrink-0" />;
  if (snap.state === "merged") {
    return <GitMerge className="h-4 w-4 shrink-0" style={{ color: "var(--merged)" }} />;
  }
  if (snap.state === "closed") {
    return <GitPullRequestClosed className="h-4 w-4 text-destructive shrink-0" />;
  }
  if (snap.isDraft) {
    return <GitPullRequestDraft className="h-4 w-4 text-muted-foreground shrink-0" />;
  }
  return <GitPullRequest className="h-4 w-4 text-success shrink-0" />;
}

function ChecksBadge({ state }: { state: NonNullable<ThreadPullRequestLink["snapshot"]>["checksState"] }) {
  if (!state) return null;
  if (state === "success") {
    return (
      <span title="Checks passed" className="inline-flex items-center text-success">
        <CheckCircle2 className="h-3.5 w-3.5" />
      </span>
    );
  }
  if (state === "failure") {
    return (
      <span title="Checks failed" className="inline-flex items-center text-destructive">
        <XCircle className="h-3.5 w-3.5" />
      </span>
    );
  }
  if (state === "pending") {
    return (
      <span title="Checks running" className="inline-flex items-center text-warning">
        <Clock className="h-3.5 w-3.5" />
      </span>
    );
  }
  return null;
}

function ReviewBadge({
  decision,
}: {
  decision: NonNullable<ThreadPullRequestLink["snapshot"]>["reviewDecision"];
}) {
  if (!decision) return null;
  if (decision === "approved") {
    return (
      <span className="inline-flex items-center gap-0.5 rounded px-1.5 py-0.5 text-[11px] bg-success/15 text-success">
        <Check className="h-3 w-3" /> Approved
      </span>
    );
  }
  if (decision === "changes_requested") {
    return (
      <span className="inline-flex items-center gap-0.5 rounded px-1.5 py-0.5 text-[11px] bg-destructive/15 text-destructive">
        Changes requested
      </span>
    );
  }
  return (
    <span className="inline-flex items-center rounded px-1.5 py-0.5 text-[11px] bg-muted text-muted-foreground">
      Review required
    </span>
  );
}

export function App() {
  const [bridge, setBridge] = useState<ConnPanelBridgeConfig | null>(null);
  const [context, setContext] = useState<ConnPanelContext | null>(null);
  const [connected, setConnected] = useState<boolean>(true);
  const [capabilities, setCapabilities] = useState<ServerCapabilities>(DEFAULT_CAPABILITIES);
  const [projects, setProjects] = useState<Record<string, ProjectRepoInfo>>({});
  const [loadState, setLoadState] = useState<LoadState>({ kind: "loading" });
  const [issueDetails, setIssueDetails] = useState<Record<string, IssueDetailSummary>>({});
  const [breakdowns, setBreakdowns] = useState<Record<string, BreakdownState>>({});
  const [openBreakdownKey, setOpenBreakdownKey] = useState<string | null>(null);
  const [openMenuKey, setOpenMenuKey] = useState<string | null>(null);
  const [actionNotice, setActionNotice] = useState<string | null>(null);
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const [nowMs, setNowMs] = useState<number>(() => Date.now());

  // Link Pull Request modal state
  const [linkDialogOpen, setLinkDialogOpen] = useState(false);
  const [linkInput, setLinkInput] = useState("");
  const [linkDirty, setLinkDirty] = useState(false);
  const [linkPending, setLinkPending] = useState(false);
  const [linkError, setLinkError] = useState<string | null>(null);

  const loadGenRef = useRef(0);
  const commandSeqRef = useRef(0);
  const stateRef = useRef({
    bridge,
    context,
    capabilities,
    projects,
    loadState,
    nowMs,
  });
  stateRef.current = { bridge, context, capabilities, projects, loadState, nowMs };

  const nextCommandId = useCallback((verb: string): string => {
    commandSeqRef.current += 1;
    return `linked-items-${verb}-${Date.now()}-${commandSeqRef.current}`;
  }, []);

  const currentProject = useMemo((): ProjectRepoInfo | null => {
    const pid =
      (loadState.kind === "ready" ? loadState.data.projectId : null) ?? context?.projectId ?? null;
    if (pid && projects[pid]) return projects[pid];
    if (context?.workspaceRoot) {
      return Object.values(projects).find((p) => p.workspaceRoot === context.workspaceRoot) ?? null;
    }
    return null;
  }, [context?.projectId, context?.workspaceRoot, loadState, projects]);

  const fetchIssueDetails = useCallback(
    async (
      activeBridge: ConnPanelBridgeConfig,
      issues: readonly ThreadIssueLink[],
      generation: number,
      caps: ServerCapabilities,
    ) => {
      if (!caps.issues || issues.length === 0) return;
      for (const issue of issues) {
        const key = threadIssueKey(issue);
        try {
          const detail = await connRpc<IssueDetailSummary>(activeBridge, "issues.detail", {
            projectId: issue.projectId,
            tracker: issue.tracker,
            host: issue.host,
            scope: issue.scope,
            key: issue.key,
          });
          if (loadGenRef.current !== generation) return;
          if (detail && typeof detail === "object" && "title" in detail) {
            setIssueDetails((prev) => ({ ...prev, [key]: detail }));
          }
        } catch {
          // Issue enrichment is best-effort.
        }
      }
    },
    [],
  );

  const reloadThread = useCallback(
    async (quiet: boolean) => {
      const activeBridge = stateRef.current.bridge;
      const threadId = stateRef.current.context?.threadId;
      if (!activeBridge || !threadId) {
        setLoadState({
          kind: "ready",
          data: { projectId: stateRef.current.context?.projectId ?? null, pullRequests: [], issues: [] },
        });
        return;
      }
      const generation = ++loadGenRef.current;
      if (!quiet) {
        setLoadState({ kind: "loading" });
      }
      try {
        const projection = await connRpc<Record<string, unknown>>(
          activeBridge,
          "orchestration.getThreadProjection",
          { threadId },
        );
        if (loadGenRef.current !== generation) return;
        const threadJson =
          projection && typeof projection === "object" && "thread" in projection
            ? projection.thread
            : projection;
        const data = parseThreadLinkedData(threadJson);
        setNowMs(Date.now());
        setLoadState({ kind: "ready", data });
        void fetchIssueDetails(activeBridge, data.issues, generation, stateRef.current.capabilities);
      } catch (err) {
        if (loadGenRef.current !== generation) return;
        if (!quiet || stateRef.current.loadState.kind !== "ready") {
          setLoadState({
            kind: "error",
            message: err instanceof Error ? err.message : String(err),
          });
        }
      }
    },
    [fetchIssueDetails],
  );

  const openPullRequest = useCallback(async (link: ThreadPullRequestLink) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    setOpenMenuKey(null);
    const threadProjectId =
      (stateRef.current.loadState.kind === "ready"
        ? stateRef.current.loadState.data.projectId
        : null) ??
      stateRef.current.context?.projectId ??
      null;
    const projectId = findProjectForLink(
      Object.values(stateRef.current.projects),
      threadProjectId,
      link,
    );
    await dispatchHostAction(activeBridge, {
      action: "openPullRequest",
      projectId,
      host: link.host,
      repository: link.repository,
      number: link.number,
      url: link.url,
    });
  }, []);

  const openIssue = useCallback(async (issue: ThreadIssueLink) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    setOpenMenuKey(null);
    await dispatchHostAction(activeBridge, {
      action: "openIssue",
      projectId: issue.projectId,
      tracker: issue.tracker,
      host: issue.host,
      scope: issue.scope,
      key: issue.key,
      displayKey: issue.displayKey,
      url: issue.url,
    });
  }, []);

  const setWatching = useCallback(
    async (
      link: Pick<ThreadPullRequestLink, "host" | "repository" | "number">,
      watching: boolean,
      until?: "checks" | "merged",
    ) => {
      const activeBridge = stateRef.current.bridge;
      const threadId = stateRef.current.context?.threadId;
      if (!activeBridge || !threadId) {
        throw new Error("No active thread is selected.");
      }
      setOpenMenuKey(null);
      setActionNotice(null);
      const payload: Record<string, unknown> = {
        type: "thread.pull-request.watch",
        commandId: nextCommandId("watch"),
        threadId,
        host: link.host,
        repository: link.repository,
        number: link.number,
        watching,
      };
      if (until) payload.until = until;
      await connRpc(activeBridge, "orchestration.dispatchCommand", payload);
      await reloadThread(true);
    },
    [nextCommandId, reloadThread],
  );

  const unlinkPullRequest = useCallback(
    async (link: Pick<ThreadPullRequestLink, "host" | "repository" | "number">) => {
      const activeBridge = stateRef.current.bridge;
      const threadId = stateRef.current.context?.threadId;
      if (!activeBridge || !threadId) {
        throw new Error("No active thread is selected.");
      }
      setOpenMenuKey(null);
      setOpenBreakdownKey(null);
      setActionNotice(null);
      await connRpc(activeBridge, "orchestration.dispatchCommand", {
        type: "thread.pull-request.unlink",
        commandId: nextCommandId("unlink"),
        threadId,
        host: link.host,
        repository: link.repository,
        number: link.number,
      });
      await reloadThread(true);
    },
    [nextCommandId, reloadThread],
  );

  const linkPullRequestByInput = useCallback(
    async (rawInput: string) => {
      const activeBridge = stateRef.current.bridge;
      const threadId = stateRef.current.context?.threadId;
      if (!activeBridge || !threadId) {
        throw new Error("The thread's environment is not available.");
      }
      const pid =
        (stateRef.current.loadState.kind === "ready"
          ? stateRef.current.loadState.data.projectId
          : null) ??
        stateRef.current.context?.projectId ??
        null;
      const proj =
        (pid && stateRef.current.projects[pid]) ||
        (stateRef.current.context?.workspaceRoot
          ? Object.values(stateRef.current.projects).find(
              (p) => p.workspaceRoot === stateRef.current.context?.workspaceRoot,
            ) ?? null
          : null);
      const resolution = resolveLinkPullRequestInput(rawInput, proj);
      if (resolution.kind === "empty") {
        throw new Error("Enter a pull request URL or number.");
      }
      if (resolution.kind === "error") {
        throw new Error(resolution.message);
      }
      const { parsed } = resolution;
      await connRpc(activeBridge, "orchestration.dispatchCommand", {
        type: "thread.pull-request.link",
        commandId: nextCommandId("link"),
        threadId,
        host: parsed.host,
        repository: parsed.repository,
        number: parsed.number,
        url: parsed.url,
        source: "manual",
      });
      await reloadThread(true);
      return parsed;
    },
    [nextCommandId, reloadThread],
  );

  const toggleBreakdown = useCallback(async (key: string, link: ThreadPullRequestLink) => {
    setOpenMenuKey(null);
    if (openBreakdownKey === key) {
      setOpenBreakdownKey(null);
      return;
    }
    setOpenBreakdownKey(key);
    if (breakdowns[key]) return;
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    const threadProjectId =
      (stateRef.current.loadState.kind === "ready"
        ? stateRef.current.loadState.data.projectId
        : null) ??
      stateRef.current.context?.projectId ??
      null;
    const projectId = findProjectForLink(
      Object.values(stateRef.current.projects),
      threadProjectId,
      link,
    );
    if (!projectId) {
      setBreakdowns((prev) => ({
        ...prev,
        [key]: { kind: "error", message: "Project not found for pull request." },
      }));
      return;
    }
    setBreakdowns((prev) => ({ ...prev, [key]: { kind: "loading" } }));
    try {
      const result = await connRpc<ChangeBreakdown | null>(
        activeBridge,
        "pullRequests.changeBreakdown",
        {
          projectId,
          host: link.host,
          repository: link.repository,
          number: link.number,
        },
      );
      setBreakdowns((prev) => ({ ...prev, [key]: { kind: "ready", data: result } }));
    } catch (err) {
      setBreakdowns((prev) => ({
        ...prev,
        [key]: {
          kind: "error",
          message: err instanceof Error ? err.message : String(err),
        },
      }));
    }
  }, [breakdowns, openBreakdownKey]);

  const buildTools = useCallback((): WebMcpTool[] => {
    return [
      {
        name: "list_linked_items",
        description:
          "List the active thread's linked pull requests (including stack chains) and linked issues.",
        annotations: { readOnlyHint: true, idempotentHint: true },
        inputSchema: { type: "object", properties: {} },
        execute: async () => {
          if (stateRef.current.loadState.kind !== "ready") {
            await reloadThread(true);
          }
          const cur = stateRef.current;
          const data = cur.loadState.kind === "ready" ? cur.loadState.data : null;
          const visible = data ? visibleThreadPullRequests(data.pullRequests) : [];
          return {
            threadId: cur.context?.threadId ?? null,
            projectId: data?.projectId ?? cur.context?.projectId ?? null,
            capabilities: cur.capabilities,
            pullRequests: visible,
            chains: resolveThreadPullRequestChains(visible),
            issues: data?.issues ?? [],
          };
        },
      },
      {
        name: "link_pull_request",
        description: "Link a pull request to the active thread by URL or PR number (e.g. '#123').",
        inputSchema: {
          type: "object",
          properties: { input: { type: "string" } },
          required: ["input"],
        },
        execute: async (input) => {
          const parsed = await linkPullRequestByInput(String(input.input ?? ""));
          return { ok: true, linked: parsed };
        },
      },
      {
        name: "unlink_pull_request",
        description: "Unlink a pull request from the active thread.",
        annotations: { destructiveHint: true },
        inputSchema: {
          type: "object",
          properties: {
            host: { type: "string" },
            repository: { type: "string" },
            number: { type: "integer", minimum: 1 },
          },
          required: ["host", "repository", "number"],
        },
        execute: async (input) => {
          await unlinkPullRequest({
            host: String(input.host ?? ""),
            repository: String(input.repository ?? ""),
            number: Number(input.number ?? 0),
          });
          return { ok: true };
        },
      },
      {
        name: "set_watch",
        description: "Enable or disable watch mode for a linked pull request on the active thread.",
        inputSchema: {
          type: "object",
          properties: {
            host: { type: "string" },
            repository: { type: "string" },
            number: { type: "integer", minimum: 1 },
            enabled: { type: "boolean" },
            until: { type: "string", enum: ["checks", "merged"] },
          },
          required: ["host", "repository", "number", "enabled"],
        },
        execute: async (input) => {
          const until =
            input.until === "checks" || input.until === "merged" ? input.until : undefined;
          await setWatching(
            {
              host: String(input.host ?? ""),
              repository: String(input.repository ?? ""),
              number: Number(input.number ?? 0),
            },
            Boolean(input.enabled),
            until,
          );
          return { ok: true };
        },
      },
      {
        name: "open_pull_request",
        description: "Open a linked pull request in Conn's Pull request panel.",
        inputSchema: {
          type: "object",
          properties: {
            host: { type: "string" },
            repository: { type: "string" },
            number: { type: "integer", minimum: 1 },
            url: { type: "string" },
            projectId: { type: "string" },
          },
          required: ["host", "repository", "number"],
        },
        execute: async (input) => {
          const activeBridge = stateRef.current.bridge;
          if (!activeBridge) throw new Error("Bridge unavailable");
          const host = String(input.host ?? "");
          const repository = String(input.repository ?? "");
          const number = Number(input.number ?? 0);
          const url =
            typeof input.url === "string" && input.url.trim()
              ? input.url.trim()
              : `https://${host}/${repository}/pull/${number}`;
          const projectId =
            typeof input.projectId === "string" && input.projectId.trim()
              ? input.projectId.trim()
              : findProjectForLink(
                  Object.values(stateRef.current.projects),
                  stateRef.current.context?.projectId ?? null,
                  { host, repository },
                );
          await dispatchHostAction(activeBridge, {
            action: "openPullRequest",
            projectId,
            host,
            repository,
            number,
            url,
          });
          return { ok: true };
        },
      },
    ];
  }, [linkPullRequestByInput, reloadThread, setWatching, unlinkPullRequest]);

  // Bootstrap host protocol & WebMCP tools once on mount.
  useEffect(() => {
    bootstrapConnPanel({
      onBridge: (next) => setBridge(next),
      onContext: (next) => setContext(next),
      tools: buildTools,
    });
  }, [buildTools]);

  // Minute clock for relative timestamps.
  useEffect(() => {
    const id = setInterval(() => setNowMs(Date.now()), 60_000);
    return () => clearInterval(id);
  }, []);

  // Fetch capabilities + open SSE event stream whenever bridge changes.
  useEffect(() => {
    if (!bridge) return;
    let cancelled = false;

    const loadCapabilities = async () => {
      try {
        const cfg = await connRpc(bridge, "server.getConfig", {});
        if (!cancelled) {
          setCapabilities(parseServerCapabilities(cfg));
        }
      } catch {
        // Keep defaults if config lags.
      }
    };
    void loadCapabilities();

    const stopSse = subscribeConnEvents(bridge, ({ event, data }) => {
      if (cancelled) return;
      if (event === "connection" && data && typeof data === "object") {
        const isConnected = Boolean((data as { connected?: unknown }).connected);
        setConnected(isConnected);
        if (isConnected) {
          void loadCapabilities();
          void reloadThread(true);
        }
        return;
      }
      if (event === "pullRequests.linkedThreadRefresh") {
        void reloadThread(true);
        return;
      }
      if (event === "orchestration.shell" && data && typeof data === "object") {
        const item = data as Record<string, unknown>;
        if (item.kind === "snapshot" && item.snapshot && typeof item.snapshot === "object") {
          const snap = item.snapshot as Record<string, unknown>;
          if (Array.isArray(snap.projects)) {
            const nextProjects: Record<string, ProjectRepoInfo> = {};
            for (const raw of snap.projects) {
              if (raw && typeof raw === "object") {
                const parsed = parseProjectRepoInfo(raw as Record<string, unknown>);
                if (parsed) nextProjects[parsed.id] = parsed;
              }
            }
            setProjects(nextProjects);
          }
          const activeThreadId = stateRef.current.context?.threadId;
          if (activeThreadId && Array.isArray(snap.threads)) {
            const found = snap.threads.find(
              (t) => t && typeof t === "object" && (t as { id?: unknown }).id === activeThreadId,
            );
            if (found) {
              const parsed = parseThreadLinkedData(found);
              setLoadState({ kind: "ready", data: parsed });
              void fetchIssueDetails(bridge, parsed.issues, loadGenRef.current, stateRef.current.capabilities);
            }
          }
        } else if (
          item.kind === "threadUpdated" ||
          item.kind === "threadUpsert" ||
          item.kind === "patch"
        ) {
          void reloadThread(true);
        }
      }
    });

    return () => {
      cancelled = true;
      stopSse();
    };
  }, [bridge, fetchIssueDetails, reloadThread]);

  // Reload whenever active thread changes.
  useEffect(() => {
    setOpenBreakdownKey(null);
    setOpenMenuKey(null);
    setBreakdowns({});
    setIssueDetails({});
    setActionNotice(null);
    if (bridge) {
      void reloadThread(false);
    }
  }, [bridge, context?.threadId, reloadThread]);

  // Escape closes dialogs/menus.
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (linkDialogOpen && !linkPending) {
          setLinkDialogOpen(false);
          setLinkError(null);
        } else if (openMenuKey) {
          setOpenMenuKey(null);
        } else if (openBreakdownKey) {
          setOpenBreakdownKey(null);
        }
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [linkDialogOpen, linkPending, openBreakdownKey, openMenuKey]);

  const lines = useMemo(() => {
    if (loadState.kind !== "ready") return [];
    return pullRequestListLines(resolveThreadPullRequestChains(loadState.data.pullRequests));
  }, [loadState]);

  const issues = useMemo(() => {
    if (loadState.kind !== "ready") return [];
    return loadState.data.issues;
  }, [loadState]);

  const openPrCount = useMemo(
    () => lines.filter((l) => l.link.snapshot?.state === "open").length,
    [lines],
  );

  const lastSyncedIso = useMemo(() => {
    let best: string | null = null;
    let bestMs = 0;
    for (const line of lines) {
      const ts = line.link.snapshot?.syncedAt;
      if (ts) {
        const ms = Date.parse(ts);
        if (Number.isFinite(ms) && ms > bestMs) {
          bestMs = ms;
          best = ts;
        }
      }
    }
    return best;
  }, [lines]);

  const linkResolution = useMemo(
    () => resolveLinkPullRequestInput(linkInput, currentProject),
    [linkInput, currentProject],
  );

  const handleSubmitLink = async (e: React.FormEvent) => {
    e.preventDefault();
    if (linkPending) return;
    setLinkDirty(true);
    if (linkResolution.kind !== "resolved") return;
    setLinkPending(true);
    setLinkError(null);
    try {
      await linkPullRequestByInput(linkInput);
      setLinkDialogOpen(false);
      setLinkInput("");
      setLinkDirty(false);
    } catch (err) {
      setLinkError(err instanceof Error ? err.message : String(err));
    } finally {
      setLinkPending(false);
    }
  };

  if (!context?.threadId) {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-2 px-6 text-center text-muted-foreground">
        <Link2 className="h-5 w-5 opacity-60" />
        <div className="text-[13px] font-medium text-foreground">No thread selected</div>
        <div className="text-xs">Select a thread to view or link pull requests and issues.</div>
      </div>
    );
  }

  if (!connected && loadState.kind !== "ready") {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-2 px-6 text-center text-muted-foreground">
        <AlertTriangle className="h-5 w-5 text-warning" />
        <div className="text-[13px] font-medium text-foreground">Environment disconnected</div>
        <div className="text-xs">Connect to a Conn server to load linked items.</div>
      </div>
    );
  }

  return (
    <div
      className="relative flex h-full flex-col overflow-hidden bg-background text-foreground"
      onClick={() => {
        if (openMenuKey) setOpenMenuKey(null);
      }}
    >
      {/* Top action bar */}
      <div className="flex items-center justify-between gap-2 border-b border-border px-3 py-2 shrink-0">
        <div className="flex items-center gap-2 text-xs text-muted-foreground">
          {lines.length > 0 ? (
            <span>{formatFooterSummary(openPrCount, lines.length, lastSyncedIso, nowMs)}</span>
          ) : (
            <span>Linked items</span>
          )}
        </div>
        <div className="flex items-center gap-1.5">
          <button
            type="button"
            onClick={() => void reloadThread(false)}
            title="Refresh linked items"
            className="inline-flex h-6 w-6 items-center justify-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <RefreshCw className="h-3.5 w-3.5" />
          </button>
          {capabilities.threadPullRequestLinking && (
            <button
              type="button"
              onClick={() => {
                setLinkInput("");
                setLinkDirty(false);
                setLinkError(null);
                setLinkDialogOpen(true);
              }}
              className="inline-flex h-6 items-center gap-1 rounded-md border border-border bg-shell-control px-2 text-xs font-medium text-foreground hover:bg-accent"
            >
              <Plus className="h-3 w-3" />
              Link PR
            </button>
          )}
        </div>
      </div>

      {/* Inline error notice */}
      {actionNotice && (
        <div className="mx-3 mt-2 flex items-center justify-between gap-2 rounded-md border border-destructive/40 bg-destructive/10 px-2.5 py-1.5 text-xs text-destructive">
          <span className="truncate">{actionNotice}</span>
          <button
            type="button"
            onClick={() => setActionNotice(null)}
            className="text-destructive/80 hover:text-destructive"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      )}

      {/* Main scroll body */}
      <div className="flex-1 overflow-y-auto px-2 py-2">
        {loadState.kind === "loading" && (
          <div className="flex h-32 items-center justify-center text-xs text-muted-foreground">
            Loading linked items…
          </div>
        )}

        {loadState.kind === "error" && (
          <div className="flex flex-col items-center justify-center gap-2 py-10 text-center">
            <AlertTriangle className="h-5 w-5 text-warning" />
            <div className="text-xs text-muted-foreground max-w-xs">{loadState.message}</div>
            <button
              type="button"
              onClick={() => void reloadThread(false)}
              className="rounded-md border border-border bg-shell-control px-3 py-1 text-xs font-medium hover:bg-accent"
            >
              Retry
            </button>
          </div>
        )}

        {loadState.kind === "ready" && lines.length === 0 && issues.length === 0 && (
          <div className="flex flex-col items-center justify-center gap-2.5 py-12 text-center text-muted-foreground">
            <Link2 className="h-5 w-5 opacity-60" />
            <div className="text-[13px] font-medium text-foreground">No linked pull requests or issues</div>
            <div className="text-xs max-w-[260px]">
              Pull requests created or mentioned by agents appear here automatically.
            </div>
            {capabilities.threadPullRequestLinking && (
              <button
                type="button"
                onClick={() => {
                  setLinkInput("");
                  setLinkDirty(false);
                  setLinkError(null);
                  setLinkDialogOpen(true);
                }}
                className="mt-1 inline-flex items-center gap-1.5 rounded-md border border-border bg-shell-control px-3 py-1.5 text-xs font-medium text-foreground hover:bg-accent"
              >
                <Plus className="h-3.5 w-3.5" />
                Link pull request
              </button>
            )}
          </div>
        )}

        {loadState.kind === "ready" && lines.length > 0 && (
          <div className="flex flex-col gap-1">
            {lines.map((line) => {
              const { link, depth, stack } = line;
              const key = pullRequestKey(link);
              const snap = link.snapshot;
              const watching = Boolean(link.watch);
              const breakdown = breakdowns[key];
              const isBreakdownOpen = openBreakdownKey === key;
              const isMenuOpen = openMenuKey === key;
              const updatedRel = formatRelativeTime(
                snap?.updatedAt ?? snap?.syncedAt ?? link.linkedAt,
                nowMs,
              );
              const hasConflict = snap?.mergeability === "conflicting" || snap?.rebaseRequired;

              return (
                <div
                  key={key}
                  style={{ paddingLeft: depth > 0 ? `${Math.min(depth, 4) * 16}px` : undefined }}
                  className="relative"
                >
                  <div
                    onClick={() => void openPullRequest(link)}
                    className="group relative flex flex-col gap-1 rounded-lg border border-transparent px-2.5 py-2 cursor-pointer hover:bg-muted/70 hover:border-border/60 transition-colors"
                  >
                    {/* Top row: icon, title, quick actions */}
                    <div className="flex items-start justify-between gap-2">
                      <div className="flex items-start gap-2 min-w-0">
                        <div className="mt-0.5">
                          <PullRequestStateIcon link={link} />
                        </div>
                        <div className="min-w-0">
                          <div className="flex items-center gap-1.5 flex-wrap">
                            <span className="truncate font-medium text-foreground">
                              {snap?.title || `${link.repository}#${link.number}`}
                            </span>
                            <span className="text-xs text-muted-foreground font-mono">
                              #{link.number}
                            </span>
                            {stack && (
                              <span className="inline-flex items-center gap-1 rounded bg-secondary px-1.5 py-0.5 text-[11px] text-muted-foreground">
                                <Layers className="h-3 w-3" />
                                Stack · {stack.size}
                              </span>
                            )}
                          </div>
                        </div>
                      </div>

                      <div
                        className="flex items-center gap-1 shrink-0"
                        onClick={(e) => e.stopPropagation()}
                      >
                        {capabilities.threadPullRequestWatch && (
                          <button
                            type="button"
                            title={watching ? "Stop watching pull request" : "Watch pull request"}
                            onClick={() =>
                              void setWatching(link, !watching).catch((err) =>
                                setActionNotice(err instanceof Error ? err.message : String(err)),
                              )
                            }
                            className={`inline-flex h-6 items-center gap-1 rounded px-1.5 text-[11px] ${
                              watching
                                ? "bg-info/15 text-info-foreground"
                                : "text-muted-foreground opacity-0 group-hover:opacity-100 hover:bg-accent hover:text-foreground"
                            }`}
                          >
                            {watching ? (
                              <>
                                <Eye className="h-3.5 w-3.5" />
                                <span>{link.watch?.until === "merged" ? "Watching" : "Checks"}</span>
                              </>
                            ) : (
                              <EyeOff className="h-3.5 w-3.5" />
                            )}
                          </button>
                        )}

                        <div className="relative">
                          <button
                            type="button"
                            title="More actions"
                            onClick={() => setOpenMenuKey(isMenuOpen ? null : key)}
                            className="inline-flex h-6 w-6 items-center justify-center rounded text-muted-foreground hover:bg-accent hover:text-foreground"
                          >
                            <MoreHorizontal className="h-3.5 w-3.5" />
                          </button>
                          {isMenuOpen && (
                            <div className="absolute right-0 top-7 z-20 w-44 rounded-lg border border-border bg-popover p-1 shadow-lg">
                              <button
                                type="button"
                                onClick={() => {
                                  setOpenMenuKey(null);
                                  if (bridge) {
                                    void dispatchHostAction(bridge, {
                                      action: "openExternal",
                                      url: link.url,
                                    });
                                  }
                                }}
                                className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-xs text-popover-foreground hover:bg-accent"
                              >
                                <ExternalLink className="h-3.5 w-3.5" />
                                Open in browser
                              </button>
                              <button
                                type="button"
                                onClick={() => {
                                  setOpenMenuKey(null);
                                  void navigator.clipboard?.writeText(link.url);
                                  setCopiedKey(key);
                                  setTimeout(() => setCopiedKey(null), 1500);
                                }}
                                className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-xs text-popover-foreground hover:bg-accent"
                              >
                                <Copy className="h-3.5 w-3.5" />
                                {copiedKey === key ? "Copied!" : "Copy URL"}
                              </button>
                              {capabilities.threadPullRequestLinking && (
                                <button
                                  type="button"
                                  onClick={() =>
                                    void unlinkPullRequest(link).catch((err) =>
                                      setActionNotice(
                                        err instanceof Error ? err.message : String(err),
                                      ),
                                    )
                                  }
                                  className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 text-left text-xs text-destructive hover:bg-destructive/10"
                                >
                                  <Unlink className="h-3.5 w-3.5" />
                                  Unlink pull request
                                </button>
                              )}
                            </div>
                          )}
                        </div>
                      </div>
                    </div>

                    {/* Metadata row: repo, branches, diff stats, checks, review, time */}
                    <div className="flex flex-wrap items-center gap-x-2 gap-y-1 pl-6 text-xs text-muted-foreground">
                      <span className="truncate max-w-[160px]">{link.repository}</span>
                      {snap?.headBranch && (
                        <span className="font-mono text-[11px] truncate max-w-[200px]">
                          {snap.headBranch} → {snap.baseBranch}
                        </span>
                      )}
                      {snap && (snap.additions != null || snap.deletions != null) && (
                        <button
                          type="button"
                          onClick={(e) => {
                            e.stopPropagation();
                            void toggleBreakdown(key, link);
                          }}
                          title="Show change breakdown"
                          className="inline-flex items-center gap-1 rounded px-1 font-mono text-[11px] hover:bg-accent"
                        >
                          <span className="text-success">+{formatDiffCount(snap.additions ?? 0)}</span>
                          <span className="text-destructive">-{formatDiffCount(snap.deletions ?? 0)}</span>
                        </button>
                      )}
                      {snap && <ChecksBadge state={snap.checksState} />}
                      {snap && <ReviewBadge decision={snap.reviewDecision} />}
                      {hasConflict && (
                        <span className="inline-flex items-center gap-0.5 rounded px-1.5 py-0.5 text-[11px] bg-warning/15 text-warning">
                          <AlertTriangle className="h-3 w-3" />
                          {snap?.mergeability === "conflicting" ? "Conflicts" : "Rebase"}
                        </span>
                      )}
                      {snap?.author?.login && <span>@{snap.author.login}</span>}
                      {updatedRel && <span>{updatedRel}</span>}
                    </div>

                    {/* Expandable Change Breakdown */}
                    {isBreakdownOpen && (
                      <div
                        onClick={(e) => e.stopPropagation()}
                        className="mt-1 ml-6 rounded-md border border-border bg-card p-2 text-xs"
                      >
                        {breakdown?.kind === "loading" && (
                          <span className="text-muted-foreground">Loading change breakdown…</span>
                        )}
                        {breakdown?.kind === "error" && (
                          <span className="text-destructive">{breakdown.message}</span>
                        )}
                        {breakdown?.kind === "ready" && breakdown.data && (
                          <div className="grid grid-cols-2 gap-x-4 gap-y-1">
                            {(
                              [
                                ["Code", breakdown.data.code],
                                ["Tests", breakdown.data.tests],
                                ["Mocks", breakdown.data.mocks],
                                ["Generated", breakdown.data.generated],
                                ...(breakdown.data.docs ? [["Docs", breakdown.data.docs] as const] : []),
                              ] as const
                            ).map(([label, slice]) => (
                              <div key={label} className="flex items-center justify-between">
                                <span className="text-muted-foreground">{label}</span>
                                <span className="font-mono text-[11px]">
                                  <span className="text-success">+{formatDiffCount(slice.additions)}</span>{" "}
                                  <span className="text-destructive">-{formatDiffCount(slice.deletions)}</span>
                                </span>
                              </div>
                            ))}
                          </div>
                        )}
                        {breakdown?.kind === "ready" && !breakdown.data && (
                          <span className="text-muted-foreground">No breakdown available.</span>
                        )}
                      </div>
                    )}
                  </div>
                </div>
              );
            })}
          </div>
        )}

        {/* Linked Issues Section */}
        {loadState.kind === "ready" && issues.length > 0 && (
          <div className="mt-3 pt-3 border-t border-border">
            <div className="px-2.5 pb-1.5 text-[11px] font-medium text-muted-foreground">
              Issues ({issues.length})
            </div>
            <div className="flex flex-col gap-1">
              {issues.map((issue) => {
                const key = threadIssueKey(issue);
                const detail = issueDetails[key];
                const isClosed = detail?.state.category === "closed";
                const updatedRel = formatRelativeTime(detail?.updatedAt ?? issue.linkedAt, nowMs);
                return (
                  <div
                    key={key}
                    onClick={() => void openIssue(issue)}
                    className="flex flex-col gap-1 rounded-lg border border-transparent px-2.5 py-2 cursor-pointer hover:bg-muted/70 hover:border-border/60"
                  >
                    <div className="flex items-center gap-2 min-w-0">
                      <CircleDot
                        className={`h-4 w-4 shrink-0 ${isClosed ? "text-muted-foreground" : "text-success"}`}
                      />
                      <span className="font-mono text-xs text-muted-foreground shrink-0">
                        {issue.displayKey}
                      </span>
                      <span className="truncate font-medium text-foreground">
                        {detail?.title || issue.title}
                      </span>
                    </div>
                    <div className="flex items-center gap-2 pl-6 text-xs text-muted-foreground">
                      {detail?.state.name && (
                        <span className="rounded bg-secondary px-1.5 py-0.5 text-[11px]">
                          {detail.state.name}
                        </span>
                      )}
                      {detail?.author?.login && <span>@{detail.author.login}</span>}
                      {typeof detail?.commentCount === "number" && detail.commentCount > 0 && (
                        <span className="inline-flex items-center gap-0.5">
                          <MessageSquare className="h-3 w-3" />
                          {detail.commentCount}
                        </span>
                      )}
                      {updatedRel && <span>{updatedRel}</span>}
                    </div>
                  </div>
                );
              })}
            </div>
          </div>
        )}
      </div>

      {/* Link Pull Request Modal */}
      {linkDialogOpen && (
        <div
          onClick={() => {
            if (!linkPending) {
              setLinkDialogOpen(false);
              setLinkError(null);
            }
          }}
          className="absolute inset-0 z-30 flex items-center justify-center bg-black/50 p-4"
        >
          <form
            onClick={(e) => e.stopPropagation()}
            onSubmit={(e) => void handleSubmitLink(e)}
            className="w-full max-w-sm rounded-xl border border-border bg-popover p-4 shadow-xl"
          >
            <div className="flex items-center justify-between mb-2">
              <h2 className="text-sm font-semibold text-popover-foreground">Link pull request</h2>
              <button
                type="button"
                disabled={linkPending}
                onClick={() => {
                  setLinkDialogOpen(false);
                  setLinkError(null);
                }}
                className="text-muted-foreground hover:text-foreground"
              >
                <X className="h-4 w-4" />
              </button>
            </div>
            <p className="text-xs text-muted-foreground mb-3">
              Paste a GitHub, GitLab, Bitbucket, Forgejo, or Azure DevOps pull request URL
              {currentProject?.repository ? `, or enter #number for ${currentProject.repository}.` : "."}
            </p>
            <input
              autoFocus
              type="text"
              value={linkInput}
              disabled={linkPending}
              onChange={(e) => {
                setLinkInput(e.target.value);
                setLinkError(null);
              }}
              placeholder={currentProject?.repository ? "https://… or #123" : "https://github.com/owner/repo/pull/123"}
              className="w-full rounded-md border border-border bg-shell-field px-2.5 py-1.5 text-xs text-foreground outline-none focus:border-ring"
            />
            {linkResolution.kind === "resolved" && (
              <div className="mt-2 truncate text-[11px] text-success">
                Will link {linkResolution.parsed.repository}#{linkResolution.parsed.number}
              </div>
            )}
            {linkDirty && linkResolution.kind === "error" && (
              <div className="mt-2 text-[11px] text-destructive">{linkResolution.message}</div>
            )}
            {linkError && <div className="mt-2 text-[11px] text-destructive">{linkError}</div>}
            <div className="mt-4 flex justify-end gap-2">
              <button
                type="button"
                disabled={linkPending}
                onClick={() => {
                  setLinkDialogOpen(false);
                  setLinkError(null);
                }}
                className="rounded-md border border-border bg-shell-control px-3 py-1.5 text-xs font-medium hover:bg-accent"
              >
                Cancel
              </button>
              <button
                type="submit"
                disabled={linkPending || linkResolution.kind !== "resolved"}
                className="rounded-md bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground disabled:opacity-50"
              >
                {linkPending ? "Linking…" : "Link"}
              </button>
            </div>
          </form>
        </div>
      )}
    </div>
  );
}
