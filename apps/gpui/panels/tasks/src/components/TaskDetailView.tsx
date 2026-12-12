// The Task detail view: breadcrumb bar, title, key-value metadata, line tabs (Brief, Subtasks,
// Agents), the Markdown brief, subtask rows and agent rows (native `panels/tasks/detail.rs`,
// `TaskDetail.tsx`).

import { type ReactNode, useMemo } from "react";
import Markdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import { type TasksError, tasksErrorNotice } from "@/lib/board";
import {
  type AgentRow,
  type StatusTone,
  type SubtaskLead,
  agentRowText,
  agentStateText,
  agentStateTone,
  agentsFor,
  subtaskLead,
  subtaskMetaText,
  subtaskRowMeta,
  subtaskStatusText,
  taskEnvironment,
  taskStatusText,
  taskUsage,
} from "@/lib/detail";
import { DASH, formatDiffCount } from "@/lib/format";
import type { Subtask, TaskAgent, TaskDetail, TaskMetrics, TasksDetailTab, TasksLiveStatus } from "@/types";
import { pullRequestPresentation, liveStatusLabel } from "./Board";
import { useElementSize } from "./Charts";
import { LoadingState, Tooltip } from "./chrome";
import { Icon, type IconName, ProviderMark } from "./Icon";

const DETAIL_PAD_X_PX = 18;
const NAV_HEIGHT_PX = 49;
const META_LABEL_WIDTH_PX = 120;
/** From this panel width the metadata moves into a sidebar beside the tabs. */
const WIDE_LAYOUT_MIN_PX = 760;
const SIDEBAR_WIDTH_PX = 280;

export interface DetailNavigation {
  taskId: number;
  subtaskId: number | null;
  tab: TasksDetailTab;
}

export interface AgentOpen {
  environmentId: string;
  threadId: string;
  /** The agent's assignment (its subtask's title, else the task's). */
  title: string;
  /** Its role and model, as the row shows them. */
  detail: string;
}

export interface TaskDetailViewProps {
  navigation: DetailNavigation;
  detail: TaskDetail | null;
  error: TasksError | null;
  listTitle: string | null;
  liveStatus: TasksLiveStatus;
  notice: string | null;
  expandedSubtasks: ReadonlySet<number>;
  onDismissNotice: () => void;
  onBack: () => void;
  onRetry: () => void;
  onOpenSubtask: (subtaskId: number | null, tab: TasksDetailTab | null) => void;
  onSetTab: (tab: TasksDetailTab) => void;
  onToggleSubtask: (subtaskId: number) => void;
  onOpenPullRequest: (url: string) => void;
  onOpenAgent: (open: AgentOpen) => void;
}

function parseHttpUrl(href: string | undefined): string | null {
  if (!href) return null;
  try {
    const parsed = new URL(href.trim());
    return parsed.protocol === "http:" || parsed.protocol === "https:" ? parsed.toString() : null;
  } catch {
    // Relative or malformed URLs never navigate the panel away from its bundle.
    return null;
  }
}

function toneColor(tone: StatusTone): string {
  switch (tone) {
    case "success":
      return "var(--success)";
    case "info":
      return "var(--info)";
    case "warning":
      return "var(--warning)";
    case "destructive":
      return "var(--destructive)";
    case "muted":
      return "color-mix(in srgb, var(--muted-foreground) 45%, transparent)";
  }
}

function MarkdownBrief({ source, onOpenLink }: { source: string; onOpenLink: (url: string) => void }) {
  const components = useMemo<Components>(
    () => ({
      a({ href, children }) {
        const safe = parseHttpUrl(href);
        if (!safe) return <span>{children}</span>;
        return (
          <a
            href={safe}
            onClick={(event) => {
              event.preventDefault();
              onOpenLink(safe);
            }}
          >
            {children}
          </a>
        );
      },
      img({ alt }) {
        return (
          <span className="rounded bg-shell-highlight px-1.5 py-0.5 text-xs text-muted-foreground">
            {alt?.trim() ? `[image: ${alt.trim()}]` : "[image]"}
          </span>
        );
      },
    }),
    [onOpenLink],
  );
  return (
    <div className="markdown-brief w-full min-w-0">
      <Markdown remarkPlugins={[remarkGfm]} components={components}>
        {source}
      </Markdown>
    </div>
  );
}

export function TaskDetailView(props: TaskDetailViewProps) {
  const { navigation, detail } = props;
  const title = detail?.title ?? props.listTitle;
  const subtask =
    detail && navigation.subtaskId !== null ? detail.subtasks.find((s) => s.id === navigation.subtaskId) ?? null : null;

  let body: ReactNode;
  if (detail) {
    body = <DetailBody {...props} detail={detail} subtask={subtask} />;
  } else if (props.error) {
    const notice = tasksErrorNotice(props.error);
    body = (
      <div className="flex min-h-0 w-full flex-1 flex-col items-center justify-center gap-3 p-6 text-center">
        <Icon name="unplug" size={20} className="text-muted-foreground" />
        <div className="flex flex-col items-center gap-1 text-ui">
          <div className="font-medium text-foreground">{notice.title}</div>
          <div className="max-w-[380px] text-muted-foreground">{props.error.message}</div>
        </div>
        <button
          type="button"
          onClick={props.onRetry}
          className="flex h-7 cursor-pointer items-center justify-center rounded-md border border-shell-divider-header bg-shell-control px-3 text-ui font-medium text-foreground hover:bg-shell-highlight"
        >
          Retry
        </button>
      </div>
    );
  } else {
    body = <LoadingState label="Loading task" />;
  }

  return (
    <div className="flex h-full min-h-0 w-full flex-1 flex-col overflow-hidden">
      <nav
        aria-label="Task breadcrumbs"
        className="flex w-full shrink-0 items-center gap-2 border-b border-shell-divider px-2 text-ui"
        style={{ height: NAV_HEIGHT_PX }}
      >
        <button
          type="button"
          onClick={props.onBack}
          className="flex h-8 shrink-0 cursor-pointer items-center gap-1 rounded-full border border-shell-divider bg-shell-control pr-2.5 pl-2 text-foreground hover:bg-shell-highlight"
        >
          <Icon name="chevron-left" size={16} className="text-muted-foreground" />
          Tasks
        </button>
        <span className="text-muted-foreground/60">/</span>
        {subtask ? (
          <>
            <button
              type="button"
              aria-label={title ?? "Task"}
              onClick={() => props.onOpenSubtask(null, null)}
              className="max-w-[45%] min-w-0 shrink cursor-pointer truncate text-muted-foreground hover:text-foreground"
            >
              #{navigation.taskId}
            </button>
            <span className="text-muted-foreground/60">/</span>
            <span className="min-w-0 truncate" style={{ color: "color-mix(in srgb, var(--foreground) 85%, transparent)" }}>
              {subtask.title}
            </span>
          </>
        ) : (
          <span className="min-w-0 truncate" style={{ color: "color-mix(in srgb, var(--foreground) 85%, transparent)" }}>
            #{navigation.taskId}
          </span>
        )}
        <span
          role="status"
          className="ml-auto shrink-0 pr-1"
          style={{ color: "color-mix(in srgb, var(--muted-foreground) 70%, transparent)" }}
        >
          {liveStatusLabel(props.liveStatus)}
        </span>
      </nav>
      {props.notice ? (
        <div className="m-1 flex items-center gap-2 rounded-lg bg-warning/10 px-3 py-2 text-ui text-warning">
          <Icon name="error-circle" size={16} />
          <span className="min-w-0 flex-1">{props.notice}</span>
          <button
            type="button"
            aria-label="Dismiss"
            onClick={props.onDismissNotice}
            className="flex size-6 cursor-pointer items-center justify-center rounded-full hover:bg-shell-highlight"
          >
            <Icon name="close" size={14} />
          </button>
        </div>
      ) : null}
      {body}
    </div>
  );
}

function DetailBody(props: TaskDetailViewProps & { detail: TaskDetail; subtask: Subtask | null }) {
  const { detail: task, subtask, navigation } = props;
  const [ref, size] = useElementSize<HTMLDivElement>();
  const wide = size.width >= WIDE_LAYOUT_MIN_PX;
  const tab: TasksDetailTab = subtask && navigation.tab === "subtasks" ? "brief" : navigation.tab;
  const agents = agentsFor(task, subtask?.id ?? null);
  const agentsCount = agents.current.length + agents.earlier.length;
  const titleText = subtask?.title ?? task.title;

  let tabBody: ReactNode;
  if (tab === "agents") tabBody = <AgentsList {...props} task={task} subtask={subtask} agents={agents} />;
  else if (tab === "subtasks" && !subtask) tabBody = <SubtasksList {...props} task={task} />;
  else tabBody = <Brief task={task} subtask={subtask} onOpenLink={props.onOpenPullRequest} />;

  const keyValues = subtask ? null : <KeyValues task={task} onOpenPullRequest={props.onOpenPullRequest} labelWidth={wide ? 96 : META_LABEL_WIDTH_PX} />;
  const tabsAndContent = (
    <>
      <TaskTabs task={task} isSubtask={subtask !== null} active={tab} agentsCount={agentsCount} onSelect={props.onSetTab} />
      <div className="w-full pt-[18px] pb-8" style={{ paddingInline: DETAIL_PAD_X_PX }}>
        {tabBody}
      </div>
    </>
  );

  return (
    <div ref={ref} role="region" aria-label="Task detail" className="flex min-h-0 w-full flex-1 flex-col overflow-hidden">
      {/* The title stays fixed under the breadcrumbs; only the content below it scrolls. */}
      <div className="w-full shrink-0 py-3.5" style={{ paddingInline: DETAIL_PAD_X_PX }}>
        <h1 className="m-0 text-[18px] leading-6 font-medium text-foreground [overflow-wrap:anywhere]">{titleText}</h1>
      </div>
      {wide && keyValues ? (
        <div className="flex min-h-0 w-full flex-1">
          <div className="min-h-0 min-w-0 flex-1 overflow-x-hidden overflow-y-auto">{tabsAndContent}</div>
          <aside
            aria-label="Task details"
            className="min-h-0 shrink-0 overflow-y-auto border-l border-shell-divider py-3"
            style={{ width: SIDEBAR_WIDTH_PX, paddingInline: 16 }}
          >
            {keyValues}
          </aside>
        </div>
      ) : (
        <div className="min-h-0 w-full flex-1 overflow-x-hidden overflow-y-auto">
          {keyValues ? (
            <div className="w-full py-4" style={{ paddingInline: DETAIL_PAD_X_PX }}>
              {keyValues}
            </div>
          ) : null}
          {tabsAndContent}
        </div>
      )}
    </div>
  );
}

function MetaRow({ icon, label, labelWidth, children }: { icon: IconName; label: string; labelWidth: number; children: ReactNode }) {
  return (
    <div className="flex min-h-7 w-full items-center gap-2 text-sm">
      <div className="flex shrink-0 items-center gap-1.5 text-muted-foreground" style={{ width: labelWidth }}>
        <Icon name={icon} size={14} />
        <span className="truncate">{label}</span>
      </div>
      <div className="flex min-w-0 flex-1 items-center gap-1.5 text-foreground">{children}</div>
    </div>
  );
}

function DiffStat({ added, deleted }: { added: number; deleted: number }) {
  return (
    <span className="flex shrink-0 items-baseline gap-1 tabular-nums">
      <span className="text-diff-added">+{formatDiffCount(added)}</span>
      <span className="text-diff-removed">-{formatDiffCount(deleted)}</span>
    </span>
  );
}

function KeyValues({
  task,
  labelWidth,
  onOpenPullRequest,
}: {
  task: TaskDetail;
  labelWidth: number;
  onOpenPullRequest: (url: string) => void;
}) {
  const environment = taskEnvironment(task);
  const usage = taskUsage(task.metrics);
  const envState: [string, boolean] | null =
    environment === "disposed"
      ? ["removed", true]
      : environment === "stopped"
        ? ["asleep", false]
        : environment === "unreachable"
          ? ["offline", true]
          : null;
  const workspace = task.workspace;
  const suffix = [workspace?.node?.name ? `on ${workspace.node.name}` : null, envState?.[0] ?? null].filter(Boolean).join(" · ");
  const pr = task.pull_request ?? null;
  const prLook = pr ? pullRequestPresentation(pr.state) : null;
  const prLabel = pr?.state === "open" ? "Open" : pr?.state === "merged" ? "Merged" : pr?.state === "closed" ? "Closed" : "Pull request";
  return (
    <div className="flex w-full flex-col gap-1.5">
      <MetaRow icon="circle" label="Status" labelWidth={labelWidth}>
        <span className="truncate">{taskStatusText(task.status)}</span>
      </MetaRow>
      <MetaRow icon="server" label="Workspace" labelWidth={labelWidth}>
        {workspace ? (
          <>
            <span className="min-w-0 truncate">{workspace.name}</span>
            {suffix ? (
              <span className={`shrink-0 ${envState?.[1] ? "text-destructive-foreground" : "text-muted-foreground"}`}>{suffix}</span>
            ) : null}
          </>
        ) : (
          <span className="text-muted-foreground">{environment === "not_started" ? "No workspace yet" : "Removed"}</span>
        )}
      </MetaRow>
      {workspace?.branch ? (
        <MetaRow icon="branch" label="Branch" labelWidth={labelWidth}>
          <span className="min-w-0 truncate text-muted-foreground">{workspace.branch}</span>
        </MetaRow>
      ) : null}
      {pr && prLook ? (
        <MetaRow icon="pull-request" label="Pull request" labelWidth={labelWidth}>
          <button
            type="button"
            aria-label="Linked pull request"
            onClick={() => onOpenPullRequest(pr.url)}
            className="-ml-1 flex min-w-0 cursor-pointer items-center gap-1.5 rounded px-1 hover:bg-shell-highlight"
          >
            <Icon name={prLook.icon} size={14} style={{ color: prLook.color }} />
            <span className="min-w-0 truncate">{prLabel}</span>
            <span className="shrink-0 text-muted-foreground tabular-nums">#{pr.number}</span>
          </button>
        </MetaRow>
      ) : null}
      <MetaRow icon="usage" label="Usage" labelWidth={labelWidth}>
        <Tooltip text={usage.description} maxWidth={320}>
          <span className="min-w-0 truncate tabular-nums">{usage.text}</span>
        </Tooltip>
      </MetaRow>
      <MetaRow icon="file-diff" label="Changes" labelWidth={labelWidth}>
        {usage.lines === null ? (
          <span className="text-muted-foreground">Not reported yet</span>
        ) : usage.lines[0] === 0 && usage.lines[1] === 0 ? (
          <span className="text-muted-foreground">No changes</span>
        ) : (
          <DiffStat added={usage.lines[0]} deleted={usage.lines[1]} />
        )}
      </MetaRow>
    </div>
  );
}

function TaskTabs({
  task,
  isSubtask,
  active,
  agentsCount,
  onSelect,
}: {
  task: TaskDetail;
  isSubtask: boolean;
  active: TasksDetailTab;
  agentsCount: number;
  onSelect: (tab: TasksDetailTab) => void;
}) {
  const done = task.subtasks.filter((s) => s.status === "completed").length;
  const tabs: Array<{ id: TasksDetailTab; label: string; count: string | null }> = [
    { id: "brief", label: "Brief", count: null },
    ...(isSubtask ? [] : [{ id: "subtasks" as const, label: "Subtasks", count: `${done}/${task.subtasks.length}` }]),
    { id: "agents", label: "Agents", count: String(agentsCount) },
  ];
  return (
    <div role="tablist" className="flex w-full shrink-0 items-center gap-5 border-b border-shell-divider" style={{ paddingInline: DETAIL_PAD_X_PX }}>
      {tabs.map((tab) => {
        const selected = tab.id === active;
        return (
          <button
            key={tab.id}
            type="button"
            role="tab"
            aria-selected={selected}
            onClick={() => onSelect(tab.id)}
            className={`relative flex h-12 cursor-pointer items-center gap-1.5 text-sm font-medium ${
              tab.id === "brief" ? "pr-0.5" : "px-0.5"
            } ${selected ? "text-foreground" : "text-muted-foreground hover:text-foreground/85"}`}
          >
            {tab.label}
            {tab.count !== null ? <span className="font-normal text-muted-foreground tabular-nums">{tab.count}</span> : null}
            {selected ? (
              <span className="absolute right-0 -bottom-px left-0 h-0.5" style={{ background: "color-mix(in srgb, var(--foreground) 80%, transparent)" }} />
            ) : null}
          </button>
        );
      })}
    </div>
  );
}

function Deliverables({ subtask }: { subtask: Subtask }) {
  if (subtask.deliverables.length === 0) return null;
  return (
    <section className="flex flex-col gap-1">
      <h3 className="m-0 text-sm font-medium text-foreground">Deliverables</h3>
      <ul className="m-0 flex list-none flex-col gap-1 pl-4">
        {subtask.deliverables.map((item) => (
          <li key={item.id} className="flex items-start gap-2 text-sm" style={{ color: "color-mix(in srgb, var(--foreground) 85%, transparent)" }}>
            <span className="text-muted-foreground">•</span>
            <span className="min-w-0 flex-1">{item.description}</span>
          </li>
        ))}
      </ul>
    </section>
  );
}

function Brief({ task, subtask, onOpenLink }: { task: TaskDetail; subtask: Subtask | null; onOpenLink: (url: string) => void }) {
  const attention = subtask?.attention ?? task.attention ?? null;
  const attentionText =
    attention && attention.kind !== "observation" ? attention.question || attention.reason || null : null;
  const warn = attention?.kind === "question" || attention?.kind === "direction";
  const brief = subtask ? subtask.brief : task.brief;
  return (
    <div className="flex w-full flex-col gap-5">
      {subtask ? <SubtaskSummary task={task} subtask={subtask} /> : null}
      {attentionText ? (
        <p
          className={`m-0 rounded-lg px-3 py-2 text-ui ${
            warn ? "bg-warning/10 text-warning-foreground" : "bg-destructive/10 text-destructive-foreground"
          }`}
        >
          {attentionText}
        </p>
      ) : null}
      {brief?.trim() ? (
        <div className={subtask ? "mt-2.5" : undefined}>
          <MarkdownBrief source={brief} onOpenLink={onOpenLink} />
        </div>
      ) : (
        <p className="m-0 text-ui text-muted-foreground">No brief.</p>
      )}
      {subtask ? <Deliverables subtask={subtask} /> : null}
    </div>
  );
}

function SubtaskDiff({ metrics }: { metrics: TaskMetrics | null | undefined }) {
  const added = metrics?.lines_added;
  const deleted = metrics?.lines_deleted;
  if (typeof added !== "number" || typeof deleted !== "number") {
    return <span className="text-muted-foreground/50">{DASH}</span>;
  }
  if (added === 0 && deleted === 0) return <span className="text-muted-foreground">No changes</span>;
  return <DiffStat added={added} deleted={deleted} />;
}

function SubtaskSummary({ task, subtask }: { task: TaskDetail; subtask: Subtask }) {
  return (
    <div className="flex w-full flex-col gap-1 text-ui">
      <div className="flex min-h-7 w-full items-center gap-2">
        <LeadIcon lead={subtaskLead(task, subtask)} />
        <span className="min-w-0 flex-1 truncate font-medium" style={{ color: "color-mix(in srgb, var(--foreground) 90%, transparent)" }}>
          {subtaskStatusText(subtask, task)}
        </span>
        <span className="shrink-0 text-muted-foreground tabular-nums">
          {subtask.position} of {task.subtasks.length}
        </span>
      </div>
      <div className="flex min-h-7 w-full items-center gap-2 text-muted-foreground">
        <Icon name="usage" size={14} />
        <span className="min-w-0 flex-1 truncate tabular-nums">{subtaskMetaText(subtask.metrics)}</span>
        <span className="shrink-0">
          <SubtaskDiff metrics={subtask.metrics} />
        </span>
      </div>
    </div>
  );
}

function AgentIcon({ agent, tone }: { agent: TaskAgent; tone: StatusTone }) {
  return (
    <span className="relative flex size-4 shrink-0 items-center justify-center">
      <ProviderMark provider={agent.provider ?? agent.model} size={14} color="var(--muted-foreground)" />
      <span
        aria-hidden
        className="absolute size-2 rounded-full"
        style={{ right: -3, bottom: -3, background: toneColor(tone), border: "1.5px solid var(--background)" }}
      />
    </span>
  );
}

function LeadIcon({ lead }: { lead: SubtaskLead }) {
  switch (lead.kind) {
    case "agent":
      return <AgentIcon agent={lead.agent} tone={lead.tone} />;
    case "done":
      return <Icon name="check" size={16} className="text-muted-foreground" />;
    case "not_started":
      return <Icon name="circle" size={16} style={{ color: "color-mix(in srgb, var(--muted-foreground) 40%, transparent)" }} />;
    case "state":
      switch (lead.tone) {
        case "success":
          return <Icon name="check" size={16} className="text-muted-foreground" />;
        case "info":
          return <Icon name="circle-dashed" size={16} className="text-info-foreground" />;
        case "warning":
          return <Icon name="error-circle" size={16} className="text-warning-foreground" />;
        case "destructive":
          return <Icon name="close" size={16} className="text-destructive-foreground" />;
        case "muted":
          return <Icon name="circle" size={16} className="text-muted-foreground" />;
      }
  }
}

function SubtasksList(props: TaskDetailViewProps & { task: TaskDetail }) {
  const { task } = props;
  if (task.subtasks.length === 0) return <p className="m-0 text-ui text-muted-foreground">No subtasks yet.</p>;
  return (
    <ul role="list" className="m-0 flex w-full list-none flex-col p-0">
      {task.subtasks.map((subtask, index) => {
        const lead = subtaskLead(task, subtask);
        const expanded = props.expandedSubtasks.has(subtask.id);
        const done = subtask.status === "completed";
        const added = subtask.metrics?.lines_added;
        const deleted = subtask.metrics?.lines_deleted;
        return (
          <li key={subtask.id} className="flex w-full flex-col">
            <div
              role="button"
              tabIndex={0}
              aria-expanded={expanded}
              onClick={() => props.onToggleSubtask(subtask.id)}
              onKeyDown={(event) => {
                if (event.key === "Enter" || event.key === " ") {
                  event.preventDefault();
                  props.onToggleSubtask(subtask.id);
                }
              }}
              className={`flex min-h-[46px] w-full cursor-pointer items-start gap-2 pb-2 ${index === 0 ? "" : "pt-2"}`}
            >
              {lead.kind === "agent" ? (
                <button
                  type="button"
                  aria-label="Open agents"
                  onClick={(event) => {
                    event.stopPropagation();
                    props.onOpenSubtask(subtask.id, "agents");
                  }}
                  className="flex h-[21px] w-[18px] shrink-0 cursor-pointer items-center justify-center rounded hover:bg-shell-highlight"
                >
                  <LeadIcon lead={lead} />
                </button>
              ) : (
                <span className="flex h-[21px] w-[18px] shrink-0 items-center justify-center">
                  <LeadIcon lead={lead} />
                </span>
              )}
              <div className="flex min-w-0 flex-1 flex-col">
                <div className="flex w-full items-start gap-2">
                  <span className="min-w-0 flex-1 text-sm leading-[21px] font-medium text-foreground [overflow-wrap:anywhere]">
                    {subtask.title}
                  </span>
                  {done && typeof added === "number" && typeof deleted === "number" ? (
                    <span className="text-ui leading-[21px]">
                      <DiffStat added={added} deleted={deleted} />
                    </span>
                  ) : null}
                </div>
                <div className="text-ui leading-[19px] text-muted-foreground tabular-nums">{subtaskRowMeta(subtask, task)}</div>
              </div>
            </div>
            {expanded ? (
              <div role="group" aria-label="Subtask preview" className="flex flex-col gap-2 pt-[3px] pb-2.5 pl-[26px]">
                {subtask.brief.trim() ? <MarkdownBrief source={subtask.brief} onOpenLink={props.onOpenPullRequest} /> : null}
                <Deliverables subtask={subtask} />
                <button
                  type="button"
                  onClick={() => props.onOpenSubtask(subtask.id, null)}
                  className="flex cursor-pointer items-center gap-1 self-start text-ui text-muted-foreground hover:text-foreground"
                >
                  Open subtask
                  <Icon name="chevron-right" size={14} />
                </button>
              </div>
            ) : null}
          </li>
        );
      })}
    </ul>
  );
}

function AgentState({ agent }: { agent: TaskAgent }) {
  if (agent.needs_input === true || agent.state === "asking_for_input") {
    return (
      <span className="flex shrink-0 items-center gap-1 text-ui font-medium text-warning-foreground">
        <Icon name="question" size={14} />
        Input
      </span>
    );
  }
  if (agent.state === "working") {
    return (
      <span aria-label="Working" className="flex shrink-0 items-center text-info-foreground">
        <Icon name="circle-dashed" size={14} />
      </span>
    );
  }
  return (
    <span className={`shrink-0 text-ui ${agent.state === "failed" ? "text-destructive-foreground" : "text-muted-foreground"}`}>
      {agentStateText(agent)}
    </span>
  );
}

function AgentRowView({
  task,
  subtask,
  row,
  first,
  onOpenAgent,
}: {
  task: TaskDetail;
  subtask: Subtask | null;
  row: AgentRow;
  first: boolean;
  onOpenAgent: (open: AgentOpen) => void;
}) {
  const { title, detail } = agentRowText(task, subtask, row);
  const conversation = row.conversation;
  const content = (
    <>
      <span className="mt-0.5">
        <AgentIcon agent={row.agent} tone={agentStateTone(row.agent)} />
      </span>
      <span className="flex min-w-0 flex-1 flex-col text-left">
        <span className="text-sm leading-[21px] font-medium text-foreground [overflow-wrap:anywhere]">{title}</span>
        {detail ? <span className="truncate text-ui leading-[19px] text-muted-foreground">{detail}</span> : null}
      </span>
      <AgentState agent={row.agent} />
    </>
  );
  const className = `flex min-h-[46px] w-full items-start gap-2 rounded-lg pb-2 ${first ? "" : "pt-2"}`;
  if (!conversation) {
    return <li className={className}>{content}</li>;
  }
  return (
    <li className="w-full">
      <button
        type="button"
        onClick={() =>
          onOpenAgent({ environmentId: conversation.environment_id, threadId: conversation.thread_id, title, detail })
        }
        className={`${className} cursor-pointer hover:bg-shell-highlight`}
      >
        {content}
      </button>
    </li>
  );
}

function AgentsList(
  props: TaskDetailViewProps & { task: TaskDetail; subtask: Subtask | null; agents: ReturnType<typeof agentsFor> },
) {
  const { task, subtask, agents } = props;
  return (
    <div className="flex w-full flex-col gap-6">
      {agents.current.length === 0 ? (
        <p className="m-0 text-ui text-muted-foreground">No agent has started.</p>
      ) : (
        <ul className="m-0 flex w-full list-none flex-col p-0">
          {agents.current.map((row, index) => (
            <AgentRowView key={row.agent.id} task={task} subtask={subtask} row={row} first={index === 0} onOpenAgent={props.onOpenAgent} />
          ))}
        </ul>
      )}
      {agents.earlier.length > 0 ? (
        <section className="flex flex-col gap-2">
          <h3 className="m-0 text-sm font-medium text-muted-foreground">Earlier attempts</h3>
          <ul className="m-0 flex w-full list-none flex-col p-0">
            {agents.earlier.map((row) => (
              <AgentRowView key={row.agent.id} task={task} subtask={subtask} row={row} first={false} onOpenAgent={props.onOpenAgent} />
            ))}
          </ul>
        </section>
      ) : null}
    </div>
  );
}
