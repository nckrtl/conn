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

export async function orbitGatewayGet<T = unknown>(
  bridge: ConnPanelBridgeConfig,
  url: string,
): Promise<{ status: number; body: T | null; error: string | null }> {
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
    return { status: res.status, body: null, error: `Bridge error (${res.status})` };
  }
  const reply = (await res.json()) as {
    error?: string | null;
    status: number;
    body: string;
  };
  if (reply.error) {
    return { status: reply.status || 0, body: null, error: reply.error };
  }
  let parsed: T | null = null;
  try {
    parsed = JSON.parse(reply.body) as T;
  } catch {
    parsed = null;
  }
  if (reply.status < 200 || reply.status >= 300) {
    const errObj = parsed as { message?: string; error?: string } | null;
    return {
      status: reply.status,
      body: parsed,
      error: errObj?.message || errObj?.error || `Orbit Gateway returned ${reply.status}`,
    };
  }
  return { status: reply.status, body: parsed, error: null };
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
      if (!res.ok || !res.body) throw new Error(`SSE failed (${res.status})`);
      retryDelayMs = 500;
      const reader = res.body.getReader();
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
  };
}

export function bootstrapConnPanel(callbacks: {
  onBridge: (bridge: ConnPanelBridgeConfig) => void;
  onContext: (context: ConnPanelContext) => void;
  tools: () => WebMcpTool[];
}): void {
  const params = new URLSearchParams(window.location.search);
  const bridgeUrl = params.get("bridge");
  const bridgeToken = params.get("token");
  if (bridgeUrl) {
    callbacks.onBridge({ url: bridgeUrl, token: bridgeToken ?? "" });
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
      callbacks.onBridge(bridge);
    },
    setTheme(theme: ConnPanelTheme) {
      applyTheme(theme);
    },
    setContext(context: ConnPanelContext) {
      callbacks.onContext(context);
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
    navigator.modelContext.provideContext({ tools: callbacks.tools() });
  }
}
