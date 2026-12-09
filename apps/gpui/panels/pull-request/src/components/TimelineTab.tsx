import {
  Check,
  CheckCircle2,
  GitCommitHorizontal,
  Loader2,
  MessageSquare,
  Send,
  Sparkles,
} from "lucide-react";
import { useMemo, useState } from "react";
import { MarkdownBody } from "@/components/MarkdownBody";
import { ReactionsBar } from "@/components/ReactionsBar";
import {
  availableReviewVerdicts,
  canSubmitReview,
  formatRelativeTime,
} from "@/lib/prLogic";
import type {
  IssueReactionContent,
  PullRequestActivity,
  PullRequestDetail,
  PullRequestReviewThread,
  PullRequestReviewVerdict,
} from "@/types";

interface TimelineTabProps {
  detail: PullRequestDetail;
  activity: PullRequestActivity | null;
  loadingActivity: boolean;
  onAddComment: (body: string) => Promise<void>;
  onReplyThread: (threadId: string, body: string) => Promise<void>;
  onResolveThread: (threadId: string, resolved: boolean) => Promise<void>;
  onSubmitReview: (verdict: PullRequestReviewVerdict, body: string) => Promise<void>;
  onToggleReaction: (
    subjectId: string | null,
    content: IssueReactionContent,
    reacted: boolean,
  ) => void;
  onFixReviewThreads: (threads: PullRequestReviewThread[]) => void;
  onOpenExternal: (url: string) => void;
  onJumpToFile: (path: string) => void;
}

type TimelineFilter = "all" | "unresolved" | "comments" | "commits";

export function TimelineTab({
  detail,
  activity,
  loadingActivity,
  onAddComment,
  onReplyThread,
  onResolveThread,
  onSubmitReview,
  onToggleReaction,
  onFixReviewThreads,
  onOpenExternal,
  onJumpToFile,
}: TimelineTabProps) {
  const [filter, setFilter] = useState<TimelineFilter>("all");
  const [commentText, setCommentText] = useState("");
  const [submittingComment, setSubmittingComment] = useState(false);
  const [replyDrafts, setReplyDrafts] = useState<Record<string, string>>({});
  const [busyThread, setBusyThread] = useState<string | null>(null);
  const [reviewOpen, setReviewOpen] = useState(false);
  const verdicts = useMemo(() => availableReviewVerdicts(detail), [detail]);
  const [verdict, setVerdict] = useState<PullRequestReviewVerdict>(verdicts[0] ?? "comment");
  const [reviewBody, setReviewBody] = useState("");
  const [submittingReview, setSubmittingReview] = useState(false);

  const canComment = detail.capabilities.comment && detail.viewerPermissions.comment;
  const canReply = detail.capabilities.review.reply && detail.viewerPermissions.comment;
  const canResolve = detail.capabilities.review.resolve && detail.viewerPermissions.resolve;
  const reactionsEnabled = Boolean(detail.capabilities.reactions);

  const reviewThreads = activity?.reviewThreads ?? [];
  const unresolvedThreads = useMemo(
    () => reviewThreads.filter((t) => !t.isResolved),
    [reviewThreads],
  );
  const comments = activity?.comments ?? [];
  const commits = activity?.commits ?? [];

  const effectiveVerdict = verdicts.includes(verdict) ? verdict : verdicts[0] ?? "comment";
  const reviewValid =
    verdicts.length > 0 && canSubmitReview(effectiveVerdict, reviewBody, detail.provider);

  const handlePostComment = async () => {
    const trimmed = commentText.trim();
    if (!trimmed) return;
    setSubmittingComment(true);
    try {
      await onAddComment(trimmed);
      setCommentText("");
    } catch {
      // App.tsx surfaces the error notice; preserve draft text for retry.
    } finally {
      setSubmittingComment(false);
    }
  };

  const handleReply = async (threadId: string) => {
    const trimmed = (replyDrafts[threadId] ?? "").trim();
    if (!trimmed) return;
    setBusyThread(threadId);
    try {
      await onReplyThread(threadId, trimmed);
      setReplyDrafts((prev) => ({ ...prev, [threadId]: "" }));
    } catch {
      // App.tsx surfaces the error notice; preserve draft text for retry.
    } finally {
      setBusyThread(null);
    }
  };

  const handleReviewSubmit = async () => {
    if (!reviewValid) return;
    setSubmittingReview(true);
    try {
      await onSubmitReview(effectiveVerdict, reviewBody.trim());
      setReviewBody("");
      setReviewOpen(false);
    } catch {
      // App.tsx surfaces the error notice; keep the review composer open for retry.
    } finally {
      setSubmittingReview(false);
    }
  };

  if (loadingActivity && !activity) {
    return (
      <div className="flex h-40 items-center justify-center gap-2 text-xs text-muted-foreground">
        <Loader2 className="h-4 w-4 animate-spin" />
        <span>Loading timeline…</span>
      </div>
    );
  }

  return (
    <div className="flex h-full flex-col overflow-hidden">
      {/* Filter & Review bar */}
      <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border bg-card/60 px-3 py-2">
        <div className="flex items-center gap-1">
          {(
            [
              ["all", "All"],
              ["unresolved", `Unresolved (${unresolvedThreads.length})`],
              ["comments", `Comments (${comments.length})`],
              ["commits", `Commits (${commits.length})`],
            ] as Array<[TimelineFilter, string]>
          ).map(([id, label]) => (
            <button
              key={id}
              type="button"
              onClick={() => setFilter(id)}
              className={`rounded px-2 py-0.5 text-[11px] transition-colors ${
                filter === id
                  ? "bg-accent font-medium text-accent-foreground"
                  : "text-muted-foreground hover:bg-secondary/60 hover:text-foreground"
              }`}
            >
              {label}
            </button>
          ))}
        </div>
        <div className="flex items-center gap-1.5">
          {unresolvedThreads.length > 0 && (
            <button
              type="button"
              onClick={() => onFixReviewThreads(unresolvedThreads)}
              className="inline-flex items-center gap-1 rounded border border-border bg-secondary/50 px-2 py-0.5 text-[11px] text-foreground hover:bg-secondary"
            >
              <Sparkles className="h-3 w-3 text-info-foreground" />
              <span>Fix comments</span>
            </button>
          )}
          {verdicts.length > 0 && (
            <button
              type="button"
              onClick={() => setReviewOpen((o) => !o)}
              className="inline-flex items-center gap-1 rounded bg-primary px-2 py-0.5 text-[11px] font-medium text-primary-foreground hover:opacity-90"
            >
              <CheckCircle2 className="h-3 w-3" />
              <span>Review</span>
            </button>
          )}
        </div>
      </div>

      {/* Submit review drawer */}
      {reviewOpen && verdicts.length > 0 && (
        <div className="border-b border-border bg-muted/40 p-3">
          <div className="mb-2 flex items-center gap-1.5">
            {verdicts.map((v) => (
              <button
                key={v}
                type="button"
                onClick={() => setVerdict(v)}
                className={`rounded border px-2 py-0.5 text-[11px] capitalize ${
                  effectiveVerdict === v
                    ? v === "approve"
                      ? "border-success/60 bg-success/15 text-success-foreground"
                      : v === "request-changes"
                        ? "border-destructive/60 bg-destructive/15 text-destructive-foreground"
                        : "border-primary/60 bg-primary/15 text-foreground"
                    : "border-border bg-secondary/40 text-muted-foreground hover:text-foreground"
                }`}
              >
                {v.replace("-", " ")}
              </button>
            ))}
          </div>
          <textarea
            rows={3}
            value={reviewBody}
            onChange={(e) => setReviewBody(e.target.value)}
            placeholder={
              effectiveVerdict === "approve"
                ? "Optional approval note…"
                : "Write review summary…"
            }
            className="w-full resize-none rounded-md border border-border bg-shell-field p-2 text-xs text-foreground placeholder:text-muted-foreground focus:border-ring focus:outline-none"
          />
          <div className="mt-2 flex items-center justify-end gap-1.5">
            <button
              type="button"
              onClick={() => setReviewOpen(false)}
              className="rounded px-2 py-1 text-[11px] text-muted-foreground hover:text-foreground"
            >
              Cancel
            </button>
            <button
              type="button"
              disabled={!reviewValid || submittingReview}
              onClick={() => void handleReviewSubmit()}
              className="inline-flex items-center gap-1 rounded bg-primary px-2.5 py-1 text-[11px] font-medium text-primary-foreground disabled:opacity-40"
            >
              {submittingReview && <Loader2 className="h-3 w-3 animate-spin" />}
              <span>Submit review</span>
            </button>
          </div>
        </div>
      )}

      {/* Timeline content */}
      <div className="flex-1 space-y-2.5 overflow-y-auto p-3">
        {/* Review threads */}
        {(filter === "all" || filter === "unresolved") &&
          (filter === "unresolved" ? unresolvedThreads : reviewThreads).map((thread) => (
            <div key={thread.id} className="rounded-md border border-border bg-card p-2.5">
              <div className="mb-1.5 flex items-center justify-between gap-2 text-[11px]">
                <button
                  type="button"
                  onClick={() => onJumpToFile(thread.path)}
                  className="truncate font-mono text-info-foreground hover:underline"
                >
                  {thread.path}
                  {thread.line ? `:${thread.line}` : ""}
                </button>
                <div className="flex shrink-0 items-center gap-1.5">
                  {thread.isOutdated && (
                    <span className="rounded bg-secondary px-1.5 py-0.2 text-[10px] text-muted-foreground">
                      Outdated
                    </span>
                  )}
                  {thread.isResolved && (
                    <span className="rounded bg-success/15 px-1.5 py-0.2 text-[10px] text-success-foreground">
                      Resolved
                    </span>
                  )}
                  {canResolve && thread.canResolve !== false && (
                    <button
                      type="button"
                      disabled={busyThread === thread.id}
                      onClick={async () => {
                        setBusyThread(thread.id);
                        try {
                          await onResolveThread(thread.id, !thread.isResolved);
                        } finally {
                          setBusyThread(null);
                        }
                      }}
                      className="inline-flex items-center gap-0.5 rounded border border-border bg-secondary/40 px-1.5 py-0.5 text-[10.5px] text-foreground hover:bg-secondary disabled:opacity-50"
                    >
                      <Check className="h-3 w-3" />
                      <span>{thread.isResolved ? "Unresolve" : "Resolve"}</span>
                    </button>
                  )}
                </div>
              </div>
              <div className="space-y-2">
                {thread.comments.map((comment) => (
                  <div key={comment.id} className="rounded bg-muted/40 px-2.5 py-1.5">
                    <div className="mb-0.5 flex items-center justify-between text-[11px] text-muted-foreground">
                      <span className="font-medium text-foreground">
                        @{comment.author?.login ?? "unknown"}
                      </span>
                      <span>{formatRelativeTime(comment.createdAt)}</span>
                    </div>
                    <MarkdownBody content={comment.body} onOpenExternal={onOpenExternal} />
                    <ReactionsBar
                      reactions={comment.reactions}
                      enabled={reactionsEnabled}
                      onToggle={(content, reacted) =>
                        onToggleReaction(comment.id, content, reacted)
                      }
                    />
                  </div>
                ))}
              </div>
              {canReply && (
                <div className="mt-2 flex items-center gap-1.5">
                  <input
                    type="text"
                    value={replyDrafts[thread.id] ?? ""}
                    onChange={(e) =>
                      setReplyDrafts((prev) => ({ ...prev, [thread.id]: e.target.value }))
                    }
                    onKeyDown={(e) => {
                      if (e.key === "Enter" && !e.shiftKey) {
                        e.preventDefault();
                        void handleReply(thread.id);
                      }
                    }}
                    placeholder="Reply…"
                    className="flex-1 rounded border border-border bg-shell-field px-2 py-1 text-xs text-foreground placeholder:text-muted-foreground focus:border-ring focus:outline-none"
                  />
                  <button
                    type="button"
                    disabled={busyThread === thread.id || !(replyDrafts[thread.id] ?? "").trim()}
                    onClick={() => void handleReply(thread.id)}
                    className="inline-flex h-6 items-center gap-1 rounded bg-primary px-2 text-[11px] font-medium text-primary-foreground disabled:opacity-40"
                  >
                    <Send className="h-3 w-3" />
                  </button>
                </div>
              )}
            </div>
          ))}

        {/* Issue / review comments */}
        {(filter === "all" || filter === "comments") &&
          comments.map((comment) => (
            <div key={comment.id} className="rounded-md border border-border bg-card p-2.5">
              <div className="mb-1 flex items-center justify-between gap-2 text-[11px] text-muted-foreground">
                <div className="flex items-center gap-1.5">
                  <MessageSquare className="h-3 w-3" />
                  <span className="font-medium text-foreground">
                    @{comment.author?.login ?? "unknown"}
                  </span>
                  {comment.reviewState && (
                    <span className="rounded bg-secondary px-1.5 py-0.2 text-[10px] uppercase">
                      {comment.reviewState.replace("_", " ")}
                    </span>
                  )}
                </div>
                <span>{formatRelativeTime(comment.createdAt)}</span>
              </div>
              <MarkdownBody content={comment.body} onOpenExternal={onOpenExternal} />
              <ReactionsBar
                reactions={comment.reactions}
                enabled={reactionsEnabled}
                onToggle={(content, reacted) => onToggleReaction(comment.id, content, reacted)}
              />
            </div>
          ))}

        {/* Commits */}
        {(filter === "all" || filter === "commits") && commits.length > 0 && (
          <div className="rounded-md border border-border bg-card">
            <div className="border-b border-border px-2.5 py-1.5 text-[11px] font-medium text-muted-foreground">
              Commits ({commits.length})
            </div>
            <div className="divide-y divide-border">
              {commits.map((commit) => (
                <div
                  key={commit.oid}
                  className="flex items-center justify-between gap-2 px-2.5 py-1.5 text-xs"
                >
                  <div className="flex min-w-0 items-center gap-1.5">
                    <GitCommitHorizontal className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
                    <span className="truncate text-foreground">{commit.messageHeadline}</span>
                  </div>
                  <div className="flex shrink-0 items-center gap-2 font-mono text-[10.5px] text-muted-foreground">
                    <span>{commit.oid.slice(0, 7)}</span>
                    <span>{formatRelativeTime(commit.committedDate)}</span>
                  </div>
                </div>
              ))}
            </div>
          </div>
        )}

        {filter === "unresolved" && unresolvedThreads.length === 0 && (
          <div className="py-10 text-center text-xs text-muted-foreground">
            All review threads are resolved.
          </div>
        )}
      </div>

      {/* Add top-level comment composer */}
      {canComment && (
        <div className="border-t border-border bg-card p-2.5">
          <div className="flex items-end gap-1.5">
            <textarea
              rows={2}
              value={commentText}
              onChange={(e) => setCommentText(e.target.value)}
              onKeyDown={(e) => {
                if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
                  e.preventDefault();
                  void handlePostComment();
                }
              }}
              placeholder="Leave a comment… (⌘↵ to send)"
              className="flex-1 resize-none rounded-md border border-border bg-shell-field px-2.5 py-1.5 text-xs text-foreground placeholder:text-muted-foreground focus:border-ring focus:outline-none"
            />
            <button
              type="button"
              disabled={submittingComment || !commentText.trim()}
              onClick={() => void handlePostComment()}
              className="inline-flex h-8 items-center gap-1 rounded-md bg-primary px-3 text-xs font-medium text-primary-foreground hover:opacity-90 disabled:opacity-40"
            >
              {submittingComment ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <Send className="h-3.5 w-3.5" />
              )}
              <span>Comment</span>
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
