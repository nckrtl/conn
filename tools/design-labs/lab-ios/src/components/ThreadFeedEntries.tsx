import { FileChangesCard, type FileReviewSelection } from "./FileChangesCard";
import { GalleryCard } from "./GalleryCard";
import { MarkdownText } from "./Markdown";
import {
  AgentMessageCard,
  AgentPromptRow,
  OrbitTaskCard,
  QuestionRow,
  SubagentCard,
  ThreadNotice,
  UserBubble,
  WorkingDivider,
} from "./FeedCards";
import { labClockTime, MessageMenu } from "./MessageMenu";
import type { LabEntry, LabThread } from "../data/fixtures";

/** An agent message: no time under it; a long press opens its menu (native MessageReveal). */
function AssistantText(props: {
  readonly entry: Extract<LabEntry, { kind: "assistant" }>;
  readonly onReview?: ((selection: FileReviewSelection) => void) | undefined;
}) {
  const { entry } = props;
  return (
    <div className="m-feed-text">
      <MessageMenu text={entry.text} minutesAgo={entry.minutesAgo}>
        <MarkdownText markdown={entry.text} />
      </MessageMenu>
      {entry.fileChanges && <FileChangesCard files={entry.fileChanges} onReview={props.onReview} />}
    </div>
  );
}

function FeedEntry(props: {
  readonly entry: LabEntry;
  readonly agentMessageCards: boolean;
  readonly onOpenTask: (id: number) => void;
  readonly onReview?: ((selection: FileReviewSelection) => void) | undefined;
}) {
  const { entry } = props;
  switch (entry.kind) {
    case "galleryCard":
      return <GalleryCard card={entry.card} />;
    case "work":
      return <WorkingDivider label={entry.label} steps={entry.steps} />;
    case "user":
      return (
        <MessageMenu text={entry.text} minutesAgo={entry.minutesAgo} trailing>
          <UserBubble entry={entry} time={labClockTime(entry.minutesAgo)} />
        </MessageMenu>
      );
    case "assistant":
      return <AssistantText entry={entry} onReview={props.onReview} />;
    case "agentMessage":
      return props.agentMessageCards ? (
        <MessageMenu text={entry.text} minutesAgo={entry.minutesAgo}>
          <AgentMessageCard entry={entry} />
        </MessageMenu>
      ) : (
        <AgentPromptRow text={entry.text} />
      );
    case "orbitTask":
      return <OrbitTaskCard task={entry.task} onOpen={() => props.onOpenTask(entry.task.id)} />;
    case "subagent":
      return <SubagentCard entry={entry} />;
    case "answeredInput":
      return <QuestionRow answers={entry.answers} time={labClockTime(entry.minutesAgo)} />;
    case "notice":
      return <ThreadNotice text={entry.text} warning={entry.warning} />;
    case "delegatedNotice":
    case "userInput":
      return null;
  }
}

export function ThreadFeedEntries(props: {
  readonly thread: LabThread;
  readonly agentMessageCards: boolean;
  readonly onOpenTask: (id: number) => void;
  readonly hideSecretRequest?: boolean;
  readonly onReview?: ((selection: FileReviewSelection) => void) | undefined;
}) {
  return props.thread.entries.map((entry, index) => {
    if (entry.kind === "userInput" || entry.kind === "delegatedNotice") return null;
    if (props.hideSecretRequest && entry.kind === "galleryCard" && entry.card === "secret")
      return null;
    return (
      // oxlint-disable-next-line react/no-array-index-key -- static fixture list
      <div className="m-feed-item" data-kind={entry.kind} key={index}>
        <FeedEntry
          onOpenTask={props.onOpenTask}
          entry={entry}
          agentMessageCards={props.agentMessageCards}
          onReview={props.onReview}
        />
      </div>
    );
  });
}
