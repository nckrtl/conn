// Task detail: status text and tones, the subtask lead, the Agents tab and usage text.
// Port of the native `conn-orbit/src/detail.rs`.

import type { Subtask, TaskAgent, TaskDetail, TaskMetrics, TaskStatus } from "@/types";
import { DASH, formatDuration, formatTokens, localeNumber } from "./format";

export type StatusTone = "success" | "info" | "warning" | "destructive" | "muted";
export type ImplementerMode = "per_subtask" | "shared" | "task";

/** The task status as the detail header names it. */
export function taskStatusText(status: TaskStatus): string {
  switch (status) {
    case "backlog":
      return "Backlog";
    case "todo":
      return "To do";
    case "reserved":
      return "Starting";
    case "running":
      return "In progress";
    case "reviewing":
      return "In review";
    case "settling":
      return "Settling";
    case "waiting_for_review":
      return "Waiting for review";
    case "completed":
      return "Done";
    case "failed":
      return "Failed";
    case "cancelled":
      return "Cancelled";
    default:
      return "Unknown state";
  }
}

/** A missing, null or unknown mode reads as `task`: one agent for the whole task. */
export function implementerMode(task: TaskDetail): ImplementerMode {
  const mode = task.execution?.implementer_mode;
  return mode === "per_subtask" || mode === "shared" ? mode : "task";
}

function agentRole(agent: TaskAgent): "implementer" | "reviewer" | "unknown" {
  return agent.role === "implementer" || agent.role === "reviewer" ? agent.role : "unknown";
}

function agentSubtaskIds(agent: TaskAgent): number[] {
  return Array.isArray(agent.subtask_ids) ? agent.subtask_ids : [];
}

function agentAttempt(agent: TaskAgent): number {
  return typeof agent.attempt === "number" && agent.attempt >= 1 ? agent.attempt : 1;
}

function asksForInput(agent: TaskAgent): boolean {
  return agent.needs_input === true || agent.state === "asking_for_input";
}

/** The implementer that works on every subtask when Orbit runs a task with one shared agent. */
export function sharedImplementer(task: TaskDetail): TaskAgent | null {
  if (implementerMode(task) !== "shared") return null;
  return task.agents.find((agent) => agentRole(agent) === "implementer" && agent.current === true) ?? null;
}

function currentImplementer(task: TaskDetail, subtask: Subtask): TaskAgent | null {
  const byId =
    subtask.current_implementer_agent_id != null
      ? task.agents.find((agent) => agent.id === subtask.current_implementer_agent_id)
      : undefined;
  if (byId) return byId;
  for (let i = task.agents.length - 1; i >= 0; i--) {
    const agent = task.agents[i]!;
    if (agentRole(agent) === "implementer" && agent.current === true && agentSubtaskIds(agent).includes(subtask.id)) {
      return agent;
    }
  }
  return null;
}

function waitsForInput(subtask: Subtask, implementer: TaskAgent | null): boolean {
  return subtask.attention?.kind === "question" || (implementer !== null && asksForInput(implementer));
}

export function subtaskStatusText(subtask: Subtask, task: TaskDetail): string {
  const implementer =
    implementerMode(task) === "shared" ? sharedImplementer(task) : currentImplementer(task, subtask);
  if (waitsForInput(subtask, implementer)) return "Needs input";
  if (task.status === "waiting_for_review" && subtask.status === "reviewing") return "Waiting for review";
  switch (subtask.status) {
    case "todo":
      return "Not started";
    case "reserved":
      return "Starting";
    case "running":
      return "In progress";
    case "reviewing":
      return "In review";
    case "completed":
      return "Done";
    case "failed":
      return "Failed";
    case "cancelled":
      return "Cancelled";
    default:
      return "Unknown state";
  }
}

function started(subtask: Subtask): boolean {
  return subtask.status !== "todo" && subtask.status !== "reserved";
}

/** Green done, blue in progress, amber waiting on a person, red failure. */
function subtaskTone(task: TaskDetail, subtask: Subtask, implementer: TaskAgent | null): StatusTone {
  if (task.status === "waiting_for_review" && subtask.status === "reviewing") return "warning";
  if (waitsForInput(subtask, implementer)) return "warning";
  switch (subtask.status) {
    case "completed":
      return "success";
    case "running":
    case "reviewing":
      return "info";
    case "failed":
      return "destructive";
    default:
      return "muted";
  }
}

/**
 * What leads a subtask row. Per subtask, a started subtask shows its implementer with the
 * subtask's state as the dot. Shared, only the subtask the agent is on shows it. Unstarted keeps
 * a ring.
 */
export type SubtaskLead =
  | { kind: "agent"; agent: TaskAgent; tone: StatusTone }
  | { kind: "state"; tone: StatusTone }
  | { kind: "done" }
  | { kind: "not_started" };

export function subtaskLead(task: TaskDetail, subtask: Subtask): SubtaskLead {
  if (!started(subtask)) return { kind: "not_started" };
  if (implementerMode(task) === "shared") {
    if (subtask.status === "completed") return { kind: "done" };
    const active = subtask.status === "running" || subtask.status === "reviewing";
    const shared = sharedImplementer(task);
    return shared && active
      ? { kind: "agent", agent: shared, tone: subtaskTone(task, subtask, shared) }
      : { kind: "state", tone: subtaskTone(task, subtask, null) };
  }
  const implementer = currentImplementer(task, subtask);
  const tone = subtaskTone(task, subtask, implementer);
  return implementer ? { kind: "agent", agent: implementer, tone } : { kind: "state", tone };
}

export interface AgentRow {
  agent: TaskAgent;
  label: string;
  /** Only an agent with a Conn conversation opens; the rest are plain rows. */
  conversation: { environment_id: string; thread_id: string } | null;
}

export interface AgentsModel {
  current: AgentRow[];
  earlier: AgentRow[];
}

function roleText(agent: TaskAgent): string {
  const role = agentRole(agent);
  return role === "implementer" ? "Implementer" : role === "reviewer" ? "Reviewer" : "Agent";
}

/**
 * The Agents tab for the task (`subtaskId` null) or one subtask: current agents, then earlier
 * attempts. A shared implementer appears once, as "Implementer · all subtasks".
 */
export function agentsFor(task: TaskDetail, subtaskId: number | null): AgentsModel {
  const shared = sharedImplementer(task)?.id ?? null;
  const label = (agent: TaskAgent): string => {
    if (agent.id === shared) return "Implementer · all subtasks";
    const role = roleText(agent);
    if (subtaskId !== null) return role;
    const ids = agentSubtaskIds(agent);
    if (ids.length === 0) return `${role} · whole task`;
    if (ids.length === 1) {
      const sub = task.subtasks.find((s) => s.id === ids[0]);
      return sub ? `${role} · ${sub.title}` : role;
    }
    return role;
  };
  const relevant = (agent: TaskAgent): boolean => {
    if (agent.id === shared) return true;
    if (subtaskId === null) return true;
    const ids = agentSubtaskIds(agent);
    return ids.length === 0 || ids.includes(subtaskId);
  };
  // Implementers before reviewers, each in Orbit's oldest-first order.
  const ordered = [
    ...task.agents.filter((a) => relevant(a) && agentRole(a) === "implementer"),
    ...task.agents.filter((a) => relevant(a) && agentRole(a) !== "implementer"),
  ];
  const row = (agent: TaskAgent): AgentRow => {
    const base = label(agent);
    const conn = agent.conn;
    return {
      agent,
      label: agentAttempt(agent) > 1 ? `${base} · attempt ${agentAttempt(agent)}` : base,
      conversation:
        conn && typeof conn.environment_id === "string" && typeof conn.thread_id === "string" ? conn : null,
    };
  };
  return {
    current: ordered.filter((a) => a.current === true).map(row),
    earlier: ordered.filter((a) => a.current !== true).map(row),
  };
}

/** The agent row's title (its assignment) and quiet detail line (role parts and model). */
export function agentRowText(
  task: TaskDetail,
  selectedSubtask: Subtask | null,
  row: AgentRow,
): { title: string; detail: string } {
  const ids = agentSubtaskIds(row.agent);
  const assignment = ids.length === 1 ? task.subtasks.find((s) => s.id === ids[0]) ?? null : selectedSubtask;
  const title = assignment ? assignment.title : task.title;
  const detail = row.label.split(" · ").filter((part) => part !== title);
  if (row.agent.model) detail.push(row.agent.model);
  return { title, detail: detail.join(" · ") };
}

export function agentStateText(agent: TaskAgent): string {
  if (agent.needs_input === true) return "Needs input";
  switch (agent.state) {
    case "working":
      return "Working";
    case "asking_for_input":
      return "Needs input";
    case "idle":
      return "Idle";
    case "done":
      return "Done";
    case "failed":
      return "Failed";
    case null:
    case undefined:
      return "Not observed yet";
    default:
      return "Unknown state";
  }
}

export function agentStateTone(agent: TaskAgent): StatusTone {
  if (asksForInput(agent)) return "warning";
  switch (agent.state) {
    case "working":
      return "info";
    case "done":
      return "success";
    case "failed":
      return "destructive";
    default:
      return "muted";
  }
}

/** Orbit names providers by CLI; Conn's marks are keyed by brand. */
export type ProviderBrand = "claude" | "openai" | "grok" | "antigravity";

export function providerBrand(provider: string | null | undefined): ProviderBrand | null {
  if (!provider) return null;
  const lower = provider.toLowerCase();
  if (lower.includes("antigravity") || lower.includes("gemini")) return "antigravity";
  if (["claude", "anthropic", "haiku", "sonnet", "opus"].some((n) => lower.includes(n))) return "claude";
  if (lower.includes("codex") || lower.includes("openai") || lower.includes("gpt")) return "openai";
  if (lower.includes("grok")) return "grok";
  return null;
}

function num(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function tokensText(tokens: number): string {
  return `${formatTokens(tokens)} tokens`;
}

export interface TaskUsage {
  text: string;
  /** `[added, deleted]`. */
  lines: [number, number] | null;
  description: string;
}

/**
 * The task's usage row. Tokens come from Orbit as one total; never sum agents here. Lines are a
 * branch snapshot against the default branch, not a sum of subtasks.
 */
export function taskUsage(metrics: TaskMetrics | null | undefined): TaskUsage {
  const duration = num(metrics?.duration_ms);
  const tokens = num(metrics?.tokens);
  const added = num(metrics?.lines_added);
  const deleted = num(metrics?.lines_deleted);
  const text =
    duration === null && tokens === null
      ? DASH
      : `${duration === null ? DASH : formatDuration(duration)} · ${tokens === null ? DASH : tokensText(tokens)}`;
  const lines: [number, number] | null = added !== null && deleted !== null ? [added, deleted] : null;
  const description = [
    duration === null ? "Duration not reported." : `${formatDuration(duration)} across all attempts.`,
    tokens === null ? "Tokens not reported." : `${tokensText(tokens)} across all agents.`,
    lines === null
      ? "Branch diff not reported yet."
      : `Branch diff against the default branch at the last report: ${localeNumber(lines[0])} added, ${localeNumber(lines[1])} removed.`,
  ].join(" ");
  return { text, lines, description };
}

/** A subtask's duration and tokens line, with dashes for what Orbit did not report. */
export function subtaskMetaText(metrics: TaskMetrics | null | undefined): string {
  const duration = num(metrics?.duration_ms);
  const tokens = num(metrics?.tokens);
  return `${duration === null ? DASH : formatDuration(duration)} · ${tokens === null ? DASH : tokensText(tokens)}`;
}

/** The quiet metadata line under a subtask row: status, then what Orbit reported. */
export function subtaskRowMeta(subtask: Subtask, task: TaskDetail): string {
  const parts = [subtaskStatusText(subtask, task)];
  const tokens = num(subtask.metrics?.tokens);
  const duration = num(subtask.metrics?.duration_ms);
  if (tokens !== null) parts.push(tokensText(tokens));
  if (duration !== null) parts.push(formatDuration(duration));
  return parts.join(" · ");
}

/** The task's workspace state, for the Workspace row. */
export type TaskEnvironment = "not_started" | "disposed" | "stopped" | "unreachable" | "ready";

export function taskEnvironment(task: TaskDetail): TaskEnvironment {
  const workspace = task.workspace;
  if (!workspace) {
    return task.status === "backlog" || task.status === "todo" || task.status === "reserved" ? "not_started" : "disposed";
  }
  if (workspace.status === "removing" || workspace.status === "removed") return "disposed";
  if (workspace.power_state === "stopped") return "stopped";
  return workspace.conn_environment_id ? "ready" : "unreachable";
}

/** Normalizes a raw Orbit task detail body (`{ data: task }`) with subtasks in position order. */
export function normalizeTaskDetail(body: unknown): TaskDetail | null {
  if (!body || typeof body !== "object") return null;
  const obj = body as { data?: unknown; task?: unknown };
  const candidate = (obj.data ?? obj.task ?? body) as TaskDetail;
  if (!candidate || typeof candidate !== "object" || typeof candidate.id !== "number") return null;
  const subtasks = Array.isArray(candidate.subtasks)
    ? candidate.subtasks
        .filter((sub) => sub && typeof sub === "object" && typeof sub.id === "number")
        .map((sub) => ({ ...sub, deliverables: Array.isArray(sub.deliverables) ? sub.deliverables : [] }))
        .sort((a, b) => (a.position ?? 0) - (b.position ?? 0))
    : [];
  return {
    ...candidate,
    brief: typeof candidate.brief === "string" ? candidate.brief : "",
    subtasks,
    agents: Array.isArray(candidate.agents) ? candidate.agents.filter((a) => a && typeof a.id === "number") : [],
  };
}
