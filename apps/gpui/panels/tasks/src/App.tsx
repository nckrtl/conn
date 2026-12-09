import {
  AlertTriangle,
  CheckCircle2,
  GitBranch,
  GitMerge,
  GitPullRequest,
  GitPullRequestClosed,
  HelpCircle,
  Loader2,
  RefreshCw,
  Search,
  SlidersHorizontal,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  bootstrapConnPanel,
  dispatchHostAction,
  orbitGatewayGet,
  subscribeConnEvents,
} from "@/bridge";
import { InsightsBar } from "@/components/InsightsBar";
import { TaskDetailView } from "@/components/TaskDetailView";
import {
  ALL_LANES,
  INSIGHTS,
  decodeTaskInsights,
  extractTasksPage,
  filterTasks,
  formatRelativeTime,
  groupTasksByLane,
  loadBoardSettings,
  parsePullRequestUrlParts,
  saveBoardSettings,
} from "@/lib/tasks";
import type {
  BoardSettings,
  ConnPanelBridgeConfig,
  ConnPanelContext,
  InsightId,
  InsightsPeriod,
  TaskAgent,
  TaskDetail,
  TaskInsights,
  TaskLane,
  TaskSummary,
  TasksLiveStatus,
  WebMcpTool,
} from "@/types";

const ORBIT_BASE = "https://gateway.orbit/api/v1";

export function App() {
  const [bridge, setBridge] = useState<ConnPanelBridgeConfig | null>(null);
  const [context, setContext] = useState<ConnPanelContext | null>(null);
  const [liveStatus, setLiveStatus] = useState<TasksLiveStatus>("connecting");
  const [tasks, setTasks] = useState<TaskSummary[]>([]);
  const [loadingList, setLoadingList] = useState<boolean>(true);
  const [listError, setListError] = useState<string | null>(null);
  const [insights, setInsights] = useState<TaskInsights | null>(null);
  const [settings, setSettings] = useState<BoardSettings>(() => loadBoardSettings());
  const [query, setQuery] = useState<string>("");
  const [settingsOpen, setSettingsOpen] = useState<boolean>(false);
  const [expandedInsight, setExpandedInsight] = useState<InsightId | null>(null);
  const [nowMs, setNowMs] = useState<number>(() => Date.now());

  // Detail view state
  const [selectedTaskId, setSelectedTaskId] = useState<number | null>(null);
  const [openSeq, setOpenSeq] = useState<number>(0);
  const [detail, setDetail] = useState<TaskDetail | null>(null);
  const [detailLoading, setDetailLoading] = useState<boolean>(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [actionNotice, setActionNotice] = useState<string | null>(null);

  const listReqIdRef = useRef(0);
  const insightsReqIdRef = useRef(0);
  const detailReqIdRef = useRef(0);

  const stateRef = useRef({
    bridge,
    context,
    tasks,
    insights,
    settings,
    query,
    selectedTaskId,
  });
  stateRef.current = { bridge, context, tasks, insights, settings, query, selectedTaskId };

  const setBridgeIfChanged = useCallback((next: ConnPanelBridgeConfig) => {
    setBridge((prev) =>
      prev && prev.url === next.url && prev.token === next.token ? prev : next,
    );
  }, []);

  const updateSettings = useCallback((updater: (prev: BoardSettings) => BoardSettings) => {
    setSettings((prev) => {
      const next = updater(prev);
      saveBoardSettings(next);
      return next;
    });
  }, []);

  const loadTasks = useCallback(async (quiet: boolean) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    const reqId = ++listReqIdRef.current;
    if (!quiet) setLoadingList(true);
    try {
      const all: TaskSummary[] = [];
      let cursor: string | null = null;
      for (let page = 0; page < 8; page++) {
        const qs = new URLSearchParams({ limit: "100" });
        if (cursor) qs.set("cursor", cursor);
        const res = await orbitGatewayGet(
          activeBridge,
          `${ORBIT_BASE}/conn/tasks?${qs.toString()}`,
        );
        if (reqId !== listReqIdRef.current) return;
        if (res.error) {
          if (!quiet || stateRef.current.tasks.length === 0) {
            setListError(res.error);
          }
          setLoadingList(false);
          return;
        }
        const { rows, nextCursor } = extractTasksPage(res.body);
        all.push(...rows);
        cursor = nextCursor;
        if (!cursor) break;
      }
      if (reqId !== listReqIdRef.current) return;
      setTasks(all);
      setListError(null);
      setNowMs(Date.now());
    } catch (err) {
      if (reqId !== listReqIdRef.current) return;
      if (!quiet || stateRef.current.tasks.length === 0) {
        setListError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      if (reqId === listReqIdRef.current) {
        setLoadingList(false);
      }
    }
  }, []);

  const fetchInsights = useCallback(
    async (
      activeBridge: ConnPanelBridgeConfig,
      period: InsightsPeriod,
    ): Promise<TaskInsights | null> => {
      try {
        const res = await orbitGatewayGet(
          activeBridge,
          `${ORBIT_BASE}/task-insights?period=${encodeURIComponent(period)}`,
        );
        if (!res.error && res.body) {
          return decodeTaskInsights(res.body, period);
        }
      } catch {
        // Insights are best-effort and do not block the task board.
      }
      return null;
    },
    [],
  );

  const loadInsights = useCallback(
    async (period: InsightsPeriod) => {
      const activeBridge = stateRef.current.bridge;
      if (!activeBridge) return;
      const reqId = ++insightsReqIdRef.current;
      const decoded = await fetchInsights(activeBridge, period);
      if (reqId !== insightsReqIdRef.current) return;
      if (decoded) setInsights(decoded);
    },
    [fetchInsights],
  );

  const loadTaskDetail = useCallback(async (taskId: number, quiet: boolean) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    const reqId = ++detailReqIdRef.current;
    if (!quiet) {
      setDetailLoading(true);
      setDetailError(null);
    }
    try {
      const res = await orbitGatewayGet<
        { task?: TaskDetail; data?: TaskDetail } & Partial<TaskDetail>
      >(activeBridge, `${ORBIT_BASE}/conn/tasks/${taskId}`);
      if (reqId !== detailReqIdRef.current || stateRef.current.selectedTaskId !== taskId) return;
      if (res.error || !res.body) {
        if (!quiet) setDetailError(res.error || "Could not load task details.");
        return;
      }
      const candidate = (res.body.task ?? res.body.data ?? res.body) as TaskDetail;
      if (candidate && typeof candidate.id === "number") {
        const subtasks = Array.isArray(candidate.subtasks)
          ? [...candidate.subtasks]
              .map((sub) => ({
                ...sub,
                deliverables: Array.isArray(sub.deliverables) ? sub.deliverables : [],
              }))
              .sort((a, b) => (a.position ?? 0) - (b.position ?? 0))
          : [];
        setDetail({
          ...candidate,
          subtasks,
          agents: Array.isArray(candidate.agents) ? candidate.agents : [],
        });
        setDetailError(null);
      } else if (!quiet) {
        setDetailError("Unexpected task detail response from Orbit Gateway.");
      }
    } catch (err) {
      if (reqId !== detailReqIdRef.current || stateRef.current.selectedTaskId !== taskId) return;
      if (!quiet) {
        setDetailError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      if (reqId === detailReqIdRef.current) {
        setDetailLoading(false);
      }
    }
  }, []);

  const openTask = useCallback((taskId: number) => {
    const isSameTask = stateRef.current.selectedTaskId === taskId;
    setSelectedTaskId(taskId);
    if (!isSameTask) {
      setDetail(null);
    }
    setDetailError(null);
    setActionNotice(null);
    setOpenSeq((n) => n + 1);
  }, []);

  const openPullRequest = useCallback(async (url: string) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    const trimmed = url.trim();
    if (!trimmed) return;
    setActionNotice(null);
    try {
      const parts = parsePullRequestUrlParts(trimmed);
      if (parts) {
        const rawProjectId = stateRef.current.context?.projectId;
        const projectId =
          typeof rawProjectId === "string" && rawProjectId.trim() ? rawProjectId.trim() : null;
        await dispatchHostAction(activeBridge, {
          action: "openPullRequest",
          projectId,
          host: parts.host,
          repository: parts.repository,
          number: parts.number,
          url: parts.url,
        });
      } else {
        await dispatchHostAction(activeBridge, { action: "openExternal", url: trimmed });
      }
    } catch (err) {
      setActionNotice(err instanceof Error ? err.message : String(err));
    }
  }, []);

  const openAgent = useCallback(async (taskId: number, taskTitle: string, agent: TaskAgent) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge || !agent.conn) return;
    setActionNotice(null);
    try {
      const rawRole = typeof agent.role === "string" && agent.role.trim() ? agent.role.trim() : "agent";
      const roleLabel =
        rawRole.charAt(0).toUpperCase() +
        rawRole.slice(1) +
        (agent.attempt && agent.attempt > 1 ? ` #${agent.attempt}` : "");
      const detailText = [agent.provider, agent.model, agent.effort].filter(Boolean).join(" · ");
      await dispatchHostAction(activeBridge, {
        action: "openTaskAgent",
        environmentId: agent.conn.environment_id,
        threadId: agent.conn.thread_id,
        taskId,
        agentLabel: taskTitle,
        agentRole: detailText ? `${roleLabel} · ${detailText}` : roleLabel,
      });
    } catch (err) {
      setActionNotice(err instanceof Error ? err.message : String(err));
    }
  }, []);

  const buildTools = useCallback((): WebMcpTool[] => {
    const validLanes = new Set<string>(ALL_LANES.map((l) => l.id));
    const validInsights = new Set<string>(INSIGHTS.map((i) => i.id));
    return [
      {
        name: "list_tasks",
        description: "List Orbit tasks on the board, optionally filtered by search query or lane.",
        annotations: { readOnlyHint: true, idempotentHint: true },
        inputSchema: {
          type: "object",
          properties: {
            query: { type: "string" },
            lane: {
              type: "string",
              enum: ["attention", "in_progress", "review", "backlog", "done"],
            },
          },
        },
        execute: async (input) => {
          const q = typeof input.query === "string" ? input.query : stateRef.current.query;
          const filtered = filterTasks(stateRef.current.tasks, q);
          const grouped = groupTasksByLane(filtered);
          const lane = typeof input.lane === "string" ? input.lane : null;
          return {
            total: filtered.length,
            tasks:
              lane && Object.hasOwn(grouped, lane) ? grouped[lane as TaskLane] : filtered,
          };
        },
      },
      {
        name: "open_task",
        description: "Open the detail view for a specific Orbit task by numeric ID.",
        inputSchema: {
          type: "object",
          properties: { taskId: { type: "integer", minimum: 1 } },
          required: ["taskId"],
        },
        execute: async (input) => {
          const taskId = Number(input.taskId);
          if (!Number.isInteger(taskId) || taskId <= 0) {
            throw new Error("taskId must be a positive integer");
          }
          openTask(taskId);
          return { ok: true, taskId };
        },
      },
      {
        name: "close_task",
        description: "Return from a task detail view back to the Tasks board.",
        inputSchema: { type: "object", properties: {} },
        execute: async () => {
          setSelectedTaskId(null);
          setDetail(null);
          return { ok: true };
        },
      },
      {
        name: "get_insights",
        description: "Read Orbit task delivery and token insights for a time period.",
        annotations: { readOnlyHint: true, idempotentHint: true },
        inputSchema: {
          type: "object",
          properties: { period: { type: "string", enum: ["24h", "7d", "30d"] } },
        },
        execute: async (input) => {
          const period: InsightsPeriod =
            input.period === "24h" || input.period === "7d" || input.period === "30d"
              ? input.period
              : stateRef.current.settings.insightPeriod;
          if (stateRef.current.insights?.period === period) {
            return { period, insights: stateRef.current.insights };
          }
          const activeBridge = stateRef.current.bridge;
          if (!activeBridge) {
            return { period, insights: null };
          }
          const fetched = await fetchInsights(activeBridge, period);
          return { period, insights: fetched };
        },
      },
      {
        name: "set_board_filters",
        description: "Update board search query, hidden lanes, hidden insights, or insight period.",
        inputSchema: {
          type: "object",
          properties: {
            query: { type: "string" },
            hiddenLanes: { type: "array", items: { type: "string" } },
            hiddenInsights: { type: "array", items: { type: "string" } },
            insightPeriod: { type: "string", enum: ["24h", "7d", "30d"] },
          },
        },
        execute: async (input) => {
          if (typeof input.query === "string") setQuery(input.query);
          updateSettings((prev) => ({
            hiddenLanes: Array.isArray(input.hiddenLanes)
              ? input.hiddenLanes.filter(
                  (l): l is TaskLane => typeof l === "string" && validLanes.has(l),
                )
              : prev.hiddenLanes,
            hiddenInsights: Array.isArray(input.hiddenInsights)
              ? input.hiddenInsights.filter(
                  (i): i is InsightId => typeof i === "string" && validInsights.has(i),
                )
              : prev.hiddenInsights,
            insightPeriod:
              input.insightPeriod === "24h" ||
              input.insightPeriod === "7d" ||
              input.insightPeriod === "30d"
                ? input.insightPeriod
                : prev.insightPeriod,
          }));
          return { ok: true };
        },
      },
    ];
  }, [fetchInsights, openTask, updateSettings]);

  useEffect(() => {
    bootstrapConnPanel({
      onBridge: setBridgeIfChanged,
      onContext: setContext,
      tools: buildTools,
    });
  }, [buildTools, setBridgeIfChanged]);

  // Minute clock for relative timestamps
  useEffect(() => {
    const id = setInterval(() => setNowMs(Date.now()), 60_000);
    return () => clearInterval(id);
  }, []);

  // Bridge data loads + Orbit NATS SSE invalidations + 30s fallback & 5m insights poll
  useEffect(() => {
    if (!bridge) return;
    void loadTasks(false);

    const stopSse = subscribeConnEvents(bridge, ({ event, data }) => {
      if (event === "orbit.tasks.status" && data && typeof data === "object") {
        const s = (data as { status?: string }).status;
        if (s === "connecting" || s === "live" || s === "polling") {
          setLiveStatus(s);
        }
      } else if (event === "orbit.tasks.invalidation" && data && typeof data === "object") {
        void loadTasks(true);
        const taskId = (data as { taskId?: number }).taskId;
        const selected = stateRef.current.selectedTaskId;
        if (selected !== null && (taskId === undefined || taskId === selected)) {
          void loadTaskDetail(selected, true);
        }
      }
    });

    const listPoll = setInterval(() => void loadTasks(true), 30_000);
    const insightsPoll = setInterval(
      () => void loadInsights(stateRef.current.settings.insightPeriod),
      300_000,
    );
    return () => {
      stopSse();
      clearInterval(listPoll);
      clearInterval(insightsPoll);
    };
  }, [bridge, loadInsights, loadTaskDetail, loadTasks]);

  // Load selected task detail whenever bridge, selectedTaskId, or openSeq changes
  useEffect(() => {
    if (bridge && selectedTaskId !== null) {
      void loadTaskDetail(selectedTaskId, false);
    }
  }, [bridge, loadTaskDetail, openSeq, selectedTaskId]);

  // Reload insights whenever bridge or period changes
  useEffect(() => {
    if (bridge) {
      void loadInsights(settings.insightPeriod);
    }
  }, [bridge, loadInsights, settings.insightPeriod]);

  // Escape closes popovers/expanded charts
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        if (settingsOpen) setSettingsOpen(false);
        else if (expandedInsight) setExpandedInsight(null);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [expandedInsight, settingsOpen]);

  const filtered = useMemo(() => filterTasks(tasks, query), [tasks, query]);
  const grouped = useMemo(() => groupTasksByLane(filtered), [filtered]);
  const hiddenLaneSet = useMemo(() => new Set(settings.hiddenLanes), [settings.hiddenLanes]);

  if (selectedTaskId !== null) {
    return (
      <div className="flex h-full flex-col overflow-hidden bg-background text-foreground">
        {actionNotice && (
          <div className="mx-3 mt-2 flex items-center justify-between gap-2 rounded-md border border-destructive/40 bg-destructive/10 px-2.5 py-1.5 text-xs text-destructive shrink-0">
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
        <div className="min-h-0 flex-1">
          <TaskDetailView
            key={selectedTaskId}
            detail={detail}
            loading={detailLoading}
            error={detailError}
            nowMs={nowMs}
            onBack={() => {
              setSelectedTaskId(null);
              setDetail(null);
              setActionNotice(null);
            }}
            onRetry={() => void loadTaskDetail(selectedTaskId, false)}
            onOpenPullRequest={(url) => void openPullRequest(url)}
            onOpenAgent={(taskId, title, agent) => void openAgent(taskId, title, agent)}
          />
        </div>
      </div>
    );
  }

  return (
    <div
      className="relative flex h-full flex-col overflow-hidden bg-background text-foreground"
      onClick={() => {
        if (settingsOpen) setSettingsOpen(false);
      }}
    >
      {/* Toolbar */}
      <div className="flex items-center gap-2 border-b border-border px-3 py-2 shrink-0">
        <div className="relative flex-1 min-w-0">
          <Search className="pointer-events-none absolute left-2 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
          <input
            type="text"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="Search tasks"
            className="h-7 w-full rounded-md border border-border bg-shell-field pl-7 pr-7 text-xs text-foreground outline-none focus:border-ring"
          />
          {query && (
            <button
              type="button"
              onClick={() => setQuery("")}
              className="absolute right-1.5 top-1/2 -translate-y-1/2 text-muted-foreground hover:text-foreground"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          )}
        </div>

        <span
          title={`Realtime status: ${liveStatus}`}
          className={`h-2 w-2 rounded-full shrink-0 ${
            liveStatus === "live"
              ? "bg-success"
              : liveStatus === "connecting"
                ? "bg-warning"
                : "bg-muted-foreground/50"
          }`}
        />

        <button
          type="button"
          onClick={() => void loadTasks(false)}
          title="Refresh tasks"
          className="inline-flex h-7 w-7 items-center justify-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground"
        >
          <RefreshCw className="h-3.5 w-3.5" />
        </button>

        <div className="relative" onClick={(e) => e.stopPropagation()}>
          <button
            type="button"
            onClick={() => setSettingsOpen((v) => !v)}
            className="inline-flex h-7 items-center gap-1 rounded-md border border-border bg-shell-control px-2 text-xs text-foreground hover:bg-accent"
          >
            <SlidersHorizontal className="h-3.5 w-3.5" />
            <span>View</span>
          </button>
          {settingsOpen && (
            <div className="absolute right-0 top-8 z-20 w-56 rounded-xl border border-border bg-popover p-3 shadow-xl text-xs">
              <div className="font-medium text-popover-foreground mb-1.5">Insights period</div>
              <div className="flex gap-1 mb-3">
                {(["24h", "7d", "30d"] as const).map((period) => (
                  <button
                    key={period}
                    type="button"
                    onClick={() =>
                      updateSettings((prev) => ({ ...prev, insightPeriod: period }))
                    }
                    className={`flex-1 rounded px-2 py-1 text-[11px] font-medium ${
                      settings.insightPeriod === period
                        ? "bg-primary text-primary-foreground"
                        : "bg-shell-control text-foreground hover:bg-accent"
                    }`}
                  >
                    {period}
                  </button>
                ))}
              </div>
              <div className="font-medium text-popover-foreground mb-1">Lanes</div>
              <div className="space-y-1 mb-3">
                {ALL_LANES.map((lane) => {
                  const shown = !hiddenLaneSet.has(lane.id);
                  return (
                    <label key={lane.id} className="flex items-center gap-2 cursor-pointer">
                      <input
                        type="checkbox"
                        checked={shown}
                        onChange={() =>
                          updateSettings((prev) => ({
                            ...prev,
                            hiddenLanes: shown
                              ? [...prev.hiddenLanes, lane.id]
                              : prev.hiddenLanes.filter((l) => l !== lane.id),
                          }))
                        }
                      />
                      <span>{lane.label}</span>
                    </label>
                  );
                })}
              </div>
              <div className="font-medium text-popover-foreground mb-1">Insights</div>
              <div className="space-y-1 max-h-36 overflow-y-auto">
                {INSIGHTS.map((spec) => {
                  const shown = !settings.hiddenInsights.includes(spec.id);
                  return (
                    <label key={spec.id} className="flex items-center gap-2 cursor-pointer">
                      <input
                        type="checkbox"
                        checked={shown}
                        onChange={() =>
                          updateSettings((prev) => ({
                            ...prev,
                            hiddenInsights: shown
                              ? [...prev.hiddenInsights, spec.id]
                              : prev.hiddenInsights.filter((i) => i !== spec.id),
                          }))
                        }
                      />
                      <span>{spec.label}</span>
                    </label>
                  );
                })}
              </div>
            </div>
          )}
        </div>
      </div>

      {/* Insights 2-row cards + expandable chart */}
      <InsightsBar
        insights={insights}
        hiddenInsights={settings.hiddenInsights}
        expanded={expandedInsight}
        onExpand={setExpandedInsight}
      />

      {/* Board body */}
      <div className="flex-1 overflow-y-auto px-3 py-3">
        {actionNotice && (
          <div className="mb-2 flex items-center justify-between gap-2 rounded-md border border-destructive/40 bg-destructive/10 px-2.5 py-1.5 text-xs text-destructive">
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
        {loadingList && tasks.length === 0 && (
          <div className="flex h-32 items-center justify-center gap-2 text-xs text-muted-foreground">
            <Loader2 className="h-4 w-4 animate-spin" />
            Loading Orbit tasks…
          </div>
        )}

        {listError && tasks.length === 0 && (
          <div className="flex flex-col items-center justify-center gap-2 py-12 text-center">
            <AlertTriangle className="h-5 w-5 text-warning" />
            <div className="text-xs text-muted-foreground max-w-xs">{listError}</div>
            <button
              type="button"
              onClick={() => void loadTasks(false)}
              className="rounded-md border border-border bg-shell-control px-3 py-1 text-xs font-medium hover:bg-accent"
            >
              Retry
            </button>
          </div>
        )}

        {(!loadingList || tasks.length > 0) && !listError && filtered.length === 0 && (
          <div className="py-12 text-center text-xs text-muted-foreground">
            {query.trim() ? "No matching tasks." : "Nothing here yet."}
          </div>
        )}

        {filtered.length > 0 &&
          ALL_LANES.every((lane) => hiddenLaneSet.has(lane.id) || grouped[lane.id].length === 0) && (
            <div className="py-12 text-center text-xs text-muted-foreground">
              All matching lanes are hidden in View settings.
            </div>
          )}

        {filtered.length > 0 && (
          <div className="flex flex-col gap-4">
            {ALL_LANES.filter((lane) => !hiddenLaneSet.has(lane.id)).map((lane) => {
              const rows = grouped[lane.id];
              if (rows.length === 0) return null;
              return (
                <section key={lane.id}>
                  <div className="mb-1.5 flex items-center justify-between px-1 text-xs font-medium text-muted-foreground">
                    <span>{lane.label}</span>
                    <span className="tabular-nums">{rows.length}</span>
                  </div>
                  <div className="flex flex-col gap-1">
                    {rows.map((task) => {
                      const age = formatRelativeTime(
                        task.last_activity_at ?? task.updated_at ?? task.created_at,
                        nowMs,
                      );
                      const counts = task.subtask_counts;
                      return (
                        <div
                          key={task.id}
                          onClick={() => openTask(task.id)}
                          className="flex flex-col gap-1 rounded-lg border border-border/70 bg-card px-3 py-2 cursor-pointer hover:bg-muted/70 hover:border-ring/50 transition-colors"
                        >
                          <div className="flex items-start justify-between gap-2">
                            <div className="flex items-start gap-1.5 min-w-0">
                              <span className="font-mono text-[11px] text-muted-foreground shrink-0 mt-0.5">
                                #{task.id}
                              </span>
                              <span className="font-medium text-foreground truncate">
                                {task.title}
                              </span>
                            </div>
                            {age && (
                              <span className="text-[11px] text-muted-foreground shrink-0 tabular-nums">
                                {age}
                              </span>
                            )}
                          </div>

                          {task.attention && (
                            <div className="flex items-center gap-1 text-[11px] text-warning-foreground truncate">
                              {task.attention.kind === "question" ? (
                                <HelpCircle className="h-3 w-3 shrink-0" />
                              ) : (
                                <AlertTriangle className="h-3 w-3 shrink-0" />
                              )}
                              <span className="truncate">
                                {task.attention.question || task.attention.reason || "Attention needed"}
                              </span>
                            </div>
                          )}

                          <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-[11px] text-muted-foreground">
                            <span className="rounded bg-secondary px-1.5 py-0.5 text-foreground/90">
                              {task.project.name}
                            </span>
                            {task.workspace?.branch && (
                              <span className="inline-flex items-center gap-0.5 font-mono truncate max-w-[160px]">
                                <GitBranch className="h-3 w-3" />
                                {task.workspace.branch}
                              </span>
                            )}
                            {counts && counts.total > 0 && (
                              <span className="inline-flex items-center gap-0.5 tabular-nums">
                                <CheckCircle2 className="h-3 w-3 text-success" />
                                {counts.completed}/{counts.total}
                              </span>
                            )}
                            {task.pull_request && (
                              <button
                                type="button"
                                onClick={(e) => {
                                  e.stopPropagation();
                                  void openPullRequest(task.pull_request!.url);
                                }}
                                className="inline-flex items-center gap-0.5 rounded bg-secondary px-1.5 py-0.5 font-mono hover:bg-accent text-foreground"
                              >
                                {task.pull_request.state === "merged" ? (
                                  <GitMerge className="h-3 w-3" style={{ color: "var(--merged)" }} />
                                ) : task.pull_request.state === "closed" ? (
                                  <GitPullRequestClosed className="h-3 w-3 text-destructive" />
                                ) : (
                                  <GitPullRequest className="h-3 w-3 text-success" />
                                )}
                                #{task.pull_request.number}
                              </button>
                            )}
                          </div>
                        </div>
                      );
                    })}
                  </div>
                </section>
              );
            })}
          </div>
        )}
      </div>
    </div>
  );
}
