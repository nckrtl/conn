import { record, type Catalog, type CatalogPage, type Change, type Snapshot } from "./catalog";
import { parseWireJson, unsafeIntegerIn } from "@/schema";
import type {
  ConnPanelBridgeConfig,
  McpAgentCallResult,
  McpAgentConnectResult,
  McpConnectResult,
  McpServerEntry,
  McpServerInfo,
  McpTool,
  McpTransport,
  LogEntry,
} from "@/types";

/** The one bridge route; every action is a `POST` with `{ action, projectKey, ... }`. */
export const MCP_BRIDGE_ROUTE = "/mcp";

export interface Timed<T> {
  readonly value: T;
  readonly durationMs: number;
  /** The host's exact reply when it holds integers JavaScript cannot parse exactly. */
  readonly rawReply?: string;
  /** The session generation the action connected or ran on, when the host reports one. */
  readonly generation?: number;
}

export interface AgentConnectInput {
  /** An exact saved server id; the host prefers it over `server`. */
  readonly serverId?: string;
  readonly server?: string;
  readonly workspaceRoot?: string;
}

export interface AgentCallInput extends AgentConnectInput {
  readonly tool: string;
  /** The validated session generation; the host refuses the call if it was replaced. */
  readonly generation?: number;
  readonly arguments?: Record<string, unknown>;
}

/**
 * What the panel needs from its host, scoped by `projectKey` (the context's `projectId`).
 * The host owns MCP sessions; the page names servers by id only.
 */
export interface McpHost {
  readonly kind: "bridge" | "fixture";
  log?(
    action: "protocolLog" | "clearProtocolLog",
    projectKey: string,
    ownerKey: string,
    serverId: string,
    generation: number,
  ): Promise<Timed<LogEntry[]>>;
  catalog?(
    kind: "resources" | "prompts",
    projectKey: string,
    ownerKey: string,
    serverId: string,
    generation: number,
  ): Promise<Timed<CatalogPage>>;
  read?(
    action: "readResource" | "getPrompt",
    projectKey: string,
    ownerKey: string,
    serverId: string,
    generation: number,
    id: string,
    args: Record<string, string>,
  ): Promise<Timed<unknown>>;
  assignLegacy?(projectKey: string, ownerKey: string, confirm: boolean, source?: "project" | "default"): Promise<Timed<unknown>>;
  config?(projectKey: string, ownerKey: string, change?: Change): Promise<Timed<Snapshot>>;
  servers(projectKey: string): Promise<Timed<McpServerEntry[]>>;
  connect(
    projectKey: string,
    serverId: string,
    workspaceRoot?: string,
  ): Promise<Timed<McpConnectResult>>;
  tools(projectKey: string, serverId: string, generation?: number): Promise<Timed<McpTool[]>>;
  call(
    projectKey: string,
    serverId: string,
    tool: string,
    args: Record<string, unknown>,
    generation?: number,
  ): Promise<Timed<unknown>>;
  disconnect(projectKey: string, serverId: string): Promise<Timed<unknown>>;
  agentConnect(projectKey: string, input: AgentConnectInput): Promise<Timed<McpAgentConnectResult>>;
  agentCall(projectKey: string, input: AgentCallInput): Promise<Timed<McpAgentCallResult>>;
}

export class McpHostError extends Error {
  readonly status: number;
  constructor(message: string, status: number) {
    super(message);
    this.name = "McpHostError";
    this.status = status;
  }
}

const TRANSPORTS: readonly McpTransport[] = ["stdio", "http", "sse"];

const str = (value: unknown) => (typeof value === "string" && value !== "" ? value : null);
const names = (value: unknown) =>
  Array.isArray(value) ? value.filter((v): v is string => typeof v === "string") : [];

function invalid(action: string): McpHostError {
  return new McpHostError(`The host returned an invalid "${action}" result.`, 200);
}

/** A session generation the host reported: a non-negative whole number, else none. */
export function sessionGeneration(value: unknown): number | undefined {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : undefined;
}

/** True when the host refused a request because its session generation was replaced. */
export function isReplacedSession(error: unknown): boolean {
  return error instanceof Error && /was replaced or closed/.test(error.message);
}

export function decodeServers(result: unknown): McpServerEntry[] {
  const list = record(result) ? result.servers : undefined;
  if (!Array.isArray(list)) throw invalid("servers");
  return list.flatMap((item): McpServerEntry[] => {
    if (!record(item) || !str(item.id)) return [];
    const transport = TRANSPORTS.find((t) => t === item.transport);
    if (!transport) return [];
    return [
      {
        id: item.id as string,
        label: str(item.label) ?? (item.id as string),
        transport,
        url: str(item.url),
        command: str(item.command),
        headerNames: names(item.headerNames),
        envNames: names(item.envNames),
        ...(sessionGeneration(item.logGeneration) !== undefined && {
          logGeneration: sessionGeneration(item.logGeneration),
        }),
        selected: item.selected === true,
        connected: item.connected === true,
        ...(sessionGeneration(item.generation) !== undefined
          ? { generation: sessionGeneration(item.generation) }
          : {}),
      },
    ];
  });
}

export function decodeTools(value: unknown): McpTool[] {
  if (!Array.isArray(value)) return [];
  return value.filter((t): t is McpTool => record(t) && typeof t.name === "string");
}

function decodeInfo(value: unknown): McpServerInfo | null {
  return record(value) && typeof value.name === "string"
    ? (value as unknown as McpServerInfo)
    : null;
}

function records(value: unknown): Record<string, unknown>[] {
  if (!Array.isArray(value) || !value.every(record)) throw Error("Invalid host list.");
  return value;
}
function string(v: unknown): string {
  if (typeof v !== "string") throw Error("Invalid host field.");
  return v;
}
export function catalogOf(v: unknown): Catalog | undefined {
  if (v == null) return;
  if (!record(v)) throw Error("Invalid catalog.");
  function entry(row: unknown): Catalog["tools"] {
    if (
      !record(row) ||
      (row.status !== "ok" && row.status !== "unsupported" && row.status !== "error") ||
      typeof row.count !== "number" ||
      !Number.isSafeInteger(row.count) ||
      row.count < 0
    )
      throw Error("Invalid catalog entry.");
    return {
      status: row.status,
      count: row.count,
      ...(typeof row.error === "string" && { error: row.error }),
    };
  }
  return { tools: entry(v.tools), resources: entry(v.resources), prompts: entry(v.prompts) };
}
export function decodePage(kind: "resources" | "prompts", v: unknown): CatalogPage {
  if (!record(v)) throw Error("Invalid catalog response.");
  const list =
    kind === "resources"
      ? [...records(v.resources), ...records(v.resourceTemplates)]
      : records(v.prompts);
  return {
    items: list.map((row) => ({
      id: string(row.id),
      name: string(row.name),
      ...Object.fromEntries(
        ["title", "description", "uri", "uriTemplate", "mimeType"]
          .filter((k) => typeof row[k] === "string")
          .map((k) => [k, row[k]]),
      ),
      variables: Array.isArray(row.variables) ? row.variables.map(string) : undefined,
      arguments:
        row.arguments == null
          ? undefined
          : records(row.arguments).map((a) => ({
              name: string(a.name),
              required: a.required === true,
              description: typeof a.description === "string" ? a.description : undefined,
            })),
    })),
    resourcesError: typeof v.resourcesError === "string" ? v.resourcesError : undefined,
    templatesError: typeof v.templatesError === "string" ? v.templatesError : undefined,
  };
}
export function decodeSnapshot(v: unknown): Snapshot {
  if (!record(v)) throw Error("Invalid server configuration.");
  const rows = (items: unknown) =>
    records(items).map((r) => ({
      id: string(r.id),
      name: string(r.name),
      enabled: r.enabled === true,
      hasValue: r.hasValue === true,
    }));
  return {
    servers: records(v.servers).map((s) => {
      const [entry] = decodeServers({ servers: [s] });
      if (!entry) throw Error("Invalid configuration entry.");
      return {
        ...entry,
        name: string(s.name),
        cwd: string(s.cwd),
        headers: rows(s.headers),
        env: rows(s.env),
      };
    }),
    imports: records(v.imports).map((s) => ({
      id: string(s.id),
      name: string(s.name),
      transport: string(s.transport),
    })),
  };
}

export function decodeConnect(result: unknown): McpConnectResult {
  if (!record(result) || !str(result.serverId)) throw invalid("connect");
  return {
    serverId: result.serverId as string,
    info: decodeInfo(result.info),
    tools: decodeTools(result.tools),
    toolsError: str(result.toolsError),
    ...connectionCatalog(result),
  };
}

function connectionCatalog(result: Record<string, unknown>) {
  const catalog = catalogOf(result.catalog);
  const status =
    result.status === "partial" || result.status === "connected" ? result.status : undefined;
  return {
    ...(catalog && { catalog }),
    ...(status && { status: status as "partial" | "connected" }),
  };
}

export function decodeAgentConnect(result: unknown): McpAgentConnectResult {
  if (!record(result) || !str(result.serverId) || !("agent" in result))
    throw invalid("agentConnect");
  return {
    serverId: result.serverId as string,
    agent: result.agent,
    ...connectionCatalog(result),
    ...(result.info ? { info: decodeInfo(result.info) } : {}),
  };
}

export function decodeAgentCall(result: unknown): McpAgentCallResult {
  if (!record(result) || !str(result.serverId) || !("agent" in result)) throw invalid("agentCall");
  const params = record(result.params) ? result.params : {};
  return {
    serverId: result.serverId as string,
    params: {
      name: typeof params.name === "string" ? params.name : "",
      arguments: record(params.arguments) ? params.arguments : {},
    },
    result: result.result ?? null,
    agent: result.agent,
  };
}

/** The Conn host: `POST <bridge.url>/mcp` with the bridge's bearer token. */
export function createBridgeHost(
  bridge: ConnPanelBridgeConfig,
  fetchImpl: typeof fetch = (input, init) => fetch(input, init),
): McpHost {
  const endpoint = `${bridge.url.replace(/\/+$/, "")}${MCP_BRIDGE_ROUTE}`;

  async function send(
    action: string,
    projectKey: string,
    body: Record<string, unknown>,
  ): Promise<Timed<unknown>> {
    let res: Response;
    try {
      res = await fetchImpl(endpoint, {
        method: "POST",
        headers: { "Content-Type": "application/json", Authorization: `Bearer ${bridge.token}` },
        body: JSON.stringify({ action, projectKey, ...body }),
      });
    } catch (error) {
      const reason = error instanceof Error ? error.message : String(error);
      throw new McpHostError(`Could not reach the Conn host: ${reason}`, 0);
    }
    const text = await res.text();
    let parsed: unknown = null;
    try {
      parsed = text.trim() === "" ? null : parseWireJson(text);
    } catch {
      if (!res.ok) throw new McpHostError(text.trim(), res.status);
      throw new McpHostError(`The host sent a "${action}" answer that is not JSON.`, res.status);
    }
    if (!res.ok) {
      const message =
        (record(parsed) && str(parsed.error)) ||
        (res.status === 403
          ? "This panel has no MCP permission on this host."
          : res.status === 404
            ? "This Conn host does not support the MCP panel yet."
            : `Host error (${res.status})`);
      throw new McpHostError(message, res.status);
    }
    if (!record(parsed)) throw invalid(action);
    const durationMs =
      typeof parsed.durationMs === "number" && Number.isFinite(parsed.durationMs)
        ? parsed.durationMs
        : 0;
    const error = str(parsed.error);
    if (error) throw new McpHostError(error, res.status);
    const lossy = unsafeIntegerIn(text) !== null;
    const generation = sessionGeneration(parsed.generation);
    return {
      value: parsed.result ?? null,
      durationMs,
      ...(lossy ? { rawReply: text } : {}),
      ...(generation !== undefined ? { generation } : {}),
    };
  }

  const map = async <T>(
    pending: Promise<Timed<unknown>>,
    decode: (v: unknown) => T,
  ): Promise<Timed<T>> => {
    const reply = await pending;
    return { ...reply, value: decode(reply.value) };
  };
  const optional = (input: Record<string, unknown>) =>
    Object.fromEntries(
      Object.entries(input).filter(([, v]) => v !== undefined && v !== null && v !== ""),
    );

  return {
    kind: "bridge",
    log: (action, projectKey, ownerKey, serverId, generation) =>
      map(send(action, projectKey, { ownerKey, serverId, generation }), (v) => {
        if (!record(v)) throw invalid(action);
        return records(v.entries).map((e) => {
          if (
            typeof e.id !== "number" ||
            !Number.isSafeInteger(e.id) ||
            typeof e.at !== "number" ||
            !Number.isFinite(new Date(e.at).getTime()) ||
            (e.kind !== "send" &&
              e.kind !== "receive" &&
              e.kind !== "closed" &&
              e.kind !== "stderr")
          )
            throw invalid(action);
          return {
            id: e.id,
            at: e.at,
            kind: e.kind,
            method: str(e.method),
            rpcId: typeof e.rpcId === "number" ? e.rpcId : null,
            isError: e.isError === true,
            message: record(e.message) ? e.message : null,
            text: str(e.text),
          };
        });
      }),
    assignLegacy: (projectKey, ownerKey, confirm, source) => send("assignLegacyServers", projectKey, { ownerKey, confirm, source }),
    config: (projectKey, ownerKey, change) =>
      map(
        change
          ? send("configureServer", projectKey, { ownerKey, change })
          : send("serverConfig", projectKey, { ownerKey }),
        decodeSnapshot,
      ),
    catalog: (kind, projectKey, ownerKey, serverId, generation) =>
      map(send(kind, projectKey, { ownerKey, serverId, generation }), (value) =>
        decodePage(kind, value),
      ),
    read: (action, projectKey, ownerKey, serverId, generation, id, args) =>
      send(action, projectKey, { ownerKey, serverId, generation, id, arguments: args }),
    servers: (projectKey) => map(send("servers", projectKey, {}), decodeServers),
    connect: (projectKey, serverId, workspaceRoot) =>
      map(send("connect", projectKey, optional({ serverId, workspaceRoot })), decodeConnect),
    tools: (projectKey, serverId, generation) =>
      map(send("tools", projectKey, optional({ serverId, generation })), (r) =>
        decodeTools(record(r) ? r.tools : undefined),
      ),
    call: (projectKey, serverId, tool, args, generation) =>
      send("call", projectKey, {
        serverId,
        tool,
        arguments: args,
        ...(generation !== undefined ? { generation } : {}),
      }),
    disconnect: (projectKey, serverId) => send("disconnect", projectKey, { serverId }),
    agentConnect: (projectKey, input) =>
      map(send("agentConnect", projectKey, optional({ ...input })), decodeAgentConnect),
    agentCall: (projectKey, input) =>
      map(send("agentCall", projectKey, optional({ ...input })), decodeAgentCall),
  };
}
