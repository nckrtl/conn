import type { ReactNode } from "react";
import { Icon } from "./Icon";
import "./EmptyState.css";

/**
 * The panels' empty and error state, from the approved Database design: a glyph tile, a title, a
 * description of at most two lines, an optional action and optional lists under it.
 */
export function EmptyState({
  icon,
  title,
  children,
  action,
  extra,
}: {
  icon: string;
  title: string;
  children: ReactNode;
  action?: { label: string; icon?: string; onClick: () => void };
  extra?: ReactNode;
}) {
  return (
    <div className="lab-empty">
      <div className="lab-empty-mark">
        <Icon name={icon} />
      </div>
      <h3>{title}</h3>
      <p>{children}</p>
      {action && (
        <button type="button" className="lab-empty-action" onClick={action.onClick}>
          {action.icon && <Icon name={action.icon} />}
          {action.label}
        </button>
      )}
      {extra}
    </div>
  );
}

/** A list under the empty state: rows that each open something (connections, databases). */
export function EmptyStateList({ label, children }: { label: string; children: ReactNode }) {
  return (
    <section className="lab-empty-list" aria-label={label}>
      <h4>{label}</h4>
      {children}
    </section>
  );
}
