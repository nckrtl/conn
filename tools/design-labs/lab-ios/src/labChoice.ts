import { useSyncExternalStore } from "react";

// A lab-only design choice kept in the URL (`?pins=section`), shared by the toolbar and the screen.
const EVENT = "mlab-choice";
export function useUrlChoice<T extends string>(name: string, options: readonly T[]) {
  const value = useSyncExternalStore(
    (notify) => {
      addEventListener(EVENT, notify);
      addEventListener("popstate", notify);
      return () => {
        removeEventListener(EVENT, notify);
        removeEventListener("popstate", notify);
      };
    },
    () => new URLSearchParams(location.search).get(name),
  );
  const current = (options as readonly string[]).includes(value ?? "") ? (value as T) : options[0]!;
  const set = (next: T) => {
    const url = new URL(location.href);
    url.searchParams.set(name, next);
    history.replaceState(history.state, "", url);
    dispatchEvent(new Event(EVENT));
  };
  return [current, set] as const;
}

export const PIN_STYLES = ["section", "right"] as const;
