export interface ConnPanelTheme {
  appearance: "light" | "dark";
  vars: Record<string, string>;
}

export interface ConnPanelBridgeConfig {
  url: string;
  token: string;
}

export interface ConnPanelContext {
  ownerKey: string;
  threadId: string | null;
  projectId: string | null;
  workspaceRoot: string | null;
  settings?: Record<string, unknown>;
}

export interface WebMcpToolAnnotations {
  readOnlyHint?: boolean;
  destructiveHint?: boolean;
  idempotentHint?: boolean;
  openWorldHint?: boolean;
}

export interface WebMcpTool {
  name: string;
  description: string;
  inputSchema: Record<string, unknown>;
  annotations?: WebMcpToolAnnotations;
  execute: (input: Record<string, unknown>, client?: WebMcpClient) => Promise<unknown> | unknown;
}

export interface WebMcpClient {
  requestUserInteraction?: <T>(cb: () => Promise<T> | T) => Promise<T>;
}

export interface NavigatorModelContext {
  registerTool?: (tool: WebMcpTool, options?: { signal?: AbortSignal }) => void;
  unregisterTool?: (name: string) => void;
  provideContext?: (context: { tools: WebMcpTool[] }) => void;
  clearContext?: () => void;
}

declare global {
  interface Navigator {
    modelContext?: NavigatorModelContext;
  }

  interface Window {
    __connPanel?: {
      setBridge: (bridge: ConnPanelBridgeConfig) => void;
      setTheme: (theme: ConnPanelTheme) => void;
      setContext: (context: ConnPanelContext) => void;
      handleToolCall: (tool: string, args: unknown) => Promise<unknown>;
    };
    __connPanelPending?: Array<
      | { type: "bridge"; payload: ConnPanelBridgeConfig }
      | { type: "theme"; payload: ConnPanelTheme }
      | { type: "context"; payload: ConnPanelContext }
    >;
  }
}

export type PullRequestState = "open" | "closed" | "merged";
export type PullRequestMergeability = "mergeable" | "conflicting" | "unknown";
export type PullRequestSummaryChecksState = "pending" | "success" | "failure" | "neutral";
export type PullRequestSummaryReviewDecision =
  | "approved"
  | "changes_requested"
  | "review_required";

export type ThreadPullRequestLinkSource =
  | "manual"
  | "created"
  | "agent"
  | "stack"
  | "stack-dismissed";

export interface PullRequestActor {
  login?: string | null;
  name?: string | null;
  avatarUrl?: string | null;
}

export interface ThreadPullRequestSnapshot {
  state: PullRequestState;
  title: string;
  headBranch: string;
  baseBranch: string;
  isDraft?: boolean;
  updatedAt?: string | null;
  syncedAt?: string | null;
  closedAt?: string | null;
  mergedAt?: string | null;
  author?: PullRequestActor | null;
  additions?: number | null;
  deletions?: number | null;
  changedFiles?: number | null;
  reviewDecision?: PullRequestSummaryReviewDecision | null;
  checksState?: PullRequestSummaryChecksState | null;
  mergeability?: PullRequestMergeability | null;
  rebaseRequired?: boolean | null;
}

export interface ThreadPullRequestStackLayer {
  number: number;
  headBranch: string;
  state: PullRequestState;
}

export interface ThreadPullRequestStack {
  kind: "native";
  id: string;
  number: number;
  url: string;
  base: string;
  layers: ThreadPullRequestStackLayer[];
}

export interface ThreadPullRequestWatch {
  watching?: boolean;
  until?: "checks" | "merged" | null;
  startedAt?: string | null;
}

export interface ThreadPullRequestLink {
  host: string;
  repository: string;
  number: number;
  url: string;
  repositoryWebUrl?: string | null;
  source: ThreadPullRequestLinkSource;
  linkedAt: string;
  snapshot?: ThreadPullRequestSnapshot | null;
  stack?: ThreadPullRequestStack | null;
  watch?: ThreadPullRequestWatch | null;
  endedWatch?: ThreadPullRequestWatch | null;
}

export interface ThreadIssueLink {
  tracker: string;
  host: string;
  scope: string;
  key: string;
  projectId: string;
  url: string;
  source: string;
  linkedAt: string;
  displayKey: string;
  title: string;
}

export interface IssueDetailSummary {
  title: string;
  state: {
    category: "open" | "closed";
    name: string;
    closeReason?: string | null;
  };
  author?: PullRequestActor | null;
  commentCount?: number;
  updatedAt?: string | null;
}

export interface ChangeBreakdownSlice {
  additions: number;
  deletions: number;
}

export interface ChangeBreakdown {
  code: ChangeBreakdownSlice;
  tests: ChangeBreakdownSlice;
  mocks: ChangeBreakdownSlice;
  generated: ChangeBreakdownSlice;
  docs?: ChangeBreakdownSlice | null;
}

export interface ServerCapabilities {
  pullRequests: boolean;
  threadPullRequestLinking: boolean;
  threadPullRequestWatch: boolean;
  issues: boolean;
}

export interface ProjectRepoInfo {
  id: string;
  workspaceRoot: string;
  host: string | null;
  repository: string | null;
  webUrl: string | null;
  provider: string | null;
}

export interface ThreadLinkedData {
  projectId: string | null;
  pullRequests: ThreadPullRequestLink[];
  issues: ThreadIssueLink[];
}

export interface ParsedPullRequestRef {
  host: string;
  repository: string;
  number: number;
  url: string;
}

export type LinkInputResolution =
  | { kind: "empty" }
  | { kind: "resolved"; parsed: ParsedPullRequestRef }
  | { kind: "error"; message: string };

export type ChainKind = "native" | "derived";

export interface StackSummary {
  kind: ChainKind;
  size: number;
}

export interface ThreadPullRequestChain {
  kind: ChainKind;
  layers: ThreadPullRequestLink[];
  depths: number[];
}

export interface PullRequestListLine {
  link: ThreadPullRequestLink;
  depth: number;
  chainKey: string;
  stack: StackSummary | null;
}
