// Lab-only fixture states, edited in the State inspector. Not part of Conn.
// Each choice lives in the URL as `state.<section>.<key>`, so a link reproduces the state.
import { createContext, useContext, useEffect, useRef, useSyncExternalStore } from "react";

export type LabChoice = {
  kind: "choice";
  section: string;
  key: string;
  label: string;
  options: readonly string[];
  fallback: string;
};
export type LabAction = {
  kind: "action";
  section: string;
  key: string;
  label: string;
  title?: string | undefined;
  run: () => void;
};
export type LabControl = LabChoice | LabAction;

/** False for a panel that stays mounted behind another tab, so its controls leave the inspector. */
export const LabActiveContext = createContext(true);

const listeners = new Set<() => void>();
let registrations: { token: object; control: LabControl }[] = [];
let controls: LabControl[] = [];

function emit() {
  const seen = new Set<string>();
  controls = registrations
    .map((r) => r.control)
    .filter((c) => {
      const id = c.section + "/" + c.key;
      if (seen.has(id)) return false;
      seen.add(id);
      return true;
    });
  for (const listener of listeners) listener();
}
export function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}
window.addEventListener("popstate", () => {
  for (const listener of listeners) listener();
});

const param = (section: string, key: string) =>
  "state." + section.toLowerCase().replaceAll(" ", "-") + "." + key;

export function readChoice(section: string, key: string, fallback: string) {
  return new URLSearchParams(location.search).get(param(section, key)) ?? fallback;
}
export function writeChoice(choice: LabChoice, value: string) {
  const url = new URL(location.href);
  if (value === choice.fallback) url.searchParams.delete(param(choice.section, choice.key));
  else url.searchParams.set(param(choice.section, choice.key), value);
  history.replaceState(history.state, "", url);
  for (const listener of listeners) listener();
}
export function resetChoices() {
  const url = new URL(location.href);
  for (const key of [...url.searchParams.keys()])
    if (key.startsWith("state.")) url.searchParams.delete(key);
  history.replaceState(history.state, "", url);
  for (const listener of listeners) listener();
}

function useRegistration(control: LabControl, id: string) {
  const active = useContext(LabActiveContext);
  const latest = useRef(control);
  latest.current = control;
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- registers this control with the inspector's external store while the panel is shown
  useEffect(() => {
    if (!active) return;
    const token = {};
    const current = latest.current;
    const control: LabControl =
      current.kind === "action" ? { ...current, run: () => (latest.current as LabAction).run() } : current;
    registrations = [...registrations, { token, control }];
    emit();
    return () => {
      registrations = registrations.filter((r) => r.token !== token);
      emit();
    };
  }, [active, id]);
}

/** A fixture state the inspector can switch; returns its current value. */
export function useLabChoice(
  section: string,
  key: string,
  label: string,
  options: readonly string[],
  fallback = options[0]!,
) {
  useRegistration(
    { kind: "choice", section, key, label, options, fallback },
    [section, key, label, fallback, ...options].join("|"),
  );
  return useSyncExternalStore(subscribe, () => readChoice(section, key, fallback));
}

/** A one-off button in the inspector, such as Reset. */
export function useLabAction(section: string, key: string, label: string, run: () => void, title?: string) {
  useRegistration({ kind: "action", section, key, label, title, run }, [section, key, label].join("|"));
}

export function useLabControls() {
  return useSyncExternalStore(subscribe, () => controls);
}
