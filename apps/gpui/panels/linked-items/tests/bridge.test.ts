import { afterEach, describe, expect, test } from "bun:test";
import {
  bootstrapConnPanel,
  normalizeTrustedBridgeConfig,
  subscribeConnEvents,
} from "../src/bridge";
import type { ConnPanelBridgeConfig, ConnPanelContext, WebMcpTool } from "../src/types";

const originalWindow = (globalThis as Record<string, unknown>).window;
const originalNavigator = (globalThis as Record<string, unknown>).navigator;
const originalFetch = globalThis.fetch;

afterEach(() => {
  if (originalWindow === undefined) {
    delete (globalThis as Record<string, unknown>).window;
  } else {
    (globalThis as Record<string, unknown>).window = originalWindow;
  }
  if (originalNavigator === undefined) {
    delete (globalThis as Record<string, unknown>).navigator;
  } else {
    (globalThis as Record<string, unknown>).navigator = originalNavigator;
  }
  globalThis.fetch = originalFetch;
});

describe("linked-items bridge", () => {
  test("validates bridge URLs as loopback or same-origin and strips trailing slashes", () => {
    (globalThis as Record<string, unknown>).window = {
      location: { origin: "http://127.0.0.1:4173", search: "", pathname: "/" },
    };

    expect(
      normalizeTrustedBridgeConfig({ url: "http://127.0.0.1:9999///", token: "abc" }),
    ).toEqual({ url: "http://127.0.0.1:9999", token: "abc" });
    expect(
      normalizeTrustedBridgeConfig({ url: "http://localhost:8080/base/", token: "t" }),
    ).toEqual({ url: "http://localhost:8080/base", token: "t" });
    expect(
      normalizeTrustedBridgeConfig({ url: "http://[::1]:4321/", token: "v6" }),
    ).toEqual({ url: "http://[::1]:4321", token: "v6" });

    // Remote non-loopback origin, userinfo, query params, and non-http schemes must be rejected.
    expect(
      normalizeTrustedBridgeConfig({ url: "https://evil.example.com", token: "leak" }),
    ).toBeNull();
    expect(
      normalizeTrustedBridgeConfig({ url: "http://user:pass@127.0.0.1:9999", token: "x" }),
    ).toBeNull();
    expect(
      normalizeTrustedBridgeConfig({ url: "http://127.0.0.1:9999/?x=1", token: "x" }),
    ).toBeNull();
    expect(
      normalizeTrustedBridgeConfig({ url: "javascript:alert(1)", token: "x" }),
    ).toBeNull();
  });

  test("drains __connPanelPending, isolates WebMCP provideContext errors, and waits for cold context", async () => {
    const bridges: ConnPanelBridgeConfig[] = [];
    const contexts: ConnPanelContext[] = [];
    const fakeWindow: Record<string, unknown> = {
      location: {
        origin: "http://127.0.0.1:4000",
        pathname: "/panels/linked-items-addon/dist/index.html",
        search: "?bridge=http%3A%2F%2F127.0.0.1%3A4000%2F&token=secret",
      },
      __connPanelPending: [
        { type: "bridge", payload: { url: "https://attacker.example", token: "bad" } },
        { type: "context", payload: { ownerKey: "env:t1", threadId: "t1", projectId: "p1", workspaceRoot: "/repo" } },
      ],
    };
    (globalThis as Record<string, unknown>).window = fakeWindow;
    (globalThis as Record<string, unknown>).navigator = {
      modelContext: {
        provideContext: () => {
          throw new Error("WebMCP registration rejected");
        },
      },
    };

    const tools: WebMcpTool[] = [
      {
        name: "ping",
        description: "Ping",
        inputSchema: { type: "object", properties: {} },
        execute: () => ({ ok: true, count: contexts.length }),
      },
    ];

    const cleanup = bootstrapConnPanel({
      onBridge: (b) => bridges.push(b),
      onContext: (c) => contexts.push(c),
      tools: () => tools,
    });

    expect(bridges).toEqual([{ url: "http://127.0.0.1:4000", token: "secret" }]);
    expect(contexts).toHaveLength(1);
    expect(contexts[0]?.threadId).toBe("t1");
    expect(fakeWindow.__connPanelPending).toEqual([]);

    const api = fakeWindow.__connPanel as {
      handleToolCall: (tool: string, args: unknown) => Promise<unknown>;
    };
    expect(await api.handleToolCall("ping", {})).toEqual({ ok: true, count: 1 });
    cleanup();
  });

  test("cold-boot handleToolCall awaits delayed setContext and falls back to registerTool", async () => {
    let deliveredContext: ConnPanelContext | null = null;
    const registered: string[] = [];
    const fakeWindow: Record<string, unknown> = {
      location: {
        origin: "http://127.0.0.1:4000",
        pathname: "/panels/linked-items-addon/dist/index.html",
        search: "?bridge=http%3A%2F%2F127.0.0.1%3A4000&token=secret",
      },
    };
    (globalThis as Record<string, unknown>).window = fakeWindow;
    (globalThis as Record<string, unknown>).navigator = {
      modelContext: {
        provideContext: () => {
          throw new Error("provideContext unsupported");
        },
        registerTool: (tool: WebMcpTool) => {
          registered.push(tool.name);
        },
      },
    };

    const cleanup = bootstrapConnPanel({
      onBridge: () => {},
      onContext: (ctx) => {
        deliveredContext = ctx;
      },
      hasContext: () => deliveredContext !== null,
      tools: () => [
        {
          name: "check_ctx",
          description: "Check ctx",
          inputSchema: { type: "object", properties: {} },
          execute: () => ({ threadId: deliveredContext?.threadId ?? null }),
        },
      ],
    });

    expect(registered).toEqual(["check_ctx"]);
    const api = fakeWindow.__connPanel as {
      setContext: (ctx: ConnPanelContext) => void;
      handleToolCall: (tool: string, args: unknown) => Promise<unknown>;
    };

    let resolved = false;
    const pendingCall = api.handleToolCall("check_ctx", {}).then((res) => {
      resolved = true;
      return res;
    });
    await new Promise((r) => setTimeout(r, 15));
    expect(resolved).toBe(false);

    api.setContext({
      ownerKey: "env:t-cold",
      threadId: "t-cold",
      projectId: "p-cold",
      workspaceRoot: "/repo",
    });
    expect(await pendingCall).toEqual({ threadId: "t-cold" });
    cleanup();
  });

  test("subscribes to SSE, parses events, stops on 401/403, and cancels reader on cleanup", async () => {
    const encoder = new TextEncoder();
    let cancelled = false;
    let calls = 0;

    globalThis.fetch = (async () => {
      calls += 1;
      if (calls === 1) {
        const stream = new ReadableStream<Uint8Array>({
          start(controller) {
            controller.enqueue(
              encoder.encode(
                ": keepalive\n\nevent: orchestration.shell\ndata: {\"kind\":\"thread.updated\"}\n\n",
              ),
            );
          },
          cancel() {
            cancelled = true;
          },
        });
        return new Response(stream, { status: 200 });
      }
      return new Response("unauthorized", { status: 401 });
    }) as unknown as typeof fetch;

    const received: Array<{ event: string; data: unknown }> = [];
    const stop = subscribeConnEvents(
      { url: "http://127.0.0.1:4000/", token: "tok" },
      (ev) => received.push(ev),
      { initialRetryDelayMs: 5 },
    );

    await new Promise((resolve) => setTimeout(resolve, 25));
    expect(received).toEqual([
      { event: "orchestration.shell", data: { kind: "thread.updated" } },
    ]);
    stop();
    await new Promise((resolve) => setTimeout(resolve, 15));
    expect(cancelled).toBe(true);

    // Terminal 401 must not retry endlessly.
    const stopAuth = subscribeConnEvents(
      { url: "http://127.0.0.1:4000", token: "bad" },
      () => {},
      { initialRetryDelayMs: 5 },
    );
    await new Promise((resolve) => setTimeout(resolve, 40));
    expect(calls).toBe(2);
    stopAuth();
  });
});
