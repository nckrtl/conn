import { SmilePlus } from "lucide-react";
import { useState } from "react";
import { REACTION_OPTIONS, reactionEmoji } from "@/lib/prLogic";
import type { IssueReaction, IssueReactionContent } from "@/types";

interface ReactionsBarProps {
  reactions?: IssueReaction[];
  enabled: boolean;
  onToggle: (content: IssueReactionContent, reacted: boolean) => void;
}

export function ReactionsBar({ reactions = [], enabled, onToggle }: ReactionsBarProps) {
  const [pickerOpen, setPickerOpen] = useState(false);

  const visible = reactions.filter((r) => r.count > 0);
  if (!enabled && visible.length === 0) return null;

  return (
    <div className="relative mt-1.5 flex flex-wrap items-center gap-1">
      {visible.map((reaction) => (
        <button
          key={reaction.content}
          type="button"
          disabled={!enabled}
          title={reaction.actors.length > 0 ? reaction.actors.join(", ") : reaction.content}
          onClick={() => onToggle(reaction.content, !reaction.viewerHasReacted)}
          className={`inline-flex items-center gap-1 rounded-full border px-1.5 py-0.5 text-[11px] transition-colors ${
            reaction.viewerHasReacted
              ? "border-info/60 bg-info/15 text-foreground"
              : "border-border bg-secondary/40 text-muted-foreground hover:bg-secondary hover:text-foreground"
          } disabled:cursor-default`}
        >
          <span>{reactionEmoji(reaction.content)}</span>
          <span className="tabular-nums">{reaction.count}</span>
        </button>
      ))}
      {enabled && (
        <div className="relative">
          <button
            type="button"
            onClick={() => setPickerOpen((open) => !open)}
            title="Add reaction"
            className="inline-flex h-5 w-5 items-center justify-center rounded-full border border-border bg-secondary/40 text-muted-foreground hover:bg-secondary hover:text-foreground"
          >
            <SmilePlus className="h-3 w-3" />
          </button>
          {pickerOpen && (
            <div className="absolute left-0 top-6 z-20 flex items-center gap-0.5 rounded-md border border-border bg-popover p-1 shadow-lg">
              {REACTION_OPTIONS.map((opt) => {
                const existing = reactions.find((r) => r.content === opt.content);
                const next = !(existing?.viewerHasReacted ?? false);
                return (
                  <button
                    key={opt.content}
                    type="button"
                    title={opt.label}
                    onClick={() => {
                      setPickerOpen(false);
                      onToggle(opt.content, next);
                    }}
                    className={`rounded p-1 text-xs hover:bg-accent ${
                      existing?.viewerHasReacted ? "bg-info/20" : ""
                    }`}
                  >
                    {opt.emoji}
                  </button>
                );
              })}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
