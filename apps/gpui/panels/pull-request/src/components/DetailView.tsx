import {
  AlertTriangle,
  ArrowLeft,
  Check,
  CheckCircle2,
  ChevronDown,
  Clock,
  Copy,
  Edit3,
  ExternalLink,
  GitBranch,
  GitMerge,
  GitPullRequest,
  GitPullRequestClosed,
  GitPullRequestDraft,
  Loader2,
  MoreHorizontal,
  RefreshCw,
  Sparkles,
  Tag,
  Users,
  X,
  XCircle,
} from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import { CodeTab, type FileDiffState } from "@/components/CodeTab";
import { MarkdownBody } from "@/components/MarkdownBody";
import { ReactionsBar } from "@/components/ReactionsBar";
import { TimelineTab } from "@/components/TimelineTab";
import type { CodeFileEntry } from "@/lib/diff";
import {
  availableActions,
  availableMergeMethods,
  availableUpdateMethods,
  formatRelativeTime,
  summarizeChecks,
} from "@/lib/prLogic";
import type {
  DetailTab,
  IssueReactionContent,
  PullRequestAction,
  PullRequestActivity,
  PullRequestCheck,
  PullRequestDetail,
  PullRequestFileViewedState,
  PullRequestLabelCandidate,
  PullRequestMergeMethod,
  PullRequestReviewerCandidate,
  PullRequestReviewThread,
  PullRequestReviewVerdict,
} from "@/types";

interface DetailViewProps {
  detail: PullRequestDetail;
  activity: PullRequestActivity | null;
  loadingActivity: boolean;
  activeTab: DetailTab;
  notice: string | null;
  actionPending: boolean;
  refreshing: boolean;
  codeFiles: CodeFileEntry[];
  loadingCodeFiles: boolean;
  codeFilesError: string | null;
  viewedStates: Record<string, PullRequestFileViewedState>;
  diffsByPath: Record<string, FileDiffState>;
  selectedFilePath: string | null;
  reviewerCandidates: PullRequestReviewerCandidate[];
  reviewersLoading: boolean;
  labelCandidates: PullRequestLabelCandidate[];
  labelsLoading: boolean;
  onDismissNotice: () => void;
  onTabChange: (tab: DetailTab) => void;
  onBackToInbox: () => void;
  onRefresh: () => void;
  onOpenExternal: (url: string) => void;
  onRunAction: (
    action: PullRequestAction,
    opts?: { mergeMethod?: PullRequestMergeMethod; updateMethod?: "merge" | "rebase" },
  ) => Promise<void>;
  onUpdatePr: (patch: { title?: string; body?: string }) => Promise<void>;
  onLoadReviewers: () => void;
  onToggleReviewer: (candidate: PullRequestReviewerCandidate) => Promise<void>;
  onLoadLabels: () => void;
  onToggleLabel: (candidate: PullRequestLabelCandidate) => Promise<void>;
  onAddComment: (body: string) => Promise<void>;
  onReplyThread: (threadId: string, body: string) => Promise<void>;
  onResolveThread: (threadId: string, resolved: boolean) => Promise<void>;
  onSubmitReview: (verdict: PullRequestReviewVerdict, body: string) => Promise<void>;
  onToggleReaction: (
    subjectId: string | null,
    content: IssueReactionContent,
    reacted: boolean,
  ) => void;
  onSelectFile: (path: string, opts?: { forceFullContents?: boolean }) => void;
  onJumpToFile: (path: string) => void;
  onToggleViewed: (path: string, viewed: boolean) => void;
  onFixFailingChecks: (checks: PullRequestCheck[]) => void;
  onFixReviewThreads: (threads: PullRequestReviewThread[]) => void;
}

export function DetailView({
  detail,
  activity,
  loadingActivity,
  activeTab,
  notice,
  actionPending,
  refreshing,
  codeFiles,
  loadingCodeFiles,
  codeFilesError,
  viewedStates,
  diffsByPath,
  selectedFilePath,
  reviewerCandidates,
  reviewersLoading,
  labelCandidates,
  labelsLoading,
  onDismissNotice,
  onTabChange,
  onBackToInbox,
  onRefresh,
  onOpenExternal,
  onRunAction,
  onUpdatePr,
  onLoadReviewers,
  onToggleReviewer,
  onLoadLabels,
  onToggleLabel,
  onAddComment,
  onReplyThread,
  onResolveThread,
  onSubmitReview,
  onToggleReaction,
  onSelectFile,
  onJumpToFile,
  onToggleViewed,
  onFixFailingChecks,
  onFixReviewThreads,
}: DetailViewProps) {
  const [copiedBranch, setCopiedBranch] = useState(false);
  const [actionsMenuOpen, setActionsMenuOpen] = useState(false);
  const [mergeMethodOpen, setMergeMethodOpen] = useState(false);
  const [reviewerPickerOpen, setReviewerPickerOpen] = useState(false);
  const [labelPickerOpen, setLabelPickerOpen] = useState(false);
  const [confirmingAction, setConfirmingAction] = useState<PullRequestAction | null>(null);
  const [editingTitle, setEditingTitle] = useState(false);
  const [titleDraft, setTitleDraft] = useState(detail.title);
  const [editingBody, setEditingBody] = useState(false);
  const [bodyDraft, setBodyDraft] = useState(detail.body);
  const [savingEdit, setSavingEdit] = useState(false);

  const closeAllPopovers = () => {
    setActionsMenuOpen(false);
    setMergeMethodOpen(false);
    setReviewerPickerOpen(false);
    setLabelPickerOpen(false);
    setConfirmingAction(null);
  };

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        closeAllPopovers();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  const actions = useMemo(() => availableActions(detail), [detail]);
  const mergeMethods = useMemo(() => availableMergeMethods(detail), [detail]);
  const updateMethods = useMemo(() => availableUpdateMethods(detail), [detail]);
  const [selectedMergeMethod, setSelectedMergeMethod] = useState<PullRequestMergeMethod>(
    mergeMethods.includes("squash") ? "squash" : mergeMethods[0] ?? "merge",
  );
  const effectiveMergeMethod = mergeMethods.includes(selectedMergeMethod)
    ? selectedMergeMethod
    : mergeMethods[0] ?? "merge";

  const hasOverflowActions =
    (detail.state === "open" && detail.isDraft && actions.has("ready")) ||
    (detail.state === "open" && !detail.isDraft && actions.has("draft")) ||
    (detail.state === "open" && actions.has("update-branch") && updateMethods.length > 0) ||
    (detail.state === "open" &&
      !detail.autoMergeEnabled &&
      actions.has("enable-auto-merge") &&
      mergeMethods.length > 0) ||
    (detail.state === "open" && detail.autoMergeEnabled && actions.has("disable-auto-merge")) ||
    (detail.state === "open" &&
      (detail.workflowApprovalsRequired ?? 0) > 0 &&
      actions.has("approve-workflows")) ||
    (detail.state === "open" && actions.has("close")) ||
    (detail.state === "closed" && actions.has("reopen")) ||
    (detail.state === "merged" && actions.has("revert")) ||
    (detail.state !== "open" && actions.has("delete-branch"));

  const triggerDestructiveAction = (
    action: PullRequestAction,
    opts?: { mergeMethod?: PullRequestMergeMethod },
  ) => {
    if (confirmingAction !== action) {
      setConfirmingAction(action);
      return;
    }
    setConfirmingAction(null);
    setActionsMenuOpen(false);
    void onRunAction(action, opts);
  };

  const checksSummary = useMemo(() => summarizeChecks(detail.checks), [detail.checks]);
  const failingChecks = useMemo(
    () =>
      detail.checks.filter(
        (c) => c.status === "failure" || c.status === "action-required" || c.status === "cancelled",
      ),
    [detail.checks],
  );
  const unresolvedThreadCount = useMemo(
    () => (activity?.reviewThreads ?? []).filter((t) => !t.isResolved).length,
    [activity?.reviewThreads],
  );

  const canEdit = Boolean(
    detail.capabilities.edit?.changeRequest && detail.viewerPermissions.editChangeRequest !== false,
  );
  const canPickReviewers =
    detail.capabilities.reviewers.request &&
    detail.capabilities.reviewers.listCandidates &&
    detail.viewerPermissions.requestReviewers;
  const canPickLabels = Boolean(detail.capabilities.labels && detail.viewerPermissions.labels);
  const canToggleViewed = Boolean(detail.capabilities.viewedFiles);
  const reactionsEnabled = Boolean(detail.capabilities.reactions);

  const handleCopyBranch = async () => {
    try {
      await navigator.clipboard.writeText(detail.headBranch);
      setCopiedBranch(true);
      setTimeout(() => setCopiedBranch(false), 1500);
    } catch {
      // Clipboard may be restricted in headless mode.
    }
  };

  const handleSaveTitle = async () => {
    const trimmed = titleDraft.trim();
    if (!trimmed || trimmed === detail.title) {
      setEditingTitle(false);
      return;
    }
    setSavingEdit(true);
    try {
      await onUpdatePr({ title: trimmed });
      setEditingTitle(false);
    } catch {
      // App.tsx surfaces the error notice; keep the editor open for retry.
    } finally {
      setSavingEdit(false);
    }
  };

  const handleSaveBody = async () => {
    setSavingEdit(true);
    try {
      await onUpdatePr({ body: bodyDraft });
      setEditingBody(false);
    } catch {
      // App.tsx surfaces the error notice; keep the editor open for retry.
    } finally {
      setSavingEdit(false);
    }
  };

  const stateBadge =
    detail.state === "merged" ? (
      <span className="inline-flex items-center gap-1 rounded-full bg-[var(--merged)]/20 px-2 py-0.5 text-[10.5px] font-medium text-[var(--merged)]">
        <GitMerge className="h-3 w-3" />
        Merged
      </span>
    ) : detail.state === "closed" ? (
      <span className="inline-flex items-center gap-1 rounded-full bg-destructive/15 px-2 py-0.5 text-[10.5px] font-medium text-destructive-foreground">
        <GitPullRequestClosed className="h-3 w-3" />
        Closed
      </span>
    ) : detail.isDraft ? (
      <span className="inline-flex items-center gap-1 rounded-full bg-secondary px-2 py-0.5 text-[10.5px] font-medium text-muted-foreground">
        <GitPullRequestDraft className="h-3 w-3" />
        Draft
      </span>
    ) : (
      <span className="inline-flex items-center gap-1 rounded-full bg-success/15 px-2 py-0.5 text-[10.5px] font-medium text-success-foreground">
        <GitPullRequest className="h-3 w-3" />
        Open
      </span>
    );

  return (
    <div
      className="flex h-full flex-col overflow-hidden bg-background text-foreground"
      onClick={() => {
        if (actionsMenuOpen || mergeMethodOpen || reviewerPickerOpen || labelPickerOpen || confirmingAction) {
          closeAllPopovers();
        }
      }}
    >
      {/* Header */}
      <div className="border-b border-border bg-card px-3 py-2.5">
        <div className="flex items-center justify-between gap-2">
          <div className="flex min-w-0 items-center gap-1.5">
            <button
              type="button"
              onClick={onBackToInbox}
              title="Pull requests inbox"
              className="inline-flex h-6 items-center gap-1 rounded border border-border bg-secondary/40 px-1.5 text-[11px] text-muted-foreground hover:bg-secondary hover:text-foreground"
            >
              <ArrowLeft className="h-3 w-3" />
              <span>Inbox</span>
            </button>
            <span className="truncate font-mono text-[11px] text-muted-foreground">
              {detail.repository}#{detail.number}
            </span>
          </div>
          <div className="flex shrink-0 items-center gap-1">
            <button
              type="button"
              onClick={onRefresh}
              disabled={refreshing}
              title="Refresh pull request"
              className="inline-flex h-6 w-6 items-center justify-center rounded border border-border bg-secondary/40 text-muted-foreground hover:bg-secondary hover:text-foreground disabled:opacity-50"
            >
              <RefreshCw className={`h-3 w-3 ${refreshing ? "animate-spin" : ""}`} />
            </button>
            <button
              type="button"
              onClick={() => onOpenExternal(detail.url)}
              title="Open in browser"
              className="inline-flex h-6 w-6 items-center justify-center rounded border border-border bg-secondary/40 text-muted-foreground hover:bg-secondary hover:text-foreground"
            >
              <ExternalLink className="h-3 w-3" />
            </button>
            {hasOverflowActions && (
              <div className="relative" onClick={(e) => e.stopPropagation()}>
                <button
                  type="button"
                  onClick={() => {
                    const next = !actionsMenuOpen;
                    closeAllPopovers();
                    setActionsMenuOpen(next);
                  }}
                  title="Pull request actions"
                  className="inline-flex h-6 w-6 items-center justify-center rounded border border-border bg-secondary/40 text-muted-foreground hover:bg-secondary hover:text-foreground"
                >
                  <MoreHorizontal className="h-3.5 w-3.5" />
                </button>
                {actionsMenuOpen && (
                  <div className="absolute right-0 top-7 z-30 w-52 rounded-md border border-border bg-popover p-1 shadow-xl">
                    {detail.state === "open" && detail.isDraft && actions.has("ready") && (
                      <button
                        type="button"
                        disabled={actionPending}
                        onClick={() => {
                          closeAllPopovers();
                          void onRunAction("ready");
                        }}
                        className="flex w-full items-center rounded px-2 py-1.5 text-left text-xs hover:bg-accent"
                      >
                        Mark ready for review
                      </button>
                    )}
                    {detail.state === "open" && !detail.isDraft && actions.has("draft") && (
                      <button
                        type="button"
                        disabled={actionPending}
                        onClick={() => {
                          closeAllPopovers();
                          void onRunAction("draft");
                        }}
                        className="flex w-full items-center rounded px-2 py-1.5 text-left text-xs hover:bg-accent"
                      >
                        Convert to draft
                      </button>
                    )}
                    {detail.state === "open" &&
                      actions.has("update-branch") &&
                      updateMethods.map((method) => (
                        <button
                          key={method}
                          type="button"
                          disabled={actionPending}
                          onClick={() => {
                            closeAllPopovers();
                            void onRunAction("update-branch", { updateMethod: method });
                          }}
                          className="flex w-full items-center rounded px-2 py-1.5 text-left text-xs hover:bg-accent"
                        >
                          {updateMethods.length > 1
                            ? `Update branch (${method})`
                            : "Update branch"}
                        </button>
                      ))}
                    {detail.state === "open" &&
                      !detail.autoMergeEnabled &&
                      actions.has("enable-auto-merge") &&
                      mergeMethods.length > 0 && (
                        <button
                          type="button"
                          disabled={actionPending}
                          onClick={() => {
                            closeAllPopovers();
                            void onRunAction("enable-auto-merge", {
                              mergeMethod: effectiveMergeMethod,
                            });
                          }}
                          className="flex w-full items-center rounded px-2 py-1.5 text-left text-xs hover:bg-accent"
                        >
                          Enable auto-merge ({effectiveMergeMethod})
                        </button>
                      )}
                    {detail.state === "open" &&
                      detail.autoMergeEnabled &&
                      actions.has("disable-auto-merge") && (
                        <button
                          type="button"
                          disabled={actionPending}
                          onClick={() => {
                            closeAllPopovers();
                            void onRunAction("disable-auto-merge");
                          }}
                          className="flex w-full items-center rounded px-2 py-1.5 text-left text-xs hover:bg-accent"
                        >
                          Disable auto-merge
                        </button>
                      )}
                    {detail.state === "open" &&
                      (detail.workflowApprovalsRequired ?? 0) > 0 &&
                      actions.has("approve-workflows") && (
                        <button
                          type="button"
                          disabled={actionPending}
                          onClick={() => {
                            closeAllPopovers();
                            void onRunAction("approve-workflows");
                          }}
                          className="flex w-full items-center rounded px-2 py-1.5 text-left text-xs hover:bg-accent"
                        >
                          Approve workflows
                        </button>
                      )}
                    {detail.state === "open" && actions.has("close") && (
                      <button
                        type="button"
                        disabled={actionPending}
                        onClick={() => triggerDestructiveAction("close")}
                        className={`flex w-full items-center rounded px-2 py-1.5 text-left text-xs text-destructive-foreground ${
                          confirmingAction === "close"
                            ? "bg-destructive/15 font-medium"
                            : "hover:bg-accent"
                        }`}
                      >
                        {confirmingAction === "close"
                          ? "Click again to confirm close"
                          : "Close pull request"}
                      </button>
                    )}
                    {detail.state === "closed" && actions.has("reopen") && (
                      <button
                        type="button"
                        disabled={actionPending}
                        onClick={() => {
                          closeAllPopovers();
                          void onRunAction("reopen");
                        }}
                        className="flex w-full items-center rounded px-2 py-1.5 text-left text-xs hover:bg-accent"
                      >
                        Reopen pull request
                      </button>
                    )}
                    {detail.state === "merged" && actions.has("revert") && (
                      <button
                        type="button"
                        disabled={actionPending}
                        onClick={() => triggerDestructiveAction("revert")}
                        className={`flex w-full items-center rounded px-2 py-1.5 text-left text-xs ${
                          confirmingAction === "revert"
                            ? "bg-warning/20 font-medium text-warning-foreground"
                            : "hover:bg-accent"
                        }`}
                      >
                        {confirmingAction === "revert"
                          ? "Click again to confirm revert"
                          : "Revert pull request"}
                      </button>
                    )}
                    {detail.state !== "open" && actions.has("delete-branch") && (
                      <button
                        type="button"
                        disabled={actionPending}
                        onClick={() => triggerDestructiveAction("delete-branch")}
                        className={`flex w-full items-center rounded px-2 py-1.5 text-left text-xs text-destructive-foreground ${
                          confirmingAction === "delete-branch"
                            ? "bg-destructive/15 font-medium"
                            : "hover:bg-accent"
                        }`}
                      >
                        {confirmingAction === "delete-branch"
                          ? "Click again to delete branch"
                          : "Delete branch"}
                      </button>
                    )}
                  </div>
                )}
              </div>
            )}
          </div>
        </div>

        {/* Title */}
        <div className="mt-2">
          {editingTitle ? (
            <div className="flex items-center gap-1.5">
              <input
                type="text"
                value={titleDraft}
                onChange={(e) => setTitleDraft(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void handleSaveTitle();
                  if (e.key === "Escape") setEditingTitle(false);
                }}
                className="flex-1 rounded border border-border bg-shell-field px-2 py-1 text-xs font-semibold text-foreground focus:border-ring focus:outline-none"
              />
              <button
                type="button"
                disabled={savingEdit}
                onClick={() => void handleSaveTitle()}
                className="rounded bg-primary px-2 py-1 text-[11px] font-medium text-primary-foreground"
              >
                Save
              </button>
              <button
                type="button"
                onClick={() => setEditingTitle(false)}
                className="rounded p-1 text-muted-foreground hover:text-foreground"
              >
                <X className="h-3.5 w-3.5" />
              </button>
            </div>
          ) : (
            <div className="group flex items-start justify-between gap-1.5">
              <h1 className="text-[13.5px] font-semibold leading-snug text-foreground">
                {detail.title}
              </h1>
              {canEdit && (
                <button
                  type="button"
                  onClick={() => {
                    setTitleDraft(detail.title);
                    setEditingTitle(true);
                  }}
                  title="Edit title"
                  className="shrink-0 rounded p-1 text-muted-foreground opacity-60 hover:bg-secondary hover:text-foreground group-hover:opacity-100"
                >
                  <Edit3 className="h-3 w-3" />
                </button>
              )}
            </div>
          )}
        </div>

        {/* Status pills + branch + diff stats */}
        <div className="mt-2 flex flex-wrap items-center gap-1.5 text-[11px]">
          {stateBadge}
          {detail.mergeability === "conflicting" && detail.state === "open" && (
            <span className="inline-flex items-center gap-1 rounded-full bg-destructive/15 px-2 py-0.5 text-[10.5px] text-destructive-foreground">
              <AlertTriangle className="h-3 w-3" />
              Conflicts
            </span>
          )}
          {detail.autoMergeEnabled && detail.state === "open" && (
            <span className="rounded-full bg-info/15 px-2 py-0.5 text-[10.5px] text-info-foreground">
              Auto-merge ({detail.autoMergeMethod ?? "merge"})
            </span>
          )}
          {detail.baseComparison === "behind" && (detail.behindBy ?? 0) > 0 && (
            <span className="rounded-full bg-warning/15 px-2 py-0.5 text-[10.5px] text-warning-foreground">
              Behind by {detail.behindBy}
            </span>
          )}
          <button
            type="button"
            onClick={() => void handleCopyBranch()}
            title="Copy head branch"
            className="inline-flex max-w-full items-center gap-1 rounded bg-secondary/60 px-1.5 py-0.5 font-mono text-[10.5px] text-muted-foreground hover:text-foreground"
          >
            <GitBranch className="h-3 w-3 shrink-0" />
            <span className="truncate">{detail.headBranch}</span>
            <span className="opacity-60">→</span>
            <span className="truncate">{detail.baseBranch}</span>
            {copiedBranch ? (
              <Check className="h-2.5 w-2.5 text-success-foreground" />
            ) : (
              <Copy className="h-2.5 w-2.5 opacity-60" />
            )}
          </button>
          <span className="font-mono text-[10.5px] tabular-nums">
            <span className="text-success-foreground">+{detail.additions}</span>{" "}
            <span className="text-destructive-foreground">-{detail.deletions}</span>{" "}
            <span className="text-muted-foreground">({detail.changedFiles} files)</span>
          </span>
        </div>

        {/* Metadata + Primary Merge / Reviewers / Labels */}
        <div className="mt-2 flex flex-wrap items-center justify-between gap-2 text-[11px] text-muted-foreground">
          <div className="flex flex-wrap items-center gap-1.5">
            {detail.author?.login && <span>by @{detail.author.login}</span>}
            <span>· updated {formatRelativeTime(detail.updatedAt)}</span>
            {/* Reviewers button */}
            <div className="relative" onClick={(e) => e.stopPropagation()}>
              <button
                type="button"
                disabled={!canPickReviewers}
                onClick={() => {
                  const next = !reviewerPickerOpen;
                  closeAllPopovers();
                  setReviewerPickerOpen(next);
                  if (next) onLoadReviewers();
                }}
                className="inline-flex items-center gap-1 rounded border border-border bg-secondary/40 px-1.5 py-0.5 text-[10.5px] text-foreground hover:bg-secondary disabled:cursor-default disabled:opacity-70"
              >
                <Users className="h-3 w-3" />
                <span>
                  {detail.reviewers.length > 0
                    ? detail.reviewers.map((r) => `@${r.login}`).join(", ")
                    : "Reviewers"}
                </span>
              </button>
              {reviewerPickerOpen && (
                <div className="absolute left-0 top-6 z-30 max-h-52 w-56 overflow-y-auto rounded-md border border-border bg-popover p-1.5 shadow-xl">
                  <div className="mb-1 flex items-center justify-between px-1 text-[10.5px] font-medium text-muted-foreground">
                    <span>Request reviewers</span>
                    <button type="button" onClick={() => setReviewerPickerOpen(false)}>
                      <X className="h-3 w-3" />
                    </button>
                  </div>
                  {reviewersLoading ? (
                    <div className="flex items-center justify-center py-3 text-xs text-muted-foreground">
                      <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    </div>
                  ) : reviewerCandidates.length === 0 ? (
                    <div className="px-1 py-2 text-[11px] text-muted-foreground">
                      No reviewer candidates.
                    </div>
                  ) : (
                    reviewerCandidates.map((cand) => (
                      <button
                        key={`${cand.kind}:${cand.id}`}
                        type="button"
                        onClick={() => void onToggleReviewer(cand)}
                        className="flex w-full items-center justify-between rounded px-2 py-1 text-left text-xs hover:bg-accent"
                      >
                        <span className="truncate">@{cand.login}</span>
                        {cand.isRequested && (
                          <Check className="h-3.5 w-3.5 shrink-0 text-success-foreground" />
                        )}
                      </button>
                    ))
                  )}
                </div>
              )}
            </div>

            {/* Labels button */}
            <div className="relative" onClick={(e) => e.stopPropagation()}>
              <button
                type="button"
                disabled={!canPickLabels}
                onClick={() => {
                  const next = !labelPickerOpen;
                  closeAllPopovers();
                  setLabelPickerOpen(next);
                  if (next) onLoadLabels();
                }}
                className="inline-flex items-center gap-1 rounded border border-border bg-secondary/40 px-1.5 py-0.5 text-[10.5px] text-foreground hover:bg-secondary disabled:cursor-default disabled:opacity-70"
              >
                <Tag className="h-3 w-3" />
                <span>{detail.labels.length > 0 ? `${detail.labels.length} labels` : "Labels"}</span>
              </button>
              {labelPickerOpen && (
                <div className="absolute left-0 top-6 z-30 max-h-52 w-56 overflow-y-auto rounded-md border border-border bg-popover p-1.5 shadow-xl">
                  <div className="mb-1 flex items-center justify-between px-1 text-[10.5px] font-medium text-muted-foreground">
                    <span>Labels</span>
                    <button type="button" onClick={() => setLabelPickerOpen(false)}>
                      <X className="h-3 w-3" />
                    </button>
                  </div>
                  {labelsLoading ? (
                    <div className="flex items-center justify-center py-3 text-xs text-muted-foreground">
                      <Loader2 className="h-3.5 w-3.5 animate-spin" />
                    </div>
                  ) : labelCandidates.length === 0 ? (
                    <div className="px-1 py-2 text-[11px] text-muted-foreground">No labels.</div>
                  ) : (
                    labelCandidates.map((cand) => (
                      <button
                        key={cand.name}
                        type="button"
                        onClick={() => void onToggleLabel(cand)}
                        className="flex w-full items-center justify-between rounded px-2 py-1 text-left text-xs hover:bg-accent"
                      >
                        <span className="flex items-center gap-1.5 truncate">
                          {cand.color && (
                            <span
                              className="h-2.5 w-2.5 shrink-0 rounded-full"
                              style={{ backgroundColor: `#${cand.color.replace(/^#/, "")}` }}
                            />
                          )}
                          <span className="truncate">{cand.name}</span>
                        </span>
                        {cand.isApplied && (
                          <Check className="h-3.5 w-3.5 shrink-0 text-success-foreground" />
                        )}
                      </button>
                    ))
                  )}
                </div>
              )}
            </div>
          </div>

          {/* Primary merge button */}
          {detail.state === "open" &&
            !detail.isDraft &&
            actions.has("merge") &&
            mergeMethods.length > 0 && (
              <div className="relative inline-flex items-center" onClick={(e) => e.stopPropagation()}>
                <button
                  type="button"
                  disabled={actionPending}
                  onClick={() =>
                    triggerDestructiveAction("merge", { mergeMethod: effectiveMergeMethod })
                  }
                  className={`inline-flex h-6 items-center gap-1 ${
                    mergeMethods.length > 1 ? "rounded-l" : "rounded"
                  } ${
                    confirmingAction === "merge" ? "bg-warning" : "bg-success"
                  } px-2.5 text-[11px] font-medium text-primary-foreground hover:opacity-90 disabled:opacity-50`}
                >
                  {actionPending ? (
                    <Loader2 className="h-3 w-3 animate-spin" />
                  ) : (
                    <GitMerge className="h-3 w-3" />
                  )}
                  <span className="capitalize">
                    {confirmingAction === "merge"
                      ? `Confirm ${effectiveMergeMethod}?`
                      : effectiveMergeMethod}
                  </span>
                </button>
                {mergeMethods.length > 1 && (
                  <button
                    type="button"
                    onClick={() => {
                      const next = !mergeMethodOpen;
                      closeAllPopovers();
                      setMergeMethodOpen(next);
                    }}
                    className="inline-flex h-6 items-center rounded-r border-l border-background/25 bg-success px-1 text-primary-foreground hover:opacity-90"
                  >
                    <ChevronDown className="h-3 w-3" />
                  </button>
                )}
                {mergeMethodOpen && (
                  <div className="absolute right-0 top-7 z-30 w-36 rounded-md border border-border bg-popover p-1 shadow-xl">
                    {mergeMethods.map((method) => (
                      <button
                        key={method}
                        type="button"
                        onClick={() => {
                          setSelectedMergeMethod(method);
                          setMergeMethodOpen(false);
                        }}
                        className="flex w-full items-center justify-between rounded px-2 py-1 text-xs capitalize hover:bg-accent"
                      >
                        <span>{method}</span>
                        {effectiveMergeMethod === method && <Check className="h-3 w-3" />}
                      </button>
                    ))}
                  </div>
                )}
              </div>
            )}
        </div>

        {/* Applied label chips */}
        {detail.labels.length > 0 && (
          <div className="mt-1.5 flex flex-wrap gap-1">
            {detail.labels.map((label) => (
              <span
                key={label.name}
                className="rounded-full border border-border px-1.5 py-0.2 text-[10px] text-foreground"
                style={
                  label.color
                    ? {
                        borderColor: `#${label.color.replace(/^#/, "")}66`,
                        backgroundColor: `#${label.color.replace(/^#/, "")}22`,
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

      {/* Notice banner */}
      {notice && (
        <div className="flex items-center justify-between gap-2 border-b border-border bg-warning/12 px-3 py-1.5 text-[11px] text-warning-foreground">
          <span className="break-words">{notice}</span>
          <button type="button" onClick={onDismissNotice} className="shrink-0 hover:opacity-75">
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      )}

      {/* Tabs */}
      <div className="flex items-center gap-1 border-b border-border bg-card/70 px-3 pt-1.5">
        {(
          [
            ["description", "Description", null],
            [
              "checks",
              "Checks",
              checksSummary.total > 0
                ? `${checksSummary.passing}/${checksSummary.total}`
                : null,
            ],
            [
              "timeline",
              "Timeline",
              unresolvedThreadCount > 0 ? `${unresolvedThreadCount} open` : null,
            ],
            ["code", "Code", `${detail.changedFiles}`],
          ] as Array<[DetailTab, string, string | null]>
        ).map(([id, label, badge]) => (
          <button
            key={id}
            type="button"
            onClick={() => onTabChange(id)}
            className={`inline-flex items-center gap-1.5 border-b-2 px-2.5 py-1.5 text-xs transition-colors ${
              activeTab === id
                ? "border-primary font-medium text-foreground"
                : "border-transparent text-muted-foreground hover:text-foreground"
            }`}
          >
            <span>{label}</span>
            {badge && (
              <span
                className={`rounded px-1 py-0.2 text-[10px] tabular-nums ${
                  id === "checks" && checksSummary.failing > 0
                    ? "bg-destructive/20 text-destructive-foreground"
                    : id === "timeline" && unresolvedThreadCount > 0
                      ? "bg-warning/20 text-warning-foreground"
                      : "bg-secondary text-muted-foreground"
                }`}
              >
                {badge}
              </span>
            )}
          </button>
        ))}
      </div>

      {/* Tab Body */}
      <div className="min-h-0 flex-1 overflow-hidden">
        {activeTab === "description" && (
          <div className="h-full overflow-y-auto p-3">
            <div className="mb-2 flex items-center justify-between">
              <span className="text-[11px] font-medium text-muted-foreground">Description</span>
              {canEdit && !editingBody && (
                <button
                  type="button"
                  onClick={() => {
                    setBodyDraft(detail.body);
                    setEditingBody(true);
                  }}
                  className="inline-flex items-center gap-1 rounded border border-border bg-secondary/40 px-2 py-0.5 text-[11px] text-foreground hover:bg-secondary"
                >
                  <Edit3 className="h-3 w-3" />
                  <span>Edit</span>
                </button>
              )}
            </div>
            {editingBody ? (
              <div className="space-y-2">
                <textarea
                  rows={10}
                  value={bodyDraft}
                  onChange={(e) => setBodyDraft(e.target.value)}
                  className="w-full rounded-md border border-border bg-shell-field p-2.5 font-mono text-xs text-foreground focus:border-ring focus:outline-none"
                />
                <div className="flex justify-end gap-1.5">
                  <button
                    type="button"
                    onClick={() => setEditingBody(false)}
                    className="rounded px-2.5 py-1 text-xs text-muted-foreground hover:text-foreground"
                  >
                    Cancel
                  </button>
                  <button
                    type="button"
                    disabled={savingEdit}
                    onClick={() => void handleSaveBody()}
                    className="rounded bg-primary px-3 py-1 text-xs font-medium text-primary-foreground disabled:opacity-50"
                  >
                    Save
                  </button>
                </div>
              </div>
            ) : (
              <div className="rounded-md border border-border bg-card p-3">
                <MarkdownBody
                  content={detail.body}
                  emptyText="No description provided."
                  onOpenExternal={onOpenExternal}
                />
                <ReactionsBar
                  reactions={activity?.reactions}
                  enabled={reactionsEnabled}
                  onToggle={(content, reacted) => onToggleReaction(null, content, reacted)}
                />
              </div>
            )}
          </div>
        )}

        {activeTab === "checks" && (
          <div className="flex h-full flex-col overflow-hidden">
            <div className="flex items-center justify-between gap-2 border-b border-border bg-card/60 px-3 py-2 text-xs">
              <div className="flex items-center gap-2 text-muted-foreground">
                <span className="text-success-foreground">{checksSummary.passing} passed</span>
                <span>·</span>
                <span
                  className={
                    checksSummary.failing > 0 ? "text-destructive-foreground" : undefined
                  }
                >
                  {checksSummary.failing} failed
                </span>
                <span>·</span>
                <span
                  className={checksSummary.pending > 0 ? "text-warning-foreground" : undefined}
                >
                  {checksSummary.pending} pending
                </span>
              </div>
              {failingChecks.length > 0 && (
                <button
                  type="button"
                  onClick={() => onFixFailingChecks(failingChecks)}
                  className="inline-flex items-center gap-1 rounded bg-primary px-2.5 py-1 text-[11px] font-medium text-primary-foreground hover:opacity-90"
                >
                  <Sparkles className="h-3 w-3" />
                  <span>Fix failing checks</span>
                </button>
              )}
            </div>
            <div className="flex-1 overflow-y-auto p-3">
              {detail.checks.length === 0 ? (
                <div className="py-10 text-center text-xs text-muted-foreground">
                  No CI checks reported yet.
                </div>
              ) : (
                <div className="divide-y divide-border rounded-md border border-border bg-card">
                  {detail.checks.map((check, idx) => (
                    <div
                      key={`${check.name}-${idx}`}
                      className="flex items-center justify-between gap-2 px-3 py-2 text-xs"
                    >
                      <div className="flex min-w-0 items-center gap-2">
                        {check.status === "success" ? (
                          <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-success-foreground" />
                        ) : check.status === "failure" ||
                          check.status === "action-required" ||
                          check.status === "cancelled" ? (
                          <XCircle className="h-3.5 w-3.5 shrink-0 text-destructive-foreground" />
                        ) : check.status === "pending" ? (
                          <Clock className="h-3.5 w-3.5 shrink-0 text-warning-foreground" />
                        ) : (
                          <Clock className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
                        )}
                        <div className="min-w-0">
                          <div className="flex items-center gap-1.5">
                            <span className="truncate font-medium text-foreground">
                              {check.name}
                            </span>
                            {check.required && (
                              <span className="rounded bg-secondary px-1 py-0.2 text-[9.5px] text-muted-foreground">
                                Required
                              </span>
                            )}
                          </div>
                          {check.description && (
                            <div className="truncate text-[11px] text-muted-foreground">
                              {check.description}
                            </div>
                          )}
                        </div>
                      </div>
                      {check.url && (
                        <button
                          type="button"
                          onClick={() => onOpenExternal(check.url!)}
                          className="inline-flex shrink-0 items-center gap-1 rounded border border-border bg-secondary/40 px-2 py-0.5 text-[10.5px] text-muted-foreground hover:bg-secondary hover:text-foreground"
                        >
                          <span>Details</span>
                          <ExternalLink className="h-2.5 w-2.5" />
                        </button>
                      )}
                    </div>
                  ))}
                </div>
              )}
            </div>
          </div>
        )}

        {activeTab === "timeline" && (
          <TimelineTab
            detail={detail}
            activity={activity}
            loadingActivity={loadingActivity}
            onAddComment={onAddComment}
            onReplyThread={onReplyThread}
            onResolveThread={onResolveThread}
            onSubmitReview={onSubmitReview}
            onToggleReaction={onToggleReaction}
            onFixReviewThreads={onFixReviewThreads}
            onOpenExternal={onOpenExternal}
            onJumpToFile={onJumpToFile}
          />
        )}

        {activeTab === "code" && (
          <CodeTab
            files={codeFiles}
            loadingFiles={loadingCodeFiles}
            filesError={codeFilesError}
            viewedStates={viewedStates}
            canToggleViewed={canToggleViewed}
            diffsByPath={diffsByPath}
            selectedPath={selectedFilePath}
            reviewThreads={activity?.reviewThreads ?? []}
            canReply={detail.capabilities.review.reply && detail.viewerPermissions.comment}
            canResolve={detail.capabilities.review.resolve && detail.viewerPermissions.resolve}
            reactionsEnabled={reactionsEnabled}
            onSelectFile={onSelectFile}
            onToggleViewed={onToggleViewed}
            onReplyThread={onReplyThread}
            onResolveThread={onResolveThread}
            onToggleReaction={onToggleReaction}
            onOpenExternal={onOpenExternal}
          />
        )}
      </div>
    </div>
  );
}
