import { useRef, useState, type ReactNode } from "react";
import {
  PR_INITIAL_COUNT,
  type DetailsAgent,
  type DetailsPullRequest,
  type ThreadDetails,
} from "../data/threadDetails";
import type { IconName } from "../icons.generated";
import type { DetailsSheetState } from "../urlState";
import { copyFeedText } from "./copyFeedText";
import { GlassButton } from "./GlassHeader";
import { Icon, ProviderIcon } from "./Icon";
import { WithStatusDot } from "./StatusDot";
import "./ThreadDetailsSheet.css";

const PR_ICON: Record<DetailsPullRequest["state"], IconName> = {
  open: "pull-request",
  merged: "merge",
  draft: "pull-request-draft",
};
const PR_STATE: Record<DetailsPullRequest["state"], string> = {
  open: "Open",
  merged: "Merged",
  draft: "Draft",
};

/** Pull distance (pt) that changes the detent, or closes the sheet from the medium one. */
const DRAG_STEP = 70;

function Row(props: {
  readonly icon: ReactNode;
  readonly label: ReactNode;
  readonly meta?: ReactNode;
  readonly trailing?: ReactNode;
  readonly muted?: boolean;
  readonly onClick?: () => void;
}) {
  const body = (
    <>
      <span className="m-details-icon">{props.icon}</span>
      <span className="m-details-text">
        <span className="m-details-label">{props.label}</span>
        {props.meta && <span className="m-details-meta">{props.meta}</span>}
      </span>
      {props.trailing && <span className="m-details-trailing">{props.trailing}</span>}
    </>
  );
  return props.onClick ? (
    <button className="m-details-row" data-muted={props.muted} onClick={props.onClick}>
      {body}
    </button>
  ) : (
    <div className="m-details-row">{body}</div>
  );
}

function Section(props: { readonly title?: string; readonly children: ReactNode }) {
  return (
    <section className="m-details-section" aria-label={props.title}>
      {props.title && <h3>{props.title}</h3>}
      <div className="m-details-group">{props.children}</div>
    </section>
  );
}

function AgentRow({ agent }: { agent: DetailsAgent }) {
  const live = agent.status === "Running" || agent.status === "Waiting";
  return (
    <div className="m-details-row" data-settled={!live}>
      <span className="m-details-icon">
        <WithStatusDot state={agent.state} ring="var(--m-details-ring)" label={agent.status}>
          <ProviderIcon provider={agent.provider} size={20} />
        </WithStatusDot>
      </span>
      <span className="m-details-text">
        <span className="m-details-label">{agent.title}</span>
        <span className="m-details-meta">
          {[agent.model, live ? null : agent.status, agent.elapsed].filter(Boolean).join(" · ")}
        </span>
      </span>
    </div>
  );
}

/**
 * Desktop's Thread Details card as an iPhone sheet: opens at the medium detent over the thread,
 * pulls to large, swipes down to close, and pushes "Previous agents" inside its own stack.
 */
export function ThreadDetailsSheet({
  details,
  state,
  onChange,
  onOpenPr,
}: {
  details: ThreadDetails;
  state: DetailsSheetState;
  onChange: (next: DetailsSheetState | undefined) => void;
  onOpenPr: (repo: string, number: number) => void;
}) {
  const [copied, setCopied] = useState("");
  const [gitInitialized, setGitInitialized] = useState(false);
  const [drag, setDrag] = useState(0);
  const gesture = useRef<{ y: number; active: boolean; moved: boolean } | null>(null);
  const scroller = useRef<HTMLDivElement>(null);
  const close = () => onChange(undefined);
  const set = (patch: Partial<DetailsSheetState>) => onChange({ ...state, ...patch });

  async function copy(id: string, value: string) {
    if (!(await copyFeedText(value))) return;
    setCopied(id);
    window.setTimeout(() => setCopied((current) => (current === id ? "" : current)), 1500);
  }
  const copyTrailing = (id: string, idle?: ReactNode) =>
    copied === id ? (
      <span className="m-details-copied">
        <Icon name="check" size={16} />
        Copied
      </span>
    ) : (
      idle
    );

  // Native sheet drag: the grabber and header always drag; the content drags once it is
  // scrolled to the top (down) or while the sheet sits at the medium detent (up).
  function onPointerDown(event: React.PointerEvent) {
    if (event.button !== 0) return;
    gesture.current = { y: event.clientY, active: false, moved: false };
  }
  function onPointerMove(event: React.PointerEvent<HTMLDivElement>) {
    const g = gesture.current;
    if (!g) return;
    const dy = event.clientY - g.y;
    if (!g.active) {
      if (Math.abs(dy) < 6) return;
      const inHeader = (event.target as Element).closest("header");
      const atTop = (scroller.current?.scrollTop ?? 0) <= 0;
      if (!inHeader && !(dy > 0 ? atTop : !state.large)) {
        gesture.current = null;
        return;
      }
      g.active = true;
      event.currentTarget.setPointerCapture(event.pointerId);
    }
    g.moved = true;
    // Past the large detent the sheet resists, as UIKit's rubber band does.
    setDrag(dy < 0 && state.large ? dy / 4 : dy);
  }
  function onPointerUp() {
    const g = gesture.current;
    gesture.current = null;
    if (!g?.active) return;
    setDrag(0);
    if (drag < -DRAG_STEP && !state.large) set({ large: true });
    else if (drag > DRAG_STEP * 3 && state.large) close();
    else if (drag > DRAG_STEP && state.large) set({ large: false });
    else if (drag > DRAG_STEP) close();
    // Swallow the click that ends a drag.
    if (g.moved) {
      const stop = (e: Event) => e.stopPropagation();
      window.addEventListener("click", stop, { capture: true, once: true });
      window.setTimeout(() => window.removeEventListener("click", stop, { capture: true }), 0);
    }
  }

  const prs = details.pullRequests;
  const shownPrs = state.prs ? prs : prs.slice(0, PR_INITIAL_COUNT);
  const hiddenPrs = prs.length - PR_INITIAL_COUNT;
  const branch = details.branch ?? (gitInitialized ? "main" : undefined);
  const subagents = (details.running.length > 0 || details.previous.length > 0) && (
    <Section
      title={
        details.running.length
          ? `Subagents · ${details.running.length} running`
          : "Subagents"
      }
    >
      {details.running.map((agent) => (
        <AgentRow key={agent.id} agent={agent} />
      ))}
      {details.previous.length > 0 && (
        <Row
          icon={<Icon name="agent" />}
          label="Previous agents"
          trailing={
            <>
              {details.previous.length}
              <Icon name="chevron-right" size={16} />
            </>
          }
          onClick={() => set({ page: "previous-agents" })}
        />
      )}
    </Section>
  );
  const previous = state.page === "previous-agents";

  return (
    <>
      <div className="m-agents-scrim" onClick={close} />
      <div
        className="ios-sheet m-details-sheet"
        role="dialog"
        aria-label={previous ? "Previous agents" : "Thread details"}
        data-detent={state.large ? "large" : "medium"}
        data-dragging={drag !== 0 || undefined}
        style={drag ? { transform: `translateY(${drag}px)` } : undefined}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerUp}
        onPointerCancel={onPointerUp}
        onWheel={(event) => {
          // Scrolling the content at the medium detent grows the sheet first, as on iOS.
          if (!state.large && event.deltaY > 0) set({ large: true });
        }}
      >
        <header>
          <i className="m-details-grabber" aria-hidden />
          {previous ? (
            <GlassButton
              icon="chevron-left"
              label="Back to thread details"
              onClick={() => set({ page: "panel" })}
            />
          ) : (
            <i />
          )}
          <span>{previous ? "Previous agents" : "Thread details"}</span>
          <GlassButton icon="close" label="Close thread details" onClick={close} />
        </header>
        <div className="m-details-body m-scroll" ref={scroller} key={state.page}>
          {previous ? (
            <Section>
              {details.previous.map((agent) => (
                <AgentRow key={agent.id} agent={agent} />
              ))}
            </Section>
          ) : (
            <>
              <Section>
                <Row
                  icon={<Icon name="desktop" />}
                  label={details.machine}
                  trailing={
                    <span className="m-details-project">
                      <Icon name="folder" size={18} />
                      {details.project}
                    </span>
                  }
                />
                <Row icon={<Icon name="list" />} label="Thread outline" onClick={close} />
                <Row
                  icon={<Icon name="link" />}
                  label="Copy thread link"
                  trailing={copyTrailing("link")}
                  onClick={() => void copy("link", details.threadLink)}
                />
                <Row
                  icon={<Icon name="copy" />}
                  label="Copy folder path"
                  trailing={copyTrailing("path", details.path)}
                  onClick={() => void copy("path", details.path)}
                />
              </Section>
              {/* Running subagents come first, where the medium detent shows them. */}
              {details.running.length > 0 && subagents}
              {prs.length > 0 && (
                <Section title="Pull requests">
                  {shownPrs.map((pr) => (
                    <Row
                      key={pr.number}
                      icon={
                        <span className="m-details-pr" data-state={pr.state}>
                          <Icon name={PR_ICON[pr.state]} />
                        </span>
                      }
                      label={pr.title}
                      meta={`#${pr.number} · ${PR_STATE[pr.state]}`}
                      onClick={() => onOpenPr(pr.repo, pr.number)}
                    />
                  ))}
                  {hiddenPrs > 0 && (
                    <Row
                      muted
                      icon={<Icon name={state.prs ? "chevron-up" : "chevron-down"} />}
                      label={state.prs ? "Show less" : `Show ${hiddenPrs} more`}
                      onClick={() => set({ prs: !state.prs })}
                    />
                  )}
                </Section>
              )}
              <Section title="Git">
                {branch ? (
                  <>
                    <Row
                      icon={<Icon name="branch" />}
                      label={branch}
                      trailing={copyTrailing("branch", <Icon name="copy" size={18} />)}
                      onClick={() => void copy("branch", branch)}
                    />
                    {details.changes && (
                      <Row
                        icon={<Icon name="file-diff" />}
                        label="Changes"
                        trailing={
                          <span className="m-row-diff">
                            <span data-kind="add">+{details.changes.added}</span>{" "}
                            <span data-kind="del">−{details.changes.removed}</span>
                          </span>
                        }
                        onClick={close}
                      />
                    )}
                  </>
                ) : (
                  <Row
                    icon={<Icon name="branch-add" />}
                    label="Initialize Git"
                    meta={`${details.project} is not a Git repository yet`}
                    onClick={() => setGitInitialized(true)}
                  />
                )}
              </Section>
              {details.running.length === 0 && subagents}
            </>
          )}
        </div>
      </div>
    </>
  );
}
