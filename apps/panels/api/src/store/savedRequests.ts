// Saved requests live in the desktop app's file, keyed by project id like the native API panel.
// The host's bridge reads and writes only the project it currently shows; without a bridge or a
// project (standalone, projectless) drafts stay in memory. Auth settings are never saved.
import { parseQueryParamsFromUrl } from "@/lib/utils";
import { defaultAuth, type OwnerBucket, useApiPanelStore } from "@/store/apiStore";
import type { ApiRequestDraft, BodyMode, ConnPanelBridgeConfig, KeyValueRow } from "@/types";

const SAVE_DELAY_MS = 300;

interface SavedRow {
  readonly id: string;
  readonly name: string;
  readonly value: string;
  readonly enabled: boolean;
}

interface SavedRequest {
  readonly id: string;
  readonly method: string;
  readonly url: string;
  readonly headers: readonly SavedRow[];
  readonly body: string;
  readonly bodyMode?: string;
  readonly params?: readonly SavedRow[];
}

export interface SavedProject {
  readonly requests: readonly SavedRequest[];
  readonly selectedId: string | null;
}

interface Binding {
  readonly scope: string;
  readonly bridge: ConnPanelBridgeConfig;
}

function isBodyMode(value: unknown): value is BodyMode {
  return value === "none" || value === "json" || value === "raw" || value === "form";
}

function toRow(row: KeyValueRow): SavedRow {
  return { id: row.id, name: row.name, value: row.value, enabled: row.enabled };
}

function toSavedProject(bucket: OwnerBucket): SavedProject {
  return {
    requests: bucket.tabs.map((tab) => ({
      id: tab.id,
      method: tab.method,
      url: tab.url,
      headers: tab.headers.map(toRow),
      body: tab.body,
      bodyMode: tab.bodyMode,
      params: tab.params.map(toRow),
    })),
    selectedId: bucket.activeTabId,
  };
}

function sameRows(a: readonly KeyValueRow[], b: readonly KeyValueRow[]): boolean {
  return a.length === b.length && a.every((row, i) => row.name === b[i].name && row.value === b[i].value);
}

// Saved query rows when they still match the URL (ids kept), else the URL's rows plus the saved
// disabled ones, as the native panel may have edited the URL alone.
function restoreParams(saved: SavedRequest): KeyValueRow[] {
  const fromUrl = parseQueryParamsFromUrl(saved.url);
  const rows = (saved.params ?? []).map((row) => ({ ...row }));
  const enabled = rows.filter((row) => row.enabled);
  const disabled = rows.filter((row) => !row.enabled);
  if (saved.params && sameRows(enabled, fromUrl)) return rows;
  return [...fromUrl, ...disabled];
}

function fromSavedRequest(saved: SavedRequest): ApiRequestDraft {
  return {
    id: saved.id,
    method: saved.method,
    url: saved.url,
    params: restoreParams(saved),
    headers: saved.headers.map((row) => ({ ...row })),
    bodyMode: isBodyMode(saved.bodyMode) ? saved.bodyMode : "json",
    body: saved.body,
    auth: defaultAuth(),
  };
}

// The untouched first request a new owner bucket starts with.
function isSeedDraft(tab: ApiRequestDraft): boolean {
  return (
    tab.method === "GET" &&
    tab.url === "" &&
    tab.body === "" &&
    tab.params.length === 0 &&
    tab.auth.type === "none" &&
    tab.headers.length === 2 &&
    tab.headers[0].name === "Accept" &&
    tab.headers[0].value === "application/json" &&
    tab.headers[0].enabled &&
    tab.headers[1].name === "X-Toolbar" &&
    tab.headers[1].value === "1" &&
    tab.headers[1].enabled
  );
}

// The saved project as a bucket. When the local bucket changed while it loaded (an agent filled
// a draft), local tabs win by id and stay active; an untouched seed draft is dropped.
export function mergeSavedProject(
  saved: SavedProject,
  local: OwnerBucket | undefined,
  changedLocally: boolean,
): OwnerBucket | null {
  const savedTabs = saved.requests.map(fromSavedRequest);
  if (savedTabs.length === 0) return null;
  const savedActive =
    savedTabs.find((tab) => tab.id === saved.selectedId)?.id ?? savedTabs[0].id;
  if (!changedLocally || !local) return { tabs: savedTabs, activeTabId: savedActive };
  const localById = new Map(local.tabs.map((tab) => [tab.id, tab]));
  const merged = savedTabs.map((tab) => localById.get(tab.id) ?? tab);
  const savedIds = new Set(savedTabs.map((tab) => tab.id));
  const added = local.tabs.filter((tab) => !savedIds.has(tab.id) && !isSeedDraft(tab));
  const tabs = [...merged, ...added];
  const active = tabs.some((tab) => tab.id === local.activeTabId) ? local.activeTabId : savedActive;
  return { tabs, activeTabId: active };
}

function authHeaders(bridge: ConnPanelBridgeConfig): Record<string, string> {
  return { Authorization: `Bearer ${bridge.token}`, "Content-Type": "application/json" };
}

let bindings = new Map<string, Binding>();
let lastSaved = new Map<string, string>();
let pending = new Map<string, ReturnType<typeof setTimeout>>();
let inFlight = new Set<Promise<unknown>>();
let loadGeneration = 0;
let unsubscribe: (() => void) | null = null;

function track<T>(promise: Promise<T>): Promise<T> {
  inFlight.add(promise);
  void promise.finally(() => inFlight.delete(promise));
  return promise;
}

function saveOwner(ownerKey: string, keepalive = false): void {
  const timer = pending.get(ownerKey);
  if (timer !== undefined) clearTimeout(timer);
  pending.delete(ownerKey);
  const binding = bindings.get(ownerKey);
  const bucket = useApiPanelStore.getState().byOwner[ownerKey];
  if (!binding || !bucket) return;
  const body = JSON.stringify({ scope: binding.scope, project: toSavedProject(bucket) });
  if (lastSaved.get(binding.scope) === body) return;
  lastSaved.set(binding.scope, body);
  track(
    fetch(`${binding.bridge.url}/api/requests`, {
      method: "POST",
      headers: authHeaders(binding.bridge),
      body,
      keepalive,
    })
      .then((res) => {
        // A refused write (another project, revoked bridge) is not saved: retry on next change.
        if (!res.ok && lastSaved.get(binding.scope) === body) lastSaved.delete(binding.scope);
      })
      .catch(() => {
        if (lastSaved.get(binding.scope) === body) lastSaved.delete(binding.scope);
      }),
  );
}

function scheduleSave(ownerKey: string): void {
  const timer = pending.get(ownerKey);
  if (timer !== undefined) clearTimeout(timer);
  pending.set(
    ownerKey,
    setTimeout(() => saveOwner(ownerKey), SAVE_DELAY_MS),
  );
}

// Writes every pending edit now (context switch, page hide).
export function flushSavedRequests(keepalive = false): void {
  for (const ownerKey of [...pending.keys()]) saveOwner(ownerKey, keepalive);
}

async function loadOwner(): Promise<void> {
  const generation = ++loadGeneration;
  const state = useApiPanelStore.getState();
  const ownerKey = state.activeOwnerKey;
  const projectId = state.context.projectId?.trim() || null;
  const bridge = state.bridge;
  if (!bridge || !projectId) {
    bindings.delete(ownerKey);
    return;
  }
  const before = state.byOwner[ownerKey];
  let payload: { scope: string | null; project: SavedProject | null };
  try {
    const res = await fetch(`${bridge.url}/api/requests`, { headers: authHeaders(bridge) });
    if (!res.ok) return;
    payload = (await res.json()) as typeof payload;
  } catch {
    return;
  }
  const now = useApiPanelStore.getState();
  // The context moved on while this loaded, or the host now shows another project.
  if (
    generation !== loadGeneration ||
    now.activeOwnerKey !== ownerKey ||
    (now.context.projectId?.trim() || null) !== projectId ||
    now.bridge !== bridge ||
    payload.scope !== projectId
  ) {
    return;
  }
  const local = now.byOwner[ownerKey];
  const changedLocally = local !== before;
  const merged = payload.project ? mergeSavedProject(payload.project, local, changedLocally) : null;
  const shown = merged ?? local;
  // Opening writes nothing: only an edit, or an agent draft that landed while loading, saves.
  if (shown && !(merged ? changedLocally : local.tabs.some((tab) => !isSeedDraft(tab)))) {
    lastSaved.set(projectId, JSON.stringify({ scope: projectId, project: toSavedProject(shown) }));
  }
  bindings.set(ownerKey, { scope: projectId, bridge });
  if (merged) {
    useApiPanelStore.setState((s) => ({ byOwner: { ...s.byOwner, [ownerKey]: merged } }));
  } else if (local) {
    scheduleSave(ownerKey);
  }
}

// Loads the shown project's saved requests and saves edits back, debounced.
export function startSavedRequestsSync(): void {
  if (unsubscribe) return;
  unsubscribe = useApiPanelStore.subscribe((state, prev) => {
    const contextChanged =
      state.activeOwnerKey !== prev.activeOwnerKey ||
      (state.context.projectId ?? null) !== (prev.context.projectId ?? null) ||
      state.bridge !== prev.bridge;
    if (contextChanged) {
      flushSavedRequests();
      for (const ownerKey of [...bindings.keys()]) {
        if (bindings.get(ownerKey)?.bridge !== state.bridge) bindings.delete(ownerKey);
      }
      if (state.activeOwnerKey !== prev.activeOwnerKey || state.context.projectId !== prev.context.projectId) {
        bindings.delete(state.activeOwnerKey);
      }
      track(loadOwner());
      return;
    }
    if (state.byOwner === prev.byOwner) return;
    for (const ownerKey of bindings.keys()) {
      if (state.byOwner[ownerKey] !== prev.byOwner[ownerKey]) scheduleSave(ownerKey);
    }
  });
  if (typeof window !== "undefined" && typeof window.addEventListener === "function") {
    window.addEventListener("pagehide", () => flushSavedRequests(true));
  }
  if (typeof document !== "undefined" && typeof document.addEventListener === "function") {
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "hidden") flushSavedRequests(true);
    });
  }
  track(loadOwner());
}

// Settles pending saves and loads (tests).
export async function savedRequestsIdle(): Promise<void> {
  while (pending.size > 0 || inFlight.size > 0) {
    flushSavedRequests();
    await Promise.allSettled([...inFlight]);
  }
}

// Forgets bindings and stops syncing (tests).
export function stopSavedRequestsSync(): void {
  unsubscribe?.();
  unsubscribe = null;
  for (const timer of pending.values()) clearTimeout(timer);
  bindings = new Map();
  lastSaved = new Map();
  pending = new Map();
  inFlight = new Set();
  loadGeneration += 1;
}
