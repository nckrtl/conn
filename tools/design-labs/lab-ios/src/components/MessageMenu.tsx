import { type ReactNode, useRef, useState } from "react";
import { createPortal } from "react-dom";
import type { IconName } from "../icons.generated";
import { copyFeedText } from "./copyFeedText";
import { GlassButton } from "./GlassHeader";
import { Icon } from "./Icon";
import "./MessageMenu.css";

/** The lab's clock reads 9:41; a message sent `minutesAgo` before it, as "9:38". */
export function labClockTime(minutesAgo: number) {
  const total = (((9 * 60 + 41 - minutesAgo) % 1440) + 1440) % 1440;
  return `${Math.floor(total / 60)}:${String(total % 60).padStart(2, "0")}`;
}

/** The menu header (native `messageSentLabel`): "Today, 8:45" or "Yesterday, 21:10". */
export function messageSentLabel(minutesAgo: number) {
  return (minutesAgo > 9 * 60 + 41 ? "Yesterday, " : "Today, ") + labClockTime(minutesAgo);
}

export interface MessageMenuAction {
  readonly label: string;
  readonly icon: IconName;
  readonly destructive?: boolean;
  readonly disabled?: boolean;
  readonly run: () => void;
}

const LONG_PRESS_MS = 450;

/**
 * Native `MessageReveal`: a long press (or right click) lifts the message and opens a menu headed by
 * when it was sent, then Copy and Select text. A queued message puts its own actions first. A tap
 * reveals nothing. Agent text has no bubble, so its lifted preview is inset 14 pt to keep the
 * rounded corners clear of the glyphs.
 */
export function MessageMenu(props: {
  readonly text: string;
  readonly minutesAgo: number;
  readonly trailing?: boolean;
  readonly actions?: readonly MessageMenuAction[];
  readonly children: ReactNode;
}) {
  const { text, minutesAgo, trailing = false, actions } = props;
  const ref = useRef<HTMLDivElement>(null);
  const timer = useRef<number | undefined>(undefined);
  const [open, setOpen] = useState<{ host: HTMLElement; rect: DOMRect; scale: number } | null>(
    null,
  );
  const [selecting, setSelecting] = useState<HTMLElement | null>(null);

  function show() {
    const node = ref.current;
    const host = node?.closest<HTMLElement>(".m-thread");
    if (!node || !host) return;
    const hostRect = host.getBoundingClientRect();
    const scale = hostRect.width / host.offsetWidth || 1;
    const r = node.getBoundingClientRect();
    setOpen({
      host,
      scale,
      rect: new DOMRect(
        (r.left - hostRect.left) / scale,
        (r.top - hostRect.top) / scale,
        r.width / scale,
        r.height / scale,
      ),
    });
  }
  function cancelPress() {
    window.clearTimeout(timer.current);
  }
  const close = () => setOpen(null);
  const inset = trailing ? 0 : 14;

  const items: Array<readonly MessageMenuAction[]> = [];
  const copyItems: MessageMenuAction[] = [
    { label: "Copy", icon: "copy", run: () => void copyFeedText(text) },
    {
      label: "Select text",
      icon: "text",
      run: () => setSelecting(ref.current?.closest<HTMLElement>(".m-thread") ?? null),
    },
  ];
  if (actions?.length) items.push(actions, copyItems);
  else items.push(copyItems);

  return (
    <>
      <div
        ref={ref}
        className="m-msg-menu-target"
        onContextMenu={(event) => {
          event.preventDefault();
          show();
        }}
        onPointerDown={(event) => {
          if (event.pointerType === "mouse") return;
          timer.current = window.setTimeout(show, LONG_PRESS_MS);
        }}
        onPointerUp={cancelPress}
        onPointerLeave={cancelPress}
        onPointerCancel={cancelPress}
      >
        {props.children}
      </div>
      {open &&
        createPortal(
          <MenuOverlay
            rect={open.rect}
            hostHeight={open.host.offsetHeight}
            inset={inset}
            trailing={trailing}
            header={messageSentLabel(minutesAgo)}
            sections={items}
            close={close}
          >
            {props.children}
          </MenuOverlay>,
          open.host,
        )}
      {selecting &&
        createPortal(
          <SelectTextSheet text={text} close={() => setSelecting(null)} />,
          selecting,
        )}
    </>
  );
}

function MenuOverlay(props: {
  readonly rect: DOMRect;
  readonly hostHeight: number;
  readonly inset: number;
  readonly trailing: boolean;
  readonly header: string;
  readonly sections: ReadonlyArray<readonly MessageMenuAction[]>;
  readonly close: () => void;
  readonly children: ReactNode;
}) {
  const { rect, inset, trailing, sections, close } = props;
  const rows = sections.reduce((n, s) => n + s.length, 0);
  const menuHeight = 30 + rows * 44 + (sections.length - 1) * 8;
  const previewTop = Math.max(120, rect.top - inset);
  const previewBottom = previewTop + rect.height + inset * 2;
  // The menu opens under the message, or above it when the screen ends first.
  const below = previewBottom + 10 + menuHeight < props.hostHeight - 24;
  const menuTop = below ? previewBottom + 10 : Math.max(120, previewTop - 10 - menuHeight);
  return (
    <div className="m-msg-menu-layer" role="presentation">
      <div className="m-msg-menu-scrim" onClick={close} />
      <div
        // Inside `.m-feed`, so the lifted copy keeps the feed's type and list styles.
        className="m-feed m-msg-menu-preview"
        data-bare={inset > 0 || undefined}
        style={{
          top: previewTop,
          left: rect.left - inset,
          width: rect.width + inset * 2,
          padding: inset,
        }}
        aria-hidden
      >
        {trailing ? props.children : <div className="m-feed-text">{props.children}</div>}
      </div>
      <div
        className="m-msg-menu"
        role="menu"
        style={{
          top: menuTop,
          ...(trailing
            ? { right: `calc(100% - ${rect.right}px)` }
            : { left: Math.max(16, rect.left - inset) }),
        }}
      >
        <div className="m-msg-menu-header">{props.header}</div>
        {sections.map((section, index) => (
          // oxlint-disable-next-line react/no-array-index-key -- fixed sections per menu
          <div className="m-msg-menu-section" key={index}>
            {section.map((item) => (
              <button
                key={item.label}
                role="menuitem"
                data-destructive={item.destructive || undefined}
                disabled={item.disabled}
                onClick={() => {
                  close();
                  item.run();
                }}
              >
                <span>{item.label}</span>
                <Icon name={item.icon} size={18} />
              </button>
            ))}
          </div>
        ))}
      </div>
    </div>
  );
}

/** The menu's Select text: the whole message in a sheet, to select any part of it. */
function SelectTextSheet({ text, close }: { text: string; close: () => void }) {
  return (
    <>
      <div className="m-agents-scrim" onClick={close} />
      <div className="ios-sheet m-select-sheet" role="dialog" aria-label="Select text">
        <header>
          <i />
          <span>Select text</span>
          <GlassButton icon="close" label="Close" onClick={close} />
        </header>
        <div className="m-select-sheet-text">{text}</div>
      </div>
    </>
  );
}
