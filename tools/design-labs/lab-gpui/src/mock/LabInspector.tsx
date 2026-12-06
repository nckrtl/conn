// Lab-only State inspector: a Figma-style column beside the window that switches fixture states.
import { useState, useSyncExternalStore } from "react";
import {
  readChoice,
  resetChoices,
  subscribe,
  useLabControls,
  writeChoice,
  type LabControl,
} from "./labState";
import "./LabInspector.css";

const openKey = "conn.gpui-lab.inspector";
function readOpen() {
  try {
    return localStorage.getItem(openKey) !== "closed";
  } catch {
    return true;
  }
}
export function LabInspector({ appearance, panel }: { appearance: string; panel: string | null }) {
  const [open, setOpen] = useState(readOpen);
  const controls = useLabControls();
  // Choices write the URL; re-read it so the segments follow other writers too.
  const search = useSyncExternalStore(subscribe, () => location.search);
  function toggle(next: boolean) {
    setOpen(next);
    try {
      localStorage.setItem(openKey, next ? "open" : "closed");
    } catch {
      /* The column still toggles for this page. */
    }
  }
  if (!open)
    return (
      <button
        type="button"
        className="lab-inspector-tab"
        data-theme={appearance}
        onClick={() => toggle(true)}
        aria-label="Show State inspector"
      >
        State
      </button>
    );
  const sections = new Map<string, LabControl[]>();
  for (const control of controls) sections.set(control.section, [...(sections.get(control.section) ?? []), control]);
  const changed = [...new URLSearchParams(search).keys()].some((k) => k.startsWith("state."));
  return (
    <aside className="lab-inspector" data-theme={appearance} aria-label="State inspector">
      <header>
        <strong>State</strong>
        <button type="button" disabled={!changed} onClick={resetChoices} title="Back to every default">
          Reset all
        </button>
        <button type="button" aria-label="Hide State inspector" onClick={() => toggle(false)}>
          ×
        </button>
      </header>
      {sections.size === 0 && (
        <p className="lab-inspector-empty">
          {panel ? "This panel has no states to switch yet." : "Open a panel to switch its states."}
        </p>
      )}
      {[...sections].map(([section, items]) => (
        <section key={section}>
          <h3>{section}</h3>
          {items.map((control) =>
            control.kind === "action" ? (
              <button
                type="button"
                key={control.key}
                className="lab-inspector-action"
                title={control.title}
                onClick={control.run}
              >
                {control.label}
              </button>
            ) : (
              <div key={control.key} className="lab-inspector-row" role="radiogroup" aria-label={control.label}>
                <span>{control.label}</span>
                <div>
                  {control.options.map((option) => {
                    const value = readChoice(control.section, control.key, control.fallback);
                    return (
                      <button
                        type="button"
                        key={option}
                        role="radio"
                        aria-checked={value === option}
                        onClick={() => writeChoice(control, option)}
                      >
                        {option}
                      </button>
                    );
                  })}
                </div>
              </div>
            ),
          )}
        </section>
      ))}
      <footer>States live in the URL, so a copied link opens the same state.</footer>
    </aside>
  );
}
