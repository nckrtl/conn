import type { Catalog } from "./catalog";
import { create } from "zustand";

import { createBridgeHost, isReplacedSession, type McpHost } from "@/host";
import { readCallResult, type ReadResult } from "@/results";
import {
  argumentsFromFields,
  argumentsFromJson,
  draftFromFields,
  evaluateHeldFields,
  findLossySchemaConstraints,
  splitDraft,
  fieldKind,
  fieldState,
  type FieldState,
  fieldsFromSchema,
  formFromArguments,
  getOwn,
  inspectJsonArguments,
  prettyJson,
  schemaLossySignature,
  schemaNeedsJson,
  setOwn,
  isInexactValue,
  unsafeNumberPath,
  validateArgumentsDocument,
  withOwn,
} from "@/schema";
import type { McpField } from "@/schema";
import type {
  ConnPanelToolError,
  ConnPanelBridgeConfig,
  ConnPanelContext,
  McpServerEntry,
  McpServerInfo,
  McpTool,
  McpTransport,
} from "@/types";

/** How long an agent tool call waits for the host to supply both bridge and project. */
export const AGENT_READY_TIMEOUT_MS = 10_000;

export type Load<T> =
  | { readonly status: "idle" }
  | { readonly status: "loading" }
  | { readonly status: "ready"; readonly value: T }
  | { readonly status: "error"; readonly error: string };

export type Connection =
  | { readonly status: "disconnected" }
  | { readonly status: "connecting"; readonly serverId: string }
  | {
      readonly status: "connected";
      readonly serverId: string;
      /** `null` when the host already held the session before this page loaded. */
      readonly info: McpServerInfo | null;
      readonly catalog?: Catalog;
      readonly generation?: number;
      readonly durationMs: number | null;
    }
  | { readonly status: "error"; readonly serverId: string; readonly error: string };

export type Invocation =
  | { readonly status: "idle" }
  | { readonly status: "running"; readonly id: number; readonly tool: string }
  | {
      readonly status: "done";
      readonly id: number;
      readonly tool: string;
      readonly arguments: Record<string, unknown>;
      readonly result: ReadResult;
      readonly raw: unknown;
      /** The host's exact reply when it holds integers this page cannot parse exactly. */
      readonly rawReply: string | null;
      readonly durationMs: number;
      readonly byAgent: boolean;
    }
  | {
      readonly status: "error";
      readonly id: number;
      readonly tool: string;
      readonly error: string;
      readonly byAgent: boolean;
    };

export type ArgumentMode = "form" | "json";

export interface McpPanelState {
  readonly context: ConnPanelContext | null;
  readonly bridge: ConnPanelBridgeConfig | null;
  readonly host: McpHost | null;
  /** Bumps whenever the host or project changes; answers from an older scope are dropped. */
  readonly scope: number;
  readonly servers: Load<readonly McpServerEntry[]>;
  readonly selectedServerId: string | null;
  readonly connection: Connection;
  readonly tools: Load<readonly McpTool[]>;
  readonly selectedTool: string | null;
  readonly mode: ArgumentMode;
  readonly formValues: Readonly<Record<string, string>>;
  readonly jsonText: string;
  readonly argumentError: string | null;
  /** Why the editor is not in the mode the user asked for, or what it left out. */
  readonly editorNote: string | null;
  /** Unfinished form texts kept aside while the JSON editor is open; Call waits for them. */
  readonly heldDrafts: Readonly<Record<string, string>>;
  readonly invocation: Invocation;
  /** The last agent action, shown so a user sees what an agent did here. */
  readonly agentNote: string | null;
  readonly agentError: string | null;
  /** A connection error a later server refresh settled, kept so the user still sees it. */
  readonly connectionNote: string | null;

  setContext(context: ConnPanelContext): void;
  setBridge(bridge: ConnPanelBridgeConfig): void;
  /** Development only: a host that does not come from `setBridge`. */
  useHost(host: McpHost | null): void;
  loadServers(): Promise<void>;
  selectServer(serverId: string | null): void;
  connect(): Promise<void>;
  disconnect(cancelOpening?: boolean): Promise<void>;
  catalogGeneration(): number | undefined;
  loadTools(): Promise<void>;
  selectTool(name: string | null): void;
  setMode(mode: ArgumentMode): void;
  setFormValue(name: string, value: string): void;
  setJsonText(text: string): void;
  discardHeld(name: string): void;
  invoke(): Promise<void>;
  assignLegacy(args: unknown): Promise<unknown>;
  agentConnect(args: unknown): Promise<unknown>;
  agentCall(args: unknown): Promise<unknown>;
  /** Shows a native refusal of an agent tool; it sends nothing to the host. */
  reportToolError(report: ConnPanelToolError): void;
}

/** The store scope of a thread without a project (Conn's app-wide `mcp.json`), as natively. */
export const GENERAL_PROJECT_KEY = "default";

/**
 * The host's project key for the current thread: its project, or the General scope for a
 * thread without one. `null` only while the host has supplied no thread context yet.
 */
export function projectKeyOf(state: Pick<McpPanelState, "context">): string | null {
  if (!state.context) return null;
  const id = state.context.projectId;
  return typeof id === "string" && id.trim() !== "" ? id : GENERAL_PROJECT_KEY;
}

function ownerOf(context: ConnPanelContext | null): string | null {
  return context?.ownerKey || context?.threadId || null;
}

/**
 * The workspace root to send: only a project thread has one. A General thread never forwards
 * a root, whatever its context still carries.
 */
function rootOf(context: ConnPanelContext | null): string | undefined {
  const project = context?.projectId;
  if (typeof project !== "string" || project.trim() === "") return undefined;
  const root = context?.workspaceRoot;
  return typeof root === "string" && root !== "" ? root : undefined;
}

/** Why the panel cannot act yet, or `null` when bridge and project are both set. */
export function blockedReason(state: Pick<McpPanelState, "host" | "context">): string | null {
  if (!state.host) return "Waiting for the Conn host. Open this panel in Conn to use MCP servers.";
  if (!projectKeyOf(state)) return "Waiting for the Conn thread.";
  return null;
}

export function selectedToolOf(state: Pick<McpPanelState, "tools" | "selectedTool">) {
  if (state.tools.status !== "ready" || state.selectedTool === null) return null;
  return state.tools.value.find((tool) => tool.name === state.selectedTool) ?? null;
}

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function optionalString(args: Record<string, unknown>, key: string): string | undefined {
  const value = Object.hasOwn(args, key) ? args[key] : undefined;
  if (value === undefined || value === null) return undefined;
  if (typeof value !== "string") throw new Error(`${key} must be a string.`);
  return value.trim() === "" ? undefined : value.trim();
}

const empty = {
  servers: { status: "idle" } as Load<readonly McpServerEntry[]>,
  connection: { status: "disconnected" } as Connection,
  tools: { status: "idle" } as Load<readonly McpTool[]>,
  invocation: { status: "idle" } as Invocation,
};

function canonical(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(canonical).join(",")}]`;
  if (isRecord(value)) {
    return `{${Object.keys(value)
      .sort()
      .map((k) => `${JSON.stringify(k)}:${canonical(value[k])}`)
      .join(",")}}`;
  }
  return JSON.stringify(value) ?? "undefined";
}

/** Host errors that come before it resolves or touches any server. */
function movedOwner(action: string): Error {
  return new Error(`The panel moved to another thread before ${action} ran. Nothing ran.`);
}

function refusedBeforeRunning(error: unknown): boolean {
  return (
    error instanceof Error &&
    /^(No matching saved MCP server|No saved MCP server with id|More than one saved MCP server matches|"[^"]*" matches more than one saved MCP server)/.test(
      error.message,
    )
  );
}

function unfinishedNote(names: readonly string[]): string {
  return names.length === 0
    ? ""
    : ` Unfinished values are kept aside as typed (${names.join(", ")}): fix them or discard them before calling.`;
}

function unsafeResultError(action: string): Error {
  return new Error(
    `${action} ran, but its result holds a number that would reach you rounded. The MCP panel shows the exact reply.`,
  );
}

/** The editor for a tool: defaults for a new draft, or exactly `args` when given. */
function toolEditor(tool: McpTool | null, args?: Record<string, unknown>) {
  const fields = fieldsFromSchema(tool?.inputSchema);
  const jsonOnly = schemaNeedsJson(tool?.inputSchema);
  if (args) {
    const form = tool && !jsonOnly ? formFromArguments(fields, args) : null;
    if (form?.ok) {
      return {
        mode: "form" as ArgumentMode,
        formValues: form.values,
        jsonText: prettyJson(args),
        editorNote: null,
        heldDrafts: {},
      };
    }
    return {
      mode: "json" as ArgumentMode,
      formValues: {},
      jsonText: prettyJson(args),
      editorNote: form && !form.ok ? `Shown as JSON: ${form.reason}.` : null,
      heldDrafts: {},
    };
  }
  const defaults: Record<string, string> = {};
  for (const field of fields) setOwn(defaults, field.name, field.defaultText);
  return {
    mode: (jsonOnly ? "json" : "form") as ArgumentMode,
    formValues: defaults,
    jsonText: prettyJson(draftFromFields(fields, defaults).arguments),
    editorNote: null,
    heldDrafts: {},
  };
}

export const createMcpPanelStore = () =>
  create<McpPanelState>()((set, get, api) => {
    /** Bumps on every connection change, so a server list fetched before it does not undo it. */
    let connectionEpoch = 0;
    let callCount = 0;
    /** Bumps when the panel's owner (thread) changes; late agent results of an earlier owner stay unseen. */
    let ownerEpoch = 0;
    /** Last known transport per server id; survives catalog errors and missing rows. */
    const knownTransports = new Map<string, McpTransport>();

    function transportOf(serverId: string): McpTransport | undefined {
      return serverEntry(serverId)?.transport ?? knownTransports.get(serverId);
    }

    function isKnownRemote(serverId: string): boolean {
      const transport = transportOf(serverId);
      return transport === "http" || transport === "sse";
    }

    function isKnownStdio(serverId: string): boolean {
      return transportOf(serverId) === "stdio";
    }

    type SessionState =
      | {
          readonly kind: "valid";
          readonly openedHere: boolean;
          readonly root: string | undefined;
          readonly generation: number | undefined;
          readonly validatedAt: number;
        }
      | {
          readonly kind: "uncertain";
          readonly allRoots: boolean;
          readonly roots: ReadonlySet<string | undefined>;
          readonly reason: string;
        };

    const sessions = new Map<string, SessionState>();
    let stateClock = 0;
    const cancelled = new WeakSet<Connection>();

    interface WildcardUncertainty {
      readonly at: number;
      readonly roots: ReadonlySet<string | undefined>;
      readonly reason: string;
    }
    let wildcardUncertain: WildcardUncertainty | null = null;

    /** Latest attempt per targeted server id, and latest failed wildcard attempt. */
    const targetedAttempts = new Map<string, number>();
    let latestFailedWildcardAttempt = 0;
    let attemptCount = 0;

    /** Attempts not yet settled, per server id; a wildcard one may touch any server. */
    const pending = new Map<string, Set<number>>();
    const pendingWildcard = new Set<number>();
    const activeAttempts = new Map<
      number,
      {
        readonly root: string | undefined;
        readonly serverIds: readonly string[] | null;
        readonly priorSessions: ReadonlyMap<string, SessionState>;
      }
    >();

    /** Bumps whenever this page's knowledge of sessions changes; older list snapshots then skip it. */
    let sessionEpoch = 0;
    /** Start clock of the latest catalog request accepted, and of the latest successful one. */
    let latestCatalogStartedAt = 0;
    let freshCatalogStartedAt = 0;
    /** The host has reported session generations, so every validated session has one. */
    let modernHost = false;

    function generationOf(serverId: string): number | undefined {
      const state = sessions.get(serverId);
      return state?.kind === "valid" ? state.generation : undefined;
    }

    function uncertainReasonFor(serverId: string, root: string | undefined): string | null {
      const state = sessions.get(serverId);
      if (state?.kind === "uncertain") {
        if (state.allRoots || !isKnownStdio(serverId) || state.roots.has(root)) {
          return state.reason;
        }
        return null;
      }
      if (state?.kind === "valid") {
        if (
          wildcardUncertain &&
          state.validatedAt < wildcardUncertain.at &&
          (!isKnownStdio(serverId) || wildcardUncertain.roots.has(root))
        ) {
          return wildcardUncertain.reason;
        }
        return null;
      }
      if (wildcardUncertain && (!isKnownStdio(serverId) || wildcardUncertain.roots.has(root))) {
        return wildcardUncertain.reason;
      }
      return null;
    }

    /** Discharges wildcard uncertainty once a post-failure catalog and reconnects cover all servers. */
    function reconcileWildcardUncertainty() {
      if (!wildcardUncertain || pendingWildcard.size > 0) return;
      const servers = get().servers;
      if (
        servers.status !== "ready" ||
        servers.value.length === 0 ||
        freshCatalogStartedAt <= wildcardUncertain.at
      ) {
        return;
      }
      const allKnownIds = new Set<string>([
        ...servers.value.map((s) => s.id),
        ...sessions.keys(),
        ...knownTransports.keys(),
      ]);
      for (const id of allKnownIds) {
        if (pending.has(id)) return;
        const state = sessions.get(id);
        if (!state || state.kind !== "valid" || state.validatedAt <= wildcardUncertain.at) {
          return;
        }
      }
      wildcardUncertain = null;
    }

    function anyUncertainReason(root: string | undefined): string | null {
      reconcileWildcardUncertainty();
      if (wildcardUncertain) {
        const servers = get().servers;
        if (
          servers.status !== "ready" ||
          servers.value.length === 0 ||
          freshCatalogStartedAt <= wildcardUncertain.at
        ) {
          return wildcardUncertain.reason;
        }
        const allKnownIds = new Set<string>([
          ...servers.value.map((s) => s.id),
          ...sessions.keys(),
          ...knownTransports.keys(),
        ]);
        for (const id of allKnownIds) {
          const reason = uncertainReasonFor(id, root);
          if (reason !== null) return reason;
        }
      }
      for (const [id, state] of sessions) {
        if (state.kind !== "uncertain") continue;
        if (state.allRoots || !isKnownStdio(id) || state.roots.has(root)) {
          return state.reason;
        }
      }
      return null;
    }

    function usableHere(serverId: string): boolean {
      if (pending.has(serverId) || pendingWildcard.size > 0) return false;
      const root = rootOf(get().context);
      if (uncertainReasonFor(serverId, root) !== null) return false;
      if (isKnownRemote(serverId)) return true;
      const state = sessions.get(serverId);
      return state?.kind === "valid" && state.openedHere && state.root === root;
    }

    /** A manual request needs the session's generation on a host that reports them. */
    function unconfirmed(serverId: string): boolean {
      if (!modernHost || generationOf(serverId) !== undefined) return false;
      sessionReplaced(serverId);
      set({
        connectionNote:
          "This server's session can no longer be confirmed. Connect again to use it.",
      });
      return true;
    }

    function forget(serverId: string) {
      sessionEpoch += 1;
      sessions.delete(serverId);
    }

    function forgetAll() {
      sessionEpoch += 1;
      sessions.clear();
      wildcardUncertain = null;
    }

    function markUncertain(
      serverId: string,
      extraRoot: string | undefined,
      includeExtraRoot: boolean,
      reason: string,
      prior?: SessionState,
    ) {
      sessionEpoch += 1;
      const existing = sessions.get(serverId);
      const stdio = isKnownStdio(serverId);
      let allRoots = !stdio;
      const roots = new Set<string | undefined>();

      for (const source of [prior, existing]) {
        if (!source) continue;
        if (source.kind === "uncertain") {
          if (source.allRoots) allRoots = true;
          for (const r of source.roots) roots.add(r);
        } else if (!source.openedHere) {
          allRoots = true;
        } else {
          roots.add(source.root);
        }
      }

      if (includeExtraRoot) {
        roots.add(extraRoot);
      } else if (!existing && !prior) {
        allRoots = true;
      }

      sessions.set(serverId, {
        kind: "uncertain",
        allRoots,
        roots,
        reason: existing?.kind === "uncertain" ? existing.reason : reason,
      });
    }

    function beginAttempt(serverIds: readonly string[] | null, root: string | undefined): number {
      attemptCount += 1;
      const tag = attemptCount;
      activeAttempts.set(tag, {
        root,
        serverIds,
        priorSessions: new Map(sessions),
      });
      if (serverIds === null) {
        pendingWildcard.add(tag);
      } else {
        for (const id of serverIds) {
          targetedAttempts.set(id, tag);
          const tags = pending.get(id) ?? new Set<number>();
          tags.add(tag);
          pending.set(id, tags);
        }
      }
      dropUnusable();
      return tag;
    }

    /** Ends an attempt; when nothing is in flight any more, a session known here is usable again. */
    function endAttempt(tag: number) {
      activeAttempts.delete(tag);
      pendingWildcard.delete(tag);
      for (const [id, tags] of pending) {
        tags.delete(tag);
        if (tags.size === 0) pending.delete(id);
      }
      reconcileWildcardUncertainty();
      const connection = get().connection;
      const selected = get().selectedServerId;
      if (
        connection.status === "disconnected" &&
        selected !== null &&
        sessions.get(selected)?.kind === "valid" &&
        usableHere(selected)
      ) {
        setConnection({ status: "connected", serverId: selected, info: null, durationMs: null });
        if (get().tools.status !== "ready") void get().loadTools();
      }
    }

    /** Settles a failed attempt: clean refusals preserve state; other failures mark targets uncertain. */
    function failAttempt(tag: number, serverIds: readonly string[] | null, error: unknown) {
      const info = activeAttempts.get(tag);
      if (!refusedBeforeRunning(error)) {
        sessionEpoch += 1;
        const attemptRoot = info?.root;
        if (serverIds === null) {
          latestFailedWildcardAttempt = Math.max(latestFailedWildcardAttempt, tag);
          const reason =
            "A recent connect failed, so this server's session cannot be confirmed; connect it again first.";
          const mergedRoots = new Set<string | undefined>(wildcardUncertain?.roots ?? []);
          mergedRoots.add(attemptRoot);
          wildcardUncertain = { at: ++stateClock, roots: mergedRoots, reason };
          const allIds = new Set<string>([
            ...sessions.keys(),
            ...(info ? info.priorSessions.keys() : []),
          ]);
          for (const id of allIds) {
            markUncertain(id, attemptRoot, true, reason, info?.priorSessions.get(id));
          }
        } else {
          for (const id of serverIds) {
            markUncertain(
              id,
              attemptRoot,
              true,
              `${id}'s last connect did not finish cleanly; connect it again first.`,
              info?.priorSessions.get(id),
            );
          }
        }
      }
      endAttempt(tag);
      dropUnusable();
    }

    /** The newest attempt that may have touched this server. */
    function latestAttempt(serverId: string): number {
      return Math.max(targetedAttempts.get(serverId) ?? 0, latestFailedWildcardAttempt);
    }

    /**
     * Call is disabled while the session's root is uncertain. The draft, selected tool and tool
     * list stay, so the same server's session can continue where it was.
     */
    function dropUnusable() {
      const connection = get().connection;
      if (connection.status === "connected" && !usableHere(connection.serverId)) {
        setConnection(empty.connection);
      }
    }

    /**
     * The servers an agent selector may reach, or `null` for any. A `server` name, URL or
     * command is resolved by the host against saved values this page never sees, so a catalog
     * match or miss proves nothing: every server is in play.
     */
    function agentCandidates(target: { serverId?: string; server?: string }): string[] | null {
      // `serverId` wins over `server` at the host, so it alone decides the server.
      return target.serverId ? [target.serverId] : null;
    }

    /** Records where a session now runs, if this reply comes from the server's latest attempt. */
    function sessionOpened(
      serverId: string,
      root: string | undefined,
      attempt: number,
      generation: number | undefined,
    ) {
      if (latestAttempt(serverId) > attempt) {
        markUncertain(
          serverId,
          root,
          true,
          `${serverId}'s session changed during overlapping connects; connect it again first.`,
        );
        dropUnusable();
        return;
      }
      targetedAttempts.set(serverId, attempt);
      sessionEpoch += 1;
      if (generation !== undefined) modernHost = true;
      sessions.set(serverId, {
        kind: "valid",
        openedHere: true,
        root,
        generation,
        validatedAt: ++stateClock,
      });
      dropUnusable();
    }

    /** A remote session the host reports connected; its generation is the one this page uses. */
    function adoptGeneration(entry: McpServerEntry) {
      if (!entry.connected || !isKnownRemote(entry.id)) return;
      if (sessions.has(entry.id)) return;
      if (uncertainReasonFor(entry.id, rootOf(get().context)) !== null) return;
      sessions.set(entry.id, {
        kind: "valid",
        openedHere: false,
        root: undefined,
        generation: entry.generation,
        validatedAt: ++stateClock,
      });
    }

    /** Held fields for this draft (retained across edits/modes/refreshes until explicitly discarded). */
    const trackedHeld = new Map<string, string>();
    /** Form fields explicitly supplied by the user since they became held. */
    const explicitlySupplied = new Set<string>();
    /** Tracked held fields currently restored verbatim into a live same-kind Form input. */
    const inFormInput = new Set<string>();
    /** The field kind each held text was written for. */
    const heldKind = new Map<string, string>();

    function clearHeldTracking() {
      trackedHeld.clear();
      explicitlySupplied.clear();
      inFormInput.clear();
      heldKind.clear();
    }

    function holdKinds(fields: readonly McpField[], held: Readonly<Record<string, string>>) {
      for (const name of Object.keys(held)) {
        const field = fields.find((f) => f.name === name);
        if (field && trackedHeld.get(name) !== getOwn(held, name)) {
          heldKind.set(name, fieldKind(field));
        }
      }
    }

    function trackFreshHeld(fresh: Readonly<Record<string, string>>) {
      for (const [name, text] of Object.entries(fresh)) {
        trackedHeld.set(name, text);
        explicitlySupplied.delete(name);
        inFormInput.delete(name);
      }
    }

    function syncHeld(
      mode: ArgumentMode,
      tool: McpTool | null,
      formValues: Readonly<Record<string, string>>,
      jsonText: string,
    ) {
      let args: Record<string, unknown> | null;
      let inexactTopKeys: Set<string> | undefined;
      if (mode === "json") {
        const parsed = inspectJsonArguments(jsonText);
        if (parsed.ok) {
          args = parsed.arguments;
        } else {
          args = parsed.parsed;
          if (parsed.inexact.length > 0) {
            inexactTopKeys = new Set(parsed.inexact.map((item) => item.topKey));
          }
        }
      } else {
        args = splitDraft(fieldsFromSchema(tool?.inputSchema), formValues).arguments;
      }
      return evaluateHeldFields(
        tool?.inputSchema,
        args,
        trackedHeld,
        mode === "form" ? explicitlySupplied : undefined,
        mode === "form" ? inFormInput : undefined,
        inexactTopKeys,
      );
    }

    type Binding =
      | { readonly kind: "bind"; readonly generation: number }
      | { readonly kind: "open" }
      | { readonly kind: "refuse"; readonly reason: string };

    /**
     * Decides how an agent call reaches its target: refuse unresolved names during any uncertainty,
     * refuse targets that are connecting or uncertain, bind confirmed generations, or open fresh.
     */
    function agentBinding(known: string | undefined): Binding {
      const root = rootOf(get().context);
      if (known === undefined) {
        if (pending.size > 0 || pendingWildcard.size > 0) {
          return {
            kind: "refuse",
            reason: "A server is connecting, so this target's session cannot be confirmed yet.",
          };
        }
        const uncertain = anyUncertainReason(root);
        if (uncertain !== null) return { kind: "refuse", reason: uncertain };
        return { kind: "open" };
      }

      if (pending.has(known) || pendingWildcard.size > 0) {
        return {
          kind: "refuse",
          reason: `${known} is connecting, so its session cannot be confirmed yet.`,
        };
      }

      const remote = isKnownRemote(known);
      const stdio = isKnownStdio(known);
      const state = sessions.get(known);
      if (state?.kind === "valid") {
        const sameRoot = state.openedHere && state.root === root;
        if (remote || sameRoot) {
          if (state.generation !== undefined) return { kind: "bind", generation: state.generation };
          if (modernHost) {
            return {
              kind: "refuse",
              reason: `${known}'s session can no longer be confirmed; connect it again first.`,
            };
          }
          return { kind: "open" };
        }
        if (!stdio) {
          if (state.generation !== undefined) return { kind: "bind", generation: state.generation };
          return {
            kind: "refuse",
            reason: `${known}'s transport is unknown in this workspace; connect it again first.`,
          };
        }
      }

      const uncertain = uncertainReasonFor(known, root);
      if (uncertain !== null) return { kind: "refuse", reason: uncertain };
      return { kind: "open" };
    }

    /** Drops the selected tool and its draft, keeping the server's tool list. */
    function clearDraft() {
      draftTool = null;
      clearHeldTracking();
      set({
        selectedTool: null,
        formValues: {},
        jsonText: "{}",
        mode: "form",
        argumentError: null,
        editorNote: null,
        heldDrafts: {},
      });
    }

    /** A request bound to a replaced session was refused: mark it uncertain without erasing prior roots. */
    function sessionReplaced(serverId: string) {
      markUncertain(
        serverId,
        undefined,
        false,
        `${serverId}'s session was replaced; connect it again first.`,
      );
      const connection = get().connection;
      if (connection.status === "connected" && connection.serverId === serverId) {
        setConnection(empty.connection);
        set({
          connectionNote: "The host replaced this server's session. Connect again to use it.",
        });
      }
    }

    function recordLocalCallRefusal(owner: number, tool: string, reason: string) {
      if (owner !== ownerEpoch) return;
      callCount += 1;
      set({
        agentNote: null,
        agentError: `An agent's call_tool ${tool} was refused before it ran: ${reason}`,
        invocation: { status: "error", id: callCount, tool, error: reason, byAgent: true },
      });
    }

    function setConnection(connection: Connection) {
      connectionEpoch += 1;
      if (connection.status === "connected") {
        const gen = generationOf(connection.serverId);
        if (gen !== undefined) connection = { ...connection, generation: gen };
      }
      set({ connection });
    }

    /** Host, project key and scope for an action, or `null` when the panel is not ready. */
    function ready() {
      const { host, scope } = get();
      const projectKey = projectKeyOf(get());
      return host && projectKey ? { host, projectKey, scope } : null;
    }

    const inScope = (scope: number) => get().scope === scope;

    function serverEntry(id: string | null) {
      const servers = get().servers;
      return servers.status === "ready" ? servers.value.find((s) => s.id === id) : undefined;
    }

    /** Starts a new scope: everything from the previous host or project is forgotten. */
    function resetScope(patch: Partial<McpPanelState>) {
      connectionEpoch += 1;
      latestCatalogStartedAt = 0;
      freshCatalogStartedAt = 0;
      knownTransports.clear();
      forgetAll();
      activeAttempts.clear();
      targetedAttempts.clear();
      latestFailedWildcardAttempt = 0;
      pending.clear();
      pendingWildcard.clear();
      clearHeldTracking();
      set({
        ...patch,
        scope: get().scope + 1,
        servers: empty.servers,
        selectedServerId: null,
        connection: empty.connection,
        tools: empty.tools,
        selectedTool: null,
        formValues: {},
        jsonText: "{}",
        argumentError: null,
        editorNote: null,
        heldDrafts: {},
        invocation: empty.invocation,
        agentNote: null,
        agentError: null,
        connectionNote: null,
      });
      if (ready()) void get().loadServers();
    }

    function clearServerView() {
      draftTool = null;
      clearHeldTracking();
      set({
        tools: empty.tools,
        selectedTool: null,
        formValues: {},
        jsonText: "{}",
        argumentError: null,
        editorNote: null,
        heldDrafts: {},
        invocation: empty.invocation,
      });
    }

    /** Resolves once bridge and project are both set, so an early agent call is not lost. */
    function whenReady(): Promise<NonNullable<ReturnType<typeof ready>>> {
      const now = ready();
      if (now) return Promise.resolve(now);
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          unsubscribe();
          reject(new Error(blockedReason(get()) ?? "The MCP panel is not ready."));
        }, AGENT_READY_TIMEOUT_MS);
        const unsubscribe = api.subscribe(() => {
          const next = ready();
          if (!next) return;
          clearTimeout(timer);
          unsubscribe();
          resolve(next);
        });
      });
    }

    /** Shows the server an agent action used as selected and connected. */
    function adoptServer(
      serverId: string,
      opened?: { catalog?: Catalog; info?: McpServerInfo | null },
    ) {
      const current = get().connection;
      // The tool list and draft belong to the selected server; they stay across its reconnects.
      const sameServer = get().selectedServerId === serverId;
      const known =
        current.status === "connected" &&
        current.serverId === serverId &&
        current.generation === generationOf(serverId);
      const catalog = opened ? opened.catalog : known ? current.catalog : undefined;
      if (!sameServer) clearServerView();
      set({ selectedServerId: serverId });
      setConnection({
        status: "connected",
        serverId,
        info: opened?.info ?? (known ? current.info : null),
        ...(catalog && { catalog }),
        durationMs: known ? current.durationMs : null,
      });
      return sameServer;
    }

    /**
     * Rebuilds the draft when the selected tool's input schema changed, so the editor and the
     * next call agree: the form never holds text its new fields would send differently.
     */
    /** The tool whose schema the current draft was built for, however the catalog changed since. */
    let draftTool: McpTool | null = null;

    function editorFor(tool: McpTool | null, args?: Record<string, unknown>) {
      draftTool = tool;
      clearHeldTracking();
      return toolEditor(tool, args);
    }

    /**
     * Reconciles the draft with the selected tool's current schema, so the editor and the next
     * call agree. Unchanged fields keep their text as typed, unfinished or not; new fields
     * start empty; a changed field keeps its value only when its new type holds it exactly,
     * else the draft moves to JSON with the values as they were.
     */
    function rebaseEditor(after: McpTool) {
      const before = draftTool;
      draftTool = after;
      if (
        !before ||
        (canonical(before.inputSchema) === canonical(after.inputSchema) &&
          schemaLossySignature(before.inputSchema) === schemaLossySignature(after.inputSchema))
      ) {
        return;
      }
      const state = get();
      if (state.mode === "json") {
        // The JSON text is the call itself; a new schema does not change it, but re-checks helds.
        inFormInput.clear();
        const synced = syncHeld("json", after, state.formValues, state.jsonText);
        set({
          heldDrafts: synced.heldDrafts,
          editorNote:
            synced.unprovableNote ?? "The tool's input schema changed; check the arguments.",
        });
        return;
      }
      const oldFields = fieldsFromSchema(before.inputSchema);
      const newFields = fieldsFromSchema(after.inputSchema);
      const sameKind = (x: McpField, y: McpField) =>
        x.fieldType === y.fieldType && canonical(x.options) === canonical(y.options);
      const textOf = (name: string) => getOwn(state.formValues, name) ?? "";
      const values: Record<string, string> = {};
      let conflict = schemaNeedsJson(after.inputSchema);
      // Each new field must send exactly what the old draft sent: nothing, the same value, or
      // the same unfinished text; otherwise the draft goes to JSON as it was.
      for (const field of newFields) {
        const old = oldFields.find((f) => f.name === field.name);
        const text = old ? textOf(field.name) : "";
        const was: FieldState = old ? fieldState(old, text) : { kind: "absent" };
        let next: string | undefined;
        if (was.kind === "unfinished") {
          next = old && sameKind(old, field) ? text : undefined;
        } else if (was.kind === "absent") {
          next = [text, ""].find((candidate) => fieldState(field, candidate).kind === "absent");
        } else {
          const candidates = [text];
          const single: Record<string, unknown> = {};
          setOwn(single, field.name, was.value);
          const converted = formFromArguments([field], single);
          if (converted.ok) candidates.push(getOwn(converted.values, field.name) ?? "");
          next = candidates.find((candidate) => {
            const now = fieldState(field, candidate);
            return now.kind === "value" && canonical(now.value) === canonical(was.value);
          });
        }
        if (next === undefined) conflict = true;
        else setOwn(values, field.name, next);
      }
      for (const old of oldFields) {
        const gone = !newFields.some((f) => f.name === old.name);
        if (gone && fieldState(old, textOf(old.name)).kind !== "absent") conflict = true;
      }
      if (!conflict) {
        for (const name of inFormInput) {
          const old = oldFields.find((f) => f.name === name);
          const next = newFields.find((f) => f.name === name);
          if (!old || !next || !sameKind(old, next)) inFormInput.delete(name);
        }
        const synced = syncHeld("form", after, values, state.jsonText);
        set({
          formValues: values,
          heldDrafts: synced.heldDrafts,
          argumentError: null,
          editorNote:
            synced.unprovableNote ?? "The tool's input schema changed; the form was updated.",
        });
        return;
      }
      const draft = splitDraft(oldFields, state.formValues);
      inFormInput.clear();
      holdKinds(oldFields, draft.held);
      trackFreshHeld(draft.held);
      const nextJson = prettyJson(draft.arguments);
      const synced = syncHeld("json", after, state.formValues, nextJson);
      set({
        mode: "json",
        jsonText: nextJson,
        heldDrafts: synced.heldDrafts,
        argumentError: null,
        editorNote:
          synced.unprovableNote ??
          `The tool's input schema changed, so the draft is kept as JSON with the same values.${unfinishedNote(Object.keys(synced.heldDrafts))}`,
      });
    }

    /** The visible selection, unless the agent named a server itself. */
    function agentTarget(args: Record<string, unknown>) {
      const serverId = optionalString(args, "serverId");
      const server = optionalString(args, "server");
      if (serverId || server) return { serverId, server };
      return { serverId: get().selectedServerId ?? undefined, server: undefined };
    }

    return {
      context: null,
      bridge: null,
      host: null,
      scope: 0,
      servers: empty.servers,
      selectedServerId: null,
      connection: empty.connection,
      tools: empty.tools,
      selectedTool: null,
      mode: "form",
      formValues: {},
      jsonText: "{}",
      argumentError: null,
      editorNote: null,
      heldDrafts: {},
      invocation: empty.invocation,
      agentNote: null,
      agentError: null,
      connectionNote: null,

      setContext(context) {
        const previous = get().context;
        if (projectKeyOf({ context }) !== projectKeyOf(get())) {
          if (ownerOf(previous) !== null && ownerOf(previous) !== ownerOf(context)) ownerEpoch += 1;
          resetScope({ context });
          return;
        }
        set({ context });
        if (ownerOf(previous) !== null && ownerOf(previous) !== ownerOf(context)) {
          // Another thread of the same project: its notices, result and draft are not this one's.
          // The project's servers, selection and sessions stay; nothing is sent.
          ownerEpoch += 1;
          draftTool = null;
          clearHeldTracking();
          set({
            selectedTool: null,
            formValues: {},
            jsonText: "{}",
            mode: "form",
            argumentError: null,
            editorNote: null,
            heldDrafts: {},
            invocation: empty.invocation,
            agentNote: null,
            agentError: null,
            connectionNote: null,
          });
          // Error text belongs to the thread that saw it; the shared catalog and sessions stay,
          // and the new thread loads what it is missing itself.
          const shown = get();
          if (shown.connection.status === "connected" && shown.connection.catalog)
            setConnection({ ...shown.connection, catalog: undefined });
          if (shown.connection.status === "error") setConnection(empty.connection);
          if (shown.servers.status === "error") {
            set({ servers: { status: "idle" } });
            void get().loadServers();
          }
          if (shown.tools.status === "error") {
            set({ tools: { status: "idle" } });
            if (get().connection.status === "connected") void get().loadTools();
          }
        }
        if (rootOf(previous) === rootOf(context)) return;
        // A session that may run in the old workspace needs a new explicit connect.
        const connection = get().connection;
        if (connection.status !== "disconnected" && !usableHere(connection.serverId)) {
          clearServerView();
          setConnection(empty.connection);
        }
      },

      setBridge(bridge) {
        const prev = get().bridge;
        if (prev && prev.url === bridge.url && prev.token === bridge.token) return;
        // Another bridge is another host: what the previous one could bind is not carried over.
        modernHost = false;
        resetScope({ bridge, host: bridge.url ? createBridgeHost(bridge) : null });
      },

      useHost(host) {
        modernHost = false;
        resetScope({ bridge: null, host });
      },

      async loadServers() {
        const r = ready();
        if (!r) return;
        const epoch = connectionEpoch;
        const owner = ownerEpoch;
        const knownAt = sessionEpoch;
        const startedAt = ++stateClock;
        if (get().servers.status !== "ready") set({ servers: { status: "loading" } });
        let servers: McpServerEntry[];
        try {
          servers = (await r.host.servers(r.projectKey)).value;
        } catch (error) {
          if (!inScope(r.scope) || startedAt < latestCatalogStartedAt) return;
          latestCatalogStartedAt = startedAt;
          if (owner === ownerEpoch) {
            set({ servers: { status: "error", error: message(error) } });
          } else if (get().servers.status !== "ready") {
            // An earlier thread's failure: the current thread loads its own list instead.
            set({ servers: { status: "idle" } });
            void get().loadServers();
          }
          return;
        }
        if (!inScope(r.scope) || startedAt < latestCatalogStartedAt) return;
        latestCatalogStartedAt = startedAt;
        freshCatalogStartedAt = startedAt;
        for (const server of servers) knownTransports.set(server.id, server.transport);
        // A snapshot taken before this page's latest session change (a connect, a refusal)
        // is older than what the page knows: it updates the list but no session record.
        const fresh = knownAt === sessionEpoch && pendingWildcard.size === 0;
        const root = rootOf(get().context);
        for (const server of fresh ? servers : []) {
          if (server.generation !== undefined) modernHost = true;
          if (pending.has(server.id)) continue;
          const existing = sessions.get(server.id);
          if (!server.connected) {
            if (existing?.kind === "valid") {
              markUncertain(
                server.id,
                undefined,
                false,
                `${server.id}'s session was closed; connect it again first.`,
              );
            }
            continue;
          }
          if (existing?.kind === "uncertain") continue;
          if (!existing) {
            if (isKnownRemote(server.id) && uncertainReasonFor(server.id, root) === null) {
              sessions.set(server.id, {
                kind: "valid",
                openedHere: false,
                root: undefined,
                generation: server.generation,
                validatedAt: ++stateClock,
              });
            }
            continue;
          }
          if (server.generation === undefined || existing.generation === server.generation) {
            continue;
          }
          if (
            isKnownRemote(server.id) &&
            !existing.openedHere &&
            get().selectedServerId !== server.id
          ) {
            sessions.set(server.id, {
              ...existing,
              generation: server.generation,
              validatedAt: ++stateClock,
            });
          } else if (existing.generation !== undefined) {
            sessionReplaced(server.id);
          }
        }
        const current = get().selectedServerId;
        const kept = servers.some((s) => s.id === current);
        const selectedId = kept
          ? current
          : (servers.find((s) => s.selected)?.id ?? servers[0]?.id ?? null);
        set({ servers: { status: "ready", value: servers }, selectedServerId: selectedId });
        reconcileWildcardUncertainty();
        const entry = servers.find((s) => s.id === selectedId);
        const connection = get().connection;
        if (!kept && connection.status !== "disconnected") {
          // The server this page showed is gone: nothing may still dispatch to it.
          clearServerView();
          setConnection(empty.connection);
        } else if (epoch !== connectionEpoch) {
          return;
        } else if (connection.status === "connected" && entry && !entry.connected) {
          clearServerView();
          setConnection(empty.connection);
          return;
        } else if (connection.status === "error" && entry && connection.serverId === entry.id) {
          // The host's answer settles an earlier failure, e.g. a disconnect whose reply was lost.
          const live = entry.connected && usableHere(entry.id);
          set({ connectionNote: connection.error });
          setConnection(
            live
              ? { status: "connected", serverId: entry.id, info: null, durationMs: null }
              : empty.connection,
          );
          if (live) void get().loadTools();
          return;
        }
        const now = get().connection;
        if (entry?.connected && now.status === "disconnected" && usableHere(entry.id)) {
          adoptGeneration(entry);
          setConnection({ status: "connected", serverId: entry.id, info: null, durationMs: null });
          void get().loadTools();
        }
      },

      selectServer(serverId) {
        if (serverId === get().selectedServerId) return;
        if (get().connection.status === "connecting") return;
        clearServerView();
        const entry = serverEntry(serverId);
        set({ selectedServerId: serverId, connectionNote: null });
        const adopt = entry?.connected === true && serverId !== null && usableHere(serverId);
        setConnection(
          adopt && entry
            ? { status: "connected", serverId: entry.id, info: null, durationMs: null }
            : empty.connection,
        );
        if (adopt && entry) adoptGeneration(entry);
        if (adopt) void get().loadTools();
      },

      async connect() {
        const r = ready();
        const serverId = get().selectedServerId;
        if (!r || !serverId || get().connection.status === "connecting") return;
        // The view belongs to the selected server, so its draft survives a reconnect.
        set({ connectionNote: null, argumentError: null });
        const attempt: Connection = { status: "connecting", serverId };
        setConnection(attempt);
        const current = () =>
          inScope(r.scope) && get().connection === attempt && !cancelled.has(attempt);
        const root = rootOf(get().context);
        const owner = ownerEpoch;
        const tag = beginAttempt([serverId], root);
        try {
          const reply = await r.host.connect(r.projectKey, serverId, root);
          const { value, durationMs } = reply;
          if (!inScope(r.scope)) return;
          if (!cancelled.has(attempt)) sessionOpened(value.serverId, root, tag, reply.generation);
          endAttempt(tag);
          if (!current()) return;
          setConnection({
            status: "connected",
            serverId: value.serverId,
            info: value.info,
            ...(value.catalog && owner === ownerEpoch && { catalog: value.catalog }),
            durationMs,
          });
          if (value.toolsError && owner !== ownerEpoch) {
            // The tools error was the earlier thread's; this thread lists the tools itself.
            set({ tools: { status: "idle" } });
            void get().loadTools();
            void get().loadServers();
            return;
          }
          set({
            tools: value.toolsError
              ? { status: "error", error: value.toolsError }
              : { status: "ready", value: value.tools },
          });
          const selected = get().selectedTool;
          const shown = value.toolsError ? undefined : value.tools.find((t) => t.name === selected);
          // The catalog the host just returned stays, also when the selected tool left it.
          if (shown) rebaseEditor(shown);
          else if (selected !== null && !value.toolsError) clearDraft();
          void get().loadServers();
        } catch (error) {
          // A lost reply may follow a connect the host made: the root stays unknown.
          if (inScope(r.scope)) {
            if (cancelled.has(attempt)) endAttempt(tag);
            else failAttempt(tag, [serverId], error);
          }
          if (current()) {
            setConnection(
              owner === ownerEpoch
                ? { status: "error", serverId, error: message(error) }
                : empty.connection,
            );
          }
        }
      },

      async disconnect(cancelOpening = false) {
        const r = ready();
        const connection = get().connection;
        if (!r || connection.status === "disconnected") return;
        if (connection.status === "connecting") {
          if (!cancelOpening || cancelled.has(connection)) return;
          const owner = ownerEpoch;
          cancelled.add(connection);
          try {
            await r.host.disconnect(r.projectKey, connection.serverId);
            if (get().connection !== connection) return;
            forget(connection.serverId);
            setConnection(empty.connection);
          } catch (error) {
            if (get().connection !== connection) return;
            setConnection(
              owner === ownerEpoch
                ? { status: "error", serverId: connection.serverId, error: message(error) }
                : empty.connection,
            );
          }
          if (inScope(r.scope)) void get().loadServers();
          return;
        }
        const { serverId } = connection;
        const owner = ownerEpoch;
        clearServerView();
        setConnection(empty.connection);
        if (connection.status === "error") return;
        set({ connectionNote: null });
        try {
          await r.host.disconnect(r.projectKey, serverId);
          if (inScope(r.scope)) forget(serverId);
        } catch (error) {
          if (inScope(r.scope) && owner === ownerEpoch) {
            setConnection({
              status: "error",
              serverId,
              error: `Disconnect failed: ${message(error)}`,
            });
          }
        }
        if (inScope(r.scope)) void get().loadServers();
      },

      catalogGeneration() {
        const c = get().connection;
        return c.status === "connected" && usableHere(c.serverId)
          ? generationOf(c.serverId)
          : undefined;
      },

      async loadTools() {
        const r = ready();
        const connection = get().connection;
        if (!r || connection.status !== "connected") return;
        const { serverId } = connection;
        const current = () => {
          const c = get().connection;
          return inScope(r.scope) && c.status === "connected" && c.serverId === serverId;
        };
        if (unconfirmed(serverId)) return;
        const owner = ownerEpoch;
        // A refresh keeps the list it replaces, so the selected tool and its draft stay usable.
        if (get().tools.status !== "ready") set({ tools: { status: "loading" } });
        try {
          const { value: tools } = await r.host.tools(
            r.projectKey,
            serverId,
            generationOf(serverId),
          );
          if (!current()) return;
          set({ tools: { status: "ready", value: tools } });
          const selected = get().selectedTool;
          const shownNow = tools.find((tool) => tool.name === selected);
          if (shownNow) rebaseEditor(shownNow);
          if (selected !== null && !shownNow) clearDraft();
        } catch (error) {
          if (!inScope(r.scope)) return;
          if (isReplacedSession(error)) sessionReplaced(serverId);
          if (owner !== ownerEpoch) {
            // An earlier thread's failure: the current thread lists the tools itself.
            if (get().tools.status !== "ready") set({ tools: { status: "idle" } });
            if (current()) void get().loadTools();
          } else if (current() || isReplacedSession(error)) {
            set({ tools: { status: "error", error: message(error) } });
          }
        }
      },

      selectTool(name) {
        const tool =
          name === null ? null : selectedToolOf({ tools: get().tools, selectedTool: name });
        set({
          selectedTool: tool?.name ?? null,
          ...editorFor(tool),
          argumentError: null,
          invocation: empty.invocation,
        });
      },

      setMode(mode) {
        const state = get();
        if (mode === state.mode) return;
        const tool = selectedToolOf(state);
        const fields = fieldsFromSchema(tool?.inputSchema);
        if (mode === "json") {
          const draft = splitDraft(fields, state.formValues);
          inFormInput.clear();
          holdKinds(fields, draft.held);
          trackFreshHeld(draft.held);
          const nextJson = prettyJson(draft.arguments);
          const synced = syncHeld("json", tool, state.formValues, nextJson);
          const held = Object.keys(synced.heldDrafts);
          set({
            mode,
            jsonText: nextJson,
            heldDrafts: synced.heldDrafts,
            argumentError: null,
            editorNote:
              synced.unprovableNote ?? (held.length > 0 ? unfinishedNote(held).trim() : null),
          });
          return;
        }
        if (schemaNeedsJson(tool?.inputSchema)) {
          set({ editorNote: "This tool's schema can only be edited as JSON." });
          return;
        }
        const args = argumentsFromJson(state.jsonText);
        if (!args.ok) {
          set({ argumentError: args.error });
          return;
        }
        const form = formFromArguments(fields, args.arguments);
        if (!form.ok) {
          set({ editorNote: `Kept in JSON: ${form.reason}.` });
          return;
        }
        // Moving an absent held token back into a same-kind form input never erases trackedHeld.
        const values = { ...form.values };
        for (const [name, text] of trackedHeld) {
          if (Object.hasOwn(args.arguments, name)) {
            explicitlySupplied.add(name);
            inFormInput.delete(name);
            continue;
          }
          const field = fields.find((f) => f.name === name);
          if (field && heldKind.get(name) === fieldKind(field)) {
            setOwn(values, name, text);
            inFormInput.add(name);
            explicitlySupplied.delete(name);
          } else {
            inFormInput.delete(name);
            explicitlySupplied.delete(name);
          }
        }
        const synced = syncHeld("form", tool, values, state.jsonText);
        const left = Object.keys(synced.heldDrafts);
        set({
          mode,
          formValues: values,
          heldDrafts: synced.heldDrafts,
          argumentError: null,
          editorNote:
            synced.unprovableNote ??
            (left.length > 0
              ? `Unfinished values stay aside (${left.join(", ")}): enter a valid value or discard them.`
              : null),
        });
      },

      discardHeld(name) {
        const state = get();
        trackedHeld.delete(name);
        explicitlySupplied.delete(name);
        inFormInput.delete(name);
        heldKind.delete(name);
        const tool = selectedToolOf(state);
        const synced = syncHeld(state.mode, tool, state.formValues, state.jsonText);
        const left = Object.keys(synced.heldDrafts);
        set({
          heldDrafts: synced.heldDrafts,
          argumentError: null,
          ...(Object.keys(state.heldDrafts).length !== left.length && left.length === 0
            ? { editorNote: null }
            : synced.unprovableNote
              ? { editorNote: synced.unprovableNote }
              : {}),
        });
      },

      setFormValue(name, value) {
        const state = get();
        const prev = getOwn(state.formValues, name) ?? "";
        const nextFormValues = withOwn(state.formValues, name, value);
        const tool = selectedToolOf(state);
        if (value !== prev && trackedHeld.has(name)) {
          const field = fieldsFromSchema(tool?.inputSchema).find((f) => f.name === name);
          if (field && fieldState(field, value).kind === "value") explicitlySupplied.add(name);
          else explicitlySupplied.delete(name);
        }
        const synced = syncHeld("form", tool, nextFormValues, state.jsonText);
        const clearedAll =
          Object.keys(state.heldDrafts).length > 0 && Object.keys(synced.heldDrafts).length === 0;
        set({
          formValues: nextFormValues,
          heldDrafts: synced.heldDrafts,
          argumentError: null,
          ...(clearedAll
            ? { editorNote: null }
            : synced.unprovableNote
              ? { editorNote: synced.unprovableNote }
              : {}),
        });
      },

      setJsonText(text) {
        const state = get();
        const tool = selectedToolOf(state);
        const synced = syncHeld("json", tool, state.formValues, text);
        const clearedAll =
          Object.keys(state.heldDrafts).length > 0 && Object.keys(synced.heldDrafts).length === 0;
        set({
          jsonText: text,
          heldDrafts: synced.heldDrafts,
          argumentError: null,
          ...(clearedAll
            ? { editorNote: null }
            : synced.unprovableNote
              ? { editorNote: synced.unprovableNote }
              : {}),
        });
      },

      async invoke() {
        const r = ready();
        const state = get();
        const connection = state.connection;
        const tool = selectedToolOf(state);
        if (!r || connection.status !== "connected") {
          set({ argumentError: "Connect to a server before calling a tool." });
          return;
        }
        if (!tool) {
          set({ argumentError: "Choose a tool to call." });
          return;
        }
        if (state.invocation.status === "running") return;
        const args =
          state.mode === "json"
            ? argumentsFromJson(state.jsonText)
            : argumentsFromFields(fieldsFromSchema(tool.inputSchema), state.formValues);
        if (!args.ok) {
          set({ argumentError: args.error });
          return;
        }
        // Final wire-boundary validation: held-draft histories and lossy host schema constraints
        // must validate cleanly against the original complete schema before dispatch.
        if (trackedHeld.size > 0) {
          const missing = [...trackedHeld.keys()].filter((name) => {
            if (state.mode === "form" && inFormInput.has(name)) return false;
            if (!Object.hasOwn(args.arguments, name)) return true;
            return state.mode === "form" && !explicitlySupplied.has(name);
          });
          if (missing.length > 0) {
            const restored: Record<string, string> = {};
            for (const name of missing) setOwn(restored, name, trackedHeld.get(name)!);
            set({
              heldDrafts: restored,
              argumentError: `Fix or discard the unfinished values first: ${missing.join(", ")}.`,
            });
            return;
          }
          const check = validateArgumentsDocument(tool.inputSchema, args.arguments);
          if (!check.ok) {
            if (check.unprovable) inFormInput.clear();
            const synced = syncHeld(state.mode, tool, state.formValues, state.jsonText);
            set({
              heldDrafts: synced.heldDrafts,
              argumentError: check.unprovable
                ? `Cannot verify corrected values against this tool's schema (${check.reason}). Discard the held values to send.`
                : check.reason,
            });
            return;
          }
        } else if (findLossySchemaConstraints(tool.inputSchema).length > 0) {
          const check = validateArgumentsDocument(tool.inputSchema, args.arguments);
          if (!check.ok) {
            set({
              argumentError: check.unprovable
                ? `Cannot validate this tool's schema (${check.reason}).`
                : check.reason,
            });
            return;
          }
        }
        const { serverId } = connection;
        callCount += 1;
        const id = callCount;
        set({ argumentError: null, invocation: { status: "running", id, tool: tool.name } });
        // The call settles exactly once, whatever happens to the session meanwhile; a thread
        // switch or a newer call replaces `invocation`, and then this reply is not shown.
        const current = () => {
          const s = get();
          return inScope(r.scope) && s.invocation.status === "running" && s.invocation.id === id;
        };
        if (unconfirmed(serverId)) {
          set({
            invocation: {
              status: "error",
              id,
              tool: tool.name,
              error: "Not sent: connect again first.",
              byAgent: false,
            },
          });
          return;
        }
        const generation = generationOf(serverId);
        try {
          const reply = await r.host.call(
            r.projectKey,
            serverId,
            tool.name,
            args.arguments,
            generation,
          );
          if (!current()) return;
          set({
            invocation: {
              status: "done",
              id,
              tool: tool.name,
              arguments: args.arguments,
              result: readCallResult(reply.value),
              raw: reply.value,
              rawReply: reply.rawReply ?? null,
              durationMs: reply.durationMs,
              byAgent: false,
            },
          });
        } catch (error) {
          // A refused stale generation ran nothing; it is never retried on the replacement.
          if (inScope(r.scope) && isReplacedSession(error)) sessionReplaced(serverId);
          if (current()) {
            set({
              invocation: {
                status: "error",
                id,
                tool: tool.name,
                error: message(error),
                byAgent: false,
              },
            });
          }
        }
      },

      reportToolError({ tool, message }) {
        callCount += 1;
        set({
          agentNote: null,
          agentError: `An agent's ${tool} was refused before it ran: ${message}`,
          invocation:
            tool === "call_tool"
              ? { status: "error", id: callCount, tool, error: message, byAgent: true }
              : empty.invocation,
        });
      },

      async assignLegacy(rawArgs) {
        const args = rawArgs ?? {};
        if (!isRecord(args) || Object.keys(args).some(key => key !== "confirm" && key !== "source") ||
            (args.confirm !== undefined && typeof args.confirm !== "boolean") ||
            (args.source !== undefined && args.source !== "project" && args.source !== "default")) {
          throw new Error('assign_legacy_servers accepts an optional boolean confirm and source "project" or "default".');
        }
        const epoch = ownerEpoch;
        const r = await whenReady();
        const owner = get().context?.ownerKey;
        if (epoch !== ownerEpoch || !owner) throw movedOwner("assign_legacy_servers");
        if (!r.host.assignLegacy) throw new Error("Legacy assignment is unavailable on this host.");
        const reply = await r.host.assignLegacy(r.projectKey, owner, args.confirm === true, args.source);
        if (args.confirm && epoch === ownerEpoch) await get().loadServers();
        return reply.value;
      },

      async agentConnect(rawArgs) {
        const args = rawArgs === undefined || rawArgs === null ? {} : rawArgs;
        if (!isRecord(args)) throw new Error("connect_server takes an arguments object.");
        optionalString(args, "server");
        optionalString(args, "serverId");
        const owner = ownerEpoch;
        const r = await whenReady();
        // Waiting for the bridge must not carry this thread's action into another thread.
        if (owner !== ownerEpoch) throw movedOwner("connect_server");
        const target = agentTarget(args);
        const root = rootOf(get().context);
        const candidates = agentCandidates(target);
        const tag = beginAttempt(candidates, root);
        let value;
        let connectedOn: number | undefined;
        try {
          const reply = await r.host.agentConnect(r.projectKey, { ...target, workspaceRoot: root });
          value = reply.value;
          connectedOn = reply.generation;
        } catch (error) {
          if (inScope(r.scope)) {
            // The host may have reconnected before it failed: the root stays unknown.
            failAttempt(tag, candidates, error);
            if (owner === ownerEpoch)
              set({
                agentNote: null,
                agentError: `An agent's connect_server failed: ${message(error)}`,
                invocation: empty.invocation,
              });
            void get().loadServers();
          }
          throw error;
        }
        const unsafe = isInexactValue(value.agent);
        if (inScope(r.scope)) {
          sessionOpened(value.serverId, root, tag, connectedOn);
          endAttempt(tag);
          // Provenance is recorded for any owner; only the owner who asked sees or uses the result.
          const here = owner === ownerEpoch && usableHere(value.serverId);
          if (here) adoptServer(value.serverId, value);
          if (owner === ownerEpoch)
            set({
              agentNote: here
                ? `An agent connected ${value.serverId}.`
                : `An agent connected ${value.serverId} in an earlier workspace; connect it again to use it here.`,
              agentError: unsafe ? unsafeResultError("connect_server").message : null,
            });
          void get().loadServers();
          if (here) void get().loadTools();
        }
        if (unsafe) throw unsafeResultError("connect_server");
        return value.agent;
      },

      async agentCall(rawArgs) {
        if (!isRecord(rawArgs)) throw new Error("call_tool takes an arguments object.");
        const tool = optionalString(rawArgs, "tool");
        if (!tool) throw new Error("call_tool requires a tool name.");
        optionalString(rawArgs, "server");
        optionalString(rawArgs, "serverId");
        const callArgs = Object.hasOwn(rawArgs, "arguments") ? rawArgs.arguments : undefined;
        if (callArgs !== undefined && callArgs !== null && !isRecord(callArgs)) {
          throw new Error("call_tool arguments must be an object.");
        }
        const owner = ownerEpoch;
        const unsafeArg = unsafeNumberPath(callArgs, "arguments");
        if (unsafeArg) {
          const reason = `call_tool ${unsafeArg} is a number this page cannot pass on exactly (finite numbers only, whole numbers within ±9007199254740991). Nothing was called.`;
          recordLocalCallRefusal(owner, tool, reason);
          throw new Error(reason);
        }
        const r = await whenReady();
        if (owner !== ownerEpoch) throw movedOwner(`call_tool ${tool}`);
        const target = agentTarget(rawArgs);
        const root = rootOf(get().context);
        const candidates = agentCandidates(target);
        const known = candidates?.[0];
        const binding = agentBinding(known);
        if (binding.kind === "refuse") {
          const reason = `call_tool ${tool} was not sent: ${binding.reason} Nothing ran.`;
          recordLocalCallRefusal(owner, tool, reason);
          throw new Error(reason);
        }
        const generation = binding.kind === "bind" ? binding.generation : undefined;
        // A bound call never connects, so it needs no attempt; an open one may connect.
        const tag = binding.kind === "open" ? beginAttempt(candidates, root) : null;
        callCount += 1;
        const id = callCount;
        let reply;
        try {
          reply = await r.host.agentCall(r.projectKey, {
            ...target,
            tool,
            arguments: isRecord(callArgs) ? callArgs : {},
            workspaceRoot: root,
            ...(generation !== undefined ? { generation } : {}),
          });
        } catch (error) {
          if (inScope(r.scope)) {
            if (tag !== null) failAttempt(tag, candidates, error);
            else if (known !== undefined && isReplacedSession(error)) sessionReplaced(known);
            if (owner === ownerEpoch)
              set({
                agentNote: null,
                agentError: `An agent's call_tool ${tool} failed: ${message(error)}`,
                invocation: { status: "error", id, tool, error: message(error), byAgent: true },
              });
            void get().loadServers();
          }
          throw error;
        }
        const { value } = reply;
        const unsafe = isInexactValue(value.agent);
        if (inScope(r.scope)) {
          if (tag !== null) {
            sessionOpened(value.serverId, root, tag, reply.generation);
            endAttempt(tag);
          }
          // Provenance is recorded for any owner; only the owner who asked sees or uses the result.
          const here = owner === ownerEpoch && usableHere(value.serverId);
          const sameServer = here ? adoptServer(value.serverId) : false;
          const name = value.params.name || tool;
          const shown = here ? selectedToolOf({ tools: get().tools, selectedTool: name }) : null;
          if (owner === ownerEpoch)
            set({
              ...(here
                ? {
                    selectedTool: name,
                    ...editorFor(shown, value.params.arguments),
                    argumentError: null,
                  }
                : {}),
              invocation: {
                status: "done",
                id,
                tool: name,
                arguments: value.params.arguments,
                result: readCallResult(value.result),
                raw: value.result,
                rawReply: reply.rawReply ?? null,
                durationMs: reply.durationMs,
                byAgent: true,
              },
              agentNote: here
                ? `An agent called ${name} on ${value.serverId}.`
                : `An agent called ${name} on ${value.serverId} in an earlier workspace; connect it again to use it here.`,
              agentError: unsafe ? unsafeResultError(`call_tool ${name}`).message : null,
            });
          void get().loadServers();
          if (here && (!sameServer || !shown))
            void refreshAgentTool(name, value.params.arguments, owner);
        }
        if (unsafe) throw unsafeResultError(`call_tool ${tool}`);
        return value.agent;
      },
    };

    /** Lists the tools again, then opens the agent's tool in the editor if it now exists. */
    async function refreshAgentTool(name: string, args: Record<string, unknown>, owner: number) {
      await get().loadTools();
      if (owner !== ownerEpoch) return;
      const state = get();
      const tool = selectedToolOf({ tools: state.tools, selectedTool: name });
      if (!tool) return;
      const invocation = state.invocation;
      if (invocation.status !== "done" || !invocation.byAgent || invocation.tool !== name) return;
      set({ selectedTool: name, ...editorFor(tool, args) });
    }
  });

export const useMcpPanelStore = createMcpPanelStore();
