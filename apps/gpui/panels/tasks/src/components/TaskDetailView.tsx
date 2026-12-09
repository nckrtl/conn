import {
  AlertTriangle,
  Bot,
  CheckCircle2,
  ChevronDown,
  ChevronLeft,
  ChevronRight,
  Circle,
  CircleDashed,
  Clock,
  GitBranch,
  GitMerge,
  GitPullRequest,
  GitPullRequestClosed,
  HelpCircle,
  Loader2,
  Server,
  XCircle,
} from "lucide-react";
import { useMemo, useState } from "react";
import Markdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import { formatDuration, formatRelativeTime, formatTokens } from "@/lib/tasks";
import type { SubtaskStatus, TaskAgent, TaskDetail } from "@/types";

function parseHttpUrl(href: string | undefined): string | null {
  if (!href) return null;
  const trimmed = href.trim();
  if (!trimmed) return null;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol === "http:" || parsed.protocol === "https:") {
      return parsed.toString();
    }
  } catch {
    // Reject relative or malformed URLs so CEF never navigates away from the panel bundle.
  }
  return null;
}

function SubtaskIcon({ status }: { status: SubtaskStatus }) {
  switch (status) {
    case "completed":
      return <CheckCircle2 className="h-3.5 w-3.5 text-success shrink-0" />;
    case "running":
    case "reviewing":
      return <Loader2 className="h-3.5 w-3.5 text-info-foreground animate-spin shrink-0" />;
    case "failed":
      return <XCircle className="h-3.5 w-3.5 text-destructive shrink-0" />;
    case "cancelled":
      return <CircleDashed className="h-3.5 w-3.5 text-muted-foreground shrink-0" />;
    default:
      return <Circle className="h-3.5 w-3.5 text-muted-foreground shrink-0" />;
  }
}

export function TaskDetailView({
  detail,
  loading,
  error,
  nowMs,
  onBack,
  onRetry,
  onOpenPullRequest,
  onOpenAgent,
}: {
  detail: TaskDetail | null;
  loading: boolean;
  error: string | null;
  nowMs: number;
  onBack: () => void;
  onRetry: () => void;
  onOpenPullRequest: (url: string) => void;
  onOpenAgent: (taskId: number, taskTitle: string, agent: TaskAgent) => void;
}) {
  const [tab, setTab] = useState<"overview" | "subtasks" | "agents">("overview");
  const [expandedSubtasks, setExpandedSubtasks] = useState<Record<number, boolean>>({});
  const markdownComponents = useMemo<Components>(
    () => ({
      a({ href, children }) {
        const safeUrl = parseHttpUrl(href);
        if (!safeUrl) {
          return <span>{children}</span>;
        }
        return (
          <a
            href={safeUrl}
            onClick={(e) => {
              e.preventDefault();
              onOpenPullRequest(safeUrl);
            }}
            className="underline decoration-muted-foreground/60 underline-offset-2 text-primary hover:opacity-80 cursor-pointer"
          >
            {children}
          </a>
        );
      },
      img({ alt }) {
        return (
          <span className="inline-block rounded bg-secondary px-1.5 py-0.5 text-[11px] text-muted-foreground">
            {alt?.trim() ? `[image: ${alt.trim()}]` : "[image]"}
          </span>
        );
      },
    }),
    [onOpenPullRequest],
  );

  return (
    <div className="flex h-full flex-col overflow-hidden bg-background text-foreground">
      {/* Breadcrumb bar */}
      <div className="flex h-11 items-center gap-2 border-b border-border px-2.5 shrink-0">
        <button
          type="button"
          onClick={onBack}
          className="inline-flex h-7 items-center gap-1 rounded-full border border-border bg-shell-control pl-2 pr-2.5 text-xs font-medium text-foreground hover:bg-accent"
        >
          <ChevronLeft className="h-3.5 w-3.5 text-muted-foreground" />
          Tasks
        </button>
        {detail && (
          <>
            <span className="text-muted-foreground/60">/</span>
            <span className="font-mono text-xs text-muted-foreground">#{detail.id}</span>
            <span className="truncate text-xs font-medium text-foreground">{detail.title}</span>
          </>
        )}
      </div>

      {loading && !detail && (
        <div className="flex flex-1 items-center justify-center gap-2 text-xs text-muted-foreground">
          <Loader2 className="h-4 w-4 animate-spin" />
          Loading task…
        </div>
      )}

      {error && !detail && (
        <div className="flex flex-1 flex-col items-center justify-center gap-2 px-6 text-center">
          <AlertTriangle className="h-5 w-5 text-warning" />
          <div className="text-xs text-muted-foreground max-w-xs">{error}</div>
          <button
            type="button"
            onClick={onRetry}
            className="rounded-md border border-border bg-shell-control px-3 py-1 text-xs font-medium hover:bg-accent"
          >
            Retry
          </button>
        </div>
      )}

      {detail && (
        <div className="flex flex-1 flex-col overflow-hidden">
          {/* Header summary */}
          <div className="border-b border-border px-4 py-3 shrink-0">
            <div className="flex items-start justify-between gap-2">
              <div className="min-w-0">
                <div className="text-[15px] font-semibold leading-snug text-foreground">
                  {detail.title}
                </div>
                <div className="mt-1 flex flex-wrap items-center gap-x-2.5 gap-y-1 text-xs text-muted-foreground">
                  <span className="rounded bg-secondary px-1.5 py-0.5 font-medium text-foreground">
                    {detail.project.name}
                  </span>
                  <span className="capitalize">{detail.status.replace(/_/g, " ")}</span>
                  {detail.workspace?.node?.name && (
                    <span className="inline-flex items-center gap-1">
                      <Server className="h-3 w-3" />
                      {detail.workspace.node.name}
                    </span>
                  )}
                  {detail.workspace?.branch && (
                    <span className="inline-flex items-center gap-1 font-mono text-[11px]">
                      <GitBranch className="h-3 w-3" />
                      {detail.workspace.branch}
                    </span>
                  )}
                  {detail.pull_request && (
                    <button
                      type="button"
                      onClick={() => onOpenPullRequest(detail.pull_request!.url)}
                      className="inline-flex items-center gap-1 rounded bg-secondary px-1.5 py-0.5 font-mono text-[11px] text-foreground hover:bg-accent"
                    >
                      {detail.pull_request.state === "merged" ? (
                        <GitMerge className="h-3 w-3" style={{ color: "var(--merged)" }} />
                      ) : detail.pull_request.state === "closed" ? (
                        <GitPullRequestClosed className="h-3 w-3 text-destructive" />
                      ) : (
                        <GitPullRequest className="h-3 w-3 text-success" />
                      )}
                      #{detail.pull_request.number}
                    </button>
                  )}
                </div>
              </div>
            </div>

            {detail.attention && (
              <div className="mt-2.5 flex items-start gap-2 rounded-lg border border-warning/40 bg-warning/10 px-2.5 py-2 text-xs text-warning-foreground">
                {detail.attention.kind === "question" ? (
                  <HelpCircle className="h-4 w-4 shrink-0 mt-0.5" />
                ) : (
                  <AlertTriangle className="h-4 w-4 shrink-0 mt-0.5" />
                )}
                <div className="min-w-0">
                  {detail.attention.question || detail.attention.reason || "Attention needed"}
                </div>
              </div>
            )}

            {/* Metrics strip */}
            {detail.metrics && (
              <div className="mt-2.5 flex flex-wrap items-center gap-3 text-xs text-muted-foreground tabular-nums">
                {detail.metrics.duration_ms != null && (
                  <span className="inline-flex items-center gap-1">
                    <Clock className="h-3 w-3" />
                    {formatDuration(detail.metrics.duration_ms)}
                  </span>
                )}
                {detail.metrics.tokens != null && (
                  <span>{formatTokens(detail.metrics.tokens)} tokens</span>
                )}
                {(detail.metrics.lines_added != null || detail.metrics.lines_deleted != null) && (
                  <span className="font-mono text-[11px]">
                    <span className="text-success">+{Math.round(detail.metrics.lines_added ?? 0)}</span>{" "}
                    <span className="text-destructive">-{Math.round(detail.metrics.lines_deleted ?? 0)}</span>
                  </span>
                )}
              </div>
            )}

            {/* Tabs */}
            <div className="mt-3 flex items-center gap-1">
              {(
                [
                  ["overview", "Brief"],
                  ["subtasks", `Subtasks (${detail.subtasks.length})`],
                  ["agents", `Agents (${detail.agents.length})`],
                ] as const
              ).map(([id, label]) => (
                <button
                  key={id}
                  type="button"
                  onClick={() => setTab(id)}
                  className={`rounded-md px-2.5 py-1 text-xs font-medium transition-colors ${
                    tab === id
                      ? "bg-secondary text-foreground"
                      : "text-muted-foreground hover:bg-muted hover:text-foreground"
                  }`}
                >
                  {label}
                </button>
              ))}
            </div>
          </div>

          {/* Tab content */}
          <div className="flex-1 overflow-y-auto px-4 py-3">
            {tab === "overview" && (
              <div className="markdown-brief text-[13px] text-foreground/90">
                {detail.brief?.trim() ? (
                  <Markdown remarkPlugins={[remarkGfm]} components={markdownComponents}>
                    {detail.brief}
                  </Markdown>
                ) : (
                  <span className="text-xs text-muted-foreground">No brief provided.</span>
                )}
              </div>
            )}

            {tab === "subtasks" && (
              <div className="flex flex-col gap-1.5">
                {detail.subtasks.length === 0 && (
                  <div className="py-6 text-center text-xs text-muted-foreground">
                    No subtasks on this task.
                  </div>
                )}
                {detail.subtasks.map((sub) => {
                  const isOpen = Boolean(expandedSubtasks[sub.id]);
                  return (
                    <div key={sub.id} className="rounded-lg border border-border bg-card">
                      <button
                        type="button"
                        onClick={() =>
                          setExpandedSubtasks((prev) => ({ ...prev, [sub.id]: !isOpen }))
                        }
                        className="flex w-full items-center gap-2 px-3 py-2 text-left hover:bg-muted/50"
                      >
                        {isOpen ? (
                          <ChevronDown className="h-3.5 w-3.5 text-muted-foreground shrink-0" />
                        ) : (
                          <ChevronRight className="h-3.5 w-3.5 text-muted-foreground shrink-0" />
                        )}
                        <SubtaskIcon status={sub.status} />
                        <span className="truncate flex-1 text-xs font-medium text-foreground">
                          {sub.position}. {sub.title}
                        </span>
                        {sub.metrics?.tokens != null && (
                          <span className="font-mono text-[11px] text-muted-foreground">
                            {formatTokens(sub.metrics.tokens)}
                          </span>
                        )}
                      </button>
                      {isOpen && (
                        <div className="border-t border-border px-3 py-2.5 text-xs text-foreground/90">
                          {sub.brief && (
                            <div className="markdown-brief">
                              <Markdown remarkPlugins={[remarkGfm]} components={markdownComponents}>
                                {sub.brief}
                              </Markdown>
                            </div>
                          )}
                          {Array.isArray(sub.deliverables) && sub.deliverables.length > 0 && (
                            <div className="mt-2 pt-2 border-t border-border/60">
                              <div className="text-[11px] font-medium text-muted-foreground mb-1">
                                Deliverables
                              </div>
                              <ul className="space-y-1">
                                {sub.deliverables.map((d) => (
                                  <li key={d.id} className="flex items-start gap-1.5">
                                    <span className="rounded bg-secondary px-1 py-0.5 text-[10px] font-mono text-muted-foreground">
                                      {d.type}
                                    </span>
                                    <span>{d.description}</span>
                                  </li>
                                ))}
                              </ul>
                            </div>
                          )}
                        </div>
                      )}
                    </div>
                  );
                })}
              </div>
            )}

            {tab === "agents" && (
              <div className="flex flex-col gap-1.5">
                {detail.agents.length === 0 && (
                  <div className="py-6 text-center text-xs text-muted-foreground">
                    No agents have run on this task yet.
                  </div>
                )}
                {detail.agents.map((agent) => {
                  const canOpen = Boolean(agent.conn?.environment_id && agent.conn?.thread_id);
                  const age = formatRelativeTime(agent.observed_at ?? agent.created_at, nowMs);
                  const modelParts = [agent.provider, agent.model, agent.effort]
                    .filter(Boolean)
                    .join(" · ");
                  return (
                    <button
                      key={agent.id}
                      type="button"
                      disabled={!canOpen}
                      onClick={() => canOpen && onOpenAgent(detail.id, detail.title, agent)}
                      className={`flex items-center justify-between gap-2 rounded-lg border border-border bg-card px-3 py-2 text-left transition-colors ${
                        canOpen
                          ? "cursor-pointer hover:bg-muted/70 hover:border-ring/50"
                          : "opacity-60 cursor-default"
                      }`}
                    >
                      <div className="flex items-center gap-2 min-w-0">
                        <Bot className="h-4 w-4 text-muted-foreground shrink-0" />
                        <div className="min-w-0">
                          <div className="flex items-center gap-1.5">
                            <span className="capitalize text-xs font-medium text-foreground">
                              {agent.role}
                            </span>
                            {agent.attempt && agent.attempt > 1 && (
                              <span className="text-[11px] text-muted-foreground">
                                Attempt #{agent.attempt}
                              </span>
                            )}
                            {agent.needs_input && (
                              <span className="rounded bg-warning/15 px-1.5 py-0.5 text-[10px] text-warning">
                                Needs input
                              </span>
                            )}
                          </div>
                          {modelParts && (
                            <div className="truncate text-[11px] text-muted-foreground">
                              {modelParts}
                            </div>
                          )}
                        </div>
                      </div>
                      <div className="flex items-center gap-2 shrink-0 text-[11px] text-muted-foreground">
                        {agent.state && <span className="capitalize">{agent.state.replace(/_/g, " ")}</span>}
                        {age && <span>{age}</span>}
                        {canOpen && <ChevronRight className="h-3.5 w-3.5" />}
                      </div>
                    </button>
                  );
                })}
              </div>
            )}
          </div>
        </div>
      )}
    </div>
  );
}
