import { useState, type ReactNode, type KeyboardEvent } from "react";
import { Icon, type Glyph } from "./Icon";

export function IconButton({
  icon,
  label,
  onClick,
  disabled,
  expanded,
}: {
  icon: Glyph;
  label: string;
  onClick: () => void;
  disabled?: boolean;
  expanded?: boolean;
}) {
  return (
    <button
      type="button"
      className="icon-btn"
      data-tip={label}
      aria-label={label}
      aria-expanded={expanded}
      disabled={disabled}
      onClick={onClick}
    >
      <Icon name={icon} />
    </button>
  );
}

function navigate(e: KeyboardEvent, selector: string, horizontal: boolean) {
  const keys = horizontal ? ["ArrowLeft", "ArrowRight"] : ["ArrowUp", "ArrowDown"];
  if (![...keys, "Home", "End"].includes(e.key)) return;
  const items = Array.from(e.currentTarget.querySelectorAll<HTMLButtonElement>(selector));
  const index = items.indexOf(document.activeElement as HTMLButtonElement);
  if (index < 0) return;
  e.preventDefault();
  const next =
    e.key === "Home"
      ? 0
      : e.key === "End"
        ? items.length - 1
        : (index + (e.key === keys[0] ? -1 : 1) + items.length) % items.length;
  items[next].focus();
  if (horizontal) items[next].click();
}
export function Tabs<T extends string>({
  label,
  items,
  active,
  onSelect,
  trailing,
}: {
  label: string;
  items: readonly { id: T; count?: number }[];
  active: T;
  onSelect: (tab: T) => void;
  trailing?: ReactNode;
}) {
  return (
    <div className="tabs">
      <div role="tablist" aria-label={label} onKeyDown={(e) => navigate(e, "button", true)}>
        {items.map(({ id, count }) => (
          <button
            type="button"
            role="tab"
            key={id}
            aria-selected={id === active}
            tabIndex={id === active ? 0 : -1}
            onClick={() => onSelect(id)}
          >
            {id}
            {!!count && <span>{count}</span>}
          </button>
        ))}
      </div>
      {trailing}
    </div>
  );
}

export function Empty({ children }: { children: ReactNode }) {
  return (
    <p className="empty" role="status">
      {children}
    </p>
  );
}
export function Rail({
  kind,
  items,
  selected,
  select,
  error,
  loading,
  templates,
}: {
  kind: string;
  items: readonly { id: string; label: string; detail?: string }[];
  selected?: string | null;
  select: (id: string) => void;
  error?: string;
  loading?: boolean;
  templates?: string;
}) {
  const [filter, setFilter] = useState("");
  const needle = filter.trim().toLowerCase();
  const shown = items.filter((i) =>
    (i.label + " " + (i.detail ?? "")).toLowerCase().includes(needle),
  );
  return (
    <aside className="rail">
      <label className="search">
        <Icon name="search" />
        <input
          type="search"
          aria-label={"Filter " + kind.toLowerCase()}
          placeholder={kind}
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
        />
      </label>
      <div
        className="rows"
        role="group"
        aria-label={kind}
        onKeyDown={(e) => navigate(e, "button", false)}
      >
        {error && (
          <p className="warning" role="alert">
            <Icon name="error-circle" />
            <span>{error}</span>
          </p>
        )}
        {shown.map((i) => (
          <div key={i.id}>
            {!needle && i.id === templates && <small>Templates</small>}
            <button type="button" aria-pressed={i.id === selected} onClick={() => select(i.id)}>
              {i.label}
            </button>
          </div>
        ))}
        {!shown.length && (
          <p>{loading ? "Loading…" : needle ? "No matches" : "No " + kind.toLowerCase()}</p>
        )}
      </div>
    </aside>
  );
}
