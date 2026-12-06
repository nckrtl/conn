import { type ReactNode, useLayoutEffect, useRef, useState } from "react";
import type { LabAttachment } from "../data/fixtures";
import { Icon, ProviderIcon, type Provider } from "./Icon";
import "./Composer.css";
/** The lab's stand-in for what dictation heard, put in at the end of the draft. */
const DEMO_TRANSCRIPT = "Also check the ingress deploy before you merge.";
function withTranscript(draft: string) {
  return draft.trim() ? `${draft.trimEnd()} ${DEMO_TRANSCRIPT}` : DEMO_TRANSCRIPT;
}

export function Composer({
  value,
  onChange,
  onSend,
  onStop,
  provider,
  model,
  onModel,
  working = false,
  canSend = false,
  placeholder,
  allowsAttachments = true,
  initialAttachments,
  header,
  editingQueued = false,
}: {
  value: string;
  onChange: (v: string) => void;
  /** `text` is set when dictation sends: the transcript goes out at once, with the draft. */
  onSend: (attachments: readonly LabAttachment[], text?: string) => void;
  onStop?: () => void;
  provider?: Provider;
  model?: string;
  onModel?: () => void;
  working?: boolean;
  canSend?: boolean;
  placeholder?: string;
  allowsAttachments?: boolean;
  initialAttachments?: readonly LabAttachment[] | undefined;
  /** The composer card's top row, such as the queued edit header. */
  header?: ReactNode;
  /** A queued message is open: the card's border turns primary at 45%. */
  editingQueued?: boolean;
}) {
  const input = useRef<HTMLTextAreaElement>(null);
  const box = useRef<HTMLDivElement>(null);
  const picker = useRef<HTMLInputElement>(null);
  const nextFileId = useRef(0);
  const [attachments, setAttachments] = useState<LabAttachment[]>(() => [
    ...(initialAttachments ?? []),
  ]);
  // Native dictation: only the controls change; the field keeps focus, so the keyboard stays.
  const [recordingSince, setRecordingSince] = useState<number | null>(null);
  const [now, setNow] = useState(0);
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- One-second tick for the recording clock.
  useLayoutEffect(() => {
    if (recordingSince === null) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [recordingSince]);
  const recording = recordingSince !== null;
  const elapsed = recording ? Math.max(0, Math.floor((now - recordingSince) / 1000)) : 0;
  const keepFocus = (event: { preventDefault: () => void }) => event.preventDefault();
  // One row (+, text, controls) until the text would reach the controls; then the text takes
  // its own line above them. Focus alone never changes the layout.
  const [wrapped, setWrapped] = useState(false);
  // After every render, as the controls beside the text change too: measure the DOM text against
  // the one-row space, then fit the native one-to-four-line compositor to it.
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- Reads the laid-out DOM; an unchanged result bails out.
  useLayoutEffect(() => {
    const el = input.current;
    const row = box.current;
    if (!el || !row || el.value !== value) return;
    const text = value || el.placeholder;
    setWrapped(text.includes("\n") || textWidth(el, text) > oneRowTextWidth(row, el));
    el.style.height = "44px";
    el.style.height = Math.min(113, Math.max(44, el.scrollHeight)) + "px";
  });
  const ready = canSend || !!value.trim() || attachments.length > 0;
  const busy = working && !ready;
  return (
    <div className="m-composer-slot">
      {!!attachments.length && (
        <ul className="m-draft-files" aria-label="Draft attachments">
          {attachments.map((file) => (
            <li
              key={file.id}
              data-kind={file.preview ? "image" : "file"}
              data-upload={file.upload?.status}
              aria-label={uploadLabel(file)}
              onClick={
                file.upload?.status === "failed"
                  ? () =>
                      setAttachments((files) =>
                        files.map((f) =>
                          f.id === file.id ? { ...f, upload: { status: "uploading", progress: 0 } } : f,
                        ),
                      )
                  : undefined
              }
            >
              {file.preview ? (
                <>
                  <img src={file.preview} alt={file.name} />
                  {file.upload?.status === "uploading" && (
                    <UploadRing progress={file.upload.progress} size={24} />
                  )}
                  {file.upload?.status === "failed" && (
                    <span className="m-upload-retry">
                      <Icon name="refresh" size={18} />
                    </span>
                  )}
                </>
              ) : (
                <>
                  {file.upload?.status === "uploading" ? (
                    <UploadRing progress={file.upload.progress} size={16} />
                  ) : file.upload?.status === "failed" ? (
                    <Icon name="refresh" size={16} />
                  ) : (
                    <Icon name="file-text" size={16} />
                  )}
                  <span>{file.upload?.status === "failed" ? "Tap to retry" : file.name}</span>
                </>
              )}
              <button
                aria-label={`Remove ${file.name}`}
                onClick={() => {
                  setAttachments((files) => files.filter((f) => f.id !== file.id));
                  input.current?.focus();
                }}
              >
                <Icon name="close" size={file.preview ? 10 : 14} />
              </button>
            </li>
          ))}
        </ul>
      )}
      <div
        ref={box}
        className="m-composer m-continuous"
        data-expanded={wrapped}
        data-editing-queued={editingQueued || undefined}
      >
        {header}
        {recording && (
          <button
            className="m-composer-plus"
            aria-label="Cancel dictation"
            onMouseDown={keepFocus}
            onClick={() => setRecordingSince(null)}
          >
            <Icon name="close" size={20} />
          </button>
        )}
        {allowsAttachments && !recording && (
          <>
            <input
              ref={picker}
              type="file"
              multiple
              hidden
              onChange={(event) => {
                const picked = Array.from(event.currentTarget.files ?? [], (file) => ({
                  id: String(++nextFileId.current),
                  name: file.name,
                  preview: file.type.startsWith("image/") ? URL.createObjectURL(file) : undefined,
                  size:
                    file.size < 1000
                      ? `${file.size} B`
                      : file.size < 1_000_000
                        ? `${Math.ceil(file.size / 1000)} KB`
                        : `${(file.size / 1_000_000).toFixed(1)} MB`,
                }));
                setAttachments((files) => [...files, ...picked]);
                event.currentTarget.value = "";
              }}
            />
            <button
              className="m-composer-plus"
              aria-label="Add attachment"
              onClick={() => picker.current?.click()}
            >
              <Icon name="add" size={20} />
            </button>
          </>
        )}
        <textarea
          rows={1}
          aria-label="Message"
          ref={input}
          className="m-composer-input"
          placeholder={
            recording
              ? "Listening…"
              : (placeholder ?? (working ? "Queue a follow-up…" : "Ask anything"))
          }
          value={value}
          onChange={(e) => onChange(e.target.value)}
        />
        {recording ? (
          <>
            <span className="m-composer-recording" aria-label="Recording">
              <i />
              {Math.floor(elapsed / 60)}:{String(elapsed % 60).padStart(2, "0")}
            </span>
            {/* Stop sits where the mic was and puts the transcript in the field. */}
            <button
              className="m-composer-action m-composer-dictation-stop"
              aria-label="Stop dictation"
              onMouseDown={keepFocus}
              onClick={() => {
                setRecordingSince(null);
                onChange(withTranscript(value));
              }}
            >
              <span>
                <Icon name="stop" size={12} />
              </span>
            </button>
            {/* Send sends the transcript as soon as it is ready. */}
            <button
              className="m-composer-action"
              aria-label="Send dictation"
              onMouseDown={keepFocus}
              onClick={() => {
                setRecordingSince(null);
                onSend(attachments, withTranscript(value));
                setAttachments([]);
              }}
            >
              <span>
                <Icon name="arrow-up" size={16} />
              </span>
            </button>
          </>
        ) : (
          <>
            {working && !busy && onStop && (
              <button className="ios-stop" aria-label="Stop" onClick={onStop}>
                <Icon name="stop" size={13} />
              </button>
            )}
            {onModel && (
              <button className="m-composer-provider" aria-label={"Model, " + model} onClick={onModel}>
                <ProviderIcon provider={provider ?? "codex"} size={16} />
                <Icon name="chevron-down" size={10} />
              </button>
            )}
            <button
              className="m-composer-mic"
              aria-label="Dictate"
              onMouseDown={keepFocus}
              onClick={() => setRecordingSince(Date.now())}
            >
              <Icon name="microphone" size={18} />
            </button>
            <button
              className="m-composer-action"
              aria-label={busy ? "Stop" : "Send"}
              disabled={!busy && !ready}
              onClick={
                busy
                  ? onStop
                  : () => {
                      onSend(attachments);
                      setAttachments([]);
                    }
              }
            >
              <span>
                <Icon name={busy ? "stop" : "arrow-up"} size={busy ? 12 : 16} />
              </span>
            </button>
          </>
        )}
      </div>
    </div>
  );
}

let measureContext: CanvasRenderingContext2D | null = null;
/** The text's width on one line in the field's font. */
function textWidth(field: HTMLTextAreaElement, text: string) {
  measureContext ??= document.createElement("canvas").getContext("2d");
  if (!measureContext) return 0;
  measureContext.font = getComputedStyle(field).font;
  return measureContext.measureText(text).width;
}
/** What the text gets in the one-row layout: the box less its padding, the + and the controls,
    and the field's own one-row padding (2 after the +). Less 12 pt of slack, as native, so the
    layout switches before the field itself would wrap. */
function oneRowTextWidth(row: HTMLElement, field: HTMLTextAreaElement) {
  const style = getComputedStyle(row);
  let width = row.clientWidth - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight);
  const gap = parseFloat(style.columnGap) || 0;
  for (const child of Array.from(row.children)) {
    if (child === field || child.classList.contains("m-queued-edit-bar")) continue;
    if (child instanceof HTMLElement && !child.hidden) width -= child.offsetWidth + gap;
  }
  const leading = field.previousElementSibling?.classList.contains("m-composer-plus") ? 2 : 12;
  return width - leading - 12;
}

/** VoiceOver text for a draft file's upload state. */
function uploadLabel(file: LabAttachment): string {
  switch (file.upload?.status) {
    case "uploading":
      return `${file.name}, uploading, ${Math.round(file.upload.progress * 100)} percent`;
    case "failed":
      return `${file.name} failed to upload. Tap to retry.`;
    default:
      return file.name;
  }
}

/** A still progress ring: a faint track and the share sent. It never spins. */
function UploadRing({ progress, size }: { progress: number; size: number }) {
  const r = 9;
  const c = 2 * Math.PI * r;
  return (
    <span className="m-upload-ring" aria-hidden>
      <svg width={size} height={size} viewBox="0 0 24 24">
        <circle cx="12" cy="12" r={r} className="m-upload-track" />
        <circle
          cx="12"
          cy="12"
          r={r}
          className="m-upload-progress"
          strokeDasharray={`${c * Math.max(0.04, progress)} ${c}`}
          transform="rotate(-90 12 12)"
        />
      </svg>
    </span>
  );
}
