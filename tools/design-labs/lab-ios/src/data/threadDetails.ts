import type { Provider } from "../components/Icon";
import type { DotState } from "../components/StatusDot";

/** A pull request linked to the thread, as desktop's details card lists them. */
export interface DetailsPullRequest {
  readonly repo: string;
  readonly number: number;
  readonly title: string;
  readonly state: "open" | "merged" | "draft";
}

/** One child agent of the thread: `AgentRow` in the desktop card. */
export interface DetailsAgent {
  readonly id: string;
  readonly title: string;
  readonly provider: Provider;
  /** `SubagentModel::label`: name, version and effort, no vendor word. */
  readonly model: string;
  readonly status: "Running" | "Waiting" | "Done" | "Failed" | "Stopped";
  readonly state: DotState;
  readonly elapsed: string;
}

export interface ThreadDetails {
  readonly machine: string;
  readonly project: string;
  readonly path: string;
  readonly threadLink: string;
  /** No branch: the project folder has no Git repository. */
  readonly branch?: string | undefined;
  readonly changes?: { readonly added: number; readonly removed: number } | undefined;
  readonly pullRequests: readonly DetailsPullRequest[];
  readonly running: readonly DetailsAgent[];
  readonly previous: readonly DetailsAgent[];
}

/** Linked pull requests shown before "Show N more" (desktop shows one; the phone has room for two). */
export const PR_INITIAL_COUNT = 2;

const RUNNING: readonly DetailsAgent[] = [
  {
    id: "r1",
    title: "Check stalled Orbit task PRs",
    provider: "claudeAgent",
    model: "Opus 5.5 · high",
    status: "Running",
    state: "working",
    elapsed: "4m 12s",
  },
  {
    id: "r2",
    title: "List threads idle for a day",
    provider: "codex",
    model: "Astra 6.2 · medium",
    status: "Running",
    state: "working",
    elapsed: "2m 40s",
  },
];

const PREVIOUS: readonly DetailsAgent[] = [
  {
    id: "p1",
    title: "Read CI logs for #1931",
    provider: "claudeAgent",
    model: "Sonnet 5.5 · high",
    status: "Done",
    state: "done",
    elapsed: "1m 8s",
  },
  {
    id: "p2",
    title: "Find threads waiting on a question",
    provider: "claudeAgent",
    model: "Opus 5.5 · high",
    status: "Done",
    state: "done",
    elapsed: "3m 51s",
  },
  {
    id: "p3",
    title: "Map PRs to their Orbit tasks",
    provider: "codex",
    model: "Astra 6.2 · high",
    status: "Done",
    state: "done",
    elapsed: "5m 2s",
  },
  {
    id: "p4",
    title: "Rebase #4812 onto main",
    provider: "claudeAgent",
    model: "Opus 5.5 · medium",
    status: "Failed",
    state: "failed",
    elapsed: "48s",
  },
  {
    id: "p5",
    title: "Check review state on hauzer#140",
    provider: "claudeAgent",
    model: "Sonnet 5.5 · high",
    status: "Done",
    state: "done",
    elapsed: "1m 34s",
  },
  {
    id: "p6",
    title: "Summarise the ingress thread",
    provider: "codex",
    model: "Sol 6.2 · low",
    status: "Done",
    state: "done",
    elapsed: "39s",
  },
  {
    id: "p7",
    title: "Look for duplicate dependency PRs",
    provider: "claudeAgent",
    model: "Haiku 5.5 · medium",
    status: "Stopped",
    state: "waiting",
    elapsed: "12s",
  },
  {
    id: "p8",
    title: "Check which branches are behind main",
    provider: "codex",
    model: "Astra 6.2 · medium",
    status: "Done",
    state: "done",
    elapsed: "2m 17s",
  },
  {
    id: "p9",
    title: "Draft the list of what needs Nick",
    provider: "claudeAgent",
    model: "Opus 5.5 · high",
    status: "Done",
    state: "done",
    elapsed: "6m 3s",
  },
];

/** The feed thread's details: a Git project with linked PRs and subagents. */
export const THREAD_DETAILS: ThreadDetails = {
  machine: "nick",
  project: "apps",
  path: "~/apps/conn",
  threadLink: "conn://thread/nick/stalled-threads",
  branch: "main",
  changes: { added: 764, removed: 137 },
  pullRequests: [
    { repo: "nckrtl/conn", number: 1931, title: "Attach images in the composer", state: "open" },
    {
      repo: "nckrtl/conn",
      number: 1936,
      title: "merge: integrate/ios-lab into main",
      state: "merged",
    },
    {
      repo: "nckrtl/conn",
      number: 1934,
      title: "Restore the last open thread on launch",
      state: "draft",
    },
    {
      repo: "nckrtl/conn",
      number: 1929,
      title: "Keep the thread header fixed while scrolling",
      state: "merged",
    },
  ],
  running: RUNNING,
  previous: PREVIOUS,
};

/** A plain folder without Git (`&git=none`): no branch, no PRs, "Initialize Git". */
export const THREAD_DETAILS_NO_GIT: ThreadDetails = {
  machine: "nick",
  project: "notes",
  path: "~/notes",
  threadLink: "conn://thread/nick/stalled-threads",
  pullRequests: [],
  running: RUNNING.slice(0, 1),
  previous: PREVIOUS.slice(0, 3),
};
