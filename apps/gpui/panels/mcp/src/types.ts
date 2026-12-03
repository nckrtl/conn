import type { Catalog } from "./catalog";
/** Panel lifecycle shapes, the same as `apps/gpui/panels/api/src/types.ts`. */
export interface ConnPanelContext {
  readonly settings?: Readonly<Record<string, unknown>>;
  readonly ownerKey: string;
  readonly threadId?: string | null;
  readonly projectId?: string | null;
  readonly workspaceRoot?: string | null;
}

export interface ConnPanelTheme {
  readonly appearance: "dark" | "light";
  readonly vars: Readonly<Record<string, string>>;
}

export interface ConnPanelBridgeConfig {
  readonly url: string;
  readonly token: string;
}

/** The agent tools the manifest declares. */
export const AGENT_TOOLS = ["connect_server", "call_tool", "assign_legacy_servers"] as const;
export type AgentTool = (typeof AGENT_TOOLS)[number];

/**
 * A native refusal of an agent tool before the page ran it (e.g. its scope check). The
 * message is a fixed native string; nothing in it is replayed or sent to the host.
 */
export interface ConnPanelToolError {
  readonly tool: AgentTool;
  readonly message: string;
}

export interface ConnPanelApi {
  setContext: (context: ConnPanelContext) => void;
  setTheme: (theme: ConnPanelTheme) => void;
  setBridge: (bridge: ConnPanelBridgeConfig) => void;
  handleToolCall: (tool: string, args: unknown) => Promise<unknown>;
  reportToolError: (report: unknown) => void;
}

export type ConnPanelPendingCall =
  | { readonly type: "context"; readonly payload: ConnPanelContext }
  | { readonly type: "theme"; readonly payload: ConnPanelTheme }
  | { readonly type: "bridge"; readonly payload: ConnPanelBridgeConfig }
  | { readonly type: "toolError"; readonly payload: unknown };

declare global {
  interface Window {
    __connPanel?: ConnPanelApi;
    __connPanelPending?: ConnPanelPendingCall[];
  }
}

/** MCP shapes from the host's `/mcp` route; MCP objects are `crates/conn-mcp-client` camelCase. */
export type McpTransport = "stdio" | "http" | "sse";

/**
 * A server the host saved for the project. Header and env values stay on the host; the page
 * only sees their names.
 */
export interface McpServerEntry {
  readonly id: string;
  readonly label: string;
  readonly transport: McpTransport;
  readonly url?: string | null;
  readonly command?: string | null;
  readonly headerNames: readonly string[];
  readonly envNames: readonly string[];
  readonly selected: boolean;
  readonly connected: boolean;
  readonly logGeneration?: number;
  /** The connected session's generation, from hosts that report one. */
  readonly generation?: number;
}

export interface McpCapabilities {
  readonly tools: boolean;
  readonly resources: boolean;
  readonly prompts: boolean;
  readonly logging: boolean;
}

export interface McpServerInfo {
  readonly name: string;
  readonly title?: string | null;
  readonly version: string;
  readonly protocolVersion?: string | null;
  readonly instructions?: string | null;
  readonly capabilities?: McpCapabilities;
}

export interface McpToolAnnotations {
  readonly title?: string;
  readonly readOnlyHint?: boolean;
  readonly destructiveHint?: boolean;
  readonly idempotentHint?: boolean;
  readonly openWorldHint?: boolean;
}

export interface McpTool {
  readonly name: string;
  readonly title?: string;
  readonly description?: string;
  readonly inputSchema?: unknown;
  readonly outputSchema?: unknown;
  readonly annotations?: McpToolAnnotations;
}

export interface McpConnectResult {
  readonly catalog?: Catalog;
  readonly status?: "partial" | "connected";
  readonly serverId: string;
  readonly info: McpServerInfo | null;
  readonly tools: readonly McpTool[];
  readonly toolsError: string | null;
}

export interface McpAgentConnectResult {
  readonly catalog?: Catalog;
  readonly status?: "partial" | "connected";
  readonly info?: McpServerInfo | null;
  readonly serverId: string;
  readonly agent: unknown;
}

export interface McpAgentCallResult {
  readonly serverId: string;
  readonly params: { readonly name: string; readonly arguments: Record<string, unknown> };
  readonly result: unknown;
  readonly agent: unknown;
}

export interface LogEntry {
  id: number;
  at: number;
  kind: "send" | "receive" | "stderr" | "closed";
  method: string | null;
  rpcId: number | null;
  isError: boolean;
  message: Record<string, unknown> | null;
  text: string | null;
}
