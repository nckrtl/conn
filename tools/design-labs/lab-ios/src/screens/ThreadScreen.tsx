import { lazy, type ReactNode, Suspense, useLayoutEffect, useRef, useState } from "react";
import { Composer } from "../components/Composer";
import { ComposerApprovalCard, type ApprovalExample } from "../components/ComposerApprovalCard";
import { ThreadFeedEntries } from "../components/ThreadFeedEntries";
import { FileChangeStats, type FileReviewSelection } from "../components/FileChangesCard";
import { GlassButton, GlassHeader } from "../components/GlassHeader";
import { QuestionPanel } from "../components/QuestionPanel";
import { FloatingControl, LiveWorkRow, WorkingFold } from "../components/LiveWork";
import { ThreadDetailsSheet } from "../components/ThreadDetailsSheet";
import { THREAD_DETAILS, THREAD_DETAILS_NO_GIT } from "../data/threadDetails";
import type { DetailsSheetState } from "../urlState";
import { QueuedEditBar, QueuedMessages } from "../components/QueuedMessages";
import {
  QUESTION_SCENARIOS,
  QUEUED_MESSAGES,
  type LabAttachment,
  type LabQueuedMessage,
  type LabThread,
} from "../data/fixtures";
import { contextMarkdown, useQuestionFlow } from "./useQuestionFlow";
import { DEMO_IMAGES } from "../data/demoImages";
import "./ThreadScreen.css";

const DEMO_ATTACHMENTS: readonly LabAttachment[] = [
  {
    id: "d1",
    name: "screenshot.png",
    size: "212 KB",
    preview: DEMO_IMAGES[0],
    upload: { status: "ready" },
  },
  {
    id: "d2",
    name: "sheet.png",
    size: "148 KB",
    preview: DEMO_IMAGES[1],
    upload: { status: "uploading", progress: 0.45 },
  },
  {
    id: "d4",
    name: "diagram.png",
    size: "96 KB",
    preview: DEMO_IMAGES[2],
    upload: { status: "failed", reason: "Connection lost" },
  },
  {
    id: "d3",
    name: "release-notes.docx",
    size: "42 KB",
    upload: { status: "uploading", progress: 0.7 },
  },
  {
    id: "d5",
    name: "build.log",
    size: "12 KB",
    upload: { status: "failed", reason: "Connection lost" },
  },
];

const FilePatch = lazy(() => import("../components/FilePatch"));

/** The lab's thread states: a turn that is running, with or without subagents, and a draft with attachments. */
export type ThreadLiveState =
  | "idle"
  | "working"
  | "agents"
  | "agents-approval"
  | "attachments"
  | "queued"
  | "syncing"
  | "history";

function Feed(props: {
  readonly tail?: ReactNode;
  readonly thread: LabThread;
  readonly agentMessageCards: boolean;
  readonly onOpenTask: (id: number) => void;
  readonly onReview: (selection: FileReviewSelection) => void;
}) {
  const ref = useRef<HTMLDivElement>(null);
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- a thread opens at its newest message
  useLayoutEffect(() => {
    const node = ref.current;
    if (node && props.thread.entries.length) node.scrollTop = node.scrollHeight;
  }, [props.thread.entries.length]);
  return (
    <div
      className="m-feed m-scroll"
      ref={ref}
      // Native: a tap on the feed puts the keyboard away (the composer is outside the feed).
      onClick={() => {
        if (document.activeElement instanceof HTMLTextAreaElement) document.activeElement.blur();
      }}
    >
      <div className="m-feed-inner">
        <ThreadFeedEntries
          onOpenTask={props.onOpenTask}
          thread={props.thread}
          agentMessageCards={props.agentMessageCards}
          onReview={props.onReview}
        />
        {props.tail}
      </div>
    </div>
  );
}

export function ThreadScreen({
  offline = false,
  thread,
  agentMessageCards,
  scenarioId,
  approvalExample: approvalProp,
  liveState = "idle",
  onOpenTask,
  onBack,
  onSend,
  finishQuestion,
  onModel,
  model,
  provider,
  details,
  onDetails,
  noGit = false,
  onOpenPr,
}: {
  offline?: boolean;
  thread: LabThread;
  agentMessageCards: boolean;
  scenarioId?: string | undefined;
  approvalExample?: ApprovalExample | undefined;
  liveState?: ThreadLiveState | undefined;
  onOpenTask: (id: number) => void;
  onBack: () => void;
  onSend: (text: string, attachments: readonly LabAttachment[]) => void;
  finishQuestion: (answer?: string) => void;
  onModel: () => void;
  model: string;
  provider: LabThread["instanceId"];
  details?: DetailsSheetState | undefined;
  onDetails?: ((next: DetailsSheetState | undefined) => void) | undefined;
  noGit?: boolean;
  onOpenPr?: ((repo: string, number: number) => void) | undefined;
}) {
  const scenario = QUESTION_SCENARIOS[scenarioId ?? "single"] ?? QUESTION_SCENARIOS.single!;
  const flow = useQuestionFlow(scenario);
  const questionOpen = !!scenarioId;
  const [draft, setDraft] = useState("");
  const [review, setReview] = useState<FileReviewSelection | null>(null);
  const feed = thread;
  const working =
    liveState === "working" ||
    liveState === "agents" ||
    liveState === "agents-approval" ||
    liveState === "queued";
  // One status floats above the composer: the history notice answers a tap, so it wins; "Not
  // connected" hides "Syncing".
  const status =
    liveState === "history"
      ? "history"
      : offline
        ? "offline"
        : liveState === "syncing"
          ? "syncing"
          : null;
  // The queue the lab shows for this state, as the long-press actions leave it.
  const [queueEdits, setQueueEdits] = useState<{
    state: ThreadLiveState;
    list: readonly LabQueuedMessage[];
  } | null>(null);
  const queued =
    queueEdits?.state === liveState
      ? queueEdits.list
      : liveState === "queued"
        ? QUEUED_MESSAGES
        : [];
  const setQueued = (list: readonly LabQueuedMessage[]) =>
    setQueueEdits({ state: liveState, list });
  const [editing, setEditing] = useState<{ id: string; savedDraft: string } | null>(null);
  function beginEdit(message: LabQueuedMessage) {
    setEditing({ id: message.id, savedDraft: editing?.savedDraft ?? draft });
    setDraft(message.text);
  }
  function cancelEdit() {
    if (!editing) return;
    setDraft(editing.savedDraft);
    setEditing(null);
  }
  const withAgents = liveState === "agents" || liveState === "agents-approval";
  const approvalExample = approvalProp ?? (liveState === "agents-approval" ? "command" : undefined);
  function submitAnswers() {
    if (!flow.canSubmit) return;
    const answer = flow.list
      .map((q) => {
        const { picked, custom } = flow.draftOf(q.id);
        return [...picked, custom.trim()].filter(Boolean).join(", ");
      })
      .join("\n");
    finishQuestion(answer);
  }
  function send(attachments: readonly LabAttachment[], text?: string) {
    if (questionOpen) {
      if (flow.canSubmit) submitAnswers();
      else if (flow.draft.custom.trim() && flow.step < flow.list.length - 1)
        flow.goTo(flow.step + 1);
      return;
    }
    const message = (text ?? draft).trim();
    if (editing) {
      // Save puts the new text on the queued message and brings the earlier draft back.
      if (message)
        setQueued(queued.map((q) => (q.id === editing.id ? { ...q, text: message } : q)));
      setDraft(editing.savedDraft);
      setEditing(null);
      return;
    }
    if (message || attachments.length) {
      onSend(message, attachments);
      setDraft("");
    }
  }
  return (
    <div className="m-thread">
      <div className="m-thread-chat" inert={review !== null}>
        <GlassHeader
          title={feed.title}
          // A subagent shows its parent thread in front of it: "project / parent".
          subtitle={
            feed.parentTitle
              ? `${feed.project} / ${feed.parentTitle}`
              : [feed.project, feed.branch].filter(Boolean).join(" · ")
          }
          leading={<GlassButton label="Back" icon="chevron-left" onClick={onBack} />}
          trailing={
            <GlassButton
              label="Thread details"
              icon="more-horizontal"
              expanded={!!details}
              onClick={() => onDetails?.({ page: "panel", large: false, prs: false })}
            />
          }
        />
        <Feed
          onOpenTask={onOpenTask}
          thread={feed}
          agentMessageCards={agentMessageCards}
          onReview={setReview}
          tail={
            <>
              {working && (
                <>
                  <WorkingFold startSeconds={59} />
                  <LiveWorkRow label={withAgents ? "Waiting on 2 subagents" : "Thinking"} />
                </>
              )}
              {/* Desktop: queued messages sit at the very bottom, after the live row. */}
              {queued.length > 0 && (
                <QueuedMessages
                  messages={queued}
                  editingId={editing?.id ?? null}
                  onSendNow={(id) => setQueued(queued.filter((q) => q.id !== id))}
                  onRemove={(id) => {
                    if (editing?.id === id) cancelEdit();
                    setQueued(queued.filter((q) => q.id !== id));
                  }}
                  onEdit={beginEdit}
                  onCancelEdit={cancelEdit}
                />
              )}
            </>
          }
        />
        <div className="m-thread-bottom" inert={offline}>
          <FloatingControl status={status} showScrollToEnd={withAgents} />
          {approvalExample && (
            <div className="m-thread-panel">
              <ComposerApprovalCard key={approvalExample} example={approvalExample} />
            </div>
          )}
          {questionOpen && (
            <div className="m-thread-panel">
              <QuestionPanel
                flow={flow}
                context={contextMarkdown(scenario)}
                onDismiss={() => finishQuestion()}
                onSubmit={submitAnswers}
              />
            </div>
          )}
          <Composer
            value={questionOpen ? flow.draft.custom : draft}
            onChange={questionOpen ? flow.setCustom : setDraft}
            onModel={onModel}
            model={model}
            provider={provider}
            onSend={send}
            allowsAttachments={!questionOpen}
            working={working}
            initialAttachments={liveState === "attachments" ? DEMO_ATTACHMENTS : undefined}
            onStop={() => undefined}
            canSend={questionOpen && flow.canSubmit}
            editingQueued={!!editing}
            header={editing && <QueuedEditBar onCancel={cancelEdit} />}
            placeholder={questionOpen ? "Type your own answer…" : "Ask anything"}
          />
        </div>
      </div>
      {details && onDetails && (
        <ThreadDetailsSheet
          details={noGit ? THREAD_DETAILS_NO_GIT : THREAD_DETAILS}
          state={details}
          onChange={onDetails}
          onOpenPr={(repo, number) => onOpenPr?.(repo, number)}
        />
      )}
      {review && (
        <section className="m-thread-review" aria-label="Review changes">
          <GlassHeader
            title="Latest turn"
            subtitle={
              <FileChangeStats
                additions={review.files.reduce((total, file) => total + file.additions, 0)}
                deletions={review.files.reduce((total, file) => total + file.deletions, 0)}
              />
            }
            leading={
              <GlassButton
                label="Back to chat"
                icon="chevron-left"
                onClick={() => setReview(null)}
              />
            }
          />
          <Suspense fallback={<p role="status">Loading diff…</p>}>
            <FilePatch {...review} />
          </Suspense>
        </section>
      )}
    </div>
  );
}
