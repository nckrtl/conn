import type {
  ConnPanelBridgeConfig,
  ConnPanelContext,
  ConnPanelTheme,
  PullRequestDiffResult,
  PullRequestRef,
  WebMcpTool,
} from "@/types";

export interface SseEvent {
  event: string;
  data: unknown;
}

export interface HostBridgeRpcError extends Error {
  kind: "rpc" | "connection" | "no_connection" | "http";
  details?: unknown;
}

function isLoopbackHost(hostname: string): boolean {
  const lower = hostname.toLowerCase();
  return lower === "127.0.0.1" || lower === "localhost" || lower === "::1" || lower === "[::1]";
}

export function normalizeTrustedBridgeConfig(
  candidate: unknown,
): ConnPanelBridgeConfig | null {
  if (!candidate || typeof candidate !== "object") return null;
  const obj = candidate as { url?: unknown; token?: unknown };
  if (typeof obj.url !== "string" || !obj.url.trim()) return null;
  try {
    const parsed = new URL(obj.url.trim());
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (parsed.username || parsed.password) return null;
    if (parsed.search || parsed.hash) return null;
    const sameOrigin =
      typeof window !== "undefined" &&
      Boolean(window.location?.origin) &&
      window.location.origin !== "null" &&
      parsed.origin === window.location.origin;
    if (!isLoopbackHost(parsed.hostname) && !sameOrigin) return null;
    const normalizedPath = parsed.pathname.replace(/\/+$/, "");
    return {
      url: `${parsed.origin}${normalizedPath}`,
      token: typeof obj.token === "string" ? obj.token : "",
    };
  } catch {
    return null;
  }
}

function isValidTheme(theme: unknown): theme is ConnPanelTheme {
  if (!theme || typeof theme !== "object") return false;
  const obj = theme as { appearance?: unknown; vars?: unknown };
  return (
    (obj.appearance === "light" || obj.appearance === "dark") &&
    Boolean(obj.vars) &&
    typeof obj.vars === "object" &&
    !Array.isArray(obj.vars)
  );
}

function isValidContext(context: unknown): context is ConnPanelContext {
  if (!context || typeof context !== "object") return false;
  return typeof (context as { ownerKey?: unknown }).ownerKey === "string";
}

export function applyTheme(theme: ConnPanelTheme): void {
  if (typeof document === "undefined" || !isValidTheme(theme)) return;
  const root = document.documentElement;
  root.dataset.appearance = theme.appearance;
  root.classList.toggle("dark", theme.appearance === "dark");
  root.style.colorScheme = theme.appearance;
  for (const [rawKey, value] of Object.entries(theme.vars)) {
    if (typeof value !== "string") continue;
    const key = rawKey.startsWith("--") ? rawKey : `--${rawKey}`;
    root.style.setProperty(key, value);
  }
}

function parseRpcFailure(
  text: string,
  parsed: { ok?: boolean; error?: unknown; kind?: string } | null,
  fallback: string,
): HostBridgeRpcError {
  const rawErr = parsed?.error;
  let message = fallback;
  if (typeof rawErr === "string") {
    message = rawErr;
  } else if (rawErr && typeof rawErr === "object") {
    const obj = rawErr as Record<string, unknown>;
    if (typeof obj.detail === "string" && obj.detail.trim()) {
      message = obj.detail;
    } else if (typeof obj.message === "string" && obj.message.trim()) {
      message = obj.message;
    } else if (typeof obj.reason === "string" && obj.reason.trim()) {
      message = obj.reason;
    }
  } else if (text.trim()) {
    message = text.trim();
  }
  const err = new Error(message) as HostBridgeRpcError;
  err.kind =
    parsed?.kind === "rpc" ||
    parsed?.kind === "connection" ||
    parsed?.kind === "no_connection"
      ? parsed.kind
      : "http";
  err.details = rawErr;
  return err;
}

export async function connRpc<T = unknown>(
  bridge: ConnPanelBridgeConfig,
  method: string,
  payload: Record<string, unknown> = {},
): Promise<T> {
  const baseUrl = bridge.url.replace(/\/+$/, "");
  const res = await fetch(`${baseUrl}/conn/rpc`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${bridge.token}`,
    },
    body: JSON.stringify({ method, payload }),
  });
  const text = await res.text();
  let parsed: { ok?: boolean; result?: T; error?: unknown; kind?: string } | null = null;
  try {
    parsed = JSON.parse(text) as { ok?: boolean; result?: T; error?: unknown; kind?: string };
  } catch {
    parsed = null;
  }
  if (!res.ok || !parsed?.ok) {
    throw parseRpcFailure(text, parsed, `RPC ${method} failed (${res.status})`);
  }
  return parsed.result as T;
}

export async function connPullRequestDiffPage(
  bridge: ConnPanelBridgeConfig,
  reference: PullRequestRef,
  options?: { cursor?: string | null; path?: string | null; commit?: string | null },
): Promise<PullRequestDiffResult> {
  const baseUrl = bridge.url.replace(/\/+$/, "");
  const body: Record<string, unknown> = {
    projectId: reference.projectId,
    repository: reference.repository,
    number: reference.number,
  };
  if (reference.host) body.host = reference.host;
  if (reference.expectedAccountId) body.expectedAccountId = reference.expectedAccountId;
  if (reference.allowStale !== undefined && reference.allowStale !== null) {
    body.allowStale = reference.allowStale;
  }
  if (options?.cursor) body.cursor = options.cursor;
  if (options?.path) body.path = options.path;
  if (options?.commit) body.commit = options.commit;

  const res = await fetch(`${baseUrl}/conn/pull-requests/diff`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${bridge.token}`,
    },
    body: JSON.stringify(body),
  });
  const text = await res.text();
  let parsed: {
    ok?: boolean;
    result?: PullRequestDiffResult;
    error?: unknown;
    kind?: string;
  } | null = null;
  try {
    parsed = JSON.parse(text) as {
      ok?: boolean;
      result?: PullRequestDiffResult;
      error?: unknown;
      kind?: string;
    };
  } catch {
    parsed = null;
  }
  if (!res.ok || !parsed?.ok || !parsed.result) {
    throw parseRpcFailure(text, parsed, `PR diff request failed (${res.status})`);
  }
  return parsed.result;
}

export async function dispatchHostAction(
  bridge: ConnPanelBridgeConfig,
  action: Record<string, unknown>,
): Promise<void> {
  const baseUrl = bridge.url.replace(/\/+$/, "");
  const res = await fetch(`${baseUrl}/conn/host-action`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${bridge.token}`,
    },
    body: JSON.stringify(action),
  });
  if (!res.ok) {
    const text = await res.text();
    let message = `Host action failed (${res.status})`;
    try {
      const parsed = JSON.parse(text) as { error?: string };
      if (parsed.error) message = parsed.error;
    } catch {
      if (text.trim()) message = text.trim();
    }
    throw new Error(message);
  }
}

export function subscribeConnEvents(
  bridge: ConnPanelBridgeConfig,
  onEvent: (event: SseEvent) => void,
): () => void {
  const baseUrl = bridge.url.replace(/\/+$/, "");
  let stopped = false;
  let controller: AbortController | null = null;
  let activeReader: ReadableStreamDefaultReader<Uint8Array> | null = null;
  let retryDelayMs = 500;
  let retryTimer: ReturnType<typeof setTimeout> | null = null;

  const connect = async (): Promise<void> => {
    if (stopped) return;
    controller = new AbortController();
    let reader: ReadableStreamDefaultReader<Uint8Array> | null = null;
    try {
      const res = await fetch(`${baseUrl}/conn/events`, {
        method: "GET",
        headers: {
          Accept: "text/event-stream",
          Authorization: `Bearer ${bridge.token}`,
        },
        signal: controller.signal,
      });
      if (res.status === 401 || res.status === 403) {
        try {
          await res.body?.cancel();
        } catch {
          // Ignore cancel errors on terminal auth failure.
        }
        stopped = true;
        return;
      }
      if (!res.ok || !res.body) {
        throw new Error(`SSE failed (${res.status})`);
      }
      retryDelayMs = 500;
      reader = res.body.getReader();
      activeReader = reader;
      const decoder = new TextDecoder();
      let buffer = "";
      let eventName = "message";
      let dataLines: string[] = [];

      const flush = (): void => {
        if (dataLines.length === 0) {
          eventName = "message";
          return;
        }
        const raw = dataLines.join("\n");
        let parsed: unknown = raw;
        try {
          parsed = JSON.parse(raw);
        } catch {
          // Keep raw string when payload is not JSON.
        }
        onEvent({ event: eventName, data: parsed });
        eventName = "message";
        dataLines = [];
      };

      while (!stopped) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        let newline = buffer.indexOf("\n");
        while (newline >= 0) {
          const line = buffer.slice(0, newline).replace(/\r$/, "");
          buffer = buffer.slice(newline + 1);
          if (line === "") {
            flush();
          } else if (line.startsWith(":")) {
            // Keepalive comment
          } else if (line.startsWith("event:")) {
            eventName = line.slice(6).trim();
          } else if (line.startsWith("data:")) {
            dataLines.push(line.slice(5).trimStart());
          }
          newline = buffer.indexOf("\n");
        }
      }
    } catch {
      // Reconnect below unless stopped.
    } finally {
      if (activeReader === reader) {
        activeReader = null;
      }
      if (reader) {
        try {
          await reader.cancel();
        } catch {
          // Ignore cancel errors during teardown.
        }
        try {
          reader.releaseLock();
        } catch {
          // Ignore lock release errors during teardown.
        }
      }
    }
    if (!stopped) {
      retryTimer = setTimeout(() => {
        void connect();
      }, retryDelayMs);
      retryDelayMs = Math.min(retryDelayMs * 2, 10_000);
    }
  };

  void connect();

  return () => {
    stopped = true;
    if (retryTimer !== null) {
      clearTimeout(retryTimer);
      retryTimer = null;
    }
    controller?.abort();
    const readerToCancel = activeReader;
    activeReader = null;
    if (readerToCancel) {
      void readerToCancel.cancel().catch(() => {});
    }
  };
}

export interface HostBootstrapCallbacks {
  onBridge: (bridge: ConnPanelBridgeConfig) => void;
  onContext: (context: ConnPanelContext) => void;
  tools: () => WebMcpTool[];
}

export function bootstrapConnPanel(callbacks: HostBootstrapCallbacks): () => void {
  const params = new URLSearchParams(window.location.search);
  const bridgeUrl = params.get("bridge");
  const bridgeToken = params.get("token");
  const queryBridge = bridgeUrl
    ? normalizeTrustedBridgeConfig({ url: bridgeUrl, token: bridgeToken ?? "" })
    : null;
  if (queryBridge) {
    callbacks.onBridge(queryBridge);
  }
  const ownerKey = params.get("ownerKey");
  if (ownerKey) {
    callbacks.onContext({
      ownerKey,
      threadId: params.get("threadId"),
      projectId: params.get("projectId"),
      workspaceRoot: params.get("workspaceRoot"),
    });
  }

  const executeTool = async (
    toolName: string,
    args: unknown,
    client?: Parameters<WebMcpTool["execute"]>[1],
  ): Promise<unknown> => {
    const tool = callbacks.tools().find((t) => t.name === toolName);
    if (!tool) {
      throw new Error(`Unknown tool: ${toolName}`);
    }
    const input =
      args && typeof args === "object" && !Array.isArray(args)
        ? (args as Record<string, unknown>)
        : {};
    return await tool.execute(input, client);
  };

  const api = {
    setBridge(bridge: ConnPanelBridgeConfig) {
      const normalized = normalizeTrustedBridgeConfig(bridge);
      if (!normalized) return;
      callbacks.onBridge(normalized);
    },
    setTheme(theme: ConnPanelTheme) {
      if (!isValidTheme(theme)) return;
      applyTheme(theme);
    },
    setContext(context: ConnPanelContext) {
      if (!isValidContext(context)) return;
      callbacks.onContext(context);
    },
    handleToolCall: (toolName: string, args: unknown) => executeTool(toolName, args),
  };
  window.__connPanel = api;

  const pending = window.__connPanelPending;
  if (Array.isArray(pending) && pending.length > 0) {
    window.__connPanelPending = [];
    for (const item of pending) {
      if (!item || typeof item !== "object") continue;
      if (item.type === "bridge") api.setBridge(item.payload);
      else if (item.type === "theme") api.setTheme(item.payload);
      else if (item.type === "context") api.setContext(item.payload);
    }
  }

  let registerController: AbortController | null = null;
  const modelContext = typeof navigator !== "undefined" ? navigator.modelContext : undefined;
  if (modelContext) {
    const wrappedTools: WebMcpTool[] = callbacks.tools().map((tool) => ({
      name: tool.name,
      description: tool.description,
      inputSchema: tool.inputSchema,
      ...(tool.annotations ? { annotations: tool.annotations } : {}),
      execute: (input, client) => executeTool(tool.name, input, client),
    }));
    let provided = false;
    if (typeof modelContext.provideContext === "function") {
      try {
        modelContext.provideContext({ tools: wrappedTools });
        provided = true;
      } catch {
        // Fall through to registerTool or keep window.__connPanel fallback active.
      }
    }
    if (!provided && typeof modelContext.registerTool === "function") {
      registerController = new AbortController();
      for (const tool of wrappedTools) {
        try {
          modelContext.registerTool(tool, { signal: registerController.signal });
        } catch {
          // Keep window.__connPanel fallback active when WebMCP rejects registration.
        }
      }
    }
  }

  return () => {
    registerController?.abort();
  };
}
