import { useState } from "react";
import type { LabQueuedMessage } from "../data/fixtures";
import { Icon, WorkGlyph } from "./Icon";
import { labClockTime, MessageMenu } from "./MessageMenu";

/** Desktop `QUEUE_VISIBLE_ROWS`: a longer queue shows the first two and the toggle. */
const VISIBLE_ROWS = 3;

/**
 * Desktop's queue at the very bottom of the thread, after the live row (native
 * `QueuedMessagesSection`): oldest first, each with its time under it; past three, two rows and
 * "Show all N queued" / "Show fewer".
 */
export function QueuedMessages(props: {
  readonly messages: readonly LabQueuedMessage[];
  readonly editingId: string | null;
  readonly onSendNow: (id: string) => void;
  readonly onEdit: (message: LabQueuedMessage) => void;
  readonly onRemove: (id: string) => void;
  readonly onCancelEdit: () => void;
}) {
  const { messages, editingId } = props;
  const [expanded, setExpanded] = useState(false);
  const collapsible = messages.length > VISIBLE_ROWS;
  const visible = collapsible && !expanded ? messages.slice(0, VISIBLE_ROWS - 1) : messages;
  return (
    <div className="m-queued" aria-label="Queued messages">
      {visible.map((message) => {
        const editing = editingId === message.id;
        return (
          <div className="m-queued-row" key={message.id}>
            <MessageMenu
              text={message.text}
              minutesAgo={message.minutesAgo}
              trailing
              actions={[
                {
                  label: "Send now",
                  icon: "arrow-up",
                  disabled: editing,
                  run: () => props.onSendNow(message.id),
                },
                {
                  label: "Edit",
                  icon: "edit",
                  disabled: editing,
                  run: () => props.onEdit(message),
                },
                {
                  label: "Remove",
                  icon: "close",
                  destructive: true,
                  run: () => props.onRemove(message.id),
                },
              ]}
            >
              <div
                className="m-queued-bubble"
                data-editing={editing || undefined}
                aria-label={`Queued message: ${message.text}`}
              >
                {message.text}
              </div>
            </MessageMenu>
            <div className="m-queued-meta">
              <span>{labClockTime(message.minutesAgo)}</span>
              {editing && (
                <>
                  <span className="m-queued-editing">Editing in the composer</span>
                  <button aria-label="Cancel editing queued message" onClick={props.onCancelEdit}>
                    Cancel
                  </button>
                </>
              )}
            </div>
          </div>
        );
      })}
      {collapsible && (
        <button
          className="m-queued-toggle"
          aria-expanded={expanded}
          onClick={() => setExpanded(!expanded)}
        >
          {expanded ? "Show fewer" : `Show all ${messages.length} queued`}
          <Icon name={expanded ? "chevron-up" : "chevron-down"} size={13} />
        </button>
      )}
    </div>
  );
}

/** The composer's edit-mode header (desktop's "Editing queued message" bar). */
export function QueuedEditBar({ onCancel }: { onCancel: () => void }) {
  return (
    <div className="m-queued-edit-bar">
      <WorkGlyph name="work-compose" size={12} />
      <span>Editing queued message</span>
      <button aria-label="Cancel editing queued message" onClick={onCancel}>
        Cancel
      </button>
    </div>
  );
}
