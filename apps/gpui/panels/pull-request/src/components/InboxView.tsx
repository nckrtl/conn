import {
  AlertCircle,
  CheckCircle2,
  Clock,
  GitMerge,
  GitPullRequest,
  GitPullRequestClosed,
  GitPullRequestDraft,
  Loader2,
  RefreshCw,
  Search,
  XCircle,
} from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { connRpc } from "@/bridge";
import { formatRelativeTime } from "@/lib/prLogic";
import type {
  ConnPanelBridgeConfig,
  ConnPanelContext,
  PullRequestInvolvement,
  PullRequestListEntry,
  PullRequestListResult,
  PullRequestListState,
  PullRequestListStatsResult,
  ResolvedPullRequestTarget,
} from "@/types";

interface InboxViewProps {
  bridge: ConnPanelBridgeConfig | null;
  context: ConnPanelContext | null;
  initialState?: PullRequestListState;
  initialInvolvement?: PullRequestInvolvement;
  initialQuery?: string;
  commandNonce?: number;
  refreshNonce: number;
  onOpenPullRequest: (target: ResolvedPullRequestTarget) => void;
  onInboxSnapshot?: (snapshot: {
    state: PullRequestListState;
    involvement: PullRequestInvolvement;
    query: string;
    count: number;
  }) => void;
}

const STATE_TABS: Array<{ id: PullRequestListState; label: string }> = [
  { id: "open", label: "Open" },
  { id: "merged", label: "Merged" },
  { id: "closed", label: "Closed" },
  { id: "all", label: "All" },
];

const INVOLVEMENT_TABS: Array<{ id: PullRequestInvolvement; label: string }> = [
  { id: "all", label: "All" },
  { id: "reviewing", label: "Reviewing" },
  { id: "authored", label: "Mine" },
];

export function InboxView({
  bridge,
  context,
  initialState = "open",
  initialInvolvement = "all",
  initialQuery = "",
  commandNonce = 0,
  refreshNonce,
  onOpenPullRequest,
  onInboxSnapshot,
}: InboxViewProps) {
  const [stateFilter, setStateFilter] = useState<PullRequestListState>(initialState);
  const [involvement, setInvolvement] = useState<PullRequestInvolvement>(initialInvolvement);
  const [scopeCurrentProject, setScopeCurrentProject] = useState(false);
  const [queryInput, setQueryInput] = useState(initialQuery);
  const [query, setQuery] = useState(initialQuery);
  const [entries, setEntries] = useState<PullRequestListEntry[]>([]);
  const [nextCursors, setNextCursors] = useState<Record<string, string>>({});
  const [truncated, setTruncated] = useState(false);
  const [loading, setLoading] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [providerNotice, setProviderNotice] = useState<string | null>(null);
  const [statsByKey, setStatsByKey] = useState<
    Record<string, { additions: number; deletions: number }>
  >({});
  const generationRef = useRef(0);

  useEffect(() => {
    setStateFilter(initialState);
  }, [initialState, commandNonce]);

  useEffect(() => {
    setInvolvement(initialInvolvement);
  }, [initialInvolvement, commandNonce]);

  useEffect(() => {
    setQueryInput(initialQuery);
    setQuery(initialQuery);
  }, [initialQuery, commandNonce]);

  useEffect(() => {
    const timer = setTimeout(() => setQuery(queryInput.trim()), 250);
    return () => clearTimeout(timer);
  }, [queryInput]);

  const entryKey = (e: { projectId: string; host?: string | null; repository: string; number: number }) =>
    `${e.projectId}::${(e.host ?? "").toLowerCase()}::${e.repository}#${e.number}`;

  const entryKeyNoHost = (e: { projectId: string; repository: string; number: number }) =>
    `${e.projectId}::::${e.repository}#${e.number}`;

  const fetchStats = useCallback(
    async (items: PullRequestListEntry[], generation: number) => {
      if (!bridge) return;
      const missing = items.filter((e) => e.additions === 0 && e.deletions === 0).slice(0, 30);
      if (missing.length === 0) return;
      const BATCH_SIZE = 25;
      for (let i = 0; i < missing.length; i += BATCH_SIZE) {
        const batch = missing.slice(i, i + BATCH_SIZE);
        const batchHostByRepoNum = new Map<string, string>();
        for (const item of batch) {
          batchHostByRepoNum.set(entryKeyNoHost(item), item.host);
        }
        try {
          const res = await connRpc<PullRequestListStatsResult>(bridge, "pullRequests.listStats", {
            refs: batch.map((e) => ({
              projectId: e.projectId,
              host: e.host,
              repository: e.repository,
              number: e.number,
            })),
          });
          if (generationRef.current !== generation) return;
          setStatsByKey((prev) => {
            const next = { ...prev };
            for (const stat of res.stats ?? []) {
              const statHost =
                (stat as { host?: string | null }).host ??
                batchHostByRepoNum.get(entryKeyNoHost(stat)) ??
                "";
              next[entryKey({ ...stat, host: statHost })] = {
                additions: stat.additions,
                deletions: stat.deletions,
              };
            }
            return next;
          });
        } catch {
          // Optional stats hydration failure is non-fatal.
        }
      }
    },
    [bridge],
  );

  const loadList = useCallback(
    async (cursors?: Record<string, string>) => {
      if (!bridge) return;
      const generation = ++generationRef.current;
      const append = Boolean(cursors && Object.keys(cursors).length > 0);
      if (append) {
        setLoadingMore(true);
      } else {
        setLoading(true);
        setError(null);
      }
      try {
        const payload: Record<string, unknown> = {
          state: stateFilter,
          involvement,
          limit: 30,
        };
        if (scopeCurrentProject && context?.projectId) {
          payload.projectId = context.projectId;
        }
        if (query) {
          payload.query = query;
        }
        if (append && cursors) {
          payload.cursors = cursors;
        }
        const res = await connRpc<PullRequestListResult>(bridge, "pullRequests.list", payload);
        if (generationRef.current !== generation) return;
        const incoming = res.entries ?? [];
        setEntries((prev) => {
          if (!append) return incoming;
          const seen = new Set(prev.map(entryKey));
          return [...prev, ...incoming.filter((item) => !seen.has(entryKey(item)))];
        });
        setNextCursors(res.nextCursors ?? {});
        setTruncated(Boolean(res.truncated));
        const unconfigured = (res.providers ?? []).filter((p) => !p.configured && p.detail);
        if (res.errors?.length) {
          setProviderNotice(res.errors[0].detail ?? res.errors[0].message ?? "Some projects failed to load.");
        } else if (unconfigured.length > 0 && incoming.length === 0) {
          setProviderNotice(unconfigured[0].detail ?? null);
        } else {
          setProviderNotice(null);
        }
        void fetchStats(incoming, generation);
      } catch (err) {
        if (generationRef.current !== generation) return;
        setError(err instanceof Error ? err.message : String(err));
      } finally {
        if (generationRef.current === generation) {
          setLoading(false);
          setLoadingMore(false);
        }
      }
    },
    [bridge, context?.projectId, fetchStats, involvement, query, scopeCurrentProject, stateFilter],
  );

  useEffect(() => {
    void loadList();
  }, [loadList, refreshNonce]);

  useEffect(() => {
    onInboxSnapshot?.({
      state: stateFilter,
      involvement,
      query,
      count: entries.length,
    });
  }, [entries.length, involvement, onInboxSnapshot, query, stateFilter]);

  const hasMore = truncated && Object.keys(nextCursors).length > 0;

  return (
    <div className="flex h-full flex-col overflow-hidden bg-background text-foreground">
      {/* Toolbar */}
      <div className="flex flex-col gap-2 border-b border-border bg-card px-3 py-2.5">
        <div className="flex items-center justify-between gap-2">
          <div className="flex items-center gap-1.5">
            <GitPullRequest className="h-3.5 w-3.5 text-muted-foreground" />
            <span className="text-xs font-semibold tracking-tight">Pull requests</span>
            <span className="rounded bg-secondary px-1.5 py-0.5 text-[10px] tabular-nums text-muted-foreground">
              {entries.length}
            </span>
          </div>
          <div className="flex items-center gap-1.5">
            {context?.projectId && (
              <button
                type="button"
                onClick={() => setScopeCurrentProject((v) => !v)}
                className={`rounded border px-2 py-0.5 text-[11px] transition-colors ${
                  scopeCurrentProject
                    ? "border-primary/40 bg-primary/15 text-foreground"
                    : "border-border bg-secondary/40 text-muted-foreground hover:text-foreground"
                }`}
              >
                {scopeCurrentProject ? "This project" : "All projects"}
              </button>
            )}
            <button
              type="button"
              onClick={() => void loadList()}
              disabled={loading}
              title="Refresh pull requests"
              className="inline-flex h-6 w-6 items-center justify-center rounded border border-border bg-secondary/40 text-muted-foreground hover:bg-secondary hover:text-foreground disabled:opacity-50"
            >
              <RefreshCw className={`h-3 w-3 ${loading ? "animate-spin" : ""}`} />
            </button>
          </div>
        </div>

        {/* Search */}
        <div className="relative">
          <Search className="pointer-events-none absolute left-2 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
          <input
            type="text"
            value={queryInput}
            onChange={(e) => setQueryInput(e.target.value)}
            placeholder="Search pull requests..."
            className="w-full rounded-md border border-border bg-shell-field py-1 pl-7 pr-2.5 text-xs text-foreground placeholder:text-muted-foreground focus:border-ring focus:outline-none"
          />
        </div>

        {/* State & Involvement pills */}
        <div className="flex flex-wrap items-center justify-between gap-1.5">
          <div className="flex items-center gap-1">
            {STATE_TABS.map((tab) => (
              <button
                key={tab.id}
                type="button"
                onClick={() => setStateFilter(tab.id)}
                className={`rounded px-2 py-0.5 text-[11px] transition-colors ${
                  stateFilter === tab.id
                    ? "bg-accent font-medium text-accent-foreground"
                    : "text-muted-foreground hover:bg-secondary/60 hover:text-foreground"
                }`}
              >
                {tab.label}
              </button>
            ))}
          </div>
          <div className="flex items-center gap-1">
            {INVOLVEMENT_TABS.map((tab) => (
              <button
                key={tab.id}
                type="button"
                onClick={() => setInvolvement(tab.id)}
                className={`rounded px-2 py-0.5 text-[11px] transition-colors ${
                  involvement === tab.id
                    ? "bg-secondary font-medium text-foreground"
                    : "text-muted-foreground hover:bg-secondary/50 hover:text-foreground"
                }`}
              >
                {tab.label}
              </button>
            ))}
          </div>
        </div>
      </div>

      {providerNotice && (
        <div className="flex items-center gap-1.5 border-b border-border bg-warning/10 px-3 py-1.5 text-[11px] text-warning-foreground">
          <AlertCircle className="h-3.5 w-3.5 shrink-0" />
          <span className="truncate">{providerNotice}</span>
        </div>
      )}

      {error && (
        <div className="flex items-center gap-1.5 border-b border-border bg-destructive/10 px-3 py-2 text-xs text-destructive-foreground">
          <XCircle className="h-3.5 w-3.5 shrink-0" />
          <span className="flex-1 break-words">{error}</span>
        </div>
      )}

      {/* List */}
      <div className="flex-1 overflow-y-auto">
        {loading && entries.length === 0 ? (
          <div className="flex h-40 items-center justify-center gap-2 text-xs text-muted-foreground">
            <Loader2 className="h-4 w-4 animate-spin" />
            <span>Loading pull requests…</span>
          </div>
        ) : entries.length === 0 ? (
          <div className="flex h-48 flex-col items-center justify-center gap-1.5 px-6 text-center">
            <GitPullRequest className="h-6 w-6 text-muted-foreground/60" />
            <div className="text-xs font-medium text-foreground">No pull requests match</div>
            <div className="text-[11px] text-muted-foreground">
              Adjust filters or switch between current project and all projects.
            </div>
          </div>
        ) : (
          <div className="divide-y divide-border">
            {entries.map((entry) => {
              const key = entryKey(entry);
              const hydrated = statsByKey[key];
              const additions = hydrated ? hydrated.additions : entry.additions;
              const deletions = hydrated ? hydrated.deletions : entry.deletions;
              return (
                <button
                  key={key}
                  type="button"
                  onClick={() =>
                    onOpenPullRequest({
                      reference: {
                        projectId: entry.projectId,
                        host: entry.host,
                        repository: entry.repository,
                        number: entry.number,
                      },
                      url: entry.url,
                    })
                  }
                  className="flex w-full flex-col gap-1 px-3 py-2.5 text-left transition-colors hover:bg-muted/60"
                >
                  <div className="flex items-start gap-2">
                    <span className="mt-0.5 shrink-0">
                      {entry.state === "merged" ? (
                        <GitMerge className="h-3.5 w-3.5 text-[var(--merged)]" />
                      ) : entry.state === "closed" ? (
                        <GitPullRequestClosed className="h-3.5 w-3.5 text-destructive-foreground" />
                      ) : entry.isDraft ? (
                        <GitPullRequestDraft className="h-3.5 w-3.5 text-muted-foreground" />
                      ) : (
                        <GitPullRequest className="h-3.5 w-3.5 text-success-foreground" />
                      )}
                    </span>
                    <div className="min-w-0 flex-1">
                      <div className="flex items-baseline justify-between gap-2">
                        <span className="truncate text-[12.5px] font-medium text-foreground">
                          {entry.title}
                        </span>
                        <span className="shrink-0 text-[10.5px] text-muted-foreground">
                          {formatRelativeTime(entry.updatedAt)}
                        </span>
                      </div>
                      <div className="mt-0.5 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[11px] text-muted-foreground">
                        <span className="font-mono text-[10.5px]">
                          {entry.repository}#{entry.number}
                        </span>
                        {entry.author?.login && <span>@{entry.author.login}</span>}
                        {(additions > 0 || deletions > 0) && (
                          <span className="font-mono text-[10.5px] tabular-nums">
                            <span className="text-success-foreground">+{additions}</span>{" "}
                            <span className="text-destructive-foreground">-{deletions}</span>
                          </span>
                        )}
                        {entry.checksState === "passing" && (
                          <span className="inline-flex items-center gap-0.5 text-success-foreground">
                            <CheckCircle2 className="h-3 w-3" />
                          </span>
                        )}
                        {entry.checksState === "failing" && (
                          <span className="inline-flex items-center gap-0.5 text-destructive-foreground">
                            <XCircle className="h-3 w-3" />
                          </span>
                        )}
                        {entry.checksState === "pending" && (
                          <span className="inline-flex items-center gap-0.5 text-warning-foreground">
                            <Clock className="h-3 w-3" />
                          </span>
                        )}
                        {entry.reviewDecision === "approved" && (
                          <span className="rounded bg-success/15 px-1.5 py-0.2 text-[10px] text-success-foreground">
                            Approved
                          </span>
                        )}
                        {entry.reviewDecision === "changes-requested" && (
                          <span className="rounded bg-destructive/15 px-1.5 py-0.2 text-[10px] text-destructive-foreground">
                            Changes requested
                          </span>
                        )}
                        {entry.viewerReviewRequested && (
                          <span className="rounded bg-warning/15 px-1.5 py-0.2 text-[10px] text-warning-foreground">
                            Review requested
                          </span>
                        )}
                        {entry.mergeability === "conflicting" && (
                          <span className="rounded bg-destructive/15 px-1.5 py-0.2 text-[10px] text-destructive-foreground">
                            Conflicts
                          </span>
                        )}
                      </div>
                      {entry.labels.length > 0 && (
                        <div className="mt-1 flex flex-wrap gap-1">
                          {entry.labels.slice(0, 4).map((label) => (
                            <span
                              key={label.name}
                              className="rounded-full border border-border px-1.5 py-0.2 text-[10px] text-muted-foreground"
                              style={
                                label.color
                                  ? {
                                      borderColor: `#${label.color.replace(/^#/, "")}55`,
                                      backgroundColor: `#${label.color.replace(/^#/, "")}18`,
                                    }
                                  : undefined
                              }
                            >
                              {label.name}
                            </span>
                          ))}
                        </div>
                      )}
                    </div>
                  </div>
                </button>
              );
            })}
            {hasMore && (
              <div className="flex justify-center py-3">
                <button
                  type="button"
                  disabled={loadingMore}
                  onClick={() => void loadList(nextCursors)}
                  className="inline-flex items-center gap-1.5 rounded-md border border-border bg-secondary/50 px-3 py-1 text-xs text-foreground hover:bg-secondary disabled:opacity-50"
                >
                  {loadingMore && <Loader2 className="h-3 w-3 animate-spin" />}
                  <span>Load more</span>
                </button>
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
}
