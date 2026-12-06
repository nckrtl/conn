import { copyFeedText } from "./copyFeedText";
import { FileAttachmentRow } from "./GalleryCard";
import { useId, useLayoutEffect, useRef, useState } from "react";
import { CodeBlock } from "./CodeBlock";
import { Icon, ProviderIcon, WorkGlyph, workGlyphForTitle } from "./Icon";
import { WithStatusDot } from "./StatusDot";
import { MarkdownText, markdownPreviewText } from "./Markdown";
import type { LabEntry, TaskCardData, WorkStep } from "../data/fixtures";
import "./FeedCards.css";

export function UserBubble({
  entry,
  time,
}: {
  entry: Extract<LabEntry, { kind: "user" }>;
  time: string;
}) {
  const { text, images, attachments } = entry;
  const hasImages = !!images?.length;
  // The time and Copy live in the long-press menu (native MessageReveal); a tap reveals nothing.
  return (
    <div className="m-user">
      <div
        className="m-user-bubble"
        data-images={hasImages || undefined}
      >
        {text && <span>{text}</span>}
        {!!attachments?.length && (
          <div className="m-gallery-file-list">
            {attachments.map((file) => (
              <FileAttachmentRow key={file.id} {...file} />
            ))}
          </div>
        )}
        {hasImages && (
          <div
            className="m-user-gallery"
            data-count={Math.min(images.length, 4)}
            style={{ gridTemplateColumns: `repeat(${Math.min(images.length, 4)}, minmax(0, 1fr))` }}
          >
            {images.map((image) => (
              <img key={image.src} src={image.src} alt={image.alt} />
            ))}
          </div>
        )}
      </div>
    </div>
  );
}

/** Tool output that is JSON, pretty-printed with nested JSON strings decoded in place; else null. */
export function prettyJson(text: string): string | null {
  const trimmed = text.trim();
  if (!trimmed.startsWith("{") && !trimmed.startsWith("[")) return null;
  const expand = (value: unknown, depth: number): unknown => {
    if (depth > 8) return value;
    if (Array.isArray(value)) return value.map((v) => expand(v, depth + 1));
    if (value && typeof value === "object")
      return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, expand(v, depth + 1)]));
    if (typeof value === "string" && /^\s*[[{]/.test(value)) {
      try {
        const inner: unknown = JSON.parse(value);
        if (inner && typeof inner === "object") return expand(inner, depth + 1);
      } catch {}
    }
    return value;
  };
  try {
    return JSON.stringify(expand(JSON.parse(trimmed), 0), null, 2);
  } catch {
    return null;
  }
}

function WorkLogStep({ step }: { step: WorkStep }) {
  const [open, setOpen] = useState(false);
  const { title, duration, detail, icon, thinking } =
    typeof step === "string"
      ? { title: step, duration: undefined, detail: undefined, icon: undefined, thinking: false }
      : step;
  const pretty = detail && !thinking ? prettyJson(detail) : null;
  return (
    <li data-open={open || undefined}>
      <button className="m-work-log-row" onClick={() => detail && setOpen(!open)}>
        <WorkGlyph name={icon ?? workGlyphForTitle(title)} size={16} />
        <span className="m-work-log-title">{title}</span>
        {duration && <span className="m-work-log-duration">{duration}</span>}
        {detail && <Icon name={open ? "chevron-down" : "chevron-right"} size={14} />}
      </button>
      {open &&
        detail &&
        (thinking ? (
          // A thought reads as prose at the thread text size, muted (native WorkLogRow).
          <div className="m-work-log-detail m-work-log-thought">{detail}</div>
        ) : (
          <div className="m-work-log-detail">
            <CodeBlock code={pretty ?? detail} language={pretty ? "json" : undefined} />
          </div>
        ))}
    </li>
  );
}

/**
 * An answered question (native QuestionRow): a work-log row, "Input requested", whose chevron opens
 * the answers; a soft rule under it, then the time. After "Worked for" it hangs off that divider.
 */
export function QuestionRow({
  answers,
  time,
}: {
  answers: ReadonlyArray<{ readonly question: string; readonly answer: string }>;
  time: string;
}) {
  const [open, setOpen] = useState(false);
  const text = answers
    .map((a) => [a.question, a.answer && "→ " + a.answer].filter(Boolean).join("\n"))
    .join("\n\n");
  return (
    <div className="m-question-row">
      <ul className="m-work-log">
        <li data-open={open || undefined}>
          <button className="m-work-log-row" aria-expanded={open} onClick={() => setOpen(!open)}>
            <WorkGlyph name="work-question" size={16} />
            <span className="m-work-log-title">Input requested</span>
            <Icon name={open ? "chevron-down" : "chevron-right"} size={14} />
          </button>
          {open && <div className="m-work-log-detail m-work-log-thought">{text}</div>}
        </li>
      </ul>
      <div className="m-question-row-time">{time}</div>
    </div>
  );
}

/**
 * A feed notice (native ThreadNotice): info ("Command … finished", "Context compacted") is a muted
 * work-log row that wraps; a warning is one line in the warning colour until tapped.
 */
export function ThreadNotice({ text, warning = false }: { text: string; warning?: boolean | undefined }) {
  const [expanded, setExpanded] = useState(false);
  const glyph = warning ? "notice-warning" : /compact/i.test(text) ? "notice-compact" : "notice-info";
  const body = (
    <>
      <span className="m-notice-glyph">
        <WorkGlyph name={glyph} size={14} />
      </span>
      <span className="m-notice-text">{text}</span>
    </>
  );
  return warning ? (
    <button
      className="m-notice"
      data-warning="true"
      data-expanded={expanded || undefined}
      aria-expanded={expanded}
      onClick={() => setExpanded(!expanded)}
    >
      {body}
    </button>
  ) : (
    <div className="m-notice">{body}</div>
  );
}


export function WorkingDivider({ label, steps }: { label: string; steps: readonly WorkStep[] }) {
  const [expanded, setExpanded] = useState(false);
  return (
    <div className="m-working" data-expanded={expanded || undefined}>
      <button
        className="m-working-label"
        aria-expanded={expanded}
        onClick={() => setExpanded(!expanded)}
      >
        {label} <Icon name={expanded ? "chevron-down" : "chevron-right"} size={14} />
      </button>
      {expanded && (
        <ul className="m-work-log">
          {steps.map((step) => (
            <WorkLogStep key={typeof step === "string" ? step : step.title} step={step} />
          ))}
        </ul>
      )}
    </div>
  );
}

// chat/mod.rs render_agent_prompt_row
export function AgentPromptRow({ text }: { text: string }) {
  const [expanded, setExpanded] = useState(false);
  const preview =
    text
      .split("\n")
      .map((line) => line.trim())
      .find(Boolean) ?? "Prompt";
  return (
    <div className="m-agent-prompt">
      <button
        className="m-agent-row"
        aria-expanded={expanded}
        onClick={() => setExpanded(!expanded)}
      >
        <strong>Agent</strong>
        <span>{preview}</span>
      </button>
      {expanded && <div className="m-agent-detail">{text}</div>}
    </div>
  );
}

export function AgentMessageCard({
  entry,
}: {
  entry: Extract<LabEntry, { kind: "agentMessage" }>;
}) {
  const [expanded, setExpanded] = useState(false);
  const contentId = useId();
  const senderTitle = entry.from && entry.from !== "Agent" ? entry.from : "Message";
  return (
    <section className="m-agent-message m-disclosure-card" aria-label="Agent message">
      <div className="m-feed-card-header m-agent-message-label">
        <span className="m-card-icon">
          {/* GPUI's solid 16 pt comment-text: a message, not a running agent. */}
          <WorkGlyph name="message-16" size={15} />
        </span>
        {entry.model ?? "Agent"}
      </div>
      <CardDisclosure
        label="agent message"
        contentId={contentId}
        expanded={expanded}
        onClick={() => setExpanded(!expanded)}
      />
      <div className="m-feed-card-content">
        <div className="m-feed-card-title">
          {senderTitle}
        </div>
        <CardMessage id={contentId} markdown={entry.text} expanded={expanded} />
      </div>
    </section>
  );
}

function CardMessage({
  id,
  markdown,
  expanded,
}: {
  id: string;
  markdown: string;
  expanded: boolean;
}) {
  return (
    <div id={id} className="m-feed-card-summary">
      {expanded ? (
        <MarkdownText markdown={markdown} />
      ) : (
        <CardPreview text={markdownPreviewText(markdown).replace(/\s+/g, " ").trim()} />
      )}
    </div>
  );
}

/** Two lines of the message; only text that runs longer fades out over the second line. */
function CardPreview({ text }: { text: string }) {
  const ref = useRef<HTMLDivElement>(null);
  const [overflows, setOverflows] = useState(false);
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- the fade depends on the laid-out height
  useLayoutEffect(() => {
    const node = ref.current;
    if (node) setOverflows(node.scrollHeight > node.clientHeight + 1);
  }, [text]);
  return (
    <div ref={ref} className="m-feed-card-preview" data-overflows={overflows || undefined}>
      {text}
    </div>
  );
}

function CardDisclosure({
  label,
  contentId,
  expanded,
  onClick,
}: {
  label: string;
  contentId: string;
  expanded: boolean;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      className="m-card-disclosure"
      aria-label={`${expanded ? "Collapse" : "Expand"} ${label}`}
      aria-controls={contentId}
      aria-expanded={expanded}
      onClick={onClick}
    />
  );
}

// chat/cards.rs render_subagent_row and render_subagent_summary
export function SubagentCard({ entry }: { entry: Extract<LabEntry, { kind: "subagent" }> }) {
  const [expanded, setExpanded] = useState(false);
  const contentId = useId();
  const { title, status, instanceId, model, effort, elapsed, summary } = entry;
  const state = status === "running" ? "working" : status === "completed" ? "done" : "failed";
  return (
    <section
      className={summary ? "m-subagent m-disclosure-card" : "m-subagent"}
      data-status={status}
      aria-label={`Subagent ${title}, ${status}`}
    >
      <div className="m-feed-card-header">
        <WithStatusDot state={state} ring="var(--thread-card-surface)">
          <span className="m-card-icon m-card-provider-icon">
            <ProviderIcon provider={instanceId} size={16} />
          </span>
        </WithStatusDot>
        <div className="m-subagent-meta">
          <span>{[model, effort, !elapsed && status].filter(Boolean).join(" · ")}</span>
          {elapsed && <span className="m-card-duration">{elapsed}</span>}
        </div>
      </div>
      {summary && (
        <CardDisclosure
          label={`subagent summary for ${title}`}
          contentId={contentId}
          expanded={expanded}
          onClick={() => setExpanded(!expanded)}
        />
      )}
      <div className="m-feed-card-content">
        <div className="m-feed-card-title">
          {title}
        </div>
        {summary && <CardMessage id={contentId} markdown={summary} expanded={expanded} />}
      </div>
    </section>
  );
}

// The inline TaskRow uses a checklist glyph and the same boxed face as a subagent.
export function OrbitTaskCard({ task, onOpen }: { task: TaskCardData; onOpen: () => void }) {
  return (
    <button
      onClick={onOpen}
      className="m-orbit-receipt"
      aria-label={`Orbit task #${task.id}, ${task.title}, ${task.dot}`}
    >
      <div className="m-feed-card-header">
        <WithStatusDot state={task.dot} ring="var(--thread-card-surface)">
          <span className="m-card-icon m-card-task-icon" aria-hidden="true" />
        </WithStatusDot>
        <div className="m-receipt-meta">
          <span>
            {task.project.toLowerCase()} · #{task.id} · {task.subtasks}
          </span>
          <span className="m-card-duration">{task.time}</span>
          <span>· {task.node}</span>
          {task.pr && (
            <>
              <span aria-hidden>·</span>
              <span className="m-task-pr" data-state={task.pr.state}>
                <Icon name={task.pr.state === "merged" ? "merge" : "pull-request"} size={14} />#
                {task.pr.number}
              </span>
            </>
          )}
        </div>
      </div>
      <div className="m-feed-card-content">
        <div className="m-feed-card-title">{task.title}</div>
      </div>
    </button>
  );
}
