import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { bootstrapConnPanel, dispatchHostAction, orbitGatewayGet, subscribeConnEvents } from "@/bridge";
import { Board } from "@/components/Board";
import { EmptyState, IconButton, LoadingState } from "@/components/chrome";
import { type AgentOpen, type DetailNavigation, TaskDetailView } from "@/components/TaskDetailView";
import {
  type TasksError,
  loadBoardSettings,
  normalizeHiddenLanes,
  parsePullRequestUrlParts,
  saveBoardSettings,
  tasksErrorNotice,
} from "@/lib/board";
import { normalizeTaskDetail } from "@/lib/detail";
import { decodeTaskInsights, insightsShownFor } from "@/lib/insights";
import {
  type GatewayAnswer,
  failedListReadEffect,
  failedReadEffect,
  publishListRead,
  readTaskList,
  unreachableError,
} from "@/lib/loading";
import { hydrateTaskWorkspaces } from "@/lib/omega";
import { buildTasksTools } from "@/lib/tools";
import type {
  BoardSettings,
  ConnPanelBridgeConfig,
  ConnPanelContext,
  InsightId,
  InsightsPeriod,
  TaskDetail,
  TaskInsights,
  TaskLane,
  TaskSummary,
  TasksDetailTab,
  TasksLiveStatus,
  WebMcpTool,
} from "@/types";

const ORBIT_BASE = "https://gateway.orbit/api/v1";
/** Orbit's insights refresh every 5 minutes. */
const INSIGHTS_POLL_MS = 300_000;
/** The list re-reads every 30 seconds when realtime updates are not flowing. */
const LIST_POLL_MS = 30_000;
/** Card times and working durations tick every minute. */
const CLOCK_TICK_MS = 60_000;
/** How long a cold-boot `list_tasks` waits for the first board read. */
const LIST_READY_TIMEOUT_MS = 15_000;

/** A Gateway read below `/api/v1`. */
function gatewayAnswer(bridge: ConnPanelBridgeConfig, path: string): Promise<GatewayAnswer> {
  return orbitGatewayGet(bridge, `${ORBIT_BASE}${path}`);
}

/** A Gateway read below `/api/v1` as JSON; throws when it fails, for best-effort callers. */
async function gatewayJson(bridge: ConnPanelBridgeConfig, path: string): Promise<unknown> {
  const res = await gatewayAnswer(bridge, path);
  if (res.error) throw new Error(res.error);
  return res.body;
}

/** A promise that settles once, with its resolver. */
function deferred(): { promise: Promise<void>; resolve: () => void } {
  let resolve: () => void = () => {};
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

export function App() {
  const [bridge, setBridge] = useState<ConnPanelBridgeConfig | null>(null);
  const [context, setContext] = useState<ConnPanelContext | null>(null);
  const [liveStatus, setLiveStatus] = useState<TasksLiveStatus>("connecting");
  const [tasks, setTasks] = useState<TaskSummary[]>([]);
  const [listLoaded, setListLoaded] = useState(false);
  const [listError, setListError] = useState<TasksError | null>(null);
  const [insights, setInsights] = useState<TaskInsights | null>(null);
  const [settings, setSettings] = useState<BoardSettings>(() => loadBoardSettings());
  const [query, setQuery] = useState("");
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [expandedInsight, setExpandedInsight] = useState<InsightId | null>(null);
  const [nowMs, setNowMs] = useState(() => Date.now());

  const [navigation, setNavigation] = useState<DetailNavigation | null>(null);
  const [openSeq, setOpenSeq] = useState(0);
  const [detail, setDetail] = useState<TaskDetail | null>(null);
  const [detailError, setDetailError] = useState<TasksError | null>(null);
  const [expandedSubtasks, setExpandedSubtasks] = useState<ReadonlySet<number>>(() => new Set());
  const [actionNotice, setActionNotice] = useState<string | null>(null);

  const listReqIdRef = useRef(0);
  /** Settles when the first board read finishes, for a WebMCP `list_tasks` during cold boot. */
  const listReady = useRef(deferred());
  const insightsReqIdRef = useRef(0);
  const detailReqIdRef = useRef(0);

  const selectedTaskId = navigation?.taskId ?? null;
  const stateRef = useRef({ bridge, context, tasks, listLoaded, insights, settings, query, selectedTaskId, detail });
  stateRef.current = { bridge, context, tasks, listLoaded, insights, settings, query, selectedTaskId, detail };

  const setBridgeIfChanged = useCallback((next: ConnPanelBridgeConfig) => {
    setBridge((prev) => (prev && prev.url === next.url && prev.token === next.token ? prev : next));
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
    const hadTasks = stateRef.current.tasks.length > 0;
    if (!quiet && !hadTasks) setListLoaded(false);
    // React state for the render, and the snapshot the WebMCP tools read right away.
    const settle = (next: TaskSummary[] | null) => {
      if (next) setTasks(next);
      setListLoaded(true);
      publishListRead(stateRef.current, next, listReady.current.resolve);
    };
    const result = await readTaskList((path) => gatewayAnswer(activeBridge, path));
    if (reqId !== listReqIdRef.current) return;
    if (!result.ok) {
      const effect = failedListReadEffect(result.error, { quiet, hasData: stateRef.current.tasks.length > 0 });
      if (effect.showError) setListError(result.error);
      if (effect.clearOpenTask) {
        // Revoked access or disabled Tasks: an open task must not stay readable either.
        setDetail(null);
        setDetailError(result.error);
        stateRef.current.detail = null;
        // An in-flight detail read must not bring the revoked task back.
        detailReqIdRef.current += 1;
      }
      settle(effect.clearTasks ? [] : null);
      return;
    }
    // Omega links Instances by ID; read their workspaces best-effort.
    const hydrated = await hydrateTaskWorkspaces(result.tasks, (path) => gatewayJson(activeBridge, path));
    if (reqId !== listReqIdRef.current) return;
    setListError(null);
    setNowMs(Date.now());
    settle(hydrated);
  }, []);

  const fetchInsights = useCallback(
    async (activeBridge: ConnPanelBridgeConfig, period: InsightsPeriod): Promise<TaskInsights | null> => {
      try {
        const res = await orbitGatewayGet(activeBridge, `${ORBIT_BASE}/task-insights?period=${encodeURIComponent(period)}`);
        if (!res.error && res.body) return decodeTaskInsights(res.body, period);
      } catch {
        // Insights are best-effort and never block the task board.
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
      // Another period's numbers never show under this one: dashes until it reads.
      if (stateRef.current.insights && stateRef.current.insights.period !== period) setInsights(null);
      const decoded = await fetchInsights(activeBridge, period);
      if (reqId !== insightsReqIdRef.current) return;
      // As in the native panel, a failed read shows dashes rather than older numbers.
      setInsights(decoded);
    },
    [fetchInsights],
  );

  const loadTaskDetail = useCallback(async (taskId: number, quiet: boolean) => {
    const activeBridge = stateRef.current.bridge;
    if (!activeBridge) return;
    const reqId = ++detailReqIdRef.current;
    if (!quiet) setDetailError(null);
    const stale = () => reqId !== detailReqIdRef.current || stateRef.current.selectedTaskId !== taskId;
    const fail = (error: TasksError) => {
      const effect = failedReadEffect(error, { quiet, hasData: stateRef.current.detail?.id === taskId });
      if (effect.clearData) setDetail(null);
      if (effect.showError) setDetailError(error);
    };
    let res: GatewayAnswer;
    try {
      res = await gatewayAnswer(activeBridge, `/tasks/${taskId}`);
    } catch (err) {
      if (!stale()) fail(unreachableError(err));
      return;
    }
    if (stale()) return;
    if (res.error || !res.body) {
      fail({ message: res.error ?? "Could not load the task.", status: res.status, code: res.code });
      return;
    }
    const decoded = normalizeTaskDetail(res.body);
    if (!decoded) {
      fail({ message: `The Orbit Gateway sent an unexpected /tasks/${taskId} response.`, status: res.status, code: null });
      return;
    }
    const [hydrated] = await hydrateTaskWorkspaces([decoded], (path) => gatewayJson(activeBridge, path));
    if (stale()) return;
    setDetail(hydrated ?? decoded);
    setDetailError(null);
  }, []);

  const openTask = useCallback((taskId: number) => {
    if (stateRef.current.selectedTaskId !== taskId) {
      setDetail(null);
      setExpandedSubtasks(new Set());
    }
    setNavigation({ taskId, subtaskId: null, tab: "brief" });
    setDetailError(null);
    setActionNotice(null);
    setSettingsOpen(false);
    setOpenSeq((n) => n + 1);
  }, []);

  const showBoard = useCallback(() => {
    // A detail read still in flight must not reopen the task.
    detailReqIdRef.current += 1;
    setNavigation(null);
    setDetail(null);
    setDetailError(null);
    setActionNotice(null);
    setExpandedSubtasks(new Set());
  }, []);

  const openPullRequest = useCallback(async (url: string) => {
    const activeBridge = stateRef.current.bridge;
    const trimmed = url.trim();
    if (!activeBridge || !trimmed) return;
    setActionNotice(null);
    try {
      const parts = parsePullRequestUrlParts(trimmed);
      if (parts) {
        const rawProjectId = stateRef.current.context?.projectId;
        const projectId = typeof rawProjectId === "string" && rawProjectId.trim() ? rawProjectId.trim() : null;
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

  const openAgent = useCallback(async (open: AgentOpen) => {
    const activeBridge = stateRef.current.bridge;
    const taskId = stateRef.current.selectedTaskId;
    if (!activeBridge || taskId === null) return;
    setActionNotice(null);
    try {
      await dispatchHostAction(activeBridge, {
        action: "openTaskAgent",
        environmentId: open.environmentId,
        threadId: open.threadId,
        taskId,
        agentLabel: open.title,
        agentRole: open.detail,
      });
    } catch (err) {
      setActionNotice(err instanceof Error ? err.message : String(err));
    }
  }, []);

  const buildTools = useCallback(
    (): WebMcpTool[] =>
      buildTasksTools({
        state: () => stateRef.current,
        whenListReady: () =>
          Promise.race([
            listReady.current.promise,
            new Promise<void>((done) => setTimeout(done, LIST_READY_TIMEOUT_MS)),
          ]),
        openTask,
        showBoard,
        setQuery,
        updateSettings,
        fetchInsights: async (period) => {
          const activeBridge = stateRef.current.bridge;
          const fetched = activeBridge ? await fetchInsights(activeBridge, period) : null;
          // A read of the board's own period refreshes the strip too.
          if (fetched && period === stateRef.current.settings.insightPeriod) setInsights(fetched);
          return fetched;
        },
      }),
    [fetchInsights, openTask, showBoard, updateSettings],
  );

  useEffect(() => {
    bootstrapConnPanel({ onBridge: setBridgeIfChanged, onContext: setContext, tools: buildTools });
  }, [buildTools, setBridgeIfChanged]);

  useEffect(() => {
    const id = setInterval(() => setNowMs(Date.now()), CLOCK_TICK_MS);
    return () => clearInterval(id);
  }, []);

  // Data loads, Orbit realtime invalidations over SSE, and the fallback polls.
  useEffect(() => {
    if (!bridge) return;
    void loadTasks(false);
    const stopSse = subscribeConnEvents(bridge, ({ event, data }) => {
      if (event === "orbit.tasks.status" && data && typeof data === "object") {
        const s = (data as { status?: string }).status;
        if (s === "connecting" || s === "live" || s === "polling") setLiveStatus(s);
      } else if (event === "orbit.tasks.invalidation" && data && typeof data === "object") {
        void loadTasks(true);
        const taskId = (data as { taskId?: number }).taskId;
        const selected = stateRef.current.selectedTaskId;
        if (selected !== null && (taskId === undefined || taskId === selected)) void loadTaskDetail(selected, true);
      }
    });
    const listPoll = setInterval(() => void loadTasks(true), LIST_POLL_MS);
    const insightsPoll = setInterval(() => void loadInsights(stateRef.current.settings.insightPeriod), INSIGHTS_POLL_MS);
    return () => {
      stopSse();
      clearInterval(listPoll);
      clearInterval(insightsPoll);
    };
  }, [bridge, loadInsights, loadTaskDetail, loadTasks]);

  useEffect(() => {
    if (bridge && selectedTaskId !== null) void loadTaskDetail(selectedTaskId, false);
  }, [bridge, loadTaskDetail, openSeq, selectedTaskId]);

  useEffect(() => {
    if (bridge) void loadInsights(settings.insightPeriod);
  }, [bridge, loadInsights, settings.insightPeriod]);

  // Escape closes the settings menu first, then an open insight chart.
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      if (settingsOpen) {
        setSettingsOpen(false);
        event.preventDefault();
      } else if (expandedInsight) {
        setExpandedInsight(null);
        event.preventDefault();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [expandedInsight, settingsOpen]);

  const listTitle = useMemo(
    () => (selectedTaskId !== null ? tasks.find((t) => t.id === selectedTaskId)?.title ?? null : null),
    [selectedTaskId, tasks],
  );

  let body: React.ReactNode;
  if (navigation) {
    body = (
      <TaskDetailView
        key={navigation.taskId}
        navigation={navigation}
        detail={detail?.id === navigation.taskId ? detail : null}
        error={detailError}
        listTitle={listTitle}
        liveStatus={liveStatus}
        notice={actionNotice}
        expandedSubtasks={expandedSubtasks}
        onBack={showBoard}
        onRetry={() => void loadTaskDetail(navigation.taskId, false)}
        onOpenSubtask={(subtaskId, tab) =>
          setNavigation((prev) => (prev ? { ...prev, subtaskId, tab: tab ?? "brief" } : prev))
        }
        onSetTab={(tab: TasksDetailTab) => setNavigation((prev) => (prev ? { ...prev, tab } : prev))}
        onToggleSubtask={(id) =>
          setExpandedSubtasks((prev) => {
            const next = new Set(prev);
            if (!next.delete(id)) next.add(id);
            return next;
          })
        }
        onOpenPullRequest={(url) => void openPullRequest(url)}
        onOpenAgent={(open) => void openAgent(open)}
      />
    );
  } else if (!bridge || (!listLoaded && tasks.length === 0)) {
    body = <LoadingState label="Loading Orbit tasks" />;
  } else if (listError && tasks.length === 0) {
    const notice = tasksErrorNotice(listError);
    body = (
      <EmptyState
        icon={notice.icon}
        title={notice.title}
        description={listError.message}
        actions={[{ label: "Try again", icon: "refresh", onClick: () => void loadTasks(false) }]}
      />
    );
  } else if (tasks.length === 0) {
    body = <EmptyState icon="checklist" title="No tasks" description="Tasks Orbit runs for this project show here." />;
  } else {
    body = (
      <>
        {actionNotice ? (
          <div className="m-1 flex items-center gap-2 rounded-lg bg-warning/10 px-3 py-2 text-ui text-warning">
            <span className="min-w-0 flex-1">{actionNotice}</span>
            <IconButton icon="close" label="Dismiss" onClick={() => setActionNotice(null)} />
          </div>
        ) : null}
        <Board
          tasks={tasks}
          insights={insightsShownFor(insights, settings.insightPeriod)}
          query={query}
          settings={settings}
          settingsOpen={settingsOpen}
          expandedInsight={expandedInsight}
          nowMs={nowMs}
          onQueryChange={setQuery}
          onToggleSettings={() => setSettingsOpen((open) => !open)}
          onToggleLane={(lane: TaskLane) =>
            updateSettings((prev) => ({
              ...prev,
              hiddenLanes: prev.hiddenLanes.includes(lane)
                ? prev.hiddenLanes.filter((l) => l !== lane)
                : normalizeHiddenLanes([...prev.hiddenLanes, lane]),
            }))
          }
          onToggleInsight={(id) => {
            if (expandedInsight === id) setExpandedInsight(null);
            updateSettings((prev) => ({
              ...prev,
              hiddenInsights: prev.hiddenInsights.includes(id)
                ? prev.hiddenInsights.filter((i) => i !== id)
                : [...prev.hiddenInsights, id],
            }));
          }}
          onSetPeriod={(period) => updateSettings((prev) => ({ ...prev, insightPeriod: period }))}
          onExpandInsight={setExpandedInsight}
          onOpenTask={openTask}
          onOpenPullRequest={(url) => void openPullRequest(url)}
        />
      </>
    );
  }

  return (
    <main
      aria-label="Tasks"
      className="flex h-full min-h-0 w-full flex-col overflow-hidden bg-background text-foreground"
      onMouseDown={() => {
        if (settingsOpen) setSettingsOpen(false);
      }}
    >
      {body}
    </main>
  );
}
