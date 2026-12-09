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
  isSafeExternalUrl,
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

function makeTargetKey(target: ResolvedPullRequestTarget | null): string | null {
  if (!target) return null;
  const host = (target.reference.host ?? "").trim().toLowerCase();
  return `${target.reference.projectId}::${host}::${target.reference.repository}#${target.reference.number}`;
}

function contextsEqual(a: ConnPanelContext | null, b: ConnPanelContext): boolean {
  return (
    a !== null &&
    a.ownerKey === b.ownerKey &&
    a.threadId === b.threadId &&
    a.projectId === b.projectId &&
    a.workspaceRoot === b.workspaceRoot
  );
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
  const [inboxCommandNonce, setInboxCommandNonce] = useState(0);
  const inboxSnapshotRef = useRef({
    state: "open" as PullRequestListState,
    involvement: "all" as PullRequestInvolvement,
    query: "",
    count: 0,
  });

  const target = explicitTarget ?? resolvedTarget;
  const targetKey = makeTargetKey(target);

  const generationRef = useRef(0);
  const targetSessionRef = useRef(0);
  const actionGenRef = useRef(0);
  const codeGenRef = useRef(0);
  const reviewerGenRef = useRef(0);
  const labelGenRef = useRef(0);
  const loadedDetailKeyRef = useRef<string | null>(null);
  const lastTargetKeyRef = useRef<string | null>(null);
  const resolvedSourceRef = useRef<"linked" | "branch" | null>(null);
  const resolvedBranchRef = useRef<string | null>(null);
  const [resolveNonce, setResolveNonce] = useState(0);
  const pendingJumpPathRef = useRef<string | null>(null);
  const stateRef = useRef({
    bridge,
    context,
    viewMode,
    activeTab,
    explicitTarget,
    resolvedTarget,
    target,
    targetKey,
    detail,
    activity,
    codeLoadedForKey,
    codeFiles,
    diffsByPath,
  });
  stateRef.current.codeLoadedForKey = codeLoadedForKey;
  stateRef.current.codeFiles = codeFiles;
  stateRef.current.diffsByPath = diffsByPath;

  const setBridgeSynced = useCallback((next: ConnPanelBridgeConfig) => {
    const cur = stateRef.current.bridge;
    if (cur && cur.url === next.url && cur.token === next.token) return;
    stateRef.current.bridge = next;
    setBridge(next);
  }, []);

  const setContextSynced = useCallback((next: ConnPanelContext) => {
    if (contextsEqual(stateRef.current.context, next)) return;
    stateRef.current.context = next;
    setContext(next);
  }, []);

  const setViewModeSynced = useCallback((next: PanelViewMode) => {
    stateRef.current.viewMode = next;
    setViewMode(next);
  }, []);

  const setActiveTabSynced = useCallback((next: DetailTab) => {
    stateRef.current.activeTab = next;
    setActiveTab(next);
  }, []);

  const setExplicitTargetSynced = useCallback((next: ResolvedPullRequestTarget | null) => {
    stateRef.current.explicitTarget = next;
    const effective = next ?? stateRef.current.resolvedTarget;
    stateRef.current.target = effective;
    stateRef.current.targetKey = makeTargetKey(effective);
    setExplicitTarget(next);
  }, []);

  const setResolvedTargetSynced = useCallback((next: ResolvedPullRequestTarget | null) => {
    stateRef.current.resolvedTarget = next;
    const effective = stateRef.current.explicitTarget ?? next;
    stateRef.current.target = effective;
    stateRef.current.targetKey = makeTargetKey(effective);
    setResolvedTarget(next);
  }, []);

  const setDetailSynced = useCallback((next: PullRequestDetail | null) => {
    stateRef.current.detail = next;
    setDetail(next);
  }, []);

  const setActivitySynced = useCallback((next: PullRequestActivity | null) => {
    stateRef.current.activity = next;
    setActivity(next);
  }, []);

  const clearPerPrState = useCallback(() => {
    loadedDetailKeyRef.current = null;
    pendingJumpPathRef.current = null;
    targetSessionRef.current += 1;
    generationRef.current += 1;
    actionGenRef.current += 1;
    codeGenRef.current += 1;
    reviewerGenRef.current += 1;
    labelGenRef.current += 1;
    setDetailSynced(null);
    setActivitySynced(null);
    setLoadingDetail(false);
    setLoadingActivity(false);
    setActionPending(false);
    setDetailError(null);
    setNotice(null);
    setReviewerCandidates([]);
    setReviewersLoading(false);
    setLabelCandidates([]);
    setLabelsLoading(false);
    setViewedStates({});
    setCodeLoadedForKey(null);
    setCodeFiles([]);
    setCodeFilesError(null);
    setLoadingCodeFiles(false);
    setDiffsByPath({});
    setSelectedFilePath(null);
  }, [setActivitySynced, setDetailSynced]);

  const setResolvedTargetIfChanged = useCallback(
    (next: ResolvedPullRequestTarget | null) => {
      if (makeTargetKey(stateRef.current.resolvedTarget) === makeTargetKey(next)) return;
      setResolvedTargetSynced(next);
    },
    [setResolvedTargetSynced],
  );

  // Reset explicit target & resolved PR when active thread changes.
  const prevThreadKeyRef = useRef<string | null>(null);
  useEffect(() => {
    const key = context ? `${context.ownerKey}:${context.threadId ?? ""}` : null;
    if (prevThreadKeyRef.current !== null && prevThreadKeyRef.current !== key) {
      lastTargetKeyRef.current = null;
      resolvedSourceRef.current = null;
      resolvedBranchRef.current = null;
      setExplicitTargetSynced(null);
      setResolvedTargetSynced(null);
      clearPerPrState();
    }
    prevThreadKeyRef.current = key;
  }, [clearPerPrState, context, setExplicitTargetSynced, setResolvedTargetSynced]);

  // Auto-resolve thread PR when no explicit PR target is pinned.
  useEffect(() => {
    if (!bridge || viewMode !== "detail" || explicitTarget) {
      setResolving(false);
      return;
    }
    if (!context?.threadId) {
      resolvedSourceRef.current = null;
      resolvedBranchRef.current = null;
      setResolvedTargetIfChanged(null);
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
        resolvedBranchRef.current = proj.thread.branch ?? null;
        const direct = resolveThreadPullRequestTarget(proj.thread);
        if (direct) {
          resolvedSourceRef.current = "linked";
          setResolvedTargetIfChanged(direct);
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
                resolvedSourceRef.current = "branch";
                setResolvedTargetIfChanged({
                  reference: {
                    projectId: proj.thread.projectId,
                    host: parsed.host,
                    repository: parsed.repository,
                    number: gitRes.pullRequest?.number ?? parsed.number,
                  },
                  url: isSafeExternalUrl(url) ?? undefined,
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
              resolvedSourceRef.current = "branch";
              setResolvedTargetIfChanged({
                reference: {
                  projectId: match.projectId,
                  host: match.host,
                  repository: match.repository,
                  number: match.number,
                },
                url: isSafeExternalUrl(match.url) ?? undefined,
              });
              return;
            }
          } catch {
            // No open PR matched this branch.
          }
        }
        resolvedSourceRef.current = null;
        setResolvedTargetIfChanged(null);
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
  }, [bridge, context, explicitTarget, resolveNonce, setResolvedTargetIfChanged, viewMode]);

  const loadDetailAndActivity = useCallback(
    async (currentTarget: ResolvedPullRequestTarget, quiet = false) => {
      const activeBridge = stateRef.current.bridge;
      if (!activeBridge) return;
      const expectedKey = makeTargetKey(currentTarget);
      const generation = ++generationRef.current;
      if (!quiet) {
        setLoadingDetail(true);
        setDetailError(null);
      }
      setLoadingActivity(true);
      const payload = refPayload(currentTarget.reference);
      try {
        const det = await connRpc<PullRequestDetail>(activeBridge, "pullRequests.detail", payload);
        if (generationRef.current !== generation || stateRef.current.targetKey !== expectedKey) {
          return;
        }
        loadedDetailKeyRef.current = expectedKey;
        setDetailSynced(det);
        setDetailError(null);
        setLoadingDetail(false);
      } catch (err) {
        if (generationRef.current !== generation || stateRef.current.targetKey !== expectedKey) {
          return;
        }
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
        if (generationRef.current !== generation || stateRef.current.targetKey !== expectedKey) {
          return;
        }
        setActivitySynced(act);
      } catch (err) {
        if (generationRef.current !== generation || stateRef.current.targetKey !== expectedKey) {
          return;
        }
        setNotice(err instanceof Error ? err.message : String(err));
      } finally {
        if (generationRef.current === generation && stateRef.current.targetKey === expectedKey) {
          setLoadingActivity(false);
        }
      }
    },
    [setActivitySynced, setDetailSynced],
  );

  useEffect(() => {
    if (!bridge || viewMode !== "detail") return;
    if (!target) {
      if (lastTargetKeyRef.current !== null) {
        lastTargetKeyRef.current = null;
        clearPerPrState();
      }
      return;
    }
    lastTargetKeyRef.current = targetKey;
    if (loadedDetailKeyRef.current !== targetKey) {
      clearPerPrState();
    }
    void loadDetailAndActivity(target, loadedDetailKeyRef.current === targetKey);
  }, [bridge, clearPerPrState, loadDetailAndActivity, target, targetKey, viewMode]);

  const fetchFullFileContents = useCallback(
    (path: string, entry?: CodeFileEntry) => {
      const activeBridge = stateRef.current.bridge;
      const activeTarget = stateRef.current.target;
      const opKey = stateRef.current.targetKey;
      const codeGen = codeGenRef.current;
      if (!activeBridge || !activeTarget || !opKey) return;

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
          if (stateRef.current.targetKey !== opKey || codeGenRef.current !== codeGen) return;
          const diff = buildUnifiedDiffFromContents(oldPath, path, res.oldContents, res.newContents);
          setDiffsByPath((prev) => ({
            ...prev,
            [path]: { status: "loaded", diff, fullContentsLoaded: true },
          }));
        })
        .catch((err) => {
          if (stateRef.current.targetKey !== opKey || codeGenRef.current !== codeGen) return;
          setDiffsByPath((prev) => ({
            ...prev,
            [path]: { status: "error", error: err instanceof Error ? err.message : String(err) },
          }));
        });
    },
    [],
  );

  // Lazy-load Code tab files & host diff pages.
  const loadCodeDiff = useCallback(async () => {
    const activeBridge = stateRef.current.bridge;
    const activeTarget = stateRef.current.target;
    const opKey = stateRef.current.targetKey;
    if (!activeBridge || !activeTarget || !opKey) return;
    const codeGen = ++codeGenRef.current;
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
        if (codeGenRef.current !== codeGen || stateRef.current.targetKey !== opKey) return;
        viewedList = res.files ?? [];
      } catch {
        if (codeGenRef.current !== codeGen || stateRef.current.targetKey !== opKey) return;
        viewedList = null;
      }

      const hosted: CodeFileEntry[] = [];
      const seenCursors = new Set<string>();
      let cursor: string | null = null;
      while (true) {
        const page = await connPullRequestDiffPage(activeBridge, activeTarget.reference, {
          cursor,
        });
        if (codeGenRef.current !== codeGen || stateRef.current.targetKey !== opKey) return;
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
      const jumpPath = pendingJumpPathRef.current;
      pendingJumpPathRef.current = null;
      const resolvedSelected =
        jumpPath && merged.files.some((f) => f.path === jumpPath)
          ? jumpPath
          : null;
      setSelectedFilePath((prev) =>
        resolvedSelected ??
        (prev && merged.files.some((f) => f.path === prev) ? prev : merged.files[0]?.path ?? null),
      );
      setCodeLoadedForKey(opKey);
      if (resolvedSelected) {
        const entry = merged.files.find((f) => f.path === resolvedSelected);
        if (entry && !entry.patch) {
          fetchFullFileContents(resolvedSelected, entry);
        }
      }
    } catch (err) {
      if (codeGenRef.current !== codeGen || stateRef.current.targetKey !== opKey) return;
      setCodeFilesError(err instanceof Error ? err.message : String(err));
    } finally {
      if (codeGenRef.current === codeGen && stateRef.current.targetKey === opKey) {
        setLoadingCodeFiles(false);
      }
    }
  }, [fetchFullFileContents]);

  useEffect(() => {
    if (viewMode === "detail" && activeTab === "code" && targetKey && codeLoadedForKey !== targetKey) {
      void loadCodeDiff();
    }
  }, [activeTab, codeLoadedForKey, loadCodeDiff, targetKey, viewMode]);

  const handleSelectFile = useCallback(
    (path: string, opts?: { forceFullContents?: boolean }) => {
      setSelectedFilePath(path);
      const existing = stateRef.current.diffsByPath[path];
      if (existing?.status === "loading") return;
      if (!opts?.forceFullContents && existing?.status === "loaded") return;
      if (opts?.forceFullContents && existing?.fullContentsLoaded) return;

      const entry = stateRef.current.codeFiles.find((f) => f.path === path);
      if (!opts?.forceFullContents && entry?.patch && entry.patch.hunks.length > 0) {
        setDiffsByPath((prev) => ({ ...prev, [path]: { status: "loaded", diff: entry.patch! } }));
        return;
      }
      fetchFullFileContents(path, entry);
    },
    [fetchFullFileContents],
  );

  const handleJumpToFile = useCallback(
    (path: string) => {
      const cur = stateRef.current;
      if (cur.targetKey && cur.codeLoadedForKey === cur.targetKey) {
        setActiveTabSynced("code");
        handleSelectFile(path);
      } else {
        pendingJumpPathRef.current = path;
        setSelectedFilePath(path);
        setActiveTabSynced("code");
      }
    },
    [handleSelectFile, setActiveTabSynced],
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
        const isConnected =
          Boolean(ev.data && typeof ev.data === "object") &&
          (ev.data as { connected?: unknown }).connected === true;
        if (!isConnected) return;
        const cur = stateRef.current;
        if (cur.viewMode === "inbox") {
          setRefreshNonce((n) => n + 1);
        } else if (cur.target) {
          void loadDetailAndActivity(cur.target, true);
        }
      } else if (ev.event === "orchestration.shell" && ev.data && typeof ev.data === "object") {
        const cur = stateRef.current;
        const activeThreadId = cur.context?.threadId;
        if (!activeThreadId || cur.viewMode !== "detail" || cur.explicitTarget) return;
        const item = ev.data as Record<string, unknown>;
        let matchedThread: ThreadProjectionResponse["thread"] | null = null;
        if (item.kind === "thread.updated" && item.thread && typeof item.thread === "object") {
          const candidate = item.thread as ThreadProjectionResponse["thread"];
          if (candidate.id === activeThreadId) matchedThread = candidate;
        } else if (item.kind === "snapshot" && item.snapshot && typeof item.snapshot === "object") {
          const snap = item.snapshot as { threads?: unknown[]; archivedThreads?: unknown[] };
          const allThreads = [
            ...(Array.isArray(snap.threads) ? snap.threads : []),
            ...(Array.isArray(snap.archivedThreads) ? snap.archivedThreads : []),
          ];
          const found = allThreads.find(
            (t) => t && typeof t === "object" && (t as { id?: unknown }).id === activeThreadId,
          );
          if (found) matchedThread = found as ThreadProjectionResponse["thread"];
        }
        if (matchedThread) {
          const next = resolveThreadPullRequestTarget(matchedThread);
          const nextKey = makeTargetKey(next);
          if (next) {
            resolvedSourceRef.current = "linked";
            if (nextKey !== cur.targetKey) {
              setResolvedTargetIfChanged(next);
            }
          } else if (resolvedSourceRef.current === "linked") {
            // A previously linked PR was unlinked; clear immediately and re-run branch fallback.
            resolvedSourceRef.current = null;
            setResolvedTargetIfChanged(null);
            setResolveNonce((n) => n + 1);
          } else if ((matchedThread.branch ?? null) !== resolvedBranchRef.current) {
            // Thread switched branches while using branch fallback; re-resolve for the new branch.
            setResolveNonce((n) => n + 1);
          }
        }
      }
    });
  }, [bridge, loadDetailAndActivity, setResolvedTargetIfChanged]);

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
    if (!cur.target || !cur.targetKey) return;
    const opTarget = cur.target;
    const opKey = cur.targetKey;
    const opSession = targetSessionRef.current;
    const refreshGen = ++generationRef.current;
    setLoadingDetail(true);
    try {
      await connRpc(cur.bridge, "pullRequests.invalidate", {
        reference: refPayload(opTarget.reference),
      });
    } catch {
      // Non-fatal
    }
    if (targetSessionRef.current !== opSession || stateRef.current.targetKey !== opKey) {
      return;
    }
    if (stateRef.current.viewMode !== "detail") {
      if (generationRef.current === refreshGen) {
        setLoadingDetail(false);
      }
      return;
    }
    await loadDetailAndActivity(opTarget, false);
    if (
      targetSessionRef.current === opSession &&
      stateRef.current.targetKey === opKey &&
      stateRef.current.activeTab === "code"
    ) {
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
          const number = args.number;
          if (
            !repository ||
            typeof number !== "number" ||
            !Number.isSafeInteger(number) ||
            number <= 0
          ) {
            throw new Error("repository and positive integer number are required");
          }
          const projectId =
            (typeof args.projectId === "string" ? args.projectId.trim() : "") ||
            (stateRef.current.context?.projectId ?? "").trim();
          if (!projectId) {
            throw new Error("projectId is required when no active project context is set");
          }
          let safeUrl: string | undefined;
          if (args.url !== undefined && args.url !== null) {
            const validated = isSafeExternalUrl(args.url);
            if (!validated) {
              throw new Error("url must be a valid http(s) URL");
            }
            safeUrl = validated;
          }
          const host =
            (typeof args.host === "string" && args.host.trim().toLowerCase()) ||
            (safeUrl ? parsePullRequestUrl(safeUrl)?.host : undefined) ||
            undefined;
          const next: ResolvedPullRequestTarget = {
            reference: {
              projectId,
              host,
              repository,
              number,
            },
            url: safeUrl,
          };
          const nextKey = makeTargetKey(next);
          if (stateRef.current.targetKey !== nextKey) {
            clearPerPrState();
            setExplicitTargetSynced(next);
          }
          setViewModeSynced("detail");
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
          let filterSpecified = false;
          if (
            args.state === "all" ||
            args.state === "open" ||
            args.state === "closed" ||
            args.state === "merged"
          ) {
            setInboxState(args.state);
            inboxSnapshotRef.current = { ...inboxSnapshotRef.current, state: args.state };
            filterSpecified = true;
          }
          if (
            args.involvement === "all" ||
            args.involvement === "reviewing" ||
            args.involvement === "authored"
          ) {
            setInboxInvolvement(args.involvement);
            inboxSnapshotRef.current = {
              ...inboxSnapshotRef.current,
              involvement: args.involvement,
            };
            filterSpecified = true;
          }
          if (typeof args.query === "string") {
            setInboxQuery(args.query);
            inboxSnapshotRef.current = { ...inboxSnapshotRef.current, query: args.query };
            filterSpecified = true;
          }
          if (filterSpecified) {
            setInboxCommandNonce((n) => n + 1);
          }
          setViewModeSynced("inbox");
          return { ok: true, viewMode: "inbox" };
        },
      },
      {
        name: "open_detail",
        description:
          "Switch the Pull request panel back to the Pull request detail view without changing the active detail tab.",
        inputSchema: { type: "object", properties: {} },
        execute: async () => {
          setViewModeSynced("detail");
          return { ok: true, viewMode: "detail", activeTab: stateRef.current.activeTab };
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
          setViewModeSynced("detail");
          setActiveTabSynced(tab);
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
  }, [clearPerPrState, handleRefresh, setActiveTabSynced, setExplicitTargetSynced, setViewModeSynced]);

  useEffect(() => {
    return bootstrapConnPanel({
      onBridge: setBridgeSynced,
      onContext: setContextSynced,
      tools: toolsFactory,
    });
  }, [setBridgeSynced, setContextSynced, toolsFactory]);

  const handleOpenExternal = useCallback((rawUrl: string) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    const safeUrl = isSafeExternalUrl(rawUrl);
    if (!safeUrl) {
      setNotice("Cannot open invalid URL.");
      return;
    }
    void dispatchHostAction(activeBridge, { action: "openExternal", url: safeUrl }).catch((err) => {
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

  const handleBackToInbox = useCallback(() => {
    setViewModeSynced("inbox");
    const activeBridge = stateRef.current.bridge;
    if (activeBridge) {
      void dispatchHostAction(activeBridge, { action: "openPullRequestsInbox" }).catch(() => {
        // Local view switch already succeeded.
      });
    }
  }, [setViewModeSynced]);

  const handleOpenFromInbox = useCallback(
    (next: ResolvedPullRequestTarget) => {
      setExplicitTargetSynced(next);
      setViewModeSynced("detail");
      setActiveTabSynced("description");
      const activeBridge = stateRef.current.bridge;
      const safeUrl = isSafeExternalUrl(next.url);
      const host =
        next.reference.host?.trim() || (safeUrl ? parsePullRequestUrl(safeUrl)?.host : undefined);
      if (activeBridge && safeUrl && host) {
        void dispatchHostAction(activeBridge, {
          action: "openPullRequest",
          ...(next.reference.projectId.trim() ? { projectId: next.reference.projectId.trim() } : {}),
          host,
          repository: next.reference.repository,
          number: next.reference.number,
          url: safeUrl,
        }).catch(() => {
          // Local detail navigation already succeeded.
        });
      }
    },
    [setActiveTabSynced, setExplicitTargetSynced, setViewModeSynced],
  );

  const handleRunAction = useCallback(
    async (
      action: PullRequestAction,
      opts?: { mergeMethod?: PullRequestMergeMethod; updateMethod?: "merge" | "rebase" },
    ) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target || !cur.targetKey) return;
      const opTarget = cur.target;
      const opKey = cur.targetKey;
      const actionGen = ++actionGenRef.current;
      setActionPending(true);
      setNotice(null);
      try {
        const payload: Record<string, unknown> = {
          ...refPayload(opTarget.reference),
          action,
        };
        if (opts?.mergeMethod) payload.mergeMethod = opts.mergeMethod;
        if (opts?.updateMethod) payload.updateMethod = opts.updateMethod;
        // Scope expectedHeadSha to head-sensitive actions only.
        if (
          cur.detail?.headSha &&
          (action === "merge" || action === "enable-auto-merge")
        ) {
          payload.expectedHeadSha = cur.detail.headSha;
        }
        await connRpc(cur.bridge, "pullRequests.runAction", payload);
        if (actionGenRef.current === actionGen && stateRef.current.targetKey === opKey) {
          await loadDetailAndActivity(opTarget, true);
        }
      } catch (err) {
        if (actionGenRef.current === actionGen && stateRef.current.targetKey === opKey) {
          setNotice(err instanceof Error ? err.message : String(err));
        }
      } finally {
        if (actionGenRef.current === actionGen && stateRef.current.targetKey === opKey) {
          setActionPending(false);
        }
      }
    },
    [loadDetailAndActivity],
  );

  const handleUpdatePr = useCallback(
    async (patch: { title?: string; body?: string }) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target || !cur.targetKey) return;
      const opTarget = cur.target;
      const opKey = cur.targetKey;
      setNotice(null);
      try {
        await connRpc(cur.bridge, "pullRequests.update", {
          ...refPayload(opTarget.reference),
          ...patch,
        });
        if (stateRef.current.targetKey === opKey) {
          await loadDetailAndActivity(opTarget, true);
        }
      } catch (err) {
        if (stateRef.current.targetKey === opKey) {
          setNotice(err instanceof Error ? err.message : String(err));
        }
        throw err;
      }
    },
    [loadDetailAndActivity],
  );

  const handleLoadReviewers = useCallback(() => {
    const cur = stateRef.current;
    if (!cur.bridge || !cur.target || !cur.targetKey) return;
    const opKey = cur.targetKey;
    const gen = ++reviewerGenRef.current;
    setReviewersLoading(true);
    void connRpc<{ candidates: PullRequestReviewerCandidate[] }>(
      cur.bridge,
      "pullRequests.reviewerCandidates",
      refPayload(cur.target.reference),
    )
      .then((res) => {
        if (stateRef.current.targetKey !== opKey || reviewerGenRef.current !== gen) return;
        setReviewerCandidates(res.candidates ?? []);
      })
      .catch((err) => {
        if (stateRef.current.targetKey !== opKey || reviewerGenRef.current !== gen) return;
        setNotice(err instanceof Error ? err.message : String(err));
      })
      .finally(() => {
        if (stateRef.current.targetKey === opKey && reviewerGenRef.current === gen) {
          setReviewersLoading(false);
        }
      });
  }, []);

  const handleToggleReviewer = useCallback(
    async (candidate: PullRequestReviewerCandidate) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target || !cur.targetKey) return;
      const opTarget = cur.target;
      const opKey = cur.targetKey;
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
          ...refPayload(opTarget.reference),
          reviewers: [{ id: candidate.id, kind: candidate.kind }],
          requested: nextRequested,
        });
        if (stateRef.current.targetKey === opKey) {
          await loadDetailAndActivity(opTarget, true);
        }
      } catch (err) {
        if (stateRef.current.targetKey !== opKey) return;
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
    if (!cur.bridge || !cur.target || !cur.targetKey) return;
    const opKey = cur.targetKey;
    const gen = ++labelGenRef.current;
    setLabelsLoading(true);
    void connRpc<{ candidates: PullRequestLabelCandidate[] }>(
      cur.bridge,
      "pullRequests.labelCandidates",
      refPayload(cur.target.reference),
    )
      .then((res) => {
        if (stateRef.current.targetKey !== opKey || labelGenRef.current !== gen) return;
        setLabelCandidates(res.candidates ?? []);
      })
      .catch((err) => {
        if (stateRef.current.targetKey !== opKey || labelGenRef.current !== gen) return;
        setNotice(err instanceof Error ? err.message : String(err));
      })
      .finally(() => {
        if (stateRef.current.targetKey === opKey && labelGenRef.current === gen) {
          setLabelsLoading(false);
        }
      });
  }, []);

  const handleToggleLabel = useCallback(
    async (candidate: PullRequestLabelCandidate) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target || !cur.targetKey) return;
      const opTarget = cur.target;
      const opKey = cur.targetKey;
      const nextApplied = !candidate.isApplied;
      setLabelCandidates((prev) =>
        prev.map((c) => (c.name === candidate.name ? { ...c, isApplied: nextApplied } : c)),
      );
      try {
        await connRpc(cur.bridge, "pullRequests.setLabels", {
          ...refPayload(opTarget.reference),
          labels: [candidate.name],
          applied: nextApplied,
        });
        if (stateRef.current.targetKey === opKey) {
          await loadDetailAndActivity(opTarget, true);
        }
      } catch (err) {
        if (stateRef.current.targetKey !== opKey) return;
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
      if (!cur.bridge || !cur.target || !cur.targetKey) return;
      const opTarget = cur.target;
      const opKey = cur.targetKey;
      try {
        await connRpc(cur.bridge, "pullRequests.comment", {
          ...refPayload(opTarget.reference),
          body,
        });
        if (stateRef.current.targetKey === opKey) {
          await loadDetailAndActivity(opTarget, true);
        }
      } catch (err) {
        if (stateRef.current.targetKey === opKey) {
          setNotice(err instanceof Error ? err.message : String(err));
        }
        throw err;
      }
    },
    [loadDetailAndActivity],
  );

  const handleReplyThread = useCallback(
    async (threadId: string, body: string) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target || !cur.targetKey) return;
      const opTarget = cur.target;
      const opKey = cur.targetKey;
      try {
        await connRpc(cur.bridge, "pullRequests.replyToThread", {
          ...refPayload(opTarget.reference),
          threadId,
          body,
        });
        if (stateRef.current.targetKey === opKey) {
          await loadDetailAndActivity(opTarget, true);
        }
      } catch (err) {
        if (stateRef.current.targetKey === opKey) {
          setNotice(err instanceof Error ? err.message : String(err));
        }
        throw err;
      }
    },
    [loadDetailAndActivity],
  );

  const handleResolveThread = useCallback(
    async (threadId: string, resolved: boolean) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target || !cur.targetKey) return;
      const opTarget = cur.target;
      const opKey = cur.targetKey;
      try {
        await connRpc(cur.bridge, "pullRequests.setThreadResolution", {
          ...refPayload(opTarget.reference),
          threadId,
          resolved,
        });
        if (stateRef.current.targetKey === opKey) {
          await loadDetailAndActivity(opTarget, true);
        }
      } catch (err) {
        if (stateRef.current.targetKey === opKey) {
          setNotice(err instanceof Error ? err.message : String(err));
        }
      }
    },
    [loadDetailAndActivity],
  );

  const handleSubmitReview = useCallback(
    async (verdict: PullRequestReviewVerdict, body: string) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target || !cur.targetKey) return;
      const opTarget = cur.target;
      const opKey = cur.targetKey;
      try {
        await connRpc(cur.bridge, "pullRequests.submitReview", {
          ...refPayload(opTarget.reference),
          verdict,
          body,
          comments: [],
        });
        if (stateRef.current.targetKey === opKey) {
          await loadDetailAndActivity(opTarget, true);
        }
      } catch (err) {
        if (stateRef.current.targetKey === opKey) {
          setNotice(err instanceof Error ? err.message : String(err));
        }
        throw err;
      }
    },
    [loadDetailAndActivity],
  );

  const handleToggleReaction = useCallback(
    (subjectId: string | null, content: IssueReactionContent, reacted: boolean) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target || !cur.targetKey) return;
      const opTarget = cur.target;
      const opKey = cur.targetKey;
      const payload: Record<string, unknown> = {
        ...refPayload(opTarget.reference),
        content,
        reacted,
      };
      if (subjectId) payload.subjectId = subjectId;
      void connRpc(cur.bridge, "pullRequests.setReaction", payload)
        .then(() => {
          if (stateRef.current.targetKey === opKey) {
            return loadDetailAndActivity(opTarget, true);
          }
        })
        .catch((err) => {
          if (stateRef.current.targetKey === opKey) {
            setNotice(err instanceof Error ? err.message : String(err));
          }
        });
    },
    [loadDetailAndActivity],
  );

  const handleToggleViewed = useCallback(
    (path: string, viewed: boolean) => {
      const cur = stateRef.current;
      if (!cur.bridge || !cur.target || !cur.targetKey) return;
      const opTarget = cur.target;
      const opKey = cur.targetKey;
      const prevState = viewedStates[path];
      setViewedStates((prev) => ({
        ...prev,
        [path]: viewed ? "viewed" : "unviewed",
      }));
      const fileItem: Record<string, unknown> = { path, viewed };
      if (cur.detail?.headSha) fileItem.revision = cur.detail.headSha;
      void connRpc(cur.bridge, "pullRequests.setFilesViewed", {
        ...refPayload(opTarget.reference),
        files: [fileItem],
      }).catch((err) => {
        if (stateRef.current.targetKey !== opKey) return;
        setViewedStates((prev) => {
          const next = { ...prev };
          if (prevState) next[path] = prevState;
          else delete next[path];
          return next;
        });
        setNotice(err instanceof Error ? err.message : String(err));
      });
    },
    [viewedStates],
  );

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
        commandNonce={inboxCommandNonce}
        refreshNonce={refreshNonce}
        onInboxSnapshot={(snap) => {
          inboxSnapshotRef.current = snap;
        }}
        onOpenPullRequest={handleOpenFromInbox}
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
        key={targetKey ?? "detail"}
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
        onTabChange={setActiveTabSynced}
        onBackToInbox={handleBackToInbox}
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
        onJumpToFile={handleJumpToFile}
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
          onClick={handleBackToInbox}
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
