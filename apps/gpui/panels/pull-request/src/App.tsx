import { GitPullRequest, Inbox, Loader2, RefreshCw } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import {
  bootstrapConnPanel,
  connPullRequestDiffPage,
  connRpc,
  dispatchHostAction,
  subscribeConnEvents,
} from "@/bridge";
import type { FileDiffState } from "@/components/CodeTab";
import { DetailView } from "@/components/DetailView";
import { InboxView } from "@/components/InboxView";
import {
  buildUnifiedDiffFromContents,
  type CodeFileEntry,
  extractFilesFromDiffPage,
  mergeCodeFiles,
} from "@/lib/diff";
import {
  buildFixFailingChecksPrompt,
  buildFixReviewThreadsPrompt,
  parsePullRequestUrl,
  resolveThreadPullRequestTarget,
  summarizeChecks,
} from "@/lib/prLogic";
import type {
  ConnPanelBridgeConfig,
  ConnPanelContext,
  DetailTab,
  IssueReactionContent,
  PanelViewMode,
  PullRequestAction,
  PullRequestActivity,
  PullRequestCheck,
  PullRequestDetail,
  PullRequestFilesViewedResult,
  PullRequestFileViewedState,
  PullRequestInvolvement,
  PullRequestLabelCandidate,
  PullRequestListResult,
  PullRequestListState,
  PullRequestMergeMethod,
  PullRequestRef,
  PullRequestReviewerCandidate,
  PullRequestReviewThread,
  PullRequestReviewVerdict,
  ResolvedPullRequestTarget,
  ThreadProjectionResponse,
  WebMcpTool,
} from "@/types";

function refPayload(reference: PullRequestRef): Record<string, unknown> {
  const out: Record<string, unknown> = {
    projectId: reference.projectId,
    repository: reference.repository,
    number: reference.number,
  };
  if (reference.host) out.host = reference.host;
  if (reference.expectedAccountId) out.expectedAccountId = reference.expectedAccountId;
  if (reference.allowStale !== undefined && reference.allowStale !== null) {
    out.allowStale = reference.allowStale;
  }
  return out;
}

export function App() {
  const [bridge, setBridge] = useState<ConnPanelBridgeConfig | null>(null);
  const [context, setContext] = useState<ConnPanelContext | null>(null);
  const [viewMode, setViewMode] = useState<PanelViewMode>("detail");
  const [activeTab, setActiveTab] = useState<DetailTab>("description");
  const [explicitTarget, setExplicitTarget] = useState<ResolvedPullRequestTarget | null>(null);
  const [resolvedTarget, setResolvedTarget] = useState<ResolvedPullRequestTarget | null>(null);
  const [detail, setDetail] = useState<PullRequestDetail | null>(null);
  const [activity, setActivity] = useState<PullRequestActivity | null>(null);
  const [resolving, setResolving] = useState(false);
  const [loadingDetail, setLoadingDetail] = useState(false);
  const [loadingActivity, setLoadingActivity] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [actionPending, setActionPending] = useState(false);
  const [refreshNonce, setRefreshNonce] = useState(0);

  // Code tab state
  const [codeFiles, setCodeFiles] = useState<CodeFileEntry[]>([]);
  const [loadingCodeFiles, setLoadingCodeFiles] = useState(false);
  const [codeFilesError, setCodeFilesError] = useState<string | null>(null);
  const [codeLoadedForKey, setCodeLoadedForKey] = useState<string | null>(null);
  const [viewedStates, setViewedStates] = useState<Record<string, PullRequestFileViewedState>>({});
  const [diffsByPath, setDiffsByPath] = useState<Record<string, FileDiffState>>({});
  const [selectedFilePath, setSelectedFilePath] = useState<string | null>(null);

  // Pickers
  const [reviewerCandidates, setReviewerCandidates] = useState<PullRequestReviewerCandidate[]>([]);
  const [reviewersLoading, setReviewersLoading] = useState(false);
  const [labelCandidates, setLabelCandidates] = useState<PullRequestLabelCandidate[]>([]);
  const [labelsLoading, setLabelsLoading] = useState(false);

  // Inbox filters (driven by WebMCP `open_inbox` too)
  const [inboxState, setInboxState] = useState<PullRequestListState>("open");
  const [inboxInvolvement, setInboxInvolvement] = useState<PullRequestInvolvement>("all");
  const [inboxQuery, setInboxQuery] = useState("");
  const inboxSnapshotRef = useRef({
    state: "open" as PullRequestListState,
    involvement: "all" as PullRequestInvolvement,
    query: "",
    count: 0,
  });

  const target = explicitTarget ?? resolvedTarget;
  const targetKey = target
    ? `${target.reference.projectId}::${target.reference.repository}#${target.reference.number}`
    : null;

  const generationRef = useRef(0);
  const stateRef = useRef({
    bridge,
    context,
    viewMode,
    activeTab,
    target,
    detail,
    activity,
  });
  stateRef.current = { bridge, context, viewMode, activeTab, target, detail, activity };

  // Reset explicit target & resolved PR when active thread changes.
  const prevThreadKeyRef = useRef<string | null>(null);
  useEffect(() => {
    const key = context ? `${context.ownerKey}:${context.threadId ?? ""}` : null;
    if (prevThreadKeyRef.current !== null && prevThreadKeyRef.current !== key) {
      setExplicitTarget(null);
      setResolvedTarget(null);
      setDetail(null);
      setActivity(null);
      setDetailError(null);
      setCodeLoadedForKey(null);
      setCodeFiles([]);
      setDiffsByPath({});
      setSelectedFilePath(null);
    }
    prevThreadKeyRef.current = key;
  }, [context]);

  // Auto-resolve thread PR when no explicit PR target is pinned.
  useEffect(() => {
    if (!bridge || viewMode !== "detail" || explicitTarget) return;
    if (!context?.threadId) {
      setResolvedTarget(null);
      setResolving(false);
      return;
    }

    let cancelled = false;
    setResolving(true);
    setDetailError(null);

    const resolve = async () => {
      try {
        const proj = await connRpc<ThreadProjectionResponse>(
          bridge,
          "orchestration.getThreadProjection",
          { threadId: context.threadId },
        );
        if (cancelled) return;
        const direct = resolveThreadPullRequestTarget(proj.thread);
        if (direct) {
          setResolvedTarget(direct);
          return;
        }
        const cwd = proj.thread.worktreePath ?? context.workspaceRoot ?? null;
        const branch = proj.thread.branch ?? null;
        if (cwd && branch) {
          try {
            const gitRes = await connRpc<{ pullRequest?: { url?: string; number?: number } }>(
              bridge,
              "git.resolvePullRequest",
              { cwd, reference: branch },
            );
            if (cancelled) return;
            const url = gitRes.pullRequest?.url;
            if (url) {
              const parsed = parsePullRequestUrl(url);
              if (parsed) {
                setResolvedTarget({
                  reference: {
                    projectId: proj.thread.projectId,
                    host: parsed.host,
                    repository: parsed.repository,
                    number: gitRes.pullRequest?.number ?? parsed.number,
                  },
                  url,
                });
                return;
              }
            }
          } catch {
            // Fall through to pullRequests.list branch match.
          }
          try {
            const listRes = await connRpc<PullRequestListResult>(bridge, "pullRequests.list", {
              state: "open",
              projectId: proj.thread.projectId,
              limit: 30,
            });
            if (cancelled) return;
            const match = (listRes.entries ?? []).find((e) => e.headBranch === branch);
            if (match) {
              setResolvedTarget({
                reference: {
                  projectId: match.projectId,
                  host: match.host,
                  repository: match.repository,
                  number: match.number,
                },
                url: match.url,
              });
              return;
            }
          } catch {
            // No open PR matched this branch.
          }
        }
        setResolvedTarget(null);
      } catch (err) {
        if (!cancelled) {
          setDetailError(err instanceof Error ? err.message : String(err));
        }
      } finally {
        if (!cancelled) setResolving(false);
      }
    };

    void resolve();
    return () => {
      cancelled = true;
    };
  }, [bridge, context, explicitTarget, viewMode]);

  const loadDetailAndActivity = useCallback(
    async (currentTarget: ResolvedPullRequestTarget, quiet = false) => {
      const activeBridge = stateRef.current.bridge;
      if (!activeBridge) return;
      const generation = ++generationRef.current;
      if (!quiet) {
        setLoadingDetail(true);
        setDetailError(null);
      }
      setLoadingActivity(true);
      const payload = refPayload(currentTarget.reference);
      try {
        const det = await connRpc<PullRequestDetail>(activeBridge, "pullRequests.detail", payload);
        if (generationRef.current !== generation) return;
        setDetail(det);
        setLoadingDetail(false);
      } catch (err) {
        if (generationRef.current !== generation) return;
        setDetailError(err instanceof Error ? err.message : String(err));
        setLoadingDetail(false);
        setLoadingActivity(false);
        return;
      }

      try {
        const act = await connRpc<PullRequestActivity>(
          activeBridge,
          "pullRequests.activity",
          payload,
        );
        if (generationRef.current !== generation) return;
        setActivity(act);
      } catch (err) {
        if (generationRef.current !== generation) return;
        setNotice(err instanceof Error ? err.message : String(err));
      } finally {
        if (generationRef.current === generation) {
          setLoadingActivity(false);
        }
      }
    },
    [],
  );

  useEffect(() => {
    if (!bridge || !target || viewMode !== "detail") return;
    setCodeLoadedForKey(null);
    setCodeFiles([]);
    setDiffsByPath({});
    setSelectedFilePath(null);
    void loadDetailAndActivity(target);
  }, [bridge, loadDetailAndActivity, targetKey, viewMode]);

  // Lazy-load Code tab files & host diff pages.
  const loadCodeDiff = useCallback(async () => {
    const activeBridge = stateRef.current.bridge;
    const activeTarget = stateRef.current.target;
    if (!activeBridge || !activeTarget || !targetKey) return;
    setLoadingCodeFiles(true);
    setCodeFilesError(null);
    try {
      let viewedList: Array<{ path: string; state: PullRequestFileViewedState }> | null = null;
      try {
        const res = await connRpc<PullRequestFilesViewedResult>(
          activeBridge,
          "pullRequests.filesViewed",
          refPayload(activeTarget.reference),
        );
        viewedList = res.files ?? [];
      } catch {
        viewedList = null;
      }

      const hosted: CodeFileEntry[] = [];
      const seenCursors = new Set<string>();
      let cursor: string | null = null;
      while (true) {
        const page = await connPullRequestDiffPage(activeBridge, activeTarget.reference, {
          cursor,
        });
        hosted.push(...extractFilesFromDiffPage(page));
        if (!page.nextCursor) break;
        if (seenCursors.has(page.nextCursor)) break;
        seenCursors.add(page.nextCursor);
        cursor = page.nextCursor;
      }

      const reviewPaths = (stateRef.current.activity?.reviewThreads ?? []).map((t) => t.path);
      const merged = mergeCodeFiles(viewedList, hosted, reviewPaths);
      setCodeFiles(merged.files);
      setViewedStates(merged.viewedMap);
      const nextDiffs: Record<string, FileDiffState> = {};
      for (const file of merged.files) {
        if (file.patch) {
          nextDiffs[file.path] = { status: "loaded", diff: file.patch };
        }
      }
      setDiffsByPath(nextDiffs);
      setSelectedFilePath((prev) =>
        prev && merged.files.some((f) => f.path === prev)
          ? prev
          : merged.files[0]?.path ?? null,
      );
      setCodeLoadedForKey(targetKey);
    } catch (err) {
      setCodeFilesError(err instanceof Error ? err.message : String(err));
    } finally {
      setLoadingCodeFiles(false);
    }
  }, [targetKey]);

  useEffect(() => {
    if (viewMode === "detail" && activeTab === "code" && targetKey && codeLoadedForKey !== targetKey) {
      void loadCodeDiff();
    }
  }, [activeTab, codeLoadedForKey, loadCodeDiff, targetKey, viewMode]);

  const handleSelectFile = useCallback(
    (path: string) => {
      setSelectedFilePath(path);
      const existing = diffsByPath[path];
      if (existing?.status === "loaded" || existing?.status === "loading") return;
      const entry = codeFiles.find((f) => f.path === path);
      if (entry?.patch) {
        setDiffsByPath((prev) => ({ ...prev, [path]: { status: "loaded", diff: entry.patch! } }));
        return;
      }
      const activeBridge = stateRef.current.bridge;
      const activeTarget = stateRef.current.target;
      if (!activeBridge || !activeTarget) return;

      setDiffsByPath((prev) => ({ ...prev, [path]: { status: "loading" } }));
      const oldPath = entry?.oldPath ?? path;
      const changeType = entry?.changeType ?? "change";
      void connRpc<{ oldContents: string; newContents: string }>(
        activeBridge,
        "pullRequests.diffFileContents",
        {
          ...refPayload(activeTarget.reference),
          changeType,
          oldPath,
          newPath: path,
        },
      )
        .then((res) => {
          const diff = buildUnifiedDiffFromContents(oldPath, path, res.oldContents, res.newContents);
          setDiffsByPath((prev) => ({ ...prev, [path]: { status: "loaded", diff } }));
        })
        .catch((err) => {
          setDiffsByPath((prev) => ({
            ...prev,
            [path]: { status: "error", error: err instanceof Error ? err.message : String(err) },
          }));
        });
    },
    [codeFiles, diffsByPath],
  );

  // Live SSE updates (`pullRequests.refresh`, `orchestration.shell`, `connection`).
  useEffect(() => {
    if (!bridge) return;
    return subscribeConnEvents(bridge, (ev) => {
      if (ev.event === "pullRequests.refresh") {
        const cur = stateRef.current;
        if (cur.viewMode === "inbox") {
          setRefreshNonce((n) => n + 1);
        } else if (cur.target) {
          void loadDetailAndActivity(cur.target, true);
        }
      } else if (ev.event === "connection") {
        const cur = stateRef.current;
        if (cur.viewMode === "inbox") {
          setRefreshNonce((n) => n + 1);
        } else if (cur.target) {
          void loadDetailAndActivity(cur.target, true);
        }
      }
    });
  }, [bridge, loadDetailAndActivity]);

  const handleRefresh = useCallback(async () => {
    const cur = stateRef.current;
    if (!cur.bridge) return;
    if (cur.viewMode === "inbox") {
      try {
        await connRpc(cur.bridge, "pullRequests.invalidate", {});
      } catch {
        // Proceed with list reload even if invalidate fails.
      }
      setRefreshNonce((n) => n + 1);
      return;
    }
    if (!cur.target) return;
    setLoadingDetail(true);
    try {
      await connRpc(cur.bridge, "pullRequests.invalidate", {
        reference: refPayload(cur.target.reference),
      });
    } catch {
      // Non-fatal
    }
    await loadDetailAndActivity(cur.target, false);
    if (cur.activeTab === "code") {
      setCodeLoadedForKey(null);
    }
  }, [loadDetailAndActivity]);

  // WebMCP tools & host bootstrap.
  const toolsFactory = useCallback((): WebMcpTool[] => {
    return [
      {
        name: "open_pull_request",
        description: "Open a specific pull request in the Pull request detail view.",
        inputSchema: {
          type: "object",
          properties: {
            projectId: { type: "string" },
            host: { type: "string" },
            repository: { type: "string" },
            number: { type: "integer", minimum: 1 },
            url: { type: "string" },
          },
          required: ["repository", "number"],
        },
        execute: async (args) => {
          const repository = typeof args.repository === "string" ? args.repository.trim() : "";
          const number = Number(args.number);
          const projectId =
            (typeof args.projectId === "string" && args.projectId.trim()) ||
            stateRef.current.context?.projectId ||
            "";
          if (!repository || !Number.isInteger(number) || number <= 0) {
            throw new Error("repository and positive integer number are required");
          }
          const next: ResolvedPullRequestTarget = {
            reference: {
              projectId,
              host: typeof args.host === "string" && args.host.trim() ? args.host.trim() : undefined,
              repository,
              number,
            },
            url: typeof args.url === "string" && args.url.trim() ? args.url.trim() : undefined,
          };
          setExplicitTarget(next);
          setViewMode("detail");
          return { ok: true, viewMode: "detail", repository, number };
        },
      },
      {
        name: "open_inbox",
        description:
          "Switch the Pull request panel to the Pull requests inbox view with optional filters.",
        inputSchema: {
          type: "object",
          properties: {
            state: { type: "string", enum: ["all", "open", "closed", "merged"] },
            involvement: { type: "string", enum: ["all", "reviewing", "authored"] },
            query: { type: "string" },
          },
        },
        execute: async (args) => {
          if (
            args.state === "all" ||
            args.state === "open" ||
            args.state === "closed" ||
            args.state === "merged"
          ) {
            setInboxState(args.state);
          }
          if (
            args.involvement === "all" ||
            args.involvement === "reviewing" ||
            args.involvement === "authored"
          ) {
            setInboxInvolvement(args.involvement);
          }
          if (typeof args.query === "string") {
            setInboxQuery(args.query);
          }
          setViewMode("inbox");
          return { ok: true, viewMode: "inbox" };
        },
      },
      {
        name: "get_pr_state",
        description:
          "Read the current Pull request panel view mode, active PR metadata, checks summary, and open review thread counts.",
        annotations: { readOnlyHint: true, idempotentHint: true },
        inputSchema: { type: "object", properties: {} },
        execute: async () => {
          const cur = stateRef.current;
          if (cur.viewMode === "inbox") {
            return {
              viewMode: "inbox",
              inbox: inboxSnapshotRef.current,
            };
          }
          if (!cur.detail) {
            return {
              viewMode: "detail",
              activeTab: cur.activeTab,
              pullRequest: null,
            };
          }
          const checks = summarizeChecks(cur.detail.checks);
          const threads = cur.activity?.reviewThreads ?? [];
          return {
            viewMode: "detail",
            activeTab: cur.activeTab,
            pullRequest: {
              projectId: cur.detail.projectId,
              repository: cur.detail.repository,
              number: cur.detail.number,
              title: cur.detail.title,
              state: cur.detail.state,
              isDraft: cur.detail.isDraft,
              mergeability: cur.detail.mergeability,
              headBranch: cur.detail.headBranch,
              baseBranch: cur.detail.baseBranch,
              url: cur.detail.url,
              additions: cur.detail.additions,
              deletions: cur.detail.deletions,
              changedFiles: cur.detail.changedFiles,
              checks,
              unresolvedThreads: threads.filter((t) => !t.isResolved).length,
              totalThreads: threads.length,
            },
          };
        },
      },
      {
        name: "switch_tab",
        description: "Switch the active tab inside the Pull request detail view.",
        inputSchema: {
          type: "object",
          properties: {
            tab: { type: "string", enum: ["description", "checks", "timeline", "code"] },
          },
          required: ["tab"],
        },
        execute: async (args) => {
          const tab = args.tab;
          if (tab !== "description" && tab !== "checks" && tab !== "timeline" && tab !== "code") {
            throw new Error("tab must be one of: description, checks, timeline, code");
          }
          setViewMode("detail");
          setActiveTab(tab);
          return { ok: true, activeTab: tab };
        },
      },
      {
        name: "refresh_pr",
        description: "Invalidate cached pull request data on the server and refresh the active view.",
        inputSchema: { type: "object", properties: {} },
        execute: async () => {
          await handleRefresh();
          return { ok: true };
        },
      },
    ];
  }, [handleRefresh]);

  useEffect(() => {
    bootstrapConnPanel({
      onBridge: (next) => setBridge(next),
      onContext: (next) => setContext(next),
      tools: toolsFactory,
    });
  }, [toolsFactory]);

  const handleOpenExternal = useCallback((url: string) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    void dispatchHostAction(activeBridge, { action: "openExternal", url }).catch((err) => {
      setNotice(err instanceof Error ? err.message : String(err));
    });
  }, []);

  const handleSendPrompt = useCallback((prompt: string) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    void dispatchHostAction(activeBridge, { action: "sendPrompt", prompt }).catch((err) => {
      setNotice(err instanceof Error ? err.message : String(err));
    });
  }, []);

  const handleRunAction = useCallback(
    async (
      action: PullRequestAction,
      opts?: { mergeMethod?: PullRequestMergeMethod; updateMethod?: "merge" | "rebase" },
    ) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target) return;
      setActionPending(true);
      setNotice(null);
      try {
        const payload: Record<string, unknown> = {
          ...refPayload(cur.target.reference),
          action,
        };
        if (opts?.mergeMethod) payload.mergeMethod = opts.mergeMethod;
        if (opts?.updateMethod) payload.updateMethod = opts.updateMethod;
        if (cur.detail?.headSha) payload.expectedHeadSha = cur.detail.headSha;
        await connRpc(cur.bridge, "pullRequests.runAction", payload);
        await loadDetailAndActivity(cur.target, true);
      } catch (err) {
        setNotice(err instanceof Error ? err.message : String(err));
      } finally {
        setActionPending(false);
      }
    },
    [loadDetailAndActivity],
  );

  const handleUpdatePr = useCallback(
    async (patch: { title?: string; body?: string }) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target) return;
      setNotice(null);
      try {
        await connRpc(cur.bridge, "pullRequests.update", {
          ...refPayload(cur.target.reference),
          ...patch,
        });
        await loadDetailAndActivity(cur.target, true);
      } catch (err) {
        setNotice(err instanceof Error ? err.message : String(err));
        throw err;
      }
    },
    [loadDetailAndActivity],
  );

  const handleLoadReviewers = useCallback(() => {
    const cur = stateRef.current;
    if (!cur.bridge || !cur.target) return;
    setReviewersLoading(true);
    void connRpc<{ candidates: PullRequestReviewerCandidate[] }>(
      cur.bridge,
      "pullRequests.reviewerCandidates",
      refPayload(cur.target.reference),
    )
      .then((res) => setReviewerCandidates(res.candidates ?? []))
      .catch((err) => setNotice(err instanceof Error ? err.message : String(err)))
      .finally(() => setReviewersLoading(false));
  }, []);

  const handleToggleReviewer = useCallback(
    async (candidate: PullRequestReviewerCandidate) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target) return;
      const nextRequested = !candidate.isRequested;
      setReviewerCandidates((prev) =>
        prev.map((c) =>
          c.id === candidate.id && c.kind === candidate.kind
            ? { ...c, isRequested: nextRequested }
            : c,
        ),
      );
      try {
        await connRpc(cur.bridge, "pullRequests.requestReviewers", {
          ...refPayload(cur.target.reference),
          reviewers: [{ id: candidate.id, kind: candidate.kind }],
          requested: nextRequested,
        });
        await loadDetailAndActivity(cur.target, true);
      } catch (err) {
        setReviewerCandidates((prev) =>
          prev.map((c) =>
            c.id === candidate.id && c.kind === candidate.kind
              ? { ...c, isRequested: !nextRequested }
              : c,
          ),
        );
        setNotice(err instanceof Error ? err.message : String(err));
      }
    },
    [loadDetailAndActivity],
  );

  const handleLoadLabels = useCallback(() => {
    const cur = stateRef.current;
    if (!cur.bridge || !cur.target) return;
    setLabelsLoading(true);
    void connRpc<{ candidates: PullRequestLabelCandidate[] }>(
      cur.bridge,
      "pullRequests.labelCandidates",
      refPayload(cur.target.reference),
    )
      .then((res) => setLabelCandidates(res.candidates ?? []))
      .catch((err) => setNotice(err instanceof Error ? err.message : String(err)))
      .finally(() => setLabelsLoading(false));
  }, []);

  const handleToggleLabel = useCallback(
    async (candidate: PullRequestLabelCandidate) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target) return;
      const nextApplied = !candidate.isApplied;
      setLabelCandidates((prev) =>
        prev.map((c) => (c.name === candidate.name ? { ...c, isApplied: nextApplied } : c)),
      );
      try {
        await connRpc(cur.bridge, "pullRequests.setLabels", {
          ...refPayload(cur.target.reference),
          labels: [candidate.name],
          applied: nextApplied,
        });
        await loadDetailAndActivity(cur.target, true);
      } catch (err) {
        setLabelCandidates((prev) =>
          prev.map((c) => (c.name === candidate.name ? { ...c, isApplied: !nextApplied } : c)),
        );
        setNotice(err instanceof Error ? err.message : String(err));
      }
    },
    [loadDetailAndActivity],
  );

  const handleAddComment = useCallback(
    async (body: string) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target) return;
      try {
        await connRpc(cur.bridge, "pullRequests.comment", {
          ...refPayload(cur.target.reference),
          body,
        });
        await loadDetailAndActivity(cur.target, true);
      } catch (err) {
        setNotice(err instanceof Error ? err.message : String(err));
        throw err;
      }
    },
    [loadDetailAndActivity],
  );

  const handleReplyThread = useCallback(
    async (threadId: string, body: string) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target) return;
      try {
        await connRpc(cur.bridge, "pullRequests.replyToThread", {
          ...refPayload(cur.target.reference),
          threadId,
          body,
        });
        await loadDetailAndActivity(cur.target, true);
      } catch (err) {
        setNotice(err instanceof Error ? err.message : String(err));
        throw err;
      }
    },
    [loadDetailAndActivity],
  );

  const handleResolveThread = useCallback(
    async (threadId: string, resolved: boolean) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target) return;
      try {
        await connRpc(cur.bridge, "pullRequests.setThreadResolution", {
          ...refPayload(cur.target.reference),
          threadId,
          resolved,
        });
        await loadDetailAndActivity(cur.target, true);
      } catch (err) {
        setNotice(err instanceof Error ? err.message : String(err));
      }
    },
    [loadDetailAndActivity],
  );

  const handleSubmitReview = useCallback(
    async (verdict: PullRequestReviewVerdict, body: string) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target) return;
      try {
        await connRpc(cur.bridge, "pullRequests.submitReview", {
          ...refPayload(cur.target.reference),
          verdict,
          body,
          comments: [],
        });
        await loadDetailAndActivity(cur.target, true);
      } catch (err) {
        setNotice(err instanceof Error ? err.message : String(err));
        throw err;
      }
    },
    [loadDetailAndActivity],
  );

  const handleToggleReaction = useCallback(
    (subjectId: string | null, content: IssueReactionContent, reacted: boolean) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target) return;
      const payload: Record<string, unknown> = {
        ...refPayload(cur.target.reference),
        content,
        reacted,
      };
      if (subjectId) payload.subjectId = subjectId;
      void connRpc(cur.bridge, "pullRequests.setReaction", payload)
        .then(() => loadDetailAndActivity(cur.target!, true))
        .catch((err) => setNotice(err instanceof Error ? err.message : String(err)));
    },
    [loadDetailAndActivity],
  );

  const handleToggleViewed = useCallback((path: string, viewed: boolean) => {
    const cur = stateRef.current;
    if (!cur.bridge || !cur.target) return;
    const prevState = viewedStates[path];
    setViewedStates((prev) => ({
      ...prev,
      [path]: viewed ? "viewed" : "unviewed",
    }));
    const fileItem: Record<string, unknown> = { path, viewed };
    if (cur.detail?.headSha) fileItem.revision = cur.detail.headSha;
    void connRpc(cur.bridge, "pullRequests.setFilesViewed", {
      ...refPayload(cur.target.reference),
      files: [fileItem],
    }).catch((err) => {
      setViewedStates((prev) => {
        const next = { ...prev };
        if (prevState) next[path] = prevState;
        else delete next[path];
        return next;
      });
      setNotice(err instanceof Error ? err.message : String(err));
    });
  }, [viewedStates]);

  if (!bridge) {
    return (
      <div className="flex h-full items-center justify-center gap-2 bg-background text-xs text-muted-foreground">
        <Loader2 className="h-4 w-4 animate-spin" />
        <span>Connecting to Conn host…</span>
      </div>
    );
  }

  if (viewMode === "inbox") {
    return (
      <InboxView
        bridge={bridge}
        context={context}
        initialState={inboxState}
        initialInvolvement={inboxInvolvement}
        initialQuery={inboxQuery}
        refreshNonce={refreshNonce}
        onInboxSnapshot={(snap) => {
          inboxSnapshotRef.current = snap;
        }}
        onOpenPullRequest={(next) => {
          setExplicitTarget(next);
          setViewMode("detail");
          setActiveTab("description");
        }}
      />
    );
  }

  if (resolving || (loadingDetail && !detail)) {
    return (
      <div className="flex h-full items-center justify-center gap-2 bg-background text-xs text-muted-foreground">
        <Loader2 className="h-4 w-4 animate-spin" />
        <span>{resolving ? "Resolving pull request…" : "Loading pull request…"}</span>
      </div>
    );
  }

  if (detail) {
    return (
      <DetailView
        detail={detail}
        activity={activity}
        loadingActivity={loadingActivity}
        activeTab={activeTab}
        notice={notice}
        actionPending={actionPending}
        refreshing={loadingDetail}
        codeFiles={codeFiles}
        loadingCodeFiles={loadingCodeFiles}
        codeFilesError={codeFilesError}
        viewedStates={viewedStates}
        diffsByPath={diffsByPath}
        selectedFilePath={selectedFilePath}
        reviewerCandidates={reviewerCandidates}
        reviewersLoading={reviewersLoading}
        labelCandidates={labelCandidates}
        labelsLoading={labelsLoading}
        onDismissNotice={() => setNotice(null)}
        onTabChange={setActiveTab}
        onBackToInbox={() => setViewMode("inbox")}
        onRefresh={() => void handleRefresh()}
        onOpenExternal={handleOpenExternal}
        onRunAction={handleRunAction}
        onUpdatePr={handleUpdatePr}
        onLoadReviewers={handleLoadReviewers}
        onToggleReviewer={handleToggleReviewer}
        onLoadLabels={handleLoadLabels}
        onToggleLabel={handleToggleLabel}
        onAddComment={handleAddComment}
        onReplyThread={handleReplyThread}
        onResolveThread={handleResolveThread}
        onSubmitReview={handleSubmitReview}
        onToggleReaction={handleToggleReaction}
        onSelectFile={handleSelectFile}
        onToggleViewed={handleToggleViewed}
        onFixFailingChecks={(checks: PullRequestCheck[]) =>
          handleSendPrompt(buildFixFailingChecksPrompt(detail, checks))
        }
        onFixReviewThreads={(threads: PullRequestReviewThread[]) =>
          handleSendPrompt(buildFixReviewThreadsPrompt(detail, threads))
        }
      />
    );
  }

  return (
    <div className="flex h-full flex-col items-center justify-center gap-3 bg-background px-6 text-center">
      <GitPullRequest className="h-7 w-7 text-muted-foreground/60" />
      <div className="space-y-1">
        <div className="text-xs font-semibold text-foreground">
          {detailError ? "Could not load pull request" : "No pull request linked to this thread"}
        </div>
        <div className="max-w-xs text-[11px] text-muted-foreground">
          {detailError ??
            "Link a pull request to this thread or browse open pull requests in the inbox."}
        </div>
      </div>
      <div className="flex items-center gap-2">
        <button
          type="button"
          onClick={() => setViewMode("inbox")}
          className="inline-flex items-center gap-1.5 rounded-md bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground hover:opacity-90"
        >
          <Inbox className="h-3.5 w-3.5" />
          <span>Open inbox</span>
        </button>
        {detailError && target && (
          <button
            type="button"
            onClick={() => void loadDetailAndActivity(target)}
            className="inline-flex items-center gap-1.5 rounded-md border border-border bg-secondary/50 px-3 py-1.5 text-xs text-foreground hover:bg-secondary"
          >
            <RefreshCw className="h-3.5 w-3.5" />
            <span>Retry</span>
          </button>
        )}
      </div>
    </div>
  );
}
