import {
  Check,
  CheckSquare,
  FileCode2,
  Loader2,
  MessageSquare,
  Search,
  Send,
  Square,
} from "lucide-react";
import { useMemo, useState } from "react";
import { MarkdownBody } from "@/components/MarkdownBody";
import { ReactionsBar } from "@/components/ReactionsBar";
import type { CodeFileEntry, ParsedDiffFile } from "@/lib/diff";
import { formatRelativeTime } from "@/lib/prLogic";
import type {
  IssueReactionContent,
  PullRequestFileViewedState,
  PullRequestReviewThread,
} from "@/types";

export interface FileDiffState {
  status: "idle" | "loading" | "loaded" | "error";
  diff?: ParsedDiffFile;
  fullContentsLoaded?: boolean;
  error?: string;
}

interface CodeTabProps {
  files: CodeFileEntry[];
  loadingFiles: boolean;
  filesError: string | null;
  viewedStates: Record<string, PullRequestFileViewedState>;
  canToggleViewed: boolean;
  diffsByPath: Record<string, FileDiffState>;
  selectedPath: string | null;
  reviewThreads: PullRequestReviewThread[];
  canReply: boolean;
  canResolve: boolean;
  reactionsEnabled: boolean;
  onSelectFile: (path: string, opts?: { forceFullContents?: boolean }) => void;
  onToggleViewed: (path: string, viewed: boolean) => void;
  onReplyThread: (threadId: string, body: string) => Promise<void>;
  onResolveThread: (threadId: string, resolved: boolean) => Promise<void>;
  onToggleReaction: (subjectId: string | null, content: IssueReactionContent, reacted: boolean) => void;
  onOpenExternal: (url: string) => void;
}

export function CodeTab({
  files,
  loadingFiles,
  filesError,
  viewedStates,
  canToggleViewed,
  diffsByPath,
  selectedPath,
  reviewThreads,
  canReply,
  canResolve,
  reactionsEnabled,
  onSelectFile,
  onToggleViewed,
  onReplyThread,
  onResolveThread,
  onToggleReaction,
  onOpenExternal,
}: CodeTabProps) {
  const [filter, setFilter] = useState("");
  const [replyDrafts, setReplyDrafts] = useState<Record<string, string>>({});
  const [busyThread, setBusyThread] = useState<string | null>(null);

  const threadsByFile = useMemo(() => {
    const map = new Map<string, PullRequestReviewThread[]>();
    for (const thread of reviewThreads) {
      const list = map.get(thread.path) ?? [];
      list.push(thread);
      map.set(thread.path, list);
    }
    return map;
  }, [reviewThreads]);

  const filteredFiles = useMemo(() => {
    const needle = filter.trim().toLowerCase();
    if (!needle) return files;
    return files.filter((f) => f.path.toLowerCase().includes(needle));
  }, [files, filter]);

  const activeFile = useMemo(
    () => files.find((f) => f.path === selectedPath) ?? filteredFiles[0] ?? null,
    [files, filteredFiles, selectedPath],
  );

  const viewedCount = useMemo(
    () => files.filter((f) => viewedStates[f.path] === "viewed").length,
    [files, viewedStates],
  );

  const activeDiffState: FileDiffState | null = activeFile
    ? diffsByPath[activeFile.path] ??
      (activeFile.patch ? { status: "loaded", diff: activeFile.patch } : { status: "idle" })
    : null;

  const activeThreads = activeFile ? threadsByFile.get(activeFile.path) ?? [] : [];

  const handleReplySubmit = async (threadId: string) => {
    const body = (replyDrafts[threadId] ?? "").trim();
    if (!body) return;
    setBusyThread(threadId);
    try {
      await onReplyThread(threadId, body);
      setReplyDrafts((prev) => ({ ...prev, [threadId]: "" }));
    } catch {
      // App.tsx surfaces the error notice; preserve draft text for retry.
    } finally {
      setBusyThread(null);
    }
  };

  if (loadingFiles && files.length === 0) {
    return (
      <div className="flex h-40 items-center justify-center gap-2 text-xs text-muted-foreground">
        <Loader2 className="h-4 w-4 animate-spin" />
        <span>Loading diff…</span>
      </div>
    );
  }

  if (filesError && files.length === 0) {
    return <div className="p-3 text-xs text-destructive-foreground">{filesError}</div>;
  }

  if (files.length === 0) {
    return (
      <div className="flex h-40 items-center justify-center text-xs text-muted-foreground">
        No changed files available.
      </div>
    );
  }

  const renderInlineThread = (thread: PullRequestReviewThread) => (
    <div
      key={thread.id}
      className="my-1.5 rounded-md border border-border bg-card p-2.5 font-sans text-xs shadow-xs"
    >
      <div className="mb-1.5 flex items-center justify-between gap-2 text-[11px] text-muted-foreground">
        <span className="inline-flex items-center gap-1">
          <MessageSquare className="h-3 w-3" />
          <span>
            {thread.line ? `Line ${thread.line}` : "File comment"}
            {thread.isOutdated ? " · Outdated" : ""}
            {thread.isResolved ? " · Resolved" : ""}
          </span>
        </span>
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
            className="inline-flex items-center gap-1 rounded border border-border bg-secondary/40 px-1.5 py-0.5 text-[10.5px] text-foreground hover:bg-secondary disabled:opacity-50"
          >
            <Check className="h-3 w-3" />
            <span>{thread.isResolved ? "Unresolve" : "Resolve"}</span>
          </button>
        )}
      </div>
      <div className="space-y-2">
        {thread.comments.map((comment) => (
          <div key={comment.id} className="rounded bg-muted/40 px-2 py-1.5">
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
              onToggle={(content, reacted) => onToggleReaction(comment.id, content, reacted)}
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
                void handleReplySubmit(thread.id);
              }
            }}
            placeholder="Reply to thread…"
            className="flex-1 rounded border border-border bg-shell-field px-2 py-1 text-xs text-foreground placeholder:text-muted-foreground focus:border-ring focus:outline-none"
          />
          <button
            type="button"
            disabled={busyThread === thread.id || !(replyDrafts[thread.id] ?? "").trim()}
            onClick={() => void handleReplySubmit(thread.id)}
            className="inline-flex h-6 items-center gap-1 rounded bg-primary px-2 text-[11px] font-medium text-primary-foreground disabled:opacity-40"
          >
            <Send className="h-3 w-3" />
          </button>
        </div>
      )}
    </div>
  );

  const attachedThreadIds = new Set<string>();

  return (
    <div className="flex h-full flex-col overflow-hidden">
      {/* File picker bar */}
      <div className="flex flex-col gap-1.5 border-b border-border bg-card/70 p-2.5">
        <div className="flex items-center justify-between gap-2 text-[11px] text-muted-foreground">
          <span>
            {files.length} {files.length === 1 ? "file" : "files"}
            {canToggleViewed ? ` · ${viewedCount}/${files.length} viewed` : ""}
          </span>
          <div className="relative w-44">
            <Search className="pointer-events-none absolute left-2 top-1/2 h-3 w-3 -translate-y-1/2 text-muted-foreground" />
            <input
              type="text"
              value={filter}
              onChange={(e) => setFilter(e.target.value)}
              placeholder="Filter files…"
              className="w-full rounded border border-border bg-shell-field py-0.5 pl-6 pr-2 text-[11px] text-foreground placeholder:text-muted-foreground focus:border-ring focus:outline-none"
            />
          </div>
        </div>
        <div className="max-h-36 space-y-0.5 overflow-y-auto pr-0.5">
          {filteredFiles.map((file) => {
            const isSelected = activeFile?.path === file.path;
            const isViewed = viewedStates[file.path] === "viewed";
            const fileThreads = threadsByFile.get(file.path) ?? [];
            const unresolvedCount = fileThreads.filter((t) => !t.isResolved).length;
            const loadedDiff = diffsByPath[file.path]?.diff ?? file.patch;
            const adds = file.hasHostCounts ? file.additions : loadedDiff?.additions ?? 0;
            const dels = file.hasHostCounts ? file.deletions : loadedDiff?.deletions ?? 0;

            return (
              <div
                key={file.path}
                className={`flex items-center gap-1.5 rounded px-1.5 py-1 text-[11.5px] transition-colors ${
                  isSelected
                    ? "bg-accent text-accent-foreground"
                    : "text-foreground hover:bg-muted/70"
                }`}
              >
                {canToggleViewed && (
                  <button
                    type="button"
                    title={isViewed ? "Mark unviewed" : "Mark viewed"}
                    onClick={() => onToggleViewed(file.path, !isViewed)}
                    className="shrink-0 text-muted-foreground hover:text-foreground"
                  >
                    {isViewed ? (
                      <CheckSquare className="h-3.5 w-3.5 text-success-foreground" />
                    ) : (
                      <Square className="h-3.5 w-3.5" />
                    )}
                  </button>
                )}
                <button
                  type="button"
                  onClick={() => onSelectFile(file.path)}
                  className="flex min-w-0 flex-1 items-center justify-between gap-2 text-left"
                >
                  <span
                    className={`truncate font-mono text-[11px] ${
                      isViewed ? "text-muted-foreground line-through decoration-border" : ""
                    }`}
                  >
                    {file.path}
                  </span>
                  <span className="flex shrink-0 items-center gap-1.5 font-mono text-[10.5px] tabular-nums">
                    {unresolvedCount > 0 && (
                      <span className="inline-flex items-center gap-0.5 rounded bg-warning/15 px-1 text-warning-foreground">
                        <MessageSquare className="h-2.5 w-2.5" />
                        {unresolvedCount}
                      </span>
                    )}
                    <span className="text-success-foreground">+{adds}</span>
                    <span className="text-destructive-foreground">-{dels}</span>
                  </span>
                </button>
              </div>
            );
          })}
        </div>
      </div>

      {/* Active file diff */}
      {activeFile && (
        <div className="flex min-h-0 flex-1 flex-col overflow-hidden">
          <div className="flex items-center justify-between gap-2 border-b border-border bg-muted/40 px-3 py-1.5 text-[11px]">
            <div className="flex min-w-0 items-center gap-1.5">
              <FileCode2 className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
              <span className="truncate font-mono text-foreground">{activeFile.path}</span>
              {activeDiffState?.diff?.approximate && (
                <span className="shrink-0 rounded bg-warning/15 px-1.5 py-0.2 text-[10px] text-warning-foreground">
                  Approximate diff
                </span>
              )}
            </div>
            {canToggleViewed && (
              <button
                type="button"
                onClick={() =>
                  onToggleViewed(activeFile.path, viewedStates[activeFile.path] !== "viewed")
                }
                className="shrink-0 rounded border border-border bg-secondary/40 px-2 py-0.5 text-[10.5px] text-foreground hover:bg-secondary"
              >
                {viewedStates[activeFile.path] === "viewed" ? "Viewed" : "Mark viewed"}
              </button>
            )}
          </div>

          <div className="flex-1 overflow-auto bg-code-background font-mono text-[11.5px] leading-relaxed">
            {activeDiffState?.status === "loading" ? (
              <div className="flex h-32 items-center justify-center gap-2 font-sans text-xs text-muted-foreground">
                <Loader2 className="h-4 w-4 animate-spin" />
                <span>Loading file diff…</span>
              </div>
            ) : activeDiffState?.status === "error" ? (
              <div className="p-3 font-sans text-xs text-destructive-foreground">
                {activeDiffState.error}
              </div>
            ) : activeDiffState?.diff?.isBinary ? (
              <div className="p-4 font-sans text-xs text-muted-foreground">
                Binary file changed.
              </div>
            ) : activeDiffState?.diff && activeDiffState.diff.hunks.length > 0 ? (
              <div className="min-w-fit">
                {activeDiffState.diff.hunks.map((hunk, hunkIdx) => (
                  <div key={`${hunk.header}-${hunkIdx}`}>
                    <div className="border-y border-border/60 bg-info/10 px-3 py-0.5 text-[11px] text-info-foreground">
                      {hunk.header}
                    </div>
                    {hunk.lines.map((line, lineIdx) => {
                      const matchingThreads = activeThreads.filter((thread) => {
                        if (thread.line == null) return false;
                        if (thread.side === "left") return line.oldLine === thread.line;
                        return line.newLine === thread.line;
                      });
                      for (const t of matchingThreads) attachedThreadIds.add(t.id);

                      const rowBg =
                        line.kind === "added"
                          ? "bg-success/12 text-foreground"
                          : line.kind === "deleted"
                            ? "bg-destructive/12 text-foreground"
                            : "text-muted-foreground";
                      const marker =
                        line.kind === "added" ? "+" : line.kind === "deleted" ? "-" : " ";
                      return (
                        <div key={lineIdx}>
                          <div className={`flex whitespace-pre px-2 ${rowBg}`}>
                            <span className="w-10 shrink-0 select-none pr-2 text-right text-[10.5px] text-muted-foreground/60">
                              {line.oldLine ?? ""}
                            </span>
                            <span className="w-10 shrink-0 select-none pr-2 text-right text-[10.5px] text-muted-foreground/60">
                              {line.newLine ?? ""}
                            </span>
                            <span
                              className={`w-4 shrink-0 select-none ${
                                line.kind === "added"
                                  ? "text-success-foreground"
                                  : line.kind === "deleted"
                                    ? "text-destructive-foreground"
                                    : "text-muted-foreground/50"
                              }`}
                            >
                              {marker}
                            </span>
                            <span className="flex-1">{line.text}</span>
                          </div>
                          {matchingThreads.length > 0 && (
                            <div className="border-y border-border/60 bg-background px-3 py-1">
                              {matchingThreads.map(renderInlineThread)}
                            </div>
                          )}
                        </div>
                      );
                    })}
                  </div>
                ))}
              </div>
            ) : (
              <div className="flex flex-col items-center justify-center gap-2 p-6 font-sans text-xs text-muted-foreground">
                <span>
                  {activeDiffState?.fullContentsLoaded
                    ? "No textual changes in this file."
                    : "Patch withheld or empty for this file."}
                </span>
                {!activeDiffState?.fullContentsLoaded && (
                  <button
                    type="button"
                    onClick={() => onSelectFile(activeFile.path, { forceFullContents: true })}
                    className="rounded border border-border bg-secondary px-2.5 py-1 text-xs text-foreground hover:bg-accent"
                  >
                    Load full file contents
                  </button>
                )}
              </div>
            )}
            {/* Review threads on binary, withheld, empty, or out-of-hunk lines */}
            {activeThreads.filter((t) => !attachedThreadIds.has(t.id)).length > 0 && (
              <div className="border-t border-border bg-background p-3">
                <div className="mb-1.5 font-sans text-[11px] font-medium text-muted-foreground">
                  {attachedThreadIds.size > 0
                    ? "Other review threads on this file"
                    : "Review threads on this file"}
                </div>
                {activeThreads
                  .filter((t) => !attachedThreadIds.has(t.id))
                  .map(renderInlineThread)}
              </div>
            )}
          </div>
        </div>
      )}
    </div>
  );
}
