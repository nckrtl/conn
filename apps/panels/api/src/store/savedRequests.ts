// Saved requests live in the desktop app's file, keyed by project id like the native API panel.
// The host's bridge reads and writes only the project it shows. Drafts are bound to an owner AND
// a project: switching projects in one owner parks the old project's drafts and never shows,
// saves or sends them under another scope. Without a bridge or a project, drafts stay in memory.
// Auth settings are never saved.
import { parseQueryParamsFromUrl } from "@/lib/utils";
import { createDraft, defaultAuth, type OwnerBucket, useApiPanelStore } from "@/store/apiStore";
import type { ApiRequestDraft, BodyMode, ConnPanelBridgeConfig, KeyValueRow } from "@/types";

const SAVE_DELAY_MS = 300;
const RETRY_DELAYS_MS = [100, 400, 1600, 5000];
// Browsers drop `keepalive` bodies above 64 KiB.
const KEEPALIVE_LIMIT = 60_000;
const UNSAVED_PREFIX = "conn-api-unsaved:";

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
  readonly ownerKey: string;
  readonly scope: string;
  readonly bridge: ConnPanelBridgeConfig;
}

function isBodyMode(value: unknown): value is BodyMode {
  return value === "none" || value === "json" || value === "raw" || value === "form";
}

function toRow(row: KeyValueRow): SavedRow {
  return { id: row.id, name: row.name, value: row.value, enabled: row.enabled };
}

function toSavedRequest(tab: ApiRequestDraft): SavedRequest {
  return {
    id: tab.id,
    method: tab.method,
    url: tab.url,
    headers: tab.headers.map(toRow),
    body: tab.body,
    bodyMode: tab.bodyMode,
    params: tab.params.map(toRow),
  };
}

function toSavedProject(bucket: OwnerBucket): SavedProject {
  return { requests: bucket.tabs.map(toSavedRequest), selectedId: bucket.activeTabId };
}

function sameRows(a: readonly KeyValueRow[], b: readonly KeyValueRow[]): boolean {
  return (
    a.length === b.length && a.every((row, i) => row.name === b[i].name && row.value === b[i].value)
  );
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

// A record with no body mode (the native panel's, or older) sends its body and headers exactly as
// stored: `raw` adds no Content-Type.
export function fromSavedRequest(saved: SavedRequest): ApiRequestDraft {
  return {
    id: saved.id,
    method: saved.method,
    url: saved.url,
    params: restoreParams(saved),
    headers: saved.headers.map((row) => ({ ...row })),
    bodyMode: isBodyMode(saved.bodyMode) ? saved.bodyMode : "raw",
    body: saved.body,
    auth: defaultAuth(),
  };
}

function seedBucket(): OwnerBucket {
  const first = createDraft();
  return { tabs: [first], activeTabId: first.id };
}

// The untouched first request a new bucket starts with.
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

function sameRequest(tab: ApiRequestDraft, saved: SavedRequest | undefined): boolean {
  return saved !== undefined && JSON.stringify(toSavedRequest(tab)) === JSON.stringify(saved);
}

// The saved tabs as this scope's bucket. Local tabs edited since `pageBase` (an agent draft or
// an edit made while loading, or unsaved edits from before a reload) win by id and keep focus;
// an untouched seed draft is dropped. `edited` says whether any local tab won.
export function mergeSavedTabs(
  savedTabs: readonly ApiRequestDraft[],
  savedSelectedId: string | null,
  local: OwnerBucket | undefined,
  pageBase: SavedProject | null,
): { bucket: OwnerBucket | null; edited: boolean } {
  const baseById = new Map((pageBase?.requests ?? []).map((r) => [r.id, r]));
  const edited = (local?.tabs ?? []).filter(
    (tab) => !isSeedDraft(tab) && !sameRequest(tab, baseById.get(tab.id)),
  );
  const editedById = new Map(edited.map((tab) => [tab.id, tab]));
  const savedIds = new Set(savedTabs.map((tab) => tab.id));
  const tabs = [
    ...savedTabs.map((tab) => editedById.get(tab.id) ?? tab),
    ...edited.filter((tab) => !savedIds.has(tab.id)),
  ];
  if (tabs.length === 0) return { bucket: null, edited: false };
  const localActive = local?.activeTabId;
  const active =
    edited.length > 0 && tabs.some((tab) => tab.id === localActive)
      ? localActive
      : (tabs.find((tab) => tab.id === savedSelectedId)?.id ?? tabs[0].id);
  return { bucket: { tabs, activeTabId: active ?? tabs[0].id }, edited: edited.length > 0 };
}

// After a save, requests this page left as it sent them take the file's merged version (another
// surface's edit); requests the file dropped and this page did not touch go too.
function applyMerged(
  bucket: OwnerBucket,
  sent: SavedProject,
  merged: SavedProject,
): OwnerBucket {
  const sentById = new Map(sent.requests.map((r) => [r.id, r]));
  const mergedById = new Map(merged.requests.map((r) => [r.id, r]));
  const tabs: ApiRequestDraft[] = [];
  for (const tab of bucket.tabs) {
    const untouched = sameRequest(tab, sentById.get(tab.id));
    const theirs = mergedById.get(tab.id);
    if (!untouched) tabs.push(tab);
    else if (theirs) tabs.push(sameRequest(tab, theirs) ? tab : { ...fromSavedRequest(theirs), auth: tab.auth });
  }
  const known = new Set(bucket.tabs.map((tab) => tab.id));
  for (const theirs of merged.requests) {
    if (!known.has(theirs.id) && !sentById.has(theirs.id)) tabs.push(fromSavedRequest(theirs));
  }
  if (tabs.length === 0) return bucket;
  const active = tabs.some((tab) => tab.id === bucket.activeTabId)
    ? bucket.activeTabId
    : tabs[0].id;
  return { tabs, activeTabId: active };
}

function authHeaders(bridge: ConnPanelBridgeConfig): Record<string, string> {
  return { Authorization: `Bearer ${bridge.token}`, "Content-Type": "application/json" };
}

const projectKey = (projectId: string | null) => projectId ?? "";
const bindingKey = (ownerKey: string, projectId: string | null) =>
  `${ownerKey}\u0000${projectKey(projectId)}`;

function session(): Storage | null {
  try {
    return typeof sessionStorage === "undefined" ? null : sessionStorage;
  } catch {
    return null;
  }
}

interface Unsaved {
  readonly base: SavedProject | null;
  readonly pageBase: SavedProject | null;
  readonly project: SavedProject;
}

function readUnsaved(scope: string): Unsaved | null {
  try {
    const raw = session()?.getItem(UNSAVED_PREFIX + scope);
    return raw ? (JSON.parse(raw) as Unsaved) : null;
  } catch {
    return null;
  }
}

function writeUnsaved(scope: string, value: string | null): void {
  try {
    if (value === null) session()?.removeItem(UNSAVED_PREFIX + scope);
    else session()?.setItem(UNSAVED_PREFIX + scope, value);
  } catch {
    // Storage full or blocked: the edit stays in memory and is retried.
  }
}

// The owner bucket's project, as of its last context.
const ownerProject = new Map<string, string | null>();
// Buckets parked when their owner switched to another project.
let parked = new Map<string, OwnerBucket>();
let bindings = new Map<string, Binding>();
// Per scope: the file's version as of this page's last read or acknowledged write (sent as the
// merge base), and the same knowledge in this page's form (to tell local edits apart).
let bases = new Map<string, SavedProject | null>();
let pageBases = new Map<string, SavedProject | null>();
let lastSent = new Map<string, string>();
let chains = new Map<string, Promise<void>>();
let pending = new Map<string, ReturnType<typeof setTimeout>>();
let inFlight = new Set<Promise<unknown>>();
let loadGeneration = 0;
let unsubscribe: (() => void) | null = null;
let applying = false;

function track<T>(promise: Promise<T>): Promise<T> {
  inFlight.add(promise);
  void promise.finally(() => inFlight.delete(promise));
  return promise;
}

function wait(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function setBucket(ownerKey: string, bucket: OwnerBucket): void {
  applying = true;
  try {
    useApiPanelStore.setState((s) => ({ byOwner: { ...s.byOwner, [ownerKey]: bucket } }));
  } finally {
    applying = false;
  }
}

// Captures the binding and the bucket now, then writes them in order after earlier writes of the
// same scope, merging against the scope's latest acknowledged version.
function saveBinding(key: string, keepalive = false): void {
  const timer = pending.get(key);
  if (timer !== undefined) clearTimeout(timer);
  pending.delete(key);
  const binding = bindings.get(key);
  const bucket = binding && useApiPanelStore.getState().byOwner[binding.ownerKey];
  if (!binding || !bucket) return;
  const project = toSavedProject(bucket);
  const snapshot = JSON.stringify(project);
  if (lastSent.get(binding.scope) === snapshot) return;
  lastSent.set(binding.scope, snapshot);
  const { scope, bridge, ownerKey } = binding;
  const previous = chains.get(scope) ?? Promise.resolve();
  const next = previous.then(async () => {
    const body = JSON.stringify({ scope, base: bases.get(scope) ?? null, project });
    const unsaved: Unsaved = {
      base: bases.get(scope) ?? null,
      pageBase: pageBases.get(scope) ?? null,
      project,
    };
    writeUnsaved(scope, JSON.stringify(unsaved));
    try {
      const res = await fetch(`${bridge.url}/api/requests`, {
        method: "POST",
        headers: authHeaders(bridge),
        body,
        keepalive: keepalive && body.length < KEEPALIVE_LIMIT,
      });
      if (!res.ok) throw new Error(`save refused (${res.status})`);
      const { project: merged } = (await res.json()) as { project?: SavedProject };
      const acknowledged = merged ?? project;
      bases.set(scope, acknowledged);
      pageBases.set(scope, project);
      if (lastSent.get(scope) === snapshot) writeUnsaved(scope, null);
      const live = bindings.get(key);
      const current = useApiPanelStore.getState().byOwner[ownerKey];
      if (merged && live && current) {
        const updated = applyMerged(current, project, merged);
        if (updated !== current) setBucket(ownerKey, updated);
      }
    } catch (error) {
      // Kept in memory and in this session's storage; retried on the next edit or load.
      if (lastSent.get(scope) === snapshot) lastSent.delete(scope);
      console.warn("API Client: could not save requests", error);
    }
  });
  chains.set(scope, next);
  track(next);
}

function scheduleSave(key: string): void {
  const timer = pending.get(key);
  if (timer !== undefined) clearTimeout(timer);
  pending.set(
    key,
    setTimeout(() => saveBinding(key), SAVE_DELAY_MS),
  );
}

// Writes every pending edit now (context switch, page hide).
export function flushSavedRequests(keepalive = false): void {
  for (const key of pending.keys()) saveBinding(key, keepalive);
}

async function fetchProject(
  bridge: ConnPanelBridgeConfig,
  isCurrent: () => boolean,
): Promise<{ scope: string | null; project: SavedProject | null } | null> {
  for (const delay of [0, ...RETRY_DELAYS_MS]) {
    if (delay > 0) await wait(delay);
    if (!isCurrent()) return null;
    try {
      const res = await fetch(`${bridge.url}/api/requests`, { headers: authHeaders(bridge) });
      if (res.ok) return (await res.json()) as { scope: string | null; project: SavedProject | null };
      if (res.status === 401 || res.status === 404) return null;
    } catch {
      // Retried below.
    }
  }
  return null;
}

async function loadActive(): Promise<void> {
  const generation = ++loadGeneration;
  const state = useApiPanelStore.getState();
  const ownerKey = state.activeOwnerKey;
  const projectId = state.context.projectId?.trim() || null;
  const bridge = state.bridge;
  if (!bridge || !projectId) return;
  const isCurrent = () => {
    const now = useApiPanelStore.getState();
    return (
      generation === loadGeneration &&
      now.activeOwnerKey === ownerKey &&
      (now.context.projectId?.trim() || null) === projectId &&
      now.bridge === bridge
    );
  };
  const payload = await fetchProject(bridge, isCurrent);
  // A late answer for a context that moved on, or for another project than this page shows.
  if (!payload || !isCurrent() || payload.scope !== projectId) return;
  const unsaved = readUnsaved(projectId);
  let local = useApiPanelStore.getState().byOwner[ownerKey];
  let pageBase = pageBases.get(projectId) ?? null;
  if (unsaved) {
    const restored = unsaved.project.requests.map(fromSavedRequest);
    local =
      mergeSavedTabs(restored, unsaved.project.selectedId, local, null).bucket ?? local;
    pageBase = unsaved.pageBase;
  }
  const savedTabs = (payload.project?.requests ?? []).map(fromSavedRequest);
  const { bucket, edited } = mergeSavedTabs(
    savedTabs,
    payload.project?.selectedId ?? null,
    local,
    pageBase,
  );
  const shown = bucket ?? local ?? seedBucket();
  bases.set(projectId, unsaved ? unsaved.base : payload.project);
  pageBases.set(projectId, unsaved ? unsaved.pageBase : toSavedProject({ tabs: savedTabs, activeTabId: payload.project?.selectedId ?? null }));
  const key = bindingKey(ownerKey, projectId);
  bindings.set(key, { ownerKey, scope: projectId, bridge });
  // Opening writes nothing; only edits (including ones that landed while loading) save.
  const hasEdits = edited || (!bucket && shown.tabs.some((tab) => !isSeedDraft(tab)));
  if (hasEdits) lastSent.delete(projectId);
  else lastSent.set(projectId, JSON.stringify(toSavedProject(shown)));
  if (shown !== useApiPanelStore.getState().byOwner[ownerKey]) setBucket(ownerKey, shown);
  if (hasEdits) scheduleSave(key);
}

// On a context change: flush the old binding's edits with its own scope, park the owner's bucket
// if it belongs to another project, and show this project's parked bucket or a fresh one.
function switchContext(ownerKey: string, projectId: string | null): void {
  flushSavedRequests();
  const state = useApiPanelStore.getState();
  for (const [key, binding] of bindings) {
    if (binding.bridge !== state.bridge) bindings.delete(key);
  }
  const previousProject = ownerProject.get(ownerKey);
  ownerProject.set(ownerKey, projectId);
  if (previousProject === undefined || previousProject === projectId) return;
  const bucket = state.byOwner[ownerKey];
  if (bucket) parked.set(bindingKey(ownerKey, previousProject), bucket);
  bindings.delete(bindingKey(ownerKey, previousProject));
  const restore = parked.get(bindingKey(ownerKey, projectId));
  parked.delete(bindingKey(ownerKey, projectId));
  setBucket(ownerKey, restore ?? seedBucket());
}

// Loads the shown project's saved requests and saves edits back, debounced.
export function startSavedRequestsSync(): void {
  if (unsubscribe) return;
  const initial = useApiPanelStore.getState();
  ownerProject.set(initial.activeOwnerKey, initial.context.projectId?.trim() || null);
  unsubscribe = useApiPanelStore.subscribe((state, prev) => {
    if (applying) return;
    const projectId = state.context.projectId?.trim() || null;
    const contextChanged =
      state.activeOwnerKey !== prev.activeOwnerKey ||
      projectId !== (prev.context.projectId?.trim() || null) ||
      state.bridge !== prev.bridge;
    if (contextChanged) {
      switchContext(state.activeOwnerKey, projectId);
      track(loadActive());
      return;
    }
    if (state.byOwner === prev.byOwner) return;
    for (const [key, binding] of bindings) {
      if (state.byOwner[binding.ownerKey] !== prev.byOwner[binding.ownerKey]) scheduleSave(key);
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
  track(loadActive());
}

// Settles pending saves and loads (tests).
export async function savedRequestsIdle(): Promise<void> {
  while (pending.size > 0 || inFlight.size > 0) {
    flushSavedRequests();
    await Promise.allSettled(inFlight);
  }
}

// Forgets bindings and stops syncing (tests).
export function stopSavedRequestsSync(): void {
  unsubscribe?.();
  unsubscribe = null;
  for (const timer of pending.values()) clearTimeout(timer);
  ownerProject.clear();
  parked = new Map();
  bindings = new Map();
  bases = new Map();
  pageBases = new Map();
  lastSent = new Map();
  chains = new Map();
  pending = new Map();
  inFlight = new Set();
  loadGeneration += 1;
}
