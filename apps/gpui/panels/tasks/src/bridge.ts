import type {
  ConnPanelBridgeConfig,
  ConnPanelContext,
  ConnPanelTheme,
  WebMcpTool,
} from "@/types";

export interface SseEvent {
  event: string;
  data: unknown;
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
    const host = parsed.hostname.toLowerCase();
    const isLoopback = host === "127.0.0.1" || host === "localhost" || host === "::1" || host === "[::1]";
    const sameOrigin =
      typeof window !== "undefined" &&
      window.location?.origin &&
      window.location.origin !== "null" &&
      parsed.origin === window.location.origin;
    if (!isLoopback && !sameOrigin) return null;
    const normalizedPath = parsed.pathname.replace(/\/+$/, "");
    const normalizedUrl = `${parsed.origin}${normalizedPath}`;
    const token = typeof obj.token === "string" ? obj.token : "";
    return { url: normalizedUrl, token };
  } catch {
    return null;
  }
}

export function applyTheme(theme: ConnPanelTheme): void {
  const root = document.documentElement;
  root.dataset.appearance = theme.appearance;
  root.classList.toggle("dark", theme.appearance === "dark");
  root.style.colorScheme = theme.appearance;
  for (const [rawKey, value] of Object.entries(theme.vars)) {
    const key = rawKey.startsWith("--") ? rawKey : `--${rawKey}`;
    root.style.setProperty(key, value);
  }
}

export function extractOrbitErrorMessage(parsed: unknown, status: number): string {
  if (parsed && typeof parsed === "object") {
    const obj = parsed as { message?: unknown; error?: unknown };
    if (typeof obj.message === "string" && obj.message.trim()) {
      return obj.message;
    }
    if (typeof obj.error === "string" && obj.error.trim()) {
      return obj.error;
    }
    if (obj.error && typeof obj.error === "object") {
      const nested = obj.error as { message?: unknown; code?: unknown };
      if (typeof nested.message === "string" && nested.message.trim()) {
        return nested.message;
      }
      if (typeof nested.code === "string" && nested.code.trim()) {
        return nested.code;
      }
    }
  }
  return `Orbit Gateway returned ${status}`;
}

/** The Gateway error envelope's `error.code`, such as `peer.identity_unknown`, or `null`. */
export function extractOrbitErrorCode(parsed: unknown): string | null {
  if (!parsed || typeof parsed !== "object") return null;
  const error = (parsed as { error?: unknown }).error;
  if (!error || typeof error !== "object") return null;
  const code = (error as { code?: unknown }).code;
  return typeof code === "string" && code.trim() ? code : null;
}

export interface OrbitGatewayResult<T> {
  status: number;
  body: T | null;
  error: string | null;
  /** The Gateway error code of a failed answer, when it sent one. */
  code: string | null;
}

export async function orbitGatewayGet<T = unknown>(
  bridge: ConnPanelBridgeConfig,
  url: string,
): Promise<OrbitGatewayResult<T>> {
  const res = await fetch(`${bridge.url}/api/send`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${bridge.token}`,
    },
    body: JSON.stringify({
      method: "GET",
      url,
      headers: [{ name: "Accept", value: "application/json" }],
      body: null,
    }),
  });
  if (!res.ok) {
    return { status: res.status, body: null, error: `Bridge error (${res.status})`, code: null };
  }
  const reply = (await res.json()) as {
    error?: string | null;
    status: number;
    body: string;
  };
  if (reply.error) {
    return { status: reply.status || 0, body: null, error: reply.error, code: null };
  }
  let parsed: T | null = null;
  try {
    parsed = JSON.parse(reply.body) as T;
  } catch {
    parsed = null;
  }
  if (reply.status < 200 || reply.status >= 300) {
    return {
      status: reply.status,
      body: parsed,
      error: extractOrbitErrorMessage(parsed, reply.status),
      code: extractOrbitErrorCode(parsed),
    };
  }
  return { status: reply.status, body: parsed, error: null, code: null };
}

export async function dispatchHostAction(
  bridge: ConnPanelBridgeConfig,
  action: Record<string, unknown>,
): Promise<void> {
  const res = await fetch(`${bridge.url}/conn/host-action`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${bridge.token}`,
    },
    body: JSON.stringify(action),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(text || `Host action failed (${res.status})`);
  }
}

export function subscribeConnEvents(
  bridge: ConnPanelBridgeConfig,
  onEvent: (event: SseEvent) => void,
): () => void {
  let stopped = false;
  let controller: AbortController | null = null;
  let activeReader: ReadableStreamDefaultReader<Uint8Array> | null = null;
  let retryDelayMs = 500;
  let retryTimer: ReturnType<typeof setTimeout> | null = null;

  const connect = async (): Promise<void> => {
    if (stopped) return;
    controller = new AbortController();
    try {
      const res = await fetch(`${bridge.url}/conn/events`, {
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
          // ignore
        }
        stopped = true;
        return;
      }
      if (!res.ok || !res.body) throw new Error(`SSE failed (${res.status})`);
      retryDelayMs = 500;
      const reader = res.body.getReader();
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
          // keep raw
        }
        onEvent({ event: eventName, data: parsed });
        eventName = "message";
        dataLines = [];
      };

      try {
        while (!stopped) {
          const { done, value } = await reader.read();
          if (done) break;
          buffer += decoder.decode(value, { stream: true });
          let nl = buffer.indexOf("\n");
          while (nl >= 0) {
            const line = buffer.slice(0, nl).replace(/\r$/, "");
            buffer = buffer.slice(nl + 1);
            if (line === "") flush();
            else if (line.startsWith(":")) {
              // keepalive
            } else if (line.startsWith("event:")) eventName = line.slice(6).trim();
            else if (line.startsWith("data:")) dataLines.push(line.slice(5).trimStart());
            nl = buffer.indexOf("\n");
          }
        }
      } finally {
        if (activeReader === reader) activeReader = null;
        try {
          await reader.cancel();
        } catch {
          // ignore
        }
        try {
          reader.releaseLock();
        } catch {
          // ignore
        }
      }
    } catch {
      // retry below
    }
    if (!stopped) {
      retryTimer = setTimeout(() => void connect(), retryDelayMs);
      retryDelayMs = Math.min(retryDelayMs * 2, 10_000);
    }
  };

  void connect();

  return () => {
    stopped = true;
    if (retryTimer !== null) clearTimeout(retryTimer);
    controller?.abort();
    const readerToCancel = activeReader;
    activeReader = null;
    if (readerToCancel) {
      void readerToCancel.cancel().catch(() => {});
    }
  };
}

export function bootstrapConnPanel(callbacks: {
  onBridge: (bridge: ConnPanelBridgeConfig) => void;
  onContext: (context: ConnPanelContext) => void;
  tools: () => WebMcpTool[];
}): void {
  const deliverBridge = (raw: unknown): void => {
    const normalized = normalizeTrustedBridgeConfig(raw);
    if (normalized) callbacks.onBridge(normalized);
  };

  const params = new URLSearchParams(window.location.search);
  const bridgeUrl = params.get("bridge");
  const bridgeToken = params.get("token");
  if (bridgeUrl) {
    deliverBridge({ url: bridgeUrl, token: bridgeToken ?? "" });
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

  const api = {
    setBridge(bridge: ConnPanelBridgeConfig) {
      deliverBridge(bridge);
    },
    setTheme(theme: ConnPanelTheme) {
      if (theme && typeof theme === "object" && theme.vars && typeof theme.vars === "object") {
        applyTheme(theme);
      }
    },
    setContext(context: ConnPanelContext) {
      if (context && typeof context === "object") {
        callbacks.onContext(context);
      }
    },
    async handleToolCall(toolName: string, args: unknown) {
      const tool = callbacks.tools().find((t) => t.name === toolName);
      if (!tool) throw new Error(`Unknown tool: ${toolName}`);
      const input =
        args && typeof args === "object" && !Array.isArray(args)
          ? (args as Record<string, unknown>)
          : {};
      return await tool.execute(input);
    },
  };
  window.__connPanel = api;

  const pending = window.__connPanelPending;
  if (Array.isArray(pending) && pending.length > 0) {
    window.__connPanelPending = [];
    for (const item of pending) {
      if (item.type === "bridge") api.setBridge(item.payload);
      else if (item.type === "theme") api.setTheme(item.payload);
      else if (item.type === "context") api.setContext(item.payload);
    }
  }

  if (navigator.modelContext?.provideContext) {
    try {
      navigator.modelContext.provideContext({ tools: callbacks.tools() });
    } catch {
      // Keep window.__connPanel.handleToolCall fallback active even if provideContext throws.
    }
  }
}
