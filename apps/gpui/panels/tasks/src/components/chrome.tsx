// Shared Conn chrome the native Tasks panel drew: project monograms with status dots, the
// unified empty state (`conn-ui/src/empty_state.rs`), ghost icon buttons, and tooltips.

import {
  type ReactElement,
  type ReactNode,
  cloneElement,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";
import { type ProjectIconColor, type StatusDot, projectIconCssColor } from "@/lib/board";
import { Icon, type IconName } from "./Icon";

/** Conn's tinted project monogram tile (`ProjectMonogram.tsx`): 25% radius, 14% tint, bold mono. */
export function ProjectMonogram({ text, color, size }: { text: string; color: ProjectIconColor; size: number }) {
  const accent = projectIconCssColor(color);
  return (
    <span
      aria-hidden
      className="flex shrink-0 items-center justify-center font-mono font-bold"
      style={{
        width: size,
        height: size,
        borderRadius: Math.max(3, Math.round(size * 0.25)),
        background: `color-mix(in srgb, ${accent} 14%, transparent)`,
        color: accent,
        fontSize: Math.max(7.5, size * 0.52),
        lineHeight: `${size}px`,
      }}
    >
      {text}
    </span>
  );
}

const DOT_COLOR: Record<StatusDot, string> = {
  working: "var(--info)",
  waiting: "color-mix(in srgb, var(--muted-foreground) 70%, transparent)",
  done: "var(--success)",
  failed: "var(--destructive)",
};

/**
 * Conn's `StatusDotBadge`: a 6px dot in a 2px cutout ring (10px disc) centred on the icon's
 * top-right corner. `ring` is the opaque fill under the icon.
 */
export function StatusDotBadge({ state, ring, children }: { state: StatusDot | null; ring: string; children: ReactNode }) {
  return (
    <span className="relative flex shrink-0 items-center justify-center">
      {children}
      {state ? (
        <span
          aria-hidden
          className="absolute flex items-center justify-center rounded-full transition-colors"
          style={{ top: -5, right: -5, width: 10, height: 10, background: ring }}
        >
          <span className="rounded-full" style={{ width: 6, height: 6, background: DOT_COLOR[state] }} />
        </span>
      ) : null}
    </span>
  );
}

/** A ghost 24px icon button with a 14px muted glyph and a pill hover (`chrome::icon_button`). */
export function IconButton({
  icon,
  label,
  onClick,
  className,
}: {
  icon: IconName;
  label: string;
  onClick: () => void;
  className?: string;
}) {
  return (
    <Tooltip text={label}>
      <button
        type="button"
        aria-label={label}
        onClick={(event) => {
          event.stopPropagation();
          onClick();
        }}
        className={`flex size-6 shrink-0 cursor-pointer items-center justify-center rounded-full text-muted-foreground hover:bg-shell-highlight ${className ?? ""}`}
      >
        <Icon name={icon} size={14} />
      </button>
    </Tooltip>
  );
}

export interface EmptyAction {
  label: string;
  icon?: IconName;
  onClick: () => void;
}

/**
 * The shared empty-state design: a 40px raised mark with a 16px glyph, a 14px medium title, a
 * muted description up to 380px wide, and pill actions. The top padding follows the viewport
 * (8%, at least 32px).
 */
export function EmptyState({
  icon,
  title,
  description,
  actions = [],
  label = "Tasks",
}: {
  icon: IconName;
  title: string;
  description: string;
  actions?: EmptyAction[];
  label?: string;
}) {
  return (
    <section
      aria-label={label}
      className="flex min-h-0 w-full flex-1 flex-col items-center overflow-y-auto px-6 pb-6 text-center"
      style={{ paddingTop: "max(32px, 8vh)" }}
    >
      <div className="mb-3.5 flex size-10 items-center justify-center rounded-[10px] border border-shell-divider-header bg-shell-control text-muted-foreground">
        <Icon name={icon} size={16} />
      </div>
      <h2 className="mb-1.5 text-sm font-medium text-foreground">{title}</h2>
      <p className="mb-4 max-w-[380px] text-ui leading-[19px] text-balance text-muted-foreground">{description}</p>
      {actions.length > 0 ? (
        <div className="flex flex-wrap justify-center gap-2">
          {actions.map((action) => (
            <button
              key={action.label}
              type="button"
              onClick={action.onClick}
              className="flex h-8 cursor-pointer items-center gap-1.5 rounded-full border border-shell-divider-header bg-shell-control pr-3.5 pl-[11px] text-ui text-foreground hover:bg-shell-highlight"
            >
              {action.icon ? <Icon name={action.icon} size={14} /> : null}
              {action.label}
            </button>
          ))}
        </div>
      ) : null}
    </section>
  );
}

/** The centred 18px spinner the native panel shows while a list or task loads. */
export function LoadingState({ label }: { label: string }) {
  return (
    <div role="status" aria-label={label} className="flex min-h-0 w-full flex-1 items-center justify-center text-muted-foreground">
      <Icon name="spinner" size={18} className="tasks-spin" />
    </div>
  );
}

/** `TOOLTIP_SHOW_DELAY`: every `conn_tooltip` waits 600ms. */
const TOOLTIP_SHOW_DELAY_MS = 600;
/** The popup sits 12px clear of the pointer, as gpui-kit places it. */
const TOOLTIP_POINTER_GAP_PX = 12;

/**
 * Conn's hover tooltip (`ConnTooltip`): after 600ms, a 6px-radius popover-coloured box with the
 * theme border, 8×4 padding, 12/16.5 text up to 320px wide, 12px below and right of the pointer.
 */
export function Tooltip({
  text,
  children,
}: {
  text: string | null | undefined;
  children: ReactElement<Record<string, unknown>>;
}) {
  const [anchor, setAnchor] = useState<{ x: number; y: number } | null>(null);
  const pointer = useRef({ x: 0, y: 0 });
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const bubble = useRef<HTMLDivElement | null>(null);
  const [pos, setPos] = useState<{ left: number; top: number } | null>(null);

  const clear = useCallback(() => {
    if (timer.current) clearTimeout(timer.current);
    timer.current = null;
  }, []);
  const hide = useCallback(() => {
    clear();
    setAnchor(null);
    setPos(null);
  }, [clear]);
  useEffect(() => clear, [clear]);

  useLayoutEffect(() => {
    if (!anchor || !bubble.current) return;
    const rect = bubble.current.getBoundingClientRect();
    const gap = TOOLTIP_POINTER_GAP_PX;
    let left = anchor.x + gap;
    let top = anchor.y + gap;
    if (left + rect.width > window.innerWidth - 4) left = Math.max(4, anchor.x - gap - rect.width);
    if (top + rect.height > window.innerHeight - 4) top = Math.max(4, anchor.y - gap - rect.height);
    setPos({ left, top });
  }, [anchor]);

  // The same tree with or without text, so a trigger never remounts (and loses focus) when its
  // tooltip comes and goes.
  if (!text) return <>{children}</>;
  const props = children.props as {
    onMouseEnter?: (event: React.MouseEvent<HTMLElement>) => void;
    onMouseMove?: (event: React.MouseEvent<HTMLElement>) => void;
    onMouseLeave?: (event: React.MouseEvent<HTMLElement>) => void;
    onMouseDown?: (event: React.MouseEvent<HTMLElement>) => void;
  };
  const trigger = cloneElement(children, {
    onMouseEnter: (event: React.MouseEvent<HTMLElement>) => {
      props.onMouseEnter?.(event);
      pointer.current = { x: event.clientX, y: event.clientY };
      clear();
      timer.current = setTimeout(() => setAnchor({ ...pointer.current }), TOOLTIP_SHOW_DELAY_MS);
    },
    onMouseMove: (event: React.MouseEvent<HTMLElement>) => {
      props.onMouseMove?.(event);
      pointer.current = { x: event.clientX, y: event.clientY };
    },
    onMouseLeave: (event: React.MouseEvent<HTMLElement>) => {
      props.onMouseLeave?.(event);
      hide();
    },
    onMouseDown: (event: React.MouseEvent<HTMLElement>) => {
      props.onMouseDown?.(event);
      hide();
    },
  });
  return (
    <>
      {trigger}
      {anchor
        ? createPortal(
            <div
              ref={bubble}
              role="tooltip"
              className="pointer-events-none fixed z-50 max-w-[320px] rounded-[6px] border border-border bg-popover px-[8px] py-[4px] text-[12px] leading-[16.5px] text-popover-foreground"
              style={{ left: pos?.left ?? -9999, top: pos?.top ?? -9999, boxShadow: "var(--tasks-tooltip-shadow)" }}
            >
              {text}
            </div>,
            document.body,
          )
        : null}
    </>
  );
}
