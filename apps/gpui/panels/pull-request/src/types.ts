export interface ConnPanelBridgeConfig {
  url: string;
  token: string;
}

export interface ConnPanelTheme {
  appearance: "light" | "dark";
  vars: Record<string, string>;
}

export interface ConnPanelContext {
  ownerKey: string;
  threadId?: string | null;
  projectId?: string | null;
  workspaceRoot?: string | null;
}

export interface WebMcpTool {
  name: string;
  description: string;
  inputSchema: Record<string, unknown>;
  annotations?: Record<string, unknown>;
  execute: (args: Record<string, unknown>, client?: unknown) => Promise<unknown> | unknown;
}

declare global {
  interface Navigator {
    modelContext?: {
      provideContext?: (options: { tools: WebMcpTool[] }) => void;
      registerTool?: (tool: WebMcpTool, options?: { signal?: AbortSignal }) => void;
    };
  }
  interface Window {
    __connPanel?: {
      setBridge: (bridge: ConnPanelBridgeConfig) => void;
      setTheme: (theme: ConnPanelTheme) => void;
      setContext: (context: ConnPanelContext) => void;
      handleToolCall: (toolName: string, args: unknown) => Promise<unknown>;
    };
    __connPanelPending?: Array<
      | { type: "bridge"; payload: ConnPanelBridgeConfig }
      | { type: "theme"; payload: ConnPanelTheme }
      | { type: "context"; payload: ConnPanelContext }
    >;
  }
}

export type PullRequestState = "open" | "closed" | "merged";
export type PullRequestListState = "all" | "open" | "closed" | "merged";
export type PullRequestInvolvement = "all" | "reviewing" | "authored";
export type PullRequestMergeability = "mergeable" | "conflicting" | "unknown";
export type PullRequestMergeMethod = "merge" | "squash" | "rebase" | "fast-forward";
export type PullRequestUpdateMethod = "merge" | "rebase";
export type PullRequestReviewVerdict = "comment" | "approve" | "request-changes";
export type PullRequestFileViewedState = "unviewed" | "viewed" | "dismissed";
export type PullRequestDiffSide = "left" | "right";
export type ReviewDiffChangeType = "change" | "rename-pure" | "rename-changed" | "new" | "deleted";
export type PullRequestSummaryReviewDecision =
  | "approved"
  | "changes-requested"
  | "review-required";
export type PullRequestSummaryChecksState = "passing" | "failing" | "pending";
export type PullRequestCheckStatus =
  | "pending"
  | "action-required"
  | "success"
  | "failure"
  | "skipped"
  | "neutral"
  | "cancelled";

export type PullRequestAction =
  | "merge"
  | "ready"
  | "draft"
  | "close"
  | "reopen"
  | "delete-branch"
  | "update-branch"
  | "enable-auto-merge"
  | "disable-auto-merge"
  | "revert"
  | "approve-workflows";

export type IssueReactionContent =
  | "thumbs-up"
  | "thumbs-down"
  | "laugh"
  | "hooray"
  | "confused"
  | "heart"
  | "rocket"
  | "eyes";

export type DetailTab = "description" | "checks" | "timeline" | "code";
export type PanelViewMode = "detail" | "inbox";

export interface IssueActor {
  isBot?: boolean;
  login: string;
  name?: string | null;
  avatarUrl?: string | null;
}

export interface IssueLabel {
  name: string;
  color?: string | null;
  description?: string | null;
}

export interface IssueReaction {
  content: IssueReactionContent;
  count: number;
  actors: string[];
  viewerHasReacted: boolean;
}

export interface PullRequestRef {
  projectId: string;
  host?: string | null;
  expectedAccountId?: string | null;
  allowStale?: boolean | null;
  repository: string;
  number: number;
}

export interface ResolvedPullRequestTarget {
  reference: PullRequestRef;
  url?: string | null;
}

export interface PullRequestCheck {
  name: string;
  status: PullRequestCheckStatus;
  startedAt?: string | null;
  completedAt?: string | null;
  description?: string | null;
  url?: string | null;
  required?: boolean;
  placeholder?: boolean;
}

export interface PullRequestCapabilities {
  diff: boolean;
  comment: boolean;
  actions: Array<PullRequestAction | null>;
  mergeMethods: Array<PullRequestMergeMethod | null>;
  deleteBranch?: boolean;
  updateMethods?: Array<PullRequestUpdateMethod | null>;
  search: boolean;
  reactions?: boolean;
  viewedFiles?: "host" | "environment" | null;
  review: {
    inlineComment: boolean;
    rangeComment?: boolean;
    reply: boolean;
    resolve: boolean;
    verdicts: Array<PullRequestReviewVerdict | null>;
  };
  reviewers: {
    request: boolean;
    listCandidates: boolean;
    searchCandidates?: boolean;
  };
  edit?: {
    changeRequest: boolean;
    comment: boolean;
    maintainerEdits?: boolean;
  };
  labels?: boolean;
  withheldFileDiff?: boolean;
}

export interface PullRequestViewerPermissions {
  stackRebase?: boolean;
  actions: Array<PullRequestAction | null>;
  comment: boolean;
  resolve: boolean;
  verdicts: Array<PullRequestReviewVerdict | null>;
  requestReviewers: boolean;
  updateMethods?: Array<PullRequestUpdateMethod | null>;
  labels?: boolean;
  editChangeRequest?: boolean;
  maintainerEdits?: boolean;
}

export interface PullRequestMergeCapabilities {
  merge: boolean;
  squash: boolean;
  rebase: boolean;
  "fast-forward"?: boolean;
}

export interface PullRequestDetail {
  provider: string;
  capabilities: PullRequestCapabilities;
  viewerPermissions: PullRequestViewerPermissions;
  projectId: string;
  projectTitle: string;
  workspaceRoot: string;
  repository: string;
  number: number;
  title: string;
  body: string;
  url: string;
  author?: IssueActor | null;
  state: PullRequestState;
  isDraft: boolean;
  mergeability: PullRequestMergeability;
  rebaseRequired?: boolean;
  additions: number;
  deletions: number;
  changedFiles: number;
  headBranch: string;
  headRepositoryNameWithOwner?: string | null;
  headSha?: string | null;
  baseBranch: string;
  createdAt: string;
  updatedAt: string;
  observedAt?: number;
  mergedAt?: string | null;
  mergeCommitSha?: string | null;
  mergedBy?: IssueActor | null;
  closedAt?: string | null;
  reviewers: IssueActor[];
  labels: IssueLabel[];
  checks: PullRequestCheck[];
  mergeCapabilities: PullRequestMergeCapabilities;
  viewer?: string | null;
  baseComparison?: "up-to-date" | "behind" | "unknown" | null;
  behindBy?: number | null;
  autoMergeEnabled?: boolean;
  autoMergeMethod?: PullRequestMergeMethod | null;
  workflowApprovalsRequired?: number | null;
  mergeQueueRemoval?: { id: string; removedAt: string; reason?: string | null } | null;
  maintainerCanModify?: boolean;
}

export interface PullRequestComment {
  id: string;
  kind: "issue-comment" | "review-comment" | "review";
  author?: IssueActor | null;
  body: string;
  createdAt: string;
  editedAt?: string | null;
  url?: string | null;
  path?: string | null;
  reviewState?: string | null;
  reactions?: IssueReaction[];
  canEdit?: boolean;
}

export interface PullRequestThreadComment {
  id: string;
  author?: IssueActor | null;
  body: string;
  createdAt: string;
  editedAt?: string | null;
  url?: string | null;
  reviewUrl?: string | null;
  reactions?: IssueReaction[];
  canEdit?: boolean;
}

export interface PullRequestReviewThread {
  id: string;
  path: string;
  line?: number | null;
  side: PullRequestDiffSide;
  isResolved: boolean;
  isOutdated: boolean;
  comments: PullRequestThreadComment[];
  commentCount?: number;
  nextCommentsCursor?: string | null;
  canResolve?: boolean;
}

export interface PullRequestCommit {
  oid: string;
  messageHeadline: string;
  committedDate: string;
  additions?: number;
  deletions?: number;
  authors?: IssueActor[];
}

export interface PullRequestActivity {
  author?: IssueActor | null;
  reviewers?: IssueActor[];
  comments: PullRequestComment[];
  commentCount: number;
  commentsTruncated: boolean;
  reviewThreadsTruncated?: boolean;
  reviewThreads: PullRequestReviewThread[];
  commits: PullRequestCommit[];
  reactions?: IssueReaction[];
}

export interface PullRequestProviderSummary {
  host: string;
  kind: string;
  searchesOnHost: boolean;
  projectCount: number;
  projectIds?: string[];
  configured: boolean;
  detail?: string | null;
}

export interface PullRequestListEntry {
  provider: string;
  host: string;
  projectId: string;
  projectTitle: string;
  repository: string;
  number: number;
  title: string;
  url: string;
  author?: IssueActor | null;
  headBranch: string;
  baseBranch: string;
  state: PullRequestState;
  isDraft: boolean;
  mergeability: PullRequestMergeability;
  rebaseRequired?: boolean;
  additions: number;
  deletions: number;
  createdAt: string;
  updatedAt: string;
  viewerReviewRequested: boolean;
  labels: IssueLabel[];
  reviewDecision?: PullRequestSummaryReviewDecision | null;
  checksState?: PullRequestSummaryChecksState | null;
}

export interface PullRequestListResult {
  viewers: Record<string, string>;
  providers: PullRequestProviderSummary[];
  entries: PullRequestListEntry[];
  errors: Array<{ projectId: string; projectTitle?: string; detail?: string; message?: string }>;
  truncated: boolean;
  nextCursors: Record<string, string>;
}

export interface PullRequestListStatsResult {
  stats: Array<{
    projectId: string;
    repository: string;
    number: number;
    additions: number;
    deletions: number;
  }>;
}

export interface PullRequestOmittedFileStat {
  path: string;
  additions: number;
  deletions: number;
}

export interface PullRequestDiffResult {
  patch: string;
  truncated: boolean;
  nextCursor: string | null;
  omittedFileStats?: PullRequestOmittedFileStat[];
  withheldFilesReadable?: boolean;
}

export interface PullRequestFilesViewedResult {
  files: Array<{ path: string; state: PullRequestFileViewedState }>;
  truncated: boolean;
}

export interface PullRequestReviewerCandidate {
  isBot?: boolean;
  login: string;
  name?: string | null;
  avatarUrl?: string | null;
  id: string;
  kind: "user" | "team";
  isRequested: boolean;
}

export interface PullRequestLabelCandidate {
  name: string;
  color?: string | null;
  description?: string | null;
  isApplied: boolean;
}

export interface ThreadPullRequestLink {
  host?: string | null;
  repository: string;
  number: number;
  url: string;
  projectId?: string | null;
  source?: string | null;
  linkedAt?: string | null;
  snapshot?: {
    state?: string | null;
    updatedAt?: string | null;
    syncedAt?: string | null;
  } | null;
}

export interface ThreadProjectionResponse {
  thread: {
    id: string;
    projectId: string;
    branch?: string | null;
    worktreePath?: string | null;
    pullRequests?: ThreadPullRequestLink[] | null;
    linkedPullRequest?: ThreadPullRequestLink | null;
    branchPullRequest?: ThreadPullRequestLink | null;
  };
}
