// Lab design (Nick, 2026-12-06): annotations sit in the queue pile as queued items with their own
// icon and the same actions (send, remove, edit, move, drag), in place of GPUI's single annotation
// strip (`chat/annotation_banner.rs`).
import { useLabChoice } from "./labState";
import type { QueuedMessage } from "./QueueTray";

const FIXTURE: QueuedMessage[] = [
  { id: "a1", kind: "annotation", text: "This badge fades into the row background" },
  { id: "a2", kind: "annotation", text: "Give the goal strip the composer's corners" },
  { id: "a3", kind: "annotation", text: "Should Pause be an icon only?" },
  { id: "a4", kind: "annotation", text: "More padding inside this bar" },
];

/** The open thread's annotations (State inspector › Annotations); `count` keys the pile. */
export function useAnnotations(threadId: string) {
  const count = useLabChoice(
    "Annotations",
    "count",
    "Annotations",
    ["none", "1", "2", "4"],
    threadId === "node" ? "2" : "none",
  );
  return { count, rows: FIXTURE.slice(0, count === "none" ? 0 : Number(count)) };
}
