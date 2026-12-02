import { useMcpPanelStore } from "@/store";
import {
  AGENT_TOOLS,
  type ConnPanelApi,
  type ConnPanelTheme,
  type ConnPanelToolError,
} from "@/types";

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

/**
 * The manifest's agent tools. Each maps to one host action (`agentConnect` / `agentCall`), runs
 * once, shows its outcome in the panel, and resolves to the host's `result.agent`.
 */
export function handleToolCall(
  tool: string,
  args: unknown,
  store = useMcpPanelStore,
): Promise<unknown> {
  if (tool === "connect_server") return store.getState().agentConnect(args);
  if (tool === "assign_legacy_servers") return store.getState().assignLegacy(args);
  if (tool === "call_tool") return store.getState().agentCall(args);
  return Promise.reject(
    new Error(`Unknown tool: ${tool}. The MCP Client panel offers ${AGENT_TOOLS.join(", ")}.`),
  );
}

/** Longest native tool error message shown; longer text is cut. */
const TOOL_ERROR_CHARS = 500;

/** A valid native tool error, or `null` for anything malformed or unknown. */
export function readToolError(report: unknown): ConnPanelToolError | null {
  if (typeof report !== "object" || report === null || Array.isArray(report)) return null;
  const { tool, message } = report as Record<string, unknown>;
  const known = AGENT_TOOLS.find((name) => name === tool);
  if (!known || typeof message !== "string" || message.trim() === "") return null;
  return { tool: known, message: message.trim().slice(0, TOOL_ERROR_CHARS) };
}

/** Registers `window.__connPanel` and drains calls the host queued before this script ran. */
export function bootstrapConnPanel(store = useMcpPanelStore): ConnPanelApi {
  const params = new URLSearchParams(window.location.search);
  const bridgeUrl = params.get("bridge");
  if (bridgeUrl) {
    store.getState().setBridge({ url: bridgeUrl, token: params.get("token") ?? "" });
  }
  const ownerKey = params.get("ownerKey");
  if (ownerKey) {
    store.getState().setContext({
      ownerKey,
      threadId: params.get("threadId"),
      projectId: params.get("projectId"),
      workspaceRoot: params.get("workspaceRoot"),
    });
  }

  const api: ConnPanelApi = {
    setContext: (context) => store.getState().setContext(context),
    setTheme: (theme) => applyTheme(theme),
    setBridge: (bridge) => store.getState().setBridge(bridge),
    handleToolCall: (tool, args) => handleToolCall(tool, args, store),
    reportToolError: (report) => {
      const valid = readToolError(report);
      if (valid) store.getState().reportToolError(valid);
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
      else if (item.type === "toolError") api.reportToolError(item.payload);
    }
  }

  // Standalone development only: the fixture never ships in a production build.
  if (import.meta.env?.DEV && params.get("fixture") === "1" && !store.getState().host) {
    void import("@/fixture").then(({ createFixtureHost }) => {
      if (store.getState().host) return;
      store.getState().useHost(createFixtureHost());
      if (!store.getState().context) {
        store.getState().setContext({ ownerKey: "fixture", projectId: "fixture" });
      }
    });
  }
  return api;
}
