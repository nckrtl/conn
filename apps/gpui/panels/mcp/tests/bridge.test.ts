import { afterEach, describe, expect, test } from "bun:test";
import { act, createElement } from "react";
import { Window } from "happy-dom";
import { Edit } from "../src/components/Server";

import { bootstrapConnPanel, handleToolCall } from "../src/bridge";
import { createBridgeHost, MCP_BRIDGE_ROUTE } from "../src/host";
import { argumentsFromFields, fieldsFromSchema } from "../src/schema";
import {
  blockedReason,
  createMcpPanelStore,
  selectedToolOf,
  type McpPanelState,
} from "../src/store";

type Body = Record<string, unknown> & { action: string; projectKey: string };
type Reply = { status?: number; body: unknown };
type Request = { url: string; auth: string | null; body: Body; reply: (r: Reply) => void };

const BRIDGE = { url: "http://127.0.0.1:41234", token: "bridge-token" };

/** A fake `/mcp` route: answers from `auto`, or holds a request until the test replies. */
function fakeHost(auto: Partial<Record<string, (body: Body) => Reply>> = {}) {
  const requests: Request[] = [];
  const waiters: { match: (r: Request) => boolean; resolve: (r: Request) => void }[] = [];
  const impl = ((input: string | URL | globalThis.Request, init?: RequestInit) =>
    new Promise<Response>((resolve) => {
      const body = JSON.parse(String(init?.body)) as Body;
      const request: Request = {
        url: String(input),
        auth: new Headers(init?.headers).get("authorization"),
        body,
        reply: (r) =>
          resolve(
            new Response(typeof r.body === "string" ? r.body : JSON.stringify(r.body), {
              status: r.status ?? 200,
            }),
          ),
      };
      requests.push(request);
      const handler = auto[body.action];
      if (handler) request.reply(handler(body));
      for (const waiter of waiters.splice(0)) {
        if (waiter.match(request)) waiter.resolve(request);
        else waiters.push(waiter);
      }
    })) as typeof fetch;
  return {
    impl,
    requests,
    actions: () => requests.map((r) => `${r.body.action}@${r.body.projectKey}`),
    next(action: string, projectKey?: string) {
      const match = (r: Request) =>
        r.body.action === action && (projectKey === undefined || r.body.projectKey === projectKey);
      const seen = requests.find((r) => match(r) && !handled.has(r));
      if (seen) {
        handled.add(seen);
        return Promise.resolve(seen);
      }
      return new Promise<Request>((resolve) =>
        waiters.push({
          match,
          resolve: (r) => {
            handled.add(r);
            resolve(r);
          },
        }),
      );
    },
  };
}
const handled = new Set<unknown>();

const ok = (result: unknown, durationMs = 5): Reply => ({
  body: { error: null, result, durationMs },
});

const SERVERS = (projectKey: string) => ({
  servers: [
    {
      id: `${projectKey}-a`,
      label: `A of ${projectKey}`,
      transport: "http",
      url: "https://mcp.test/",
      headerNames: ["Authorization"],
      envNames: [],
      selected: false,
      connected: false,
    },
    {
      id: `${projectKey}-b`,
      label: "B",
      transport: "stdio",
      command: "npx b",
      headerNames: [],
      envNames: ["TOKEN"],
      selected: true,
      connected: false,
    },
  ],
});

const TOOLS = [
  {
    name: "add",
    inputSchema: { type: "object", properties: { a: { type: "integer" } }, required: ["a"] },
  },
];
const INFO = { name: "srv", version: "1.0.0" };

function until(
  store: ReturnType<typeof createMcpPanelStore>,
  check: (s: McpPanelState) => boolean,
) {
  if (check(store.getState())) return Promise.resolve(store.getState());
  return new Promise<McpPanelState>((resolve) => {
    const stop = store.subscribe((s) => {
      if (check(s)) {
        stop();
        resolve(s);
      }
    });
  });
}

function withFetch(impl: typeof fetch) {
  const original = globalThis.fetch;
  globalThis.fetch = impl;
  return { [Symbol.dispose]: () => void (globalThis.fetch = original) };
}

describe("bridge host adapter", () => {
  test("every action POSTs {action, projectKey, ...} to /mcp with the bearer token and unwraps the envelope", async () => {
    const fake = fakeHost({
      servers: () => ok(SERVERS("p1")),
      connect: (b) => ok({ serverId: b.serverId, info: INFO, tools: TOOLS, toolsError: null }, 12),
      tools: () => ok({ tools: TOOLS }),
      call: () => ok({ content: [{ type: "text", text: "3" }] }, 7),
      disconnect: () => ok({ disconnected: true }),
      agentConnect: () =>
        ok({ serverId: "p1-b", agent: { server: "B", tools: [{ name: "add" }] } }),
      agentCall: () =>
        ok({
          serverId: "p1-b",
          params: { name: "add", arguments: { a: 1 } },
          result: { content: [] },
          agent: { isError: false },
        }),
    });
    const host = createBridgeHost({ ...BRIDGE, url: `${BRIDGE.url}/` }, fake.impl);

    const servers = await host.servers("p1");
    expect(
      servers.value.map((s) => [s.id, s.label, s.headerNames, s.envNames, s.selected]),
    ).toEqual([
      ["p1-a", "A of p1", ["Authorization"], [], false],
      ["p1-b", "B", [], ["TOKEN"], true],
    ]);
    const connected = await host.connect("p1", "p1-b", "/work");
    expect(connected).toEqual({
      value: { serverId: "p1-b", info: INFO, tools: TOOLS, toolsError: null },
      durationMs: 12,
    });
    expect((await host.tools("p1", "p1-b")).value).toEqual(TOOLS);
    expect(await host.call("p1", "p1-b", "add", { a: 1 })).toEqual({
      value: { content: [{ type: "text", text: "3" }] },
      durationMs: 7,
    });
    expect((await host.disconnect("p1", "p1-b")).value).toEqual({ disconnected: true });
    expect((await host.agentConnect("p1", { server: "B" })).value.agent).toEqual({
      server: "B",
      tools: [{ name: "add" }],
    });
    expect((await host.agentCall("p1", { tool: "add", arguments: { a: 1 } })).value.params).toEqual(
      {
        name: "add",
        arguments: { a: 1 },
      },
    );

    expect(fake.requests.every((r) => r.url === `${BRIDGE.url}${MCP_BRIDGE_ROUTE}`)).toBe(true);
    expect(fake.requests.every((r) => r.auth === `Bearer ${BRIDGE.token}`)).toBe(true);
    expect(fake.requests.map((r) => r.body)).toEqual([
      { action: "servers", projectKey: "p1" },
      { action: "connect", projectKey: "p1", serverId: "p1-b", workspaceRoot: "/work" },
      { action: "tools", projectKey: "p1", serverId: "p1-b" },
      { action: "call", projectKey: "p1", serverId: "p1-b", tool: "add", arguments: { a: 1 } },
      { action: "disconnect", projectKey: "p1", serverId: "p1-b" },
      { action: "agentConnect", projectKey: "p1", server: "B" },
      { action: "agentCall", projectKey: "p1", tool: "add", arguments: { a: 1 } },
    ]);
  });

  test("envelope errors and HTTP errors reject with the host's message", async () => {
    const fake = fakeHost({
      servers: () => ({ status: 403, body: { error: "mcp.servers is not granted" } }),
      connect: () => ({ body: { error: "spawn npx ENOENT", result: null, durationMs: 3 } }),
      tools: () => ({ status: 500, body: "" }),
      call: () => ({ body: "not json" }),
    });
    const host = createBridgeHost(BRIDGE, fake.impl);
    await expect(host.servers("p")).rejects.toThrow("mcp.servers is not granted");
    await expect(host.connect("p", "s")).rejects.toThrow("spawn npx ENOENT");
    await expect(host.tools("p", "s")).rejects.toThrow("Host error (500)");
    await expect(host.call("p", "s", "t", {})).rejects.toThrow(
      'The host sent a "call" answer that is not JSON.',
    );
    const down = createBridgeHost(BRIDGE, (() =>
      Promise.reject(new TypeError("Failed to fetch"))) as unknown as typeof fetch);
    await expect(down.servers("p")).rejects.toThrow(
      "Could not reach the Conn host: Failed to fetch",
    );
  });
});

describe("panel store", () => {
  test("nothing is sent until bridge and thread context are both set, in either order, keyed by projectId", async () => {
    for (const order of ["bridge-first", "context-first"] as const) {
      const fake = fakeHost({ servers: (b) => ok(SERVERS(b.projectKey)) });
      using _fetch = withFetch(fake.impl);
      const store = createMcpPanelStore();
      if (order === "bridge-first") {
        store.getState().setBridge(BRIDGE);
        // No thread context yet: nothing is sent.
        expect(store.getState().servers.status).toBe("idle");
        expect(fake.requests).toEqual([]);
        store.getState().setContext({ ownerKey: "env:thread-1", projectId: "proj-1" });
      } else {
        store.getState().setContext({ ownerKey: "env:thread-1", projectId: "proj-1" });
        expect(fake.requests).toEqual([]);
        store.getState().setBridge(BRIDGE);
      }
      const state = await until(store, (s) => s.servers.status === "ready");
      expect(fake.actions()).toEqual(["servers@proj-1"]);
      expect(state.selectedServerId).toBe("proj-1-b");
    }
  });

  test("connect, tools and call run only on explicit actions; the call body is what the form says", async () => {
    const connected = new Set<string>();
    const fake = fakeHost({
      servers: (b) =>
        ok({
          servers: SERVERS(b.projectKey).servers.map((x) => ({
            ...x,
            connected: connected.has(x.id),
          })),
        }),
      connect: (b) => {
        connected.add(b.serverId as string);
        return ok({ serverId: b.serverId, info: INFO, tools: TOOLS, toolsError: null }, 9);
      },
      call: () => ok({ content: [{ type: "text", text: "ok" }], structuredContent: { n: 4 } }, 3),
    });
    using _fetch = withFetch(fake.impl);
    const store = createMcpPanelStore();
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/w" });
    store.getState().setBridge(BRIDGE);
    await until(store, (s) => s.servers.status === "ready");

    await store.getState().connect();
    let state = store.getState();
    expect(state.connection).toEqual({
      status: "connected",
      serverId: "p-b",
      info: INFO,
      durationMs: 9,
    });
    expect(state.tools.status === "ready" && state.tools.value.map((t) => t.name)).toEqual(["add"]);

    store.getState().selectTool("add");
    await store.getState().invoke();
    expect(store.getState().argumentError).toBe("a is required.");
    expect(fake.actions().filter((a) => a.startsWith("call"))).toEqual([]);

    store.getState().setFormValue("a", "4");
    await store.getState().invoke();
    state = store.getState();
    expect(state.invocation.status === "done" && state.invocation.result.structuredContent).toEqual(
      { n: 4 },
    );
    const bodies = fake.requests.map((r) => r.body);
    expect(bodies.find((b) => b.action === "connect")).toEqual({
      action: "connect",
      projectKey: "p",
      serverId: "p-b",
      workspaceRoot: "/w",
    });
    expect(bodies.filter((b) => b.action === "call")).toEqual([
      { action: "call", projectKey: "p", serverId: "p-b", tool: "add", arguments: { a: 4 } },
    ]);
  });

  test("a project switch drops the old project's late answers and reloads the new project's servers", async () => {
    const fake = fakeHost();
    using _fetch = withFetch(fake.impl);
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "o", projectId: "p1" });
    (await fake.next("servers", "p1")).reply(ok(SERVERS("p1")));
    await until(store, (s) => s.servers.status === "ready");

    const connecting = store.getState().connect();
    const connectRequest = await fake.next("connect", "p1");
    store.getState().setContext({ ownerKey: "o2", projectId: "p2" });
    connectRequest.reply(ok({ serverId: "p1-b", info: INFO, tools: TOOLS, toolsError: null }));
    await connecting;
    expect(store.getState().connection.status).toBe("disconnected");

    (await fake.next("servers", "p2")).reply(ok(SERVERS("p2")));
    const state = await until(store, (s) => s.servers.status === "ready");
    expect(state.selectedServerId).toBe("p2-b");
    expect(
      state.servers.status === "ready" && state.servers.value.every((s) => s.id.startsWith("p2-")),
    ).toBe(true);

    // Same project, other thread: nothing is reset or refetched.
    store.getState().setContext({ ownerKey: "o3", projectId: "p2" });
    expect(store.getState().servers.status).toBe("ready");
    expect(fake.actions()).toEqual(["servers@p1", "connect@p1", "servers@p2"]);
  });

  test("a remote server the host already holds shows as connected and loads its tools read-only", async () => {
    const fake = fakeHost({
      servers: () =>
        ok({
          servers: [
            { ...SERVERS("p").servers[1], selected: false, connected: true },
            { ...SERVERS("p").servers[0], selected: true, connected: true },
          ],
        }),
      tools: () => ok({ tools: TOOLS }),
    });
    using _fetch = withFetch(fake.impl);
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "o", projectId: "p" });
    const state = await until(store, (s) => s.tools.status === "ready");
    expect(state.connection).toEqual({
      status: "connected",
      serverId: "p-a",
      info: null,
      durationMs: null,
    });
    expect(fake.actions()).toEqual(["servers@p", "tools@p"]);
    // A stdio session runs in the folder it connected in, so it needs an explicit connect here.
    store.getState().selectServer("p-b");
    expect(store.getState().connection.status).toBe("disconnected");
    expect(fake.actions()).toEqual(["servers@p", "tools@p"]);
  });
});

describe("agent tools", () => {
  test("connect_server and call_tool each send one agent action, show it in the panel and return result.agent", async () => {
    const agentCallResult = {
      content: [{ type: "text", text: "5" }],
      structuredContent: { sum: 5 },
    };
    const fake = fakeHost({
      servers: (b) =>
        ok({
          servers: SERVERS(b.projectKey).servers.map((s) => ({ ...s, connected: s.id === "p-a" })),
        }),
      tools: () => ok({ tools: TOOLS }),
      agentConnect: () =>
        ok({ serverId: "p-a", agent: { server: "A of p", tools: [{ name: "add" }] } }),
      agentCall: () =>
        ok(
          {
            serverId: "p-a",
            params: { name: "add", arguments: { a: 5 } },
            result: agentCallResult,
            agent: {
              server: "A of p",
              tool: "add",
              isError: false,
              content: [{ type: "text", text: "5" }],
            },
          },
          8,
        ),
    });
    using _fetch = withFetch(fake.impl);
    const store = createMcpPanelStore();

    // The host may call a tool before it pushes bridge and project; the call waits, then runs once.
    const early = handleToolCall("connect_server", { server: "A of p" }, store);
    store.getState().setBridge(BRIDGE);
    expect(fake.requests).toEqual([]);
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/w" });
    expect(await early).toEqual({ server: "A of p", tools: [{ name: "add" }] });
    let state = await until(
      store,
      (s) => s.tools.status === "ready" && s.servers.status === "ready",
    );
    expect(state.selectedServerId).toBe("p-a");
    expect(state.connection.status).toBe("connected");
    expect(state.agentNote).toBe("An agent connected p-a.");

    const agent = await handleToolCall(
      "call_tool",
      { tool: "add", arguments: { a: 5 }, server: "p-a" },
      store,
    );
    expect(agent).toEqual({
      server: "A of p",
      tool: "add",
      isError: false,
      content: [{ type: "text", text: "5" }],
    });
    state = store.getState();
    expect(state.selectedTool).toBe("add");
    expect(state.formValues).toEqual({ a: "5" });
    expect(state.invocation.status === "done" && state.invocation.byAgent).toBe(true);
    expect(state.invocation.status === "done" && state.invocation.result.structuredContent).toEqual(
      { sum: 5 },
    );

    const sideEffects = fake.requests
      .map((r) => r.body)
      .filter((b) => !["servers", "tools"].includes(b.action));
    expect(sideEffects).toEqual([
      { action: "agentConnect", projectKey: "p", server: "A of p", workspaceRoot: "/w" },
      {
        action: "agentCall",
        projectKey: "p",
        server: "p-a",
        tool: "add",
        arguments: { a: 5 },
        workspaceRoot: "/w",
      },
    ]);
  });

  test("bad arguments, unknown tools and host errors reject without a host action", async () => {
    const fake = fakeHost({
      servers: () => ok(SERVERS("p")),
      agentCall: () => ({ body: { error: "No tool named nope.", result: null, durationMs: 1 } }),
    });
    using _fetch = withFetch(fake.impl);
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "o", projectId: "p" });
    await expect(handleToolCall("call_tool", { arguments: {} }, store)).rejects.toThrow(
      "call_tool requires a tool name.",
    );
    await expect(handleToolCall("call_tool", { tool: "x", arguments: [1] }, store)).rejects.toThrow(
      "call_tool arguments must be an object.",
    );
    await expect(handleToolCall("mcp_call", {}, store)).rejects.toThrow("Unknown tool: mcp_call");
    expect(fake.actions().filter((a) => a.startsWith("agent"))).toEqual([]);
    await expect(handleToolCall("call_tool", { tool: "nope" }, store)).rejects.toThrow(
      "No tool named nope.",
    );
    expect(fake.actions().filter((a) => a.startsWith("agent"))).toEqual(["agentCall@p"]);
  });
});

describe("window.__connPanel", () => {
  const originalWindow = (globalThis as { window?: unknown }).window;
  afterEach(() => {
    (globalThis as { window?: unknown }).window = originalWindow;
  });

  test("bootstrap drains queued calls and wires handleToolCall to the same store", async () => {
    const fake = fakeHost({
      servers: () => ok(SERVERS("proj")),
      agentConnect: () => ok({ serverId: "proj-a", agent: { ok: true } }),
      tools: () => ok({ tools: TOOLS }),
    });
    using _fetch = withFetch(fake.impl);
    (globalThis as { window?: unknown }).window = {
      location: { search: "" },
      __connPanelPending: [
        { type: "bridge", payload: BRIDGE },
        { type: "context", payload: { ownerKey: "env:thread", projectId: "proj" } },
      ],
    };
    const store = createMcpPanelStore();
    bootstrapConnPanel(store);
    expect(window.__connPanelPending).toEqual([]);
    expect(typeof window.__connPanel?.setTheme).toBe("function");
    await until(store, (s) => s.servers.status === "ready");
    expect(await window.__connPanel!.handleToolCall("connect_server", {})).toEqual({ ok: true });
    expect(store.getState().selectedServerId).toBe("proj-a");
    expect(fake.requests[0]!.body).toEqual({ action: "servers", projectKey: "proj" });
  });
});

/** A fake host that keeps sessions like the host bridge: per server id, with the folder used. */
function liveHost(hold: string[] = [], options: { generations?: boolean } = {}) {
  const servers = [
    {
      id: "a",
      label: "A",
      transport: "http",
      url: "https://a.test/",
      headerNames: [],
      envNames: [],
      selected: false,
    },
    {
      id: "b",
      label: "B",
      transport: "stdio",
      command: "b-server",
      headerNames: [],
      envNames: [],
      selected: true,
    },
  ];
  const tools: Record<string, unknown[]> = {
    a: [
      {
        name: "add",
        inputSchema: { type: "object", properties: { a: { type: "integer" } }, required: ["a"] },
      },
    ],
    b: [
      {
        name: "deploy",
        inputSchema: {
          type: "object",
          properties: {
            port: { type: "integer" },
            limit: { type: "integer", default: 3 },
            dryRun: { type: "boolean" },
          },
          required: ["port"],
        },
      },
    ],
  };
  const sessions = new Map<string, string | undefined>();
  let last: string | null = null;
  const calls: { serverId: string; root: string | undefined; arguments: unknown }[] = [];
  const connects: { serverId: string; root: string | undefined; generation: number | undefined }[] =
    [];
  // As the host: serverId, else a name (case-insensitive, first) or id, else the last connected.
  const pick = (b: Body): string | null => {
    if (b.serverId) return b.serverId as string;
    if (typeof b.server === "string") {
      const wanted = b.server.toLowerCase();
      return (
        servers.find((s) => s.label.toLowerCase() === wanted)?.id ??
        servers.find((s) => s.id === b.server)?.id ??
        null
      );
    }
    return last ?? "b";
  };
  const refused = { body: { error: "No matching saved MCP server.", result: null, durationMs: 0 } };
  // As the host bridge: each connect opens a new session generation; a request bound to an
  // older one is refused before it runs.
  const gens = new Map<string, number>();
  let genCount = 0;
  const open = (id: string, root: unknown) => {
    sessions.set(id, root as string | undefined);
    last = id;
    const gen = options.generations ? ++genCount : undefined;
    if (gen !== undefined) gens.set(id, gen);
    connects.push({ serverId: id, root: root as string | undefined, generation: gen });
  };
  const stamp = (reply: Reply, id: string): Reply =>
    options.generations && gens.has(id)
      ? { ...reply, body: { ...(reply.body as object), generation: gens.get(id) } }
      : reply;
  const stale = (b: Body, id: string): Reply | null =>
    options.generations && b.generation !== undefined && b.generation !== gens.get(id)
      ? {
          body: {
            error: `${id} was replaced or closed. Nothing ran.`,
            result: null,
            durationMs: 0,
          },
        }
      : null;
  const replace = (id: string) => gens.set(id, ++genCount);
  const run = (id: string, tool: string, args: unknown) => {
    calls.push({ serverId: id, root: sessions.get(id), arguments: args });
    return { content: [{ type: "text", text: `${tool} ran` }] };
  };
  const handlers: Record<string, (b: Body) => Reply> = {
    servers: () =>
      ok({
        servers: servers.map((s) => ({
          ...s,
          connected: sessions.has(s.id),
          ...(options.generations && sessions.has(s.id) ? { generation: gens.get(s.id) } : {}),
        })),
      }),
    connect: (b) => {
      open(b.serverId as string, b.workspaceRoot);
      return stamp(
        ok({
          serverId: b.serverId,
          info: INFO,
          tools: tools[b.serverId as string],
          toolsError: null,
        }),
        b.serverId as string,
      );
    },
    tools: (b) =>
      stale(b, b.serverId as string) ??
      stamp(ok({ tools: tools[b.serverId as string] }), b.serverId as string),
    call: (b) =>
      stale(b, b.serverId as string) ??
      stamp(ok(run(b.serverId as string, b.tool as string, b.arguments)), b.serverId as string),
    disconnect: (b) => {
      sessions.delete(b.serverId as string);
      return ok({ disconnected: true });
    },
    agentConnect: (b) => {
      const id = pick(b);
      if (id === null) return refused;
      open(id, b.workspaceRoot);
      return stamp(ok({ serverId: id, agent: { server: id, tools: tools[id] } }), id);
    },
    agentCall: (b) => {
      const id = pick(b);
      if (id === null) return refused;
      const refusedStale = stale(b, id);
      if (refusedStale) return refusedStale;
      const stdio = servers.find((s) => s.id === id)?.transport === "stdio";
      if (!sessions.has(id) || (stdio && sessions.get(id) !== b.workspaceRoot)) {
        open(id, b.workspaceRoot);
      }
      const result = run(id, b.tool as string, b.arguments ?? {});
      return stamp(
        ok({
          serverId: id,
          params: { name: b.tool, arguments: b.arguments ?? {} },
          result,
          agent: result,
        }),
        id,
      );
    },
  };
  const auto = Object.fromEntries(
    Object.entries(handlers).filter(([action]) => !hold.includes(action)),
  );
  const fake = fakeHost(auto);
  return { fake, servers, tools, sessions, calls, connects, handlers, gens, replace };
}

async function openPanel(live: ReturnType<typeof liveHost>, workspaceRoot = "/w1") {
  const store = createMcpPanelStore();
  store.getState().setBridge(BRIDGE);
  store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot });
  await until(store, (s) => s.servers.status === "ready");
  return store;
}

const sideEffects = (live: ReturnType<typeof liveHost>) =>
  live.fake.requests.map((r) => r.body).filter((b) => !["servers", "tools"].includes(b.action));

describe("review regressions", () => {
  test("agent tools target the visible selection by exact id unless the agent names a server", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live);
    store.getState().selectServer("a");
    await store.getState().connect();
    store.getState().selectServer("b");

    await handleToolCall("connect_server", {}, store);
    await handleToolCall("call_tool", { tool: "deploy", arguments: { port: 1 } }, store);
    await handleToolCall("call_tool", { tool: "add", arguments: { a: 1 }, server: "A" }, store);
    await handleToolCall("call_tool", { tool: "add", arguments: { a: 2 }, serverId: "a" }, store);
    expect(sideEffects(live).map((b) => [b.action, b.serverId ?? null, b.server ?? null])).toEqual([
      ["connect", "a", null],
      ["agentConnect", "b", null],
      ["agentCall", "b", null],
      ["agentCall", null, "A"],
      ["agentCall", "a", null],
    ]);
    expect(live.calls.map((c) => c.serverId)).toEqual(["b", "a", "a"]);
  });

  test("a new workspace root needs an explicit connect before a stdio server is used", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live);
    await store.getState().connect();
    expect(store.getState().connection.status).toBe("connected");

    store.getState().setContext({ ownerKey: "o2", projectId: "p", workspaceRoot: "/w2" });
    expect(store.getState().connection.status).toBe("disconnected");
    store.getState().selectTool("deploy");
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    await store.getState().loadServers();
    expect(store.getState().connection.status).toBe("disconnected");

    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("port", "80");
    await store.getState().invoke();
    expect(live.calls).toEqual([{ serverId: "b", root: "/w2", arguments: { port: 80, limit: 3 } }]);
    expect(
      sideEffects(live)
        .filter((b) => b.action === "connect")
        .map((b) => b.workspaceRoot),
    ).toEqual(["/w1", "/w2"]);
  });

  test("a reload reconciles selection, connection and tools with the host", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live);
    store.getState().selectServer("a");
    await store.getState().connect();
    store.getState().selectTool("add");

    live.sessions.delete("a");
    await store.getState().loadServers();
    expect(store.getState().connection.status).toBe("disconnected");
    expect(store.getState().tools.status).toBe("idle");

    await store.getState().connect();
    live.servers.splice(0, 1);
    await store.getState().loadServers();
    let state = store.getState();
    expect([state.selectedServerId, state.connection.status, state.tools.status]).toEqual([
      "b",
      "disconnected",
      "idle",
    ]);
    await store.getState().invoke();
    expect(live.calls).toEqual([]);

    live.servers.splice(0);
    await store.getState().loadServers();
    state = store.getState();
    expect([state.selectedServerId, state.connection.status]).toEqual([null, "disconnected"]);
  });

  test("a pending connect cannot be cancelled into a page that disagrees with the host", async () => {
    const live = liveHost(["connect"]);
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live);
    const connecting = store.getState().connect();
    const request = await live.fake.next("connect");
    await store.getState().disconnect();
    store.getState().selectServer("a");
    expect(store.getState().connection).toEqual({ status: "connecting", serverId: "b" });
    request.reply(live.handlers.connect!(request.body));
    await connecting;
    expect(store.getState().connection.status).toBe("connected");
    expect(live.fake.actions().filter((a) => a.startsWith("disconnect"))).toEqual([]);
  });

  test("the JSON editor opens on any draft, and switching back never changes the call", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live);
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setMode("json");
    expect(store.getState().mode).toBe("json");
    expect(store.getState().jsonText).toBe('{\n  "limit": 3\n}');

    store.getState().setJsonText('{"port":1,"dryRun":null,"region":"west"}');
    store.getState().setMode("form");
    expect(store.getState().mode).toBe("json");
    expect(store.getState().editorNote).toBe("Kept in JSON: the form has no field for region.");
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ port: 1, dryRun: null, region: "west" });

    store.getState().setJsonText('{"port":2}');
    store.getState().setMode("form");
    expect(store.getState().mode).toBe("form");
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ port: 2 });

    await handleToolCall(
      "call_tool",
      { tool: "deploy", arguments: { port: 3, dryRun: null } },
      store,
    );
    expect([store.getState().mode, store.getState().jsonText]).toEqual([
      "json",
      '{\n  "port": 3,\n  "dryRun": null\n}',
    ]);
  });

  test("unsafe integers are refused before a call, and a reply holding them keeps its exact text", async () => {
    const live = liveHost();
    const reply =
      '{"error":null,"result":{"content":[],"structuredContent":{"id":9007199254740993}},"durationMs":1}';
    live.handlers.call = () => ({ body: reply });
    const fake = fakeHost(Object.fromEntries(Object.entries(live.handlers)));
    using _fetch = withFetch(fake.impl);
    const store = await openPanel(live);
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("port", "9007199254740993");
    await store.getState().invoke();
    expect(store.getState().argumentError).toContain("9007199254740993 cannot be sent exactly");
    expect(fake.actions().filter((a) => a.startsWith("call"))).toEqual([]);

    store.getState().setFormValue("port", "1");
    await store.getState().invoke();
    const invocation = store.getState().invocation;
    expect(invocation.status === "done" && invocation.rawReply).toBe(reply);
  });

  test("an agent reconnect refreshes the tools, and a newly listed tool becomes selectable", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live);
    await store.getState().connect();
    live.tools.b = [
      { name: "fresh", inputSchema: { type: "object", properties: { q: { type: "string" } } } },
    ];

    await handleToolCall("connect_server", {}, store);
    let state = await until(
      store,
      (s) => s.tools.status === "ready" && s.tools.value.some((t) => t.name === "fresh"),
    );
    expect(state.tools.status === "ready" && state.tools.value.map((t) => t.name)).toEqual([
      "fresh",
    ]);

    live.tools.b = [
      ...live.tools.b,
      { name: "newer", inputSchema: { type: "object", properties: { q: { type: "string" } } } },
    ];
    await handleToolCall("call_tool", { tool: "newer", arguments: { q: "x" } }, store);
    state = await until(store, (s) => selectedToolOf(s)?.name === "newer" && s.mode === "form");
    expect([state.mode, state.formValues]).toEqual(["form", { q: "x" }]);
    expect(live.calls.length).toBe(1);
  });

  test("a failed agent action shows its error in the panel and replaces the old result", async () => {
    const live = liveHost();
    live.handlers.agentConnect = () => ({
      body: { error: "spawn b-server ENOENT", result: null, durationMs: 1 },
    });
    live.handlers.agentCall = () => ({
      body: { error: "No tool named nope.", result: null, durationMs: 1 },
    });
    const fake = fakeHost(Object.fromEntries(Object.entries(live.handlers)));
    using _fetch = withFetch(fake.impl);
    const store = await openPanel(live);
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("port", "1");
    await store.getState().invoke();
    expect(store.getState().invocation.status).toBe("done");

    await expect(handleToolCall("connect_server", {}, store)).rejects.toThrow(
      "spawn b-server ENOENT",
    );
    expect(store.getState().agentError).toBe(
      "An agent's connect_server failed: spawn b-server ENOENT",
    );
    expect(store.getState().invocation.status).toBe("idle");

    await expect(
      handleToolCall("call_tool", { serverId: "a", tool: "nope" }, store),
    ).rejects.toThrow("No tool named nope.");
    const invocation = store.getState().invocation;
    expect(
      invocation.status === "error" && [invocation.tool, invocation.error, invocation.byAgent],
    ).toEqual(["nope", "No tool named nope.", true]);
    expect(fake.actions().filter((a) => a.startsWith("agent"))).toEqual([
      "agentConnect@p",
      "agentCall@p",
    ]);
  });

  test("a late reply from an earlier call of the same tool is not shown as the newer call's", async () => {
    const live = liveHost(["call"]);
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live);
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("port", "1");
    const first = store.getState().invoke();
    const firstRequest = await live.fake.next("call");
    store.getState().selectTool(null);
    store.getState().selectTool("deploy");
    store.getState().setFormValue("port", "2");
    const second = store.getState().invoke();
    const secondRequest = await live.fake.next("call");
    firstRequest.reply(ok({ content: [{ type: "text", text: "first" }] }));
    await first;
    expect(store.getState().invocation.status).toBe("running");
    secondRequest.reply(ok({ content: [{ type: "text", text: "second" }] }));
    await second;
    const invocation = store.getState().invocation;
    expect(invocation.status === "done" && invocation.result.blocks[0]!.text).toBe("second");
  });
});

describe("re-review 4251 regressions", () => {
  test("a delayed connect_server from an earlier root does not enable the stdio session here", async () => {
    const live = liveHost(["agentConnect"]);
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    const pending = handleToolCall("connect_server", {}, store);
    const request = await live.fake.next("agentConnect");
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/two" });
    request.reply(live.handlers.agentConnect!(request.body));
    await pending;
    expect(request.body.workspaceRoot).toBe("/one");
    expect(store.getState().connection.status).toBe("disconnected");
    expect(store.getState().agentNote).toContain("earlier workspace");
    await store.getState().loadServers();
    store.getState().selectServer("a");
    store.getState().selectServer("b");
    expect(store.getState().connection.status).toBe("disconnected");
    store.getState().selectTool("deploy");
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
  });

  test("a delayed call_tool from an earlier root shows its result but leaves the session unusable here", async () => {
    const live = liveHost(["agentCall"]);
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    const pending = handleToolCall("call_tool", { tool: "deploy", arguments: { port: 1 } }, store);
    const request = await live.fake.next("agentCall");
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/two" });
    await store.getState().connect();
    request.reply(live.handlers.agentCall!(request.body));
    await pending;
    // The host ran the agent's call in /one, which moved the session back there.
    expect(live.sessions.get("b")).toBe("/one");
    let state = store.getState();
    expect(state.connection.status).toBe("disconnected");
    expect(state.invocation.status === "done" && state.invocation.byAgent).toBe(true);
    store.getState().selectTool("deploy");
    await store.getState().invoke();
    expect(live.calls.map((c) => c.root)).toEqual(["/one"]);
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("port", "2");
    await store.getState().invoke();
    state = store.getState();
    expect(live.calls.map((c) => c.root)).toEqual(["/one", "/two"]);
  });

  test("after a failed server reload, a root change still asks for a new connect", async () => {
    const live = liveHost();
    let failServers = false;
    const fake = fakeHost({
      ...live.handlers,
      servers: (b) =>
        failServers ? { status: 500, body: { error: "store busy" } } : live.handlers.servers!(b),
    });
    using _fetch = withFetch(fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    failServers = true;
    await store.getState().loadServers();
    expect(store.getState().servers.status).toBe("error");
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/two" });
    expect(store.getState().connection.status).toBe("disconnected");
    store.getState().selectTool("deploy");
    await store.getState().invoke();
    expect(fake.actions().filter((a) => a.startsWith("call"))).toEqual([]);
  });

  test("returning to a live session in the same root keeps it, and it can still be disconnected", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    await store.getState().loadServers();
    store.getState().selectServer("a");
    store.getState().selectServer("b");
    await until(store, (s) => s.tools.status === "ready");
    expect(store.getState().connection.status).toBe("connected");
    await store.getState().disconnect();
    expect(sideEffects(live).map((b) => b.action)).toEqual(["connect", "disconnect"]);
    expect(live.sessions.has("b")).toBe(false);
  });

  test("a reload settles a failed disconnect from what the host reports", async () => {
    for (const sessionSurvives of [true, false]) {
      const live = liveHost();
      const fake = fakeHost({
        ...live.handlers,
        disconnect: (b) => {
          if (!sessionSurvives) live.sessions.delete(b.serverId as string);
          return { status: 502, body: { error: "bridge reply lost" } };
        },
      });
      using _fetch = withFetch(fake.impl);
      const store = await openPanel(live, "/one");
      await store.getState().connect();
      await store.getState().disconnect();
      const state = await until(
        store,
        (s) => s.connectionNote !== null && s.connection.status !== "error",
      );
      expect(state.connectionNote).toBe("Disconnect failed: bridge reply lost");
      expect(state.connection.status).toBe(sessionSurvives ? "connected" : "disconnected");
    }
  });

  test("a refreshed schema rebuilds the draft so the editor and the next call agree", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("port", "80");
    const deploy = (properties: Record<string, unknown>) => [
      { name: "deploy", inputSchema: { type: "object", properties, required: ["port"] } },
    ];

    live.tools.b = deploy({
      port: { type: "integer" },
      limit: { type: "integer", default: 3 },
      force: { type: "boolean", default: true },
    });
    await store.getState().loadTools();
    let state = store.getState();
    expect([state.mode, state.formValues.force]).toEqual(["form", ""]);
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ port: 80, limit: 3 });

    live.tools.b = deploy({ port: { type: "boolean" }, limit: { type: "integer" } });
    await store.getState().loadTools();
    state = store.getState();
    expect([state.mode, state.jsonText]).toEqual(["json", '{\n  "port": 80,\n  "limit": 3\n}']);
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ port: 80, limit: 3 });

    live.tools.b = deploy({ portNumber: { type: "integer" } });
    store.getState().setJsonText('{"port":80}');
    await store.getState().loadTools();
    state = store.getState();
    expect([state.mode, state.jsonText]).toEqual(["json", '{"port":80}']);
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ port: 80 });
  });

  test("agent numbers that may be rounded are refused, both ways, without changing safe results", async () => {
    const live = liveHost();
    const unsafeReply =
      '{"error":null,"result":{"serverId":"b","params":{"name":"deploy","arguments":{"port":1}},"result":{"content":[],"structuredContent":{"id":9007199254740993}},"agent":{"structuredContent":{"id":9007199254740993}}},"durationMs":1}';
    let unsafe = false;
    const fake = fakeHost({
      ...live.handlers,
      agentCall: (b) => (unsafe ? { body: unsafeReply } : live.handlers.agentCall!(b)),
    });
    using _fetch = withFetch(fake.impl);
    const store = await openPanel(live, "/one");

    for (const id of [
      JSON.parse("9007199254740993"),
      JSON.parse("9.007199254740993e15"),
      Number.POSITIVE_INFINITY,
    ]) {
      await expect(
        handleToolCall(
          "call_tool",
          { tool: "deploy", arguments: { port: 1, meta: { ids: [id] } } },
          store,
        ),
      ).rejects.toThrow("Nothing was called.");
    }
    expect(fake.actions().filter((a) => a.startsWith("agent"))).toEqual([]);

    expect(
      await handleToolCall("call_tool", { tool: "deploy", arguments: { port: 1 } }, store),
    ).toEqual({
      content: [{ type: "text", text: "deploy ran" }],
    });

    unsafe = true;
    await expect(
      handleToolCall("call_tool", { tool: "deploy", arguments: { port: 1 } }, store),
    ).rejects.toThrow(
      "call_tool deploy ran, but its result holds a number that would reach you rounded.",
    );
    const invocation = store.getState().invocation;
    expect(invocation.status === "done" && invocation.rawReply).toBe(unsafeReply);
    expect(fake.actions().filter((a) => a.startsWith("agent"))).toEqual([
      "agentCall@p",
      "agentCall@p",
    ]);
  });
});

describe("re-review 4259 regressions", () => {
  const atRoot = (store: ReturnType<typeof createMcpPanelStore>, root: string) =>
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: root });

  async function expectNoCallIn(
    store: ReturnType<typeof createMcpPanelStore>,
    live: ReturnType<typeof liveHost>,
  ) {
    await store.getState().loadServers();
    store.getState().selectServer("a");
    store.getState().selectServer("b");
    expect(store.getState().connection.status).toBe("disconnected");
    store.getState().selectTool("deploy");
    store.getState().setFormValue("port", "1");
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
  }

  test("returning to a root while a connect elsewhere is pending never enables the old session", async () => {
    const live = liveHost(["connect"]);
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    const first = store.getState().connect();
    (await live.fake.next("connect")).reply(
      live.handlers.connect!({
        action: "connect",
        projectKey: "p",
        serverId: "b",
        workspaceRoot: "/one",
      }),
    );
    await first;
    atRoot(store, "/two");
    const second = store.getState().connect();
    const request = await live.fake.next("connect");
    atRoot(store, "/one");
    expect(store.getState().connection.status).toBe("disconnected");
    request.reply(live.handlers.connect!(request.body));
    await second;
    expect(live.sessions.get("b")).toBe("/two");
    await expectNoCallIn(store, live);
  });

  test.each([
    ["connect_server fails to list tools", "agentConnect"],
    ["call_tool rejects an unknown tool", "agentCall"],
    ["the manual connect reply is lost", "connect"],
  ] as const)(
    "a session the host moved before %s is not reused in the old root",
    async (_name, failing) => {
      const live = liveHost();
      const fake = fakeHost({
        ...live.handlers,
        [failing]: (b: Body) => {
          if (failing === "connect" && b.workspaceRoot === "/one") return live.handlers.connect!(b);
          // The host reconnects in the requested root, then the action fails.
          live.sessions.set("b", b.workspaceRoot as string);
          return failing === "connect"
            ? { status: 502, body: { error: "reply lost" } }
            : { body: { error: "tools/list failed", result: null, durationMs: 1 } };
        },
      });
      using _fetch = withFetch(fake.impl);
      const store = await openPanel(live, "/one");
      await store.getState().connect();
      expect(store.getState().connection.status).toBe("connected");
      atRoot(store, "/two");
      if (failing === "connect") {
        await store.getState().connect();
        expect(store.getState().connection.status).toBe("error");
      } else {
        const action = failing === "agentConnect" ? "connect_server" : "call_tool";
        await expect(handleToolCall(action, { tool: "nope" }, store)).rejects.toThrow(
          "tools/list failed",
        );
      }
      expect(live.sessions.get("b")).toBe("/two");
      atRoot(store, "/one");
      await expectNoCallIn(store, live);
    },
  );

  test("schema defaults that JavaScript would round are not offered; exact ones are", async () => {
    const live = liveHost();
    const schema =
      '{"type":"object","properties":{"id":{"type":"integer","default":9007199254740993},"max":{"type":"integer","default":9007199254740992},"meta":{"type":"object","default":{"ids":[9007199254740993]}}}}';
    const toolsText = `[{"name":"deploy","inputSchema":${schema}}]`;
    const fake = fakeHost({
      ...live.handlers,
      connect: (b) => {
        live.sessions.set("b", b.workspaceRoot as string);
        return {
          body: `{"error":null,"result":{"serverId":"b","info":null,"tools":${toolsText},"toolsError":null},"durationMs":1}`,
        };
      },
      tools: () => ({ body: `{"error":null,"result":{"tools":${toolsText}},"durationMs":1}` }),
    });
    using _fetch = withFetch(fake.impl);
    const store = await openPanel(live, "/one");
    for (const reload of [false, true]) {
      await store.getState().connect();
      if (reload) await store.getState().loadTools();
      store.getState().selectTool("deploy");
      expect(store.getState().formValues).toEqual({ id: "", max: "9007199254740992", meta: "" });
      await store.getState().invoke();
      expect(live.calls.at(-1)!.arguments).toEqual({ max: 9007199254740992 });
    }
  });

  test("exact large results reach the agent unchanged", async () => {
    const live = liveHost();
    const fake = fakeHost({
      ...live.handlers,
      agentCall: (b) => {
        live.sessions.set("b", b.workspaceRoot as string);
        return {
          body: '{"error":null,"result":{"serverId":"b","params":{"name":"deploy","arguments":{}},"result":{"content":[]},"agent":{"structuredContent":{"id":9007199254740992,"big":1.5e300}}},"durationMs":1}',
        };
      },
    });
    using _fetch = withFetch(fake.impl);
    const store = await openPanel(live, "/one");
    expect(await handleToolCall("call_tool", { tool: "deploy" }, store)).toEqual({
      structuredContent: { id: 9007199254740992, big: 1.5e300 },
    });
  });

  test("a schema change seen only after a failed catalog refresh still reconciles the draft", async () => {
    const live = liveHost();
    let failTools = false;
    const fake = fakeHost({
      ...live.handlers,
      tools: (b) =>
        failTools
          ? { body: { error: "tools/list failed", result: null, durationMs: 1 } }
          : live.handlers.tools!(b),
    });
    using _fetch = withFetch(fake.impl);
    live.tools.b = [
      {
        name: "deploy",
        inputSchema: { type: "object", properties: { dryRun: { type: "string" } } },
      },
    ];
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("dryRun", "preview");
    live.tools.b = [
      {
        name: "deploy",
        inputSchema: { type: "object", properties: { dryRun: { type: "boolean" } } },
      },
    ];
    failTools = true;
    await store.getState().loadTools();
    expect(store.getState().tools.status).toBe("error");
    failTools = false;
    await store.getState().loadTools();
    const state = store.getState();
    expect([state.mode, state.jsonText]).toEqual(["json", '{\n  "dryRun": "preview"\n}']);
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ dryRun: "preview" });
  });

  test("a schema refresh keeps unfinished text in unchanged fields", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    live.tools.b = [
      {
        name: "deploy",
        inputSchema: { type: "object", properties: { changes: { type: "object" } } },
      },
    ];
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("changes", '{"changes":[1,2,3]');
    live.tools.b = [
      {
        name: "deploy",
        inputSchema: {
          type: "object",
          properties: { changes: { type: "object" }, note: { type: "string" } },
        },
      },
    ];
    await store.getState().loadTools();
    const state = store.getState();
    expect([state.mode, state.formValues]).toEqual([
      "form",
      { changes: '{"changes":[1,2,3]', note: "" },
    ]);
    await store.getState().invoke();
    expect(store.getState().argumentError).toBe("changes must be valid JSON.");
    expect(live.calls).toEqual([]);
  });
});

describe("native tool errors", () => {
  const originalWindow = (globalThis as { window?: unknown }).window;
  afterEach(() => {
    (globalThis as { window?: unknown }).window = originalWindow;
  });

  async function afterSuccess(live: ReturnType<typeof liveHost>) {
    const store = await openPanel(live, "/one");
    await handleToolCall("call_tool", { tool: "deploy", arguments: { port: 1 } }, store);
    expect(store.getState().invocation.status).toBe("done");
    expect(store.getState().agentNote).not.toBeNull();
    return store;
  }

  test("a direct report shows the refused action and replaces the earlier success, sending nothing", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await afterSuccess(live);
    (globalThis as { window?: unknown }).window = { location: { search: "" } };
    bootstrapConnPanel(store);
    const sent = live.fake.requests.length;

    window.__connPanel!.reportToolError({
      tool: "call_tool",
      message: "This thread may not use the MCP panel.",
    });
    let state = store.getState();
    expect(state.agentNote).toBeNull();
    expect(state.agentError).toBe(
      "An agent's call_tool was refused before it ran: This thread may not use the MCP panel.",
    );
    expect(
      state.invocation.status === "error" && [state.invocation.error, state.invocation.byAgent],
    ).toEqual(["This thread may not use the MCP panel.", true]);

    window.__connPanel!.reportToolError({ tool: "connect_server", message: "Scope check failed." });
    state = store.getState();
    expect(state.agentError).toBe(
      "An agent's connect_server was refused before it ran: Scope check failed.",
    );
    expect(state.invocation.status).toBe("idle");
    expect(live.fake.requests.length).toBe(sent);
    expect(live.calls.length).toBe(1);
  });

  test("a report queued before the page script ran is drained once, sending nothing", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await afterSuccess(live);
    const sent = live.fake.requests.length;
    (globalThis as { window?: unknown }).window = {
      location: { search: "" },
      __connPanelPending: [
        { type: "toolError", payload: { tool: "call_tool", message: "Refused natively." } },
      ],
    };
    bootstrapConnPanel(store);
    expect(window.__connPanelPending).toEqual([]);
    const state = store.getState();
    expect(state.agentError).toBe(
      "An agent's call_tool was refused before it ran: Refused natively.",
    );
    expect(state.agentNote).toBeNull();
    expect(state.invocation.status).toBe("error");
    expect(live.fake.requests.length).toBe(sent);
  });

  test("malformed or unknown reports change nothing", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await afterSuccess(live);
    (globalThis as { window?: unknown }).window = {
      location: { search: "" },
      __connPanelPending: [{ type: "toolError", payload: { tool: "mcp_call", message: "x" } }],
    };
    bootstrapConnPanel(store);
    const before = store.getState();
    for (const report of [
      null,
      "call_tool",
      [],
      { tool: "call_tool" },
      { tool: "call_tool", message: "  " },
      { tool: "call_tool", message: 7 },
      { tool: "toString", message: "x" },
    ]) {
      window.__connPanel!.reportToolError(report);
    }
    const after = store.getState();
    expect([after.invocation, after.agentNote, after.agentError]).toEqual([
      before.invocation,
      before.agentNote,
      before.agentError,
    ]);
    expect(after.invocation.status).toBe("done");
  });

  test("unnamed agent actions use the server the user picked; an explicit id selects that server", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    expect(store.getState().selectedServerId).toBe("b");
    store.getState().selectServer("a");
    await handleToolCall("connect_server", {}, store);
    await handleToolCall("call_tool", { tool: "add", arguments: { a: 1 } }, store);
    expect(store.getState().selectedServerId).toBe("a");
    await handleToolCall(
      "call_tool",
      { tool: "deploy", arguments: { port: 1 }, serverId: "b" },
      store,
    );
    expect(store.getState().selectedServerId).toBe("b");
    expect(sideEffects(live).map((b) => [b.action, b.serverId])).toEqual([
      ["agentConnect", "a"],
      ["agentCall", "a"],
      ["agentCall", "b"],
    ]);
  });
});

describe("review 4290 and owner switches", () => {
  const originalWindow = (globalThis as { window?: unknown }).window;
  afterEach(() => {
    (globalThis as { window?: unknown }).window = originalWindow;
  });
  const asOwner = (
    store: ReturnType<typeof createMcpPanelStore>,
    ownerKey: string,
    root = "/one",
  ) =>
    store
      .getState()
      .setContext({ ownerKey, threadId: ownerKey, projectId: "p", workspaceRoot: root });

  async function connectedWithDraft(live: ReturnType<typeof liveHost>) {
    const store = await openPanel(live, "/one");
    asOwner(store, "A");
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("port", "8080");
    return store;
  }

  test("Mac case: thread A's native refusal is not shown under thread B of the same project", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await connectedWithDraft(live);
    await store.getState().invoke();
    (globalThis as { window?: unknown }).window = {
      location: { search: "" },
      __connPanelPending: [
        { type: "toolError", payload: { tool: "connect_server", message: "Queued refusal." } },
      ],
    };
    bootstrapConnPanel(store);
    window.__connPanel!.reportToolError({
      tool: "call_tool",
      message: "Thread A may not use the MCP panel.",
    });
    expect(store.getState().agentError).toContain("Thread A may not use");
    const sent = live.fake.requests.length;

    window.__connPanel!.setContext({
      ownerKey: "B",
      threadId: "B",
      projectId: "p",
      workspaceRoot: "/one",
    });
    const state = store.getState();
    expect([
      state.agentError,
      state.agentNote,
      state.invocation.status,
      state.selectedTool,
    ]).toEqual([null, null, "idle", null]);
    expect([state.selectedServerId, state.connection.status, state.tools.status]).toEqual([
      "b",
      "connected",
      "ready",
    ]);
    expect(live.fake.requests.length).toBe(sent);

    // The same owner updating its context keeps what it shows.
    window.__connPanel!.reportToolError({ tool: "call_tool", message: "B refused." });
    window.__connPanel!.setContext({
      ownerKey: "B",
      threadId: "B",
      projectId: "p",
      workspaceRoot: "/one",
    });
    expect(store.getState().agentError).toContain("B refused.");
    expect(live.fake.requests.length).toBe(sent);
  });

  test.each(["agentCall", "agentConnect", "call"] as const)(
    "a late %s reply started by thread A does not surface under thread B",
    async (action) => {
      const live = liveHost([action]);
      using _fetch = withFetch(live.fake.impl);
      const store = await connectedWithDraft(live);
      const started =
        action === "call"
          ? store.getState().invoke()
          : handleToolCall(
              action === "agentCall" ? "call_tool" : "connect_server",
              { tool: "deploy", arguments: { port: 1 } },
              store,
            );
      const request = await live.fake.next(action);
      asOwner(store, "B");
      request.reply(live.handlers[action]!(request.body));
      await started;
      const state = store.getState();
      expect([
        state.invocation.status,
        state.agentNote,
        state.agentError,
        state.selectedTool,
      ]).toEqual(["idle", null, null, null]);
    },
  );

  test("a late failed agent action of thread A shows no error under thread B", async () => {
    const live = liveHost(["agentCall"]);
    using _fetch = withFetch(live.fake.impl);
    const store = await connectedWithDraft(live);
    const started = handleToolCall("call_tool", { tool: "nope" }, store);
    const request = await live.fake.next("agentCall");
    asOwner(store, "B");
    request.reply({ body: { error: "No tool named nope.", result: null, durationMs: 1 } });
    await expect(started).rejects.toThrow("No tool named nope.");
    expect([store.getState().agentError, store.getState().invocation.status]).toEqual([
      null,
      "idle",
    ]);
  });

  test("a named reconnect that fails invalidates every server the host's case-insensitive lookup may pick", async () => {
    const live = liveHost();
    live.servers[0] = { ...live.servers[0]!, label: "Tools", transport: "stdio" };
    live.servers[1] = { ...live.servers[1]!, label: "tools" };
    const fake = fakeHost({
      ...live.handlers,
      agentConnect: (b) => {
        // The host takes the first case-insensitive name match, moves it, then fails.
        live.sessions.set("a", b.workspaceRoot as string);
        return { body: { error: "tools/list failed", result: null, durationMs: 1 } };
      },
      agentCall: (b) => {
        live.sessions.set("a", b.workspaceRoot as string);
        return { body: { error: "tools/list failed", result: null, durationMs: 1 } };
      },
    });
    using _fetch = withFetch(fake.impl);
    for (const tool of ["connect_server", "call_tool"]) {
      live.sessions.clear();
      live.calls.length = 0;
      const store = await openPanel(live, "/one");
      store.getState().selectServer("a");
      await store.getState().connect();
      store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/two" });
      await expect(handleToolCall(tool, { server: "tools", tool: "add" }, store)).rejects.toThrow();
      store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/one" });
      await store.getState().loadServers();
      store.getState().selectServer("b");
      store.getState().selectServer("a");
      expect(store.getState().connection.status).toBe("disconnected");
      store.getState().selectTool("add");
      await store.getState().invoke();
      expect(live.calls).toEqual([]);
    }
  });

  test("a same-server agent reconnect or a rejected unrelated selector keeps the draft and session", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await connectedWithDraft(live);
    await handleToolCall("connect_server", {}, store);
    await until(store, (s) => s.tools.status === "ready" && s.connection.status === "connected");
    for (const [tool, args] of [
      ["connect_server", { server: "nope" }],
      ["call_tool", { server: "nope", tool: "deploy" }],
    ] as const) {
      await expect(handleToolCall(tool, args, store)).rejects.toThrow();
    }
    const state = store.getState();
    expect([state.selectedTool, state.formValues.port, state.connection.status]).toEqual([
      "deploy",
      "8080",
      "connected",
    ]);
    await store.getState().invoke();
    expect(live.calls.at(-1)).toEqual({
      serverId: "b",
      root: "/one",
      arguments: { port: 8080, limit: 3 },
    });
  });

  test.each(["connect_server", "call_tool"] as const)(
    "an untargeted %s that succeeds before the server list arrives leaves the session usable",
    async (tool) => {
      const live = liveHost(["servers"]);
      using _fetch = withFetch(live.fake.impl);
      const store = createMcpPanelStore();
      store.getState().setBridge(BRIDGE);
      store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/one" });
      const list = await live.fake.next("servers");
      live.handlers.agentConnect = (b) => {
        live.sessions.set("b", b.workspaceRoot as string);
        return ok({ serverId: "b", agent: { server: "b" } });
      };
      const fake2 = live.handlers;
      const started = handleToolCall(tool, { tool: "deploy", arguments: { port: 1 } }, store);
      const request = await live.fake.next(
        tool === "connect_server" ? "agentConnect" : "agentCall",
      );
      expect(request.body.serverId).toBeUndefined();
      request.reply(fake2[request.body.action]!(request.body));
      await started;
      list.reply(live.handlers.servers!(list.body));
      const state = await until(
        store,
        (s) => s.servers.status === "ready" && s.connection.status === "connected",
      );
      expect([state.selectedServerId, state.agentNote]).toEqual([
        "b",
        expect.not.stringContaining("earlier workspace"),
      ]);
    },
  );
});

describe("review 4290 schema refreshes", () => {
  type Props = Record<string, unknown>;
  const tool = (properties: Props, required: string[] = [], extra: Props = {}) => [
    { name: "deploy", inputSchema: { type: "object", properties, required, ...extra } },
  ];

  async function draft(
    live: ReturnType<typeof liveHost>,
    properties: Props,
    required: string[],
    values: Record<string, string>,
  ) {
    live.tools.b = tool(properties, required);
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("deploy");
    for (const [name, text] of Object.entries(values)) store.getState().setFormValue(name, text);
    return store;
  }

  async function refresh(store: ReturnType<typeof createMcpPanelStore>) {
    await store.getState().loadTools();
    await store.getState().invoke();
  }

  test.each([
    [
      "optional empty string becomes required",
      { sep: { type: "string" } },
      [],
      { sep: "" },
      { sep: { type: "string" } },
      ["sep"],
      {},
    ],
    [
      "required empty string becomes optional",
      { sep: { type: "string" } },
      ["sep"],
      { sep: "" },
      { sep: { type: "string" } },
      [],
      { sep: "" },
    ],
    [
      "whitespace field is removed",
      { sep: { type: "string" }, n: { type: "integer" } },
      [],
      { sep: "  ", n: "1" },
      { n: { type: "integer" } },
      [],
      { sep: "  ", n: 1 },
    ],
    [
      "whitespace field becomes boolean",
      { sep: { type: "string" } },
      [],
      { sep: "  " },
      { sep: { type: "boolean" } },
      [],
      { sep: "  " },
    ],
  ] as const)(
    "%s: the next call sends what the draft sent",
    async (_name, before, required, values, after, nextRequired, sent) => {
      const live = liveHost();
      using _fetch = withFetch(live.fake.impl);
      const store = await draft(live, before, [...required], values);
      live.tools.b = tool(after, [...nextRequired]);
      await refresh(store);
      expect(live.calls.at(-1)!.arguments).toEqual(sent);
    },
  );

  test("a type change seen after a failed refresh keeps an empty string as sent", async () => {
    const live = liveHost();
    let fail = false;
    const fake = fakeHost({
      ...live.handlers,
      tools: (b) =>
        fail ? { body: { error: "busy", result: null, durationMs: 1 } } : live.handlers.tools!(b),
    });
    using _fetch = withFetch(fake.impl);
    const store = await draft(live, { sep: { type: "string" } }, ["sep"], { sep: "" });
    live.tools.b = tool({ sep: { type: "boolean" } });
    fail = true;
    await store.getState().loadTools();
    fail = false;
    await refresh(store);
    expect(live.calls.at(-1)!.arguments).toEqual({ sep: "" });
  });

  test.each([
    [
      "a populated sibling becomes boolean",
      tool({ a: { type: "object" }, mode: { type: "boolean" } }),
    ],
    [
      "the schema gains allOf",
      tool({ a: { type: "object" }, mode: { type: "string" } }, [], { allOf: [{}] }),
    ],
  ])("when %s, unfinished text stays editable and nothing lossy is sent", async (_name, next) => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await draft(live, { a: { type: "object" }, mode: { type: "string" } }, [], {
      a: '{"a":1',
      mode: "fast",
    });
    await store.getState().invoke();
    expect(store.getState().argumentError).toBe("a must be valid JSON.");
    live.tools.b = next;
    await refresh(store);
    const state = store.getState();
    expect(state.mode).toBe("json");
    // The unfinished text is kept aside as typed, out of the JSON, and Call waits for it.
    expect(state.heldDrafts).toEqual({ a: '{"a":1' });
    expect(state.jsonText).not.toContain('{"a":1');
    expect(state.argumentError).toBe("Fix or discard the unfinished values first: a.");
    expect(live.calls).toEqual([]);
    store.getState().discardHeld("a");
    store.getState().setJsonText('{"a":{"a":1},"mode":"fast"}');
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ a: { a: 1 }, mode: "fast" });
  });
});

describe("review 4322 and session generations", () => {
  const callBodies = (live: ReturnType<typeof liveHost>, action: string) =>
    live.fake.requests.map((r) => r.body).filter((b) => b.action === action);

  test("a call bound to a replaced generation is refused, runs nothing, and a fresh connect works once", async () => {
    const live = liveHost([], { generations: true });
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    expect(live.gens.get("b")).toBe(1);
    store.getState().selectTool("deploy");
    store.getState().setFormValue("port", "1");

    live.replace("b"); // another client reconnects b at the same id: generation 2
    await store.getState().invoke();
    expect(callBodies(live, "call").at(-1)).toEqual({
      action: "call",
      projectKey: "p",
      serverId: "b",
      tool: "deploy",
      arguments: { port: 1, limit: 3 },
      generation: 1,
    });
    expect(live.calls).toEqual([]);
    let state = store.getState();
    expect(state.invocation.status === "error" && state.invocation.error).toContain(
      "was replaced or closed",
    );
    expect(state.connection.status).toBe("disconnected");
    expect(state.connectionNote).toContain("replaced this server's session");
    expect(callBodies(live, "call").length).toBe(1);

    await store.getState().connect();
    state = store.getState();
    expect([state.selectedTool, state.formValues.port]).toEqual(["deploy", "1"]);
    await store.getState().invoke();
    expect(callBodies(live, "call").at(-1)!.generation).toBe(3);
    expect(live.calls).toEqual([{ serverId: "b", root: "/one", arguments: { port: 1, limit: 3 } }]);
  });

  test("tools refresh and same-session agent calls carry the validated generation; older hosts get none", async () => {
    const live = liveHost([], { generations: true });
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    await store.getState().loadTools();
    expect(callBodies(live, "tools").at(-1)!.generation).toBe(1);
    await handleToolCall("call_tool", { tool: "deploy", arguments: { port: 1 } }, store);
    expect(callBodies(live, "agentCall").at(-1)!.generation).toBe(1);
    // A named selector may resolve elsewhere: no generation is attached to it.
    await handleToolCall("call_tool", { tool: "add", arguments: { a: 1 }, server: "A" }, store);
    expect("generation" in callBodies(live, "agentCall").at(-1)!).toBe(false);

    const old = liveHost();
    const fake = old.fake;
    using _old = withFetch(fake.impl);
    const legacy = await openPanel(old, "/one");
    await legacy.getState().connect();
    legacy.getState().selectTool("deploy");
    legacy.getState().setFormValue("port", "2");
    await legacy.getState().invoke();
    await handleToolCall("call_tool", { tool: "deploy", arguments: { port: 3 } }, legacy);
    for (const b of fake.requests.map((r) => r.body)) expect("generation" in b).toBe(false);
    expect(old.calls.length).toBe(2);
  });

  test.each(["connect_server", "call_tool"] as const)(
    "a %s naming a server outside the page's catalog may have moved any session",
    async (tool) => {
      const live = liveHost();
      const fake = fakeHost({
        ...live.handlers,
        [tool === "connect_server" ? "agentConnect" : "agentCall"]: (b: Body) => {
          // The host knows b by a name the page never saw, moves it, then fails discovery.
          live.sessions.set("b", b.workspaceRoot as string);
          return { body: { error: "tools/list failed", result: null, durationMs: 1 } };
        },
      });
      using _fetch = withFetch(fake.impl);
      const store = await openPanel(live, "/one");
      await store.getState().connect();
      store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/two" });
      await expect(
        handleToolCall(tool, { server: "renamed-b", tool: "deploy" }, store),
      ).rejects.toThrow();
      store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/one" });
      await store.getState().loadServers();
      expect(store.getState().connection.status).toBe("disconnected");
      store.getState().selectTool("deploy");
      await store.getState().invoke();
      expect(live.calls).toEqual([]);
    },
  );

  test("a success through a name the catalog does not know adopts the returned id here", async () => {
    const live = liveHost();
    const fake = fakeHost({
      ...live.handlers,
      agentConnect: (b) => {
        live.sessions.set("b", b.workspaceRoot as string);
        return ok({ serverId: "b", agent: { server: "b" } });
      },
    });
    using _fetch = withFetch(fake.impl);
    const store = await openPanel(live, "/one");
    await handleToolCall("connect_server", { server: "renamed-b" }, store);
    const state = store.getState();
    expect([state.connection.status, state.selectedServerId]).toEqual(["connected", "b"]);
    expect(state.agentNote).not.toContain("earlier workspace");
  });

  test("a dropdown never sends a value it cannot show; such values stay in JSON", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    live.tools.b = [
      {
        name: "deploy",
        inputSchema: { type: "object", properties: { region: { enum: ["west", "east"] } } },
      },
    ];
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("region", "west");
    live.tools.b = [
      {
        name: "deploy",
        inputSchema: { type: "object", properties: { region: { enum: ["east", "north"] } } },
      },
    ];
    await store.getState().loadTools();
    let state = store.getState();
    expect([state.mode, state.jsonText]).toEqual(["json", '{\n  "region": "west"\n}']);

    store.getState().setJsonText('{"region":"south"}');
    store.getState().setMode("form");
    state = store.getState();
    expect(state.mode).toBe("json");
    expect(
      argumentsFromFields(fieldsFromSchema(live.tools.b[0]!.inputSchema), { region: "west" }).ok,
    ).toBe(false);

    live.tools.b = [
      {
        name: "deploy",
        inputSchema: { type: "object", properties: { flag: { type: "boolean" } } },
      },
    ];
    await store.getState().loadTools();
    store.getState().setJsonText('{"flag":" false "}');
    store.getState().setMode("form");
    expect(store.getState().mode).toBe("json");
  });

  test.each([
    ["switching to JSON", false],
    ["an allOf refresh", true],
  ])("unfinished text cannot run or change a sibling through %s", async (_name, refresh) => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    live.tools.b = [
      {
        name: "deploy",
        inputSchema: {
          type: "object",
          properties: {
            meta: { type: "object" },
            mode: { type: "string" },
            n: { type: "integer" },
          },
        },
      },
    ];
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("mode", "preview");
    store.getState().setFormValue("meta", '{"id":1}, "mode":"apply"');
    store.getState().setFormValue("n", "1.5");
    if (refresh) {
      live.tools.b = [
        {
          name: "deploy",
          inputSchema: {
            type: "object",
            properties: {
              meta: { type: "object" },
              mode: { type: "string" },
              n: { type: "integer" },
            },
            allOf: [{}],
          },
        },
      ];
      await store.getState().loadTools();
    } else {
      store.getState().setMode("json");
    }
    const state = store.getState();
    expect(JSON.parse(state.jsonText)).toEqual({ mode: "preview" });
    expect(state.heldDrafts).toEqual({ meta: '{"id":1}, "mode":"apply"', n: "1.5" });
    await store.getState().invoke();
    expect(store.getState().argumentError).toBe(
      "Fix or discard the unfinished values first: meta, n.",
    );
    expect(live.calls).toEqual([]);
    if (!refresh) {
      store.getState().setMode("form");
      expect(store.getState().formValues).toEqual({
        meta: '{"id":1}, "mode":"apply"',
        mode: "preview",
        n: "1.5",
      });
    }
  });

  test("an agent action waiting for the bridge is refused after a thread switch, nothing sent", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = createMcpPanelStore();
    store.getState().setContext({ ownerKey: "A", projectId: "p", workspaceRoot: "/a" });
    const early = [
      handleToolCall("connect_server", {}, store),
      handleToolCall("call_tool", { tool: "deploy" }, store),
    ];
    store.getState().setContext({ ownerKey: "B", projectId: "p", workspaceRoot: "/b" });
    store.getState().setBridge(BRIDGE);
    const outcomes = await Promise.allSettled(early);
    for (const outcome of outcomes) {
      expect(outcome.status === "rejected" && String(outcome.reason)).toContain(
        "moved to another thread",
      );
    }
    expect(live.fake.actions().filter((a) => a.startsWith("agent"))).toEqual([]);
    expect([store.getState().agentNote, store.getState().invocation.status]).toEqual([
      null,
      "idle",
    ]);
  });

  test("thread A's late connect, disconnect and reload errors are not shown under thread B", async () => {
    const live = liveHost(["connect", "disconnect", "servers"]);
    using _fetch = withFetch(live.fake.impl);
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "A", projectId: "p", workspaceRoot: "/one" });
    (await live.fake.next("servers")).reply(
      live.handlers.servers!({ action: "servers", projectKey: "p" }),
    );
    await until(store, (s) => s.servers.status === "ready");

    const connecting = store.getState().connect();
    const connectRequest = await live.fake.next("connect");
    store.getState().setContext({ ownerKey: "B", projectId: "p", workspaceRoot: "/one" });
    connectRequest.reply({ status: 502, body: { error: "A's connect failed" } });
    await connecting;
    expect(store.getState().connection.status).toBe("disconnected");

    const reload = store.getState().loadServers();
    const reloadRequest = await live.fake.next("servers");
    store.getState().setContext({ ownerKey: "C", projectId: "p", workspaceRoot: "/one" });
    reloadRequest.reply({ status: 502, body: { error: "B's reload failed" } });
    await reload;
    expect(store.getState().servers.status).toBe("ready");
  });

  test("a manual reconnect keeps the catalog it returned even when the selected tool left it", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("deploy");
    live.tools.b = [{ name: "current", inputSchema: { type: "object", properties: {} } }];
    await store.getState().disconnect();
    await store.getState().connect();
    const state = store.getState();
    expect(state.tools.status === "ready" && state.tools.value.map((t) => t.name)).toEqual([
      "current",
    ]);
    expect(state.selectedTool).toBeNull();
  });

  test("a manual call that completes during a same-server agent reconnect settles once", async () => {
    const live = liveHost(["call", "agentConnect"]);
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("port", "1");
    const calling = store.getState().invoke();
    const callRequest = await live.fake.next("call");
    const reconnect = handleToolCall("connect_server", {}, store);
    const connectRequest = await live.fake.next("agentConnect");
    callRequest.reply(live.handlers.call!(callRequest.body));
    await calling;
    connectRequest.reply(live.handlers.agentConnect!(connectRequest.body));
    await reconnect;
    expect(store.getState().invocation.status).toBe("done");
    store.getState().setFormValue("port", "2");
    const again = store.getState().invoke();
    (await live.fake.next("call")).reply(
      live.handlers.call!({
        action: "call",
        projectKey: "p",
        serverId: "b",
        tool: "deploy",
        arguments: { port: 2, limit: 3 },
      }),
    );
    await again;
    expect(live.fake.actions().filter((a) => a.startsWith("call"))).toEqual(["call@p", "call@p"]);
  });
});

describe("General threads (no project)", () => {
  const originalWindow = (globalThis as { window?: unknown }).window;
  afterEach(() => {
    (globalThis as { window?: unknown }).window = originalWindow;
  });
  const bodies = (live: ReturnType<typeof liveHost>) => live.fake.requests.map((r) => r.body);

  test.each([
    ["a host with session generations", true],
    ["an older host", false],
  ])(
    "a cold General thread uses the default scope for every route with %s",
    async (_name, withGenerations) => {
      const live = liveHost([], { generations: withGenerations });
      using _fetch = withFetch(live.fake.impl);
      (globalThis as { window?: unknown }).window = {
        location: {
          search: `?bridge=${encodeURIComponent(BRIDGE.url)}&token=tk&ownerKey=env%3Ageneral`,
        },
      };
      const store = createMcpPanelStore();
      bootstrapConnPanel(store);
      expect(store.getState().context).toEqual({
        ownerKey: "env:general",
        threadId: null,
        projectId: null,
        workspaceRoot: null,
      });
      expect(blockedReason(store.getState())).toBeNull();
      await until(store, (s) => s.servers.status === "ready");
      await store.getState().connect();
      store.getState().selectTool("deploy");
      store.getState().setFormValue("port", "1");
      await store.getState().invoke();
      await handleToolCall("connect_server", {}, store);
      await handleToolCall("call_tool", { tool: "deploy", arguments: { port: 2 } }, store);

      expect(new Set(bodies(live).map((b) => b.projectKey))).toEqual(new Set(["default"]));
      expect(bodies(live).some((b) => "workspaceRoot" in b)).toBe(false);
      const call = bodies(live).find((b) => b.action === "call")!;
      expect("generation" in call).toBe(withGenerations);
      expect(live.calls.map((c) => c.arguments)).toEqual([{ port: 1, limit: 3 }, { port: 2 }]);
    },
  );

  test("before any thread context the panel waits, then a General context loads the default scope", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    expect(blockedReason(store.getState())).toBe("Waiting for the Conn thread.");
    const early = handleToolCall("call_tool", { tool: "deploy", arguments: { port: 1 } }, store);
    expect(live.fake.requests).toEqual([]);
    store.getState().setContext({ ownerKey: "G", projectId: null });
    await early;
    expect(bodies(live).every((b) => b.projectKey === "default")).toBe(true);
  });

  test.each([
    [
      "project to General",
      { ownerKey: "A", projectId: "p", workspaceRoot: "/w" },
      { ownerKey: "G", projectId: null },
    ],
    [
      "General to project",
      { ownerKey: "G", projectId: null },
      { ownerKey: "A", projectId: "p", workspaceRoot: "/w" },
    ],
    [
      "General A to General B",
      { ownerKey: "GA", projectId: null },
      { ownerKey: "GB", projectId: null },
    ],
  ] as const)(
    "%s clears the earlier thread's state and hides its late results",
    async (_name, from, to) => {
      const live = liveHost(["call"]);
      using _fetch = withFetch(live.fake.impl);
      const store = createMcpPanelStore();
      store.getState().setBridge(BRIDGE);
      store.getState().setContext(from);
      await until(store, (s) => s.servers.status === "ready");
      await store.getState().connect();
      store.getState().selectTool("deploy");
      store.getState().setFormValue("port", "1");
      const calling = store.getState().invoke();
      const request = await live.fake.next("call");
      store.getState().reportToolError({ tool: "call_tool", message: "refused" });

      store.getState().setContext(to);
      request.reply(live.handlers.call!(request.body));
      await calling;
      const state = store.getState();
      expect([state.invocation.status, state.agentError, state.selectedTool]).toEqual([
        "idle",
        null,
        null,
      ]);
      await until(store, (s) => s.servers.status === "ready");
      store.getState().selectServer("a");
      await store.getState().connect();
      const toKey = to.projectId ?? "default";
      const connects = bodies(live).filter((b) => b.action === "connect");
      expect(connects.at(-1)).toEqual({
        action: "connect",
        projectKey: toKey,
        serverId: "a",
        ...("workspaceRoot" in to ? { workspaceRoot: to.workspaceRoot } : {}),
      });
    },
  );
});

describe("review 4339", () => {
  const bodiesOf = (live: ReturnType<typeof liveHost>, action: string) =>
    live.fake.requests.map((r) => r.body).filter((b) => b.action === action);

  test("serverId wins over server: a replaced session stays refused, with no unbound call", async () => {
    const live = liveHost([], { generations: true });
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    live.replace("b");
    await expect(
      handleToolCall(
        "call_tool",
        { serverId: "b", server: "B", tool: "deploy", arguments: { port: 1 } },
        store,
      ),
    ).rejects.toThrow("was replaced or closed");
    expect(bodiesOf(live, "agentCall").at(-1)!.generation).toBe(1);
    expect(live.calls).toEqual([]);
  });

  test("concurrent agent calls on a validated session are both bound to its generation", async () => {
    const live = liveHost(["agentCall"], { generations: true });
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    const first = handleToolCall("call_tool", { tool: "deploy", arguments: { port: 1 } }, store);
    const second = handleToolCall("call_tool", { tool: "deploy", arguments: { port: 2 } }, store);
    const a = await live.fake.next("agentCall");
    const b = await live.fake.next("agentCall");
    expect([a.body.generation, b.body.generation]).toEqual([1, 1]);
    a.reply(live.handlers.agentCall!(a.body));
    b.reply(live.handlers.agentCall!(b.body));
    await Promise.all([first, second]);
    expect(live.calls.length).toBe(2);
  });

  test("an explicit id for an unselected remote server is bound to its listed generation", async () => {
    const live = liveHost([], { generations: true });
    live.handlers.connect!({ action: "connect", projectKey: "p", serverId: "a" });
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    expect(store.getState().selectedServerId).toBe("b");
    await handleToolCall("call_tool", { serverId: "a", tool: "add", arguments: { a: 1 } }, store);
    expect(bodiesOf(live, "agentCall").at(-1)!.generation).toBe(live.gens.get("a"));
  });

  test("a server list taken before a connect does not erase the connect's generation", async () => {
    const live = liveHost(["servers"], { generations: true });
    using _fetch = withFetch(live.fake.impl);
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/one" });
    (await live.fake.next("servers")).reply(
      live.handlers.servers!({ action: "servers", projectKey: "p" }),
    );
    await until(store, (s) => s.servers.status === "ready");
    const before = live.handlers.servers!({ action: "servers", projectKey: "p" });
    const reload = store.getState().loadServers();
    const reloadRequest = await live.fake.next("servers");
    await store.getState().connect();
    reloadRequest.reply(before);
    await reload;
    expect(store.getState().connection.status).toBe("connected");
    store.getState().selectTool("deploy");
    store.getState().setFormValue("port", "1");
    await store.getState().invoke();
    expect(bodiesOf(live, "call").at(-1)!.generation).toBe(1);
    expect(live.calls.length).toBe(1);
  });

  test("a named action or a published ambiguity refusal leaves another live session usable", async () => {
    const live = liveHost();
    const fake = fakeHost({
      ...live.handlers,
      agentConnect: (b) =>
        b.server === "both"
          ? {
              body: {
                error: "More than one saved MCP server matches. Pass serverId for one of: a, b.",
                result: null,
                durationMs: 0,
              },
            }
          : live.handlers.agentConnect!(b),
    });
    using _fetch = withFetch(fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    await handleToolCall("call_tool", { server: "A", tool: "add", arguments: { a: 1 } }, store);
    await handleToolCall("connect_server", { server: "A" }, store);
    await expect(handleToolCall("connect_server", { server: "both" }, store)).rejects.toThrow(
      "More than one",
    );
    store.getState().selectServer("b");
    await until(store, (s) => s.connection.status === "connected");
    expect(fake.actions().filter((a) => a === "connect@p")).toEqual(["connect@p"]);
  });

  test("held text: a JSON correction wins, and unmatched or retyped held text stays blocking", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    live.tools.b = [
      {
        name: "deploy",
        inputSchema: {
          type: "object",
          properties: { n: { type: "integer" }, m: { type: "integer" } },
          required: ["n"],
        },
      },
    ];
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("n", "1.5");
    store.getState().setFormValue("m", "2.5");
    store.getState().setMode("json");
    expect(store.getState().heldDrafts).toEqual({ n: "1.5", m: "2.5" });
    // The user corrects n in JSON; m stays unfinished. Form reopens with the required n.
    store.getState().setJsonText('{"n":2}');
    store.getState().setMode("form");
    let state = store.getState();
    expect([state.mode, state.formValues.n, state.formValues.m, state.heldDrafts]).toEqual([
      "form",
      "2",
      "2.5",
      {},
    ]);

    store.getState().setMode("json");
    live.tools.b = [
      {
        name: "deploy",
        inputSchema: {
          type: "object",
          properties: { n: { type: "integer" }, m: { type: "string" } },
          required: ["n"],
        },
      },
    ];
    await store.getState().loadTools();
    store.getState().setMode("form");
    state = store.getState();
    expect([state.mode, state.formValues.m, state.heldDrafts]).toEqual(["form", "", { m: "2.5" }]);
    await store.getState().invoke();
    expect(store.getState().argumentError).toBe("Fix or discard the unfinished values first: m.");
    expect(live.calls).toEqual([]);
    store.getState().discardHeld("m");
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ n: 2 });
  });

  test("errors seen by thread A are cleared for thread B, and A's late errors are not shown", async () => {
    const live = liveHost(["servers", "tools", "connect"]);
    using _fetch = withFetch(live.fake.impl);
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "A", projectId: "p", workspaceRoot: "/one" });
    // An initial server list failing after the switch.
    const first = await live.fake.next("servers");
    store.getState().setContext({ ownerKey: "B", projectId: "p", workspaceRoot: "/one" });
    first.reply({ status: 502, body: { error: "A's list failed" } });
    const again = await live.fake.next("servers");
    expect(store.getState().servers.status).not.toBe("error");
    again.reply(live.handlers.servers!(again.body));
    await until(store, (s) => s.servers.status === "ready");

    // A connect whose tools failed for A, answered after the switch to C.
    const connecting = store.getState().connect();
    const connect = await live.fake.next("connect");
    store.getState().setContext({ ownerKey: "C", projectId: "p", workspaceRoot: "/one" });
    live.sessions.set("b", "/one");
    connect.reply(ok({ serverId: "b", info: INFO, tools: [], toolsError: "A's tools failed" }));
    await connecting;
    expect(store.getState().tools.status).not.toBe("error");
    (await live.fake.next("tools")).reply({
      body: { error: "C's tools failed", result: null, durationMs: 1 },
    });
    await until(store, (s) => s.tools.status === "error");

    // An error already shown to C is cleared for D, which lists the tools itself.
    store.getState().setContext({ ownerKey: "D", projectId: "p", workspaceRoot: "/one" });
    expect(store.getState().tools.status).not.toBe("error");
    const delayed = await live.fake.next("tools");
    store.getState().setContext({ ownerKey: "E", projectId: "p", workspaceRoot: "/one" });
    delayed.reply({ body: { error: "D's tools failed", result: null, durationMs: 1 } });
    const retry = await live.fake.next("tools");
    expect(store.getState().tools.status).not.toBe("error");
    retry.reply(live.handlers.tools!(retry.body));
    await until(store, (s) => s.tools.status === "ready");
  });

  test("a General context never forwards a workspace root it still carries", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "G", projectId: null, workspaceRoot: "/old-project" });
    await until(store, (s) => s.servers.status === "ready");
    await store.getState().connect();
    await handleToolCall("connect_server", {}, store);
    await handleToolCall("call_tool", { tool: "deploy", arguments: { port: 1 } }, store);
    const sent = live.fake.requests.map((r) => r.body);
    expect(sent.every((b) => b.projectKey === "default" && !("workspaceRoot" in b))).toBe(true);
    expect(
      sent.filter((b) => ["connect", "agentConnect", "agentCall"].includes(b.action)).length,
    ).toBe(3);
  });
});

describe("review 4351", () => {
  const sent = (fake: ReturnType<typeof fakeHost>, action: string) =>
    fake.requests.map((r) => r.body).filter((b) => b.action === action);

  test.each([
    ["a manual reconnect", "connect"],
    ["an agent reconnect", "agentConnect"],
  ] as const)(
    "while %s is in flight, known-target agent calls stop before dispatch",
    async (_name, action) => {
      const live = liveHost([action], { generations: true });
      using _fetch = withFetch(live.fake.impl);
      const store = await openPanel(live, "/one");
      live.handlers.connect!({
        action: "connect",
        projectKey: "p",
        serverId: "b",
        workspaceRoot: "/one",
      });
      await store.getState().loadServers();
      const reconnect =
        action === "connect"
          ? store.getState().connect()
          : handleToolCall("connect_server", {}, store);
      const request = await live.fake.next(action);
      live.replace("b"); // the host already opened the replacement
      for (const args of [{ tool: "deploy" }, { tool: "deploy", serverId: "b" }]) {
        await expect(handleToolCall("call_tool", args, store)).rejects.toThrow("Nothing ran.");
      }
      expect(sent(live.fake, "agentCall")).toEqual([]);
      request.reply(live.handlers[action]!(request.body));
      await reconnect;
      expect(live.calls).toEqual([]);
    },
  );

  test("an unselected remote server's new listed generation binds the next explicit call", async () => {
    const live = liveHost([], { generations: true });
    live.handlers.connect!({ action: "connect", projectKey: "p", serverId: "a" });
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    live.replace("a");
    await store.getState().loadServers();
    await handleToolCall("call_tool", { serverId: "a", tool: "add", arguments: { a: 1 } }, store);
    expect(sent(live.fake, "agentCall").at(-1)!.generation).toBe(live.gens.get("a"));
    live.replace("a");
    await expect(
      handleToolCall("call_tool", { serverId: "a", tool: "add", arguments: { a: 2 } }, store),
    ).rejects.toThrow("was replaced or closed");
    expect(live.calls.length).toBe(1);
  });

  test("a stdio call in a new root is not bound to the old root's session; in the same root a replaced one stops", async () => {
    const live = liveHost([], { generations: true });
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/two" });
    await handleToolCall("call_tool", { tool: "deploy", arguments: { port: 1 } }, store);
    await handleToolCall(
      "call_tool",
      { serverId: "b", tool: "deploy", arguments: { port: 2 } },
      store,
    );
    const calls = sent(live.fake, "agentCall");
    expect("generation" in calls[0]!).toBe(false);
    expect(calls[1]!.generation).toBe(live.gens.get("b"));
    expect(live.calls.map((c) => c.root)).toEqual(["/two", "/two"]);

    live.replace("b");
    await store.getState().loadServers();
    // Either the page stops it or the host refuses the stale generation: nothing runs.
    await expect(handleToolCall("call_tool", { tool: "deploy" }, store)).rejects.toThrow(
      "Nothing ran.",
    );
    expect(live.calls.length).toBe(2);
  });

  test("held text survives repeated Form/JSON switches and a second refresh until discarded", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const schema = (n: unknown, extra: Record<string, unknown> = {}) => [
      {
        name: "deploy",
        inputSchema: { type: "object", properties: { n, k: { type: "string" } }, ...extra },
      },
    ];
    live.tools.b = schema({ type: "integer" });
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("n", "1.5");
    store.getState().setFormValue("k", "x");
    live.tools.b = schema({ type: "string" });
    await store.getState().loadTools();
    for (const mode of ["form", "json", "form", "json", "form"] as const) {
      store.getState().setMode(mode);
      expect([store.getState().mode, store.getState().heldDrafts]).toEqual([mode, { n: "1.5" }]);
      await store.getState().invoke();
      expect(live.calls).toEqual([]);
    }
    live.tools.b = schema({ type: "string" }, { allOf: [{}] });
    await store.getState().loadTools();
    expect([store.getState().mode, store.getState().heldDrafts]).toEqual(["json", { n: "1.5" }]);
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    store.getState().discardHeld("n");
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ k: "x" });
  });

  test("Form keeps an omitted required string omitted and an explicit empty one empty", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    live.tools.b = [
      {
        name: "deploy",
        inputSchema: {
          type: "object",
          properties: { message: { type: "string" } },
          required: ["message"],
        },
      },
    ];
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setMode("json");
    store.getState().setJsonText("{}");
    store.getState().setMode("form");
    expect(store.getState().mode).toBe("json");
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({});
    store.getState().setJsonText('{"message":""}');
    store.getState().setMode("form");
    expect([store.getState().mode, store.getState().formValues]).toEqual(["form", { message: "" }]);
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ message: "" });
  });

  test("a new bridge does not carry the previous host's generation capability", async () => {
    const modern = liveHost([], { generations: true });
    const legacy = liveHost();
    let current = modern.fake.impl;
    using _fetch = withFetch(((input: string | URL | globalThis.Request, init?: RequestInit) =>
      current(input, init)) as typeof fetch);
    const store = await openPanel(modern, "/one");
    await store.getState().connect();
    current = legacy.fake.impl;
    store.getState().setBridge({ url: "http://127.0.0.1:41235", token: "other" });
    await until(store, (s) => s.servers.status === "ready");
    await store.getState().connect();
    store.getState().selectTool("deploy");
    store.getState().setFormValue("port", "1");
    await store.getState().invoke();
    await store.getState().loadTools();
    expect(store.getState().connection.status).toBe("connected");
    expect(legacy.calls.length).toBe(1);
    for (const b of legacy.fake.requests.map((r) => r.body)) expect("generation" in b).toBe(false);
  });
});

describe("independent servers during a reconnect", () => {
  const agentCalls = (live: ReturnType<typeof liveHost>) =>
    live.fake.requests.map((r) => r.body).filter((b) => b.action === "agentCall");

  test("an explicit agent reconnect of A leaves B callable, bound, once; A and named targets stop", async () => {
    const live = liveHost(["agentConnect"], { generations: true });
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect(); // validated stdio B (picker), generation 1
    const reconnectA = handleToolCall("connect_server", { serverId: "a" }, store);
    const request = await live.fake.next("agentConnect");
    // Host opens A's replacement once (generation 2); its HTTP reply is still in flight.
    const replyA = live.handlers.agentConnect!(request.body);
    expect(live.connects).toEqual([
      { serverId: "b", root: "/one", generation: 1 },
      { serverId: "a", root: "/one", generation: 2 },
    ]);

    await handleToolCall("call_tool", { tool: "deploy", arguments: { port: 1 } }, store);
    await handleToolCall(
      "call_tool",
      { serverId: "b", tool: "deploy", arguments: { port: 2 } },
      store,
    );
    expect(agentCalls(live).map((b) => [b.serverId, b.generation])).toEqual([
      ["b", 1],
      ["b", 1],
    ]);
    expect(live.calls.map((c) => [c.serverId, c.root])).toEqual([
      ["b", "/one"],
      ["b", "/one"],
    ]);
    await expect(
      handleToolCall("call_tool", { serverId: "a", tool: "add" }, store),
    ).rejects.toThrow("a is connecting");
    // A named target could be any server, B included: while it is unresolved, B stops too.
    const named = handleToolCall("connect_server", { server: "A" }, store);
    await expect(
      handleToolCall("call_tool", { serverId: "b", tool: "deploy" }, store),
    ).rejects.toThrow("Nothing ran.");
    request.reply(replyA);
    const namedReq = await live.fake.next("agentConnect");
    namedReq.reply(live.handlers.agentConnect!(namedReq.body));
    await Promise.all([reconnectA, named]);
    expect(live.calls.length).toBe(2);
    // Exactly 1 connect for B (gen 1) and 2 for A (explicit gen 2, named gen 3) — no double apply.
    expect(live.connects).toEqual([
      { serverId: "b", root: "/one", generation: 1 },
      { serverId: "a", root: "/one", generation: 2 },
      { serverId: "a", root: "/one", generation: 3 },
    ]);
  });

  test("a manual reconnect of A leaves an explicit-id call to B running once, bound", async () => {
    const live = liveHost(["connect"], { generations: true });
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    const first = store.getState().connect();
    (await live.fake.next("connect")).reply(
      live.handlers.connect!({
        action: "connect",
        projectKey: "p",
        serverId: "b",
        workspaceRoot: "/one",
      }),
    );
    await first;
    store.getState().selectServer("a");
    const reconnectA = store.getState().connect();
    const request = await live.fake.next("connect");
    // The picker targets A, whose connect is in flight: that call stops.
    await expect(handleToolCall("call_tool", { tool: "add" }, store)).rejects.toThrow(
      "a is connecting",
    );
    // An explicit id for B is independent of A's attempt: it runs, bound, once.
    await handleToolCall(
      "call_tool",
      { serverId: "b", tool: "deploy", arguments: { port: 3 } },
      store,
    );
    request.reply(live.handlers.connect!(request.body));
    await reconnectA;
    expect(agentCalls(live).map((b) => [b.serverId, b.generation])).toEqual([["b", 1]]);
    expect(live.calls).toEqual([{ serverId: "b", root: "/one", arguments: { port: 3 } }]);
  });
});

describe("review 4361 invariants", () => {
  const agentCalls = (live: ReturnType<typeof liveHost>) =>
    live.fake.requests.map((r) => r.body).filter((b) => b.action === "agentCall");

  test.each([
    ["manual reconnect", "connect"],
    ["agent known-ID reconnect", "agentConnect"],
  ] as const)(
    "while %s of B is in flight, named calls (even unique label or other label) stop; explicit independent A runs once bound",
    async (_label, action) => {
      const live = liveHost([action], { generations: true });
      live.handlers.connect!({ action: "connect", projectKey: "p", serverId: "a" });
      live.handlers.connect!({
        action: "connect",
        projectKey: "p",
        serverId: "b",
        workspaceRoot: "/one",
      });
      using _fetch = withFetch(live.fake.impl);
      const store = await openPanel(live, "/one");
      // Validate b explicitly in /one (gen 3); a is validated remote (gen 1) from catalog.
      const first = store.getState().connect();
      if (action === "connect") {
        const r = await live.fake.next("connect");
        r.reply(live.handlers.connect!(r.body));
      }
      await first;
      const genA = live.gens.get("a");
      const genBBefore = live.gens.get("b");
      const connectsBefore = live.connects.length;

      const reconnect =
        action === "connect"
          ? store.getState().connect()
          : handleToolCall("connect_server", { serverId: "b" }, store);
      const request = await live.fake.next(action);
      // Host opens replacement once (single simulated connect); reply is still in flight.
      const reply = live.handlers[action]!(request.body);
      expect(live.connects.length).toBe(connectsBefore + 1);
      expect(live.gens.get("b")).toBe(genBBefore! + 1);

      // Unique saved name "B", another label "A", hidden alias, explicit "b", and picker all stop.
      for (const args of [
        { server: "B", tool: "deploy" },
        { server: "A", tool: "add" },
        { server: "hidden-native-alias", tool: "deploy" },
        { serverId: "b", tool: "deploy" },
        { tool: "deploy" },
      ]) {
        await expect(handleToolCall("call_tool", args, store)).rejects.toThrow("Nothing ran.");
      }
      expect(agentCalls(live)).toEqual([]);

      // Unambiguous distinct serverId "a" still runs once, carrying its confirmed generation.
      await handleToolCall("call_tool", { serverId: "a", tool: "add", arguments: { a: 7 } }, store);
      expect(agentCalls(live).map((b) => [b.serverId, b.generation])).toEqual([["a", genA]]);
      expect(live.calls).toEqual([{ serverId: "a", root: undefined, arguments: { a: 7 } }]);

      // Reply arrives once; no second simulated connect.
      request.reply(reply);
      await reconnect;
      expect(live.connects.length).toBe(connectsBefore + 1);
      // B now binds its new generation, and named calls work again once no uncertainty remains.
      await handleToolCall(
        "call_tool",
        { serverId: "b", tool: "deploy", arguments: { port: 2 } },
        store,
      );
      expect(agentCalls(live).at(-1)!.generation).toBe(live.gens.get("b"));
    },
  );

  test.each([
    ["manual reconnect", "connect"],
    ["agent known-ID reconnect", "agentConnect"],
  ] as const)(
    "after post-side-effect HTTP 502 on %s of B, same-root ID/picker/named calls stop; distinct A and new-root stdio B still work",
    async (_label, action) => {
      const live = liveHost([action], { generations: true });
      live.handlers.connect!({ action: "connect", projectKey: "p", serverId: "a" });
      using _fetch = withFetch(live.fake.impl);
      const store = await openPanel(live, "/one");
      const first = store.getState().connect();
      if (action === "connect") {
        const r = await live.fake.next("connect");
        r.reply(live.handlers.connect!(r.body));
      }
      await first;
      const genA = live.gens.get("a");

      const reconnect =
        action === "connect"
          ? store.getState().connect()
          : handleToolCall("connect_server", { serverId: "b" }, store);
      const req = await live.fake.next(action);
      // Host opens replacement, then gateway drops the response with HTTP 502.
      live.handlers[action]!(req.body);
      req.reply({ status: 502, body: { error: "bad gateway" } });
      if (action === "connect") await reconnect;
      else await expect(reconnect).rejects.toThrow("bad gateway");

      // Even after a Reload seeing the replacement, same-root calls to B (or any named target) stop.
      await store.getState().loadServers();
      for (const args of [
        { serverId: "b", tool: "deploy", arguments: { port: 1 } },
        { tool: "deploy", arguments: { port: 1 } },
        { server: "B", tool: "deploy", arguments: { port: 1 } },
        { server: "A", tool: "add", arguments: { a: 1 } },
      ]) {
        await expect(handleToolCall("call_tool", args, store)).rejects.toThrow("Nothing ran.");
      }
      expect(agentCalls(live)).toEqual([]);
      expect(live.calls).toEqual([]);

      // Unrelated explicit A is unaffected and still runs bound to its generation.
      await handleToolCall("call_tool", { serverId: "a", tool: "add", arguments: { a: 9 } }, store);
      expect(agentCalls(live).map((b) => [b.serverId, b.generation])).toEqual([["a", genA]]);

      // Intentional new-root stdio for B in /two works unbound, then binds the new /two generation.
      store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/two" });
      await handleToolCall(
        "call_tool",
        { serverId: "b", tool: "deploy", arguments: { port: 4 } },
        store,
      );
      await handleToolCall(
        "call_tool",
        { serverId: "b", tool: "deploy", arguments: { port: 5 } },
        store,
      );
      const bCalls = agentCalls(live).filter((b) => b.serverId === "b");
      expect("generation" in bCalls[0]!).toBe(false);
      expect(bCalls[1]!.generation).toBe(live.gens.get("b"));
    },
  );

  test("post-side-effect 502 on a named reconnect taints all servers until explicit reconnect, and works in General scope", async () => {
    const live = liveHost(["agentConnect"], { generations: true });
    using _fetch = withFetch(live.fake.impl);
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "g", projectId: null });
    await until(store, (s) => s.servers.status === "ready");
    await store.getState().connect();

    const reconnect = handleToolCall("connect_server", { server: "hidden-b" }, store);
    const req = await live.fake.next("agentConnect");
    // Native config resolved hidden-b to b, opened replacement, then returned 502.
    live.handlers.connect!({ action: "connect", projectKey: "default", serverId: "b" });
    req.reply({ status: 502, body: { error: "gateway lost reply" } });
    await expect(reconnect).rejects.toThrow("gateway lost reply");

    for (const args of [
      { serverId: "b", tool: "deploy" },
      { serverId: "a", tool: "add" },
      { server: "B", tool: "deploy" },
    ]) {
      await expect(handleToolCall("call_tool", args, store)).rejects.toThrow("Nothing ran.");
    }
    expect(agentCalls(live)).toEqual([]);

    // Explicit reconnect of B restores B cleanly without touching A's uncertainty.
    const explicit = handleToolCall("connect_server", { serverId: "b" }, store);
    const req2 = await live.fake.next("agentConnect");
    req2.reply(live.handlers.agentConnect!(req2.body));
    await explicit;
    await handleToolCall(
      "call_tool",
      { serverId: "b", tool: "deploy", arguments: { port: 1 } },
      store,
    );
    expect(agentCalls(live).map((b) => [b.serverId, b.generation])).toEqual([
      ["b", live.gens.get("b")],
    ]);
    await expect(
      handleToolCall("call_tool", { serverId: "a", tool: "add" }, store),
    ).rejects.toThrow("Nothing ran.");
  });

  test("an unselected HTTP or SSE server retains its generation across failed Reload and lost catalog rows", async () => {
    for (const transport of ["http", "sse"] as const) {
      const live = liveHost([], { generations: true });
      live.servers[0] = { ...live.servers[0]!, transport };
      live.handlers.connect!({ action: "connect", projectKey: "p", serverId: "a" });
      let failServers = false;
      let hideA = false;
      const fake = fakeHost({
        ...live.handlers,
        servers: (b) => {
          if (failServers) return { status: 502, body: { error: "catalog unavailable" } };
          const res = live.handlers.servers!(b);
          if (!hideA) return res;
          const body = res.body as { result: { servers: { id: string }[] } };
          return ok({ servers: body.result.servers.filter((s) => s.id !== "a") });
        },
      });
      using _fetch = withFetch(fake.impl);
      const store = await openPanel(live, "/one");
      live.replace("a"); // gen 2
      await store.getState().loadServers(); // adopts gen 2
      const adoptedGen = live.gens.get("a");

      // Catalog reload fails; then host replaces A to gen 3.
      failServers = true;
      await store.getState().loadServers();
      expect(store.getState().servers.status).toBe("error");
      live.replace("a"); // gen 3

      // Explicit-ID call MUST carry gen 2 so host refuses with zero effects.
      await expect(
        handleToolCall("call_tool", { serverId: "a", tool: "add", arguments: { a: 1 } }, store),
      ).rejects.toThrow("was replaced or closed");
      const sentCalls = fake.requests.map((r) => r.body).filter((b) => b.action === "agentCall");
      expect(sentCalls.map((b) => b.generation)).toEqual([adoptedGen]);
      expect(live.calls).toEqual([]);

      // Even after catalog returns without row A (or with A connected on gen 3), A stays refused.
      failServers = false;
      hideA = true;
      await store.getState().loadServers();
      await expect(
        handleToolCall("call_tool", { serverId: "a", tool: "add", arguments: { a: 2 } }, store),
      ).rejects.toThrow("Nothing ran.");
      hideA = false;
      await store.getState().loadServers();
      await expect(
        handleToolCall("call_tool", { serverId: "a", tool: "add", arguments: { a: 3 } }, store),
      ).rejects.toThrow("Nothing ran.");
      expect(fake.requests.filter((r) => r.body.action === "agentCall").length).toBe(1);
    }
  });

  test("known/uncertain/no-previous-session distinctions survive lost catalog rows, and new-root stdio still works", async () => {
    const live = liveHost([], { generations: true });
    live.servers.push({
      id: "c",
      label: "C",
      transport: "http",
      url: "https://c.test/",
      headerNames: [],
      envNames: [],
      selected: false,
    });
    live.tools.c = [{ name: "ping", inputSchema: { type: "object", properties: {} } }];
    live.handlers.connect!({ action: "connect", projectKey: "p", serverId: "a" });
    let emptyCatalog = false;
    const fake = fakeHost({
      ...live.handlers,
      servers: (b) => (emptyCatalog ? ok({ servers: [] }) : live.handlers.servers!(b)),
    });
    using _fetch = withFetch(fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect(); // stdio b validated in /one
    live.replace("b"); // b replaced
    await store.getState().loadServers(); // marks b uncertain in /one

    // Now visible catalog rows disappear completely.
    emptyCatalog = true;
    await store.getState().loadServers();

    // Known valid remote A still sends its generation.
    await handleToolCall("call_tool", { serverId: "a", tool: "add", arguments: { a: 1 } }, store);
    // Uncertain stdio B still stops in /one.
    await expect(
      handleToolCall("call_tool", { serverId: "b", tool: "deploy" }, store),
    ).rejects.toThrow("Nothing ran.");
    // No-previous-session C still opens cleanly.
    await handleToolCall("call_tool", { serverId: "c", tool: "ping" }, store);
    // Intentional new-root stdio for B in /two still opens cleanly even with empty catalog!
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/two" });
    await handleToolCall(
      "call_tool",
      { serverId: "b", tool: "deploy", arguments: { port: 2 } },
      store,
    );
    const calls = fake.requests.map((r) => r.body).filter((b) => b.action === "agentCall");
    expect(calls.map((c) => [c.serverId, c.generation ?? null])).toEqual([
      ["a", 1],
      ["c", null],
      ["b", null],
    ]);
    expect(live.calls.map((c) => [c.serverId, c.root])).toEqual([
      ["a", undefined],
      ["c", "/one"],
      ["b", "/two"],
    ]);
  });

  test("two concurrent stale refusals keep stdio root tainted so a third same-root call stops", async () => {
    const live = liveHost([], { generations: true });
    let holdCalls = true;
    const held: Request[] = [];
    const fake = fakeHost({
      ...live.handlers,
      agentCall: undefined,
    });
    const impl = ((input: string | URL | globalThis.Request, init?: RequestInit) => {
      const body = JSON.parse(String(init?.body)) as Body;
      if (body.action === "agentCall" && !holdCalls) {
        fake.requests.push({ url: String(input), auth: null, body, reply: () => {} });
        const r = live.handlers.agentCall!(body);
        return Promise.resolve(new Response(JSON.stringify(r.body), { status: r.status ?? 200 }));
      }
      return fake.impl(input, init);
    }) as typeof fetch;
    using _fetch = withFetch(impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect(); // stdio b in /one, gen 1
    const first = handleToolCall("call_tool", { tool: "deploy", arguments: { port: 1 } }, store);
    const second = handleToolCall(
      "call_tool",
      { serverId: "b", tool: "deploy", arguments: { port: 2 } },
      store,
    );
    const r1 = await fake.next("agentCall");
    const r2 = await fake.next("agentCall");
    held.push(r1, r2);
    expect([r1.body.generation, r2.body.generation]).toEqual([1, 1]);

    live.replace("b"); // gen 2
    holdCalls = false;
    r1.reply(live.handlers.agentCall!(r1.body));
    r2.reply(live.handlers.agentCall!(r2.body));
    const [e1, e2] = await Promise.all([
      first.catch((e: unknown) => e),
      second.catch((e: unknown) => e),
    ]);
    expect(e1).toBeInstanceOf(Error);
    expect((e1 as Error).message).toContain("was replaced or closed");
    expect(e2).toBeInstanceOf(Error);
    expect((e2 as Error).message).toContain("was replaced or closed");
    expect(live.calls).toEqual([]);

    // Third same-root call MUST stop locally without sending an unbound call!
    await expect(
      handleToolCall("call_tool", { serverId: "b", tool: "deploy", arguments: { port: 3 } }, store),
    ).rejects.toThrow("Nothing ran.");
    await expect(
      handleToolCall("call_tool", { server: "B", tool: "deploy", arguments: { port: 3 } }, store),
    ).rejects.toThrow("Nothing ran.");
    expect(fake.requests.filter((r) => r.body.action === "agentCall").length).toBe(2);
    expect(live.calls).toEqual([]);

    // Switching to /two (intentional new-root stdio) still opens cleanly.
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/two" });
    await handleToolCall(
      "call_tool",
      { serverId: "b", tool: "deploy", arguments: { port: 4 } },
      store,
    );
    const sentCalls = fake.requests.map((r) => r.body).filter((b) => b.action === "agentCall");
    expect("generation" in sentCalls.at(-1)!).toBe(false);
    expect(live.calls).toEqual([{ serverId: "b", root: "/two", arguments: { port: 4 } }]);
  });

  test("held text: valid edit in Form or JSON clears only that field; absent/unchanged/invalid stay held", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const schema = (times: unknown, limit: unknown, extra: Record<string, unknown> = {}) => [
      {
        name: "echo",
        inputSchema: {
          type: "object",
          properties: { message: { type: "string" }, times, limit },
          required: ["message"],
          ...extra,
        },
      },
    ];
    live.tools.b = schema({ type: "integer" }, { type: "integer" });
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("echo");
    store.getState().setFormValue("message", "kept");
    store.getState().setFormValue("times", "1.5");
    store.getState().setFormValue("limit", "2.5");

    // Retype both integer fields to string -> moves to JSON with both held.
    live.tools.b = schema({ type: "string" }, { type: "string" });
    await store.getState().loadTools();
    expect(store.getState().heldDrafts).toEqual({ times: "1.5", limit: "2.5" });

    // Switch to Form: both stay held, empty in Form.
    store.getState().setMode("form");
    expect(store.getState().mode).toBe("form");
    expect(store.getState().heldDrafts).toEqual({ times: "1.5", limit: "2.5" });

    // Unrelated edit and unchanged/absent edit never clear held items.
    store.getState().setFormValue("message", "still-kept");
    store.getState().setFormValue("times", "");
    expect(store.getState().heldDrafts).toEqual({ times: "1.5", limit: "2.5" });

    // Valid edit to times clears ONLY times; limit stays held across mode switches.
    store.getState().setFormValue("times", "2");
    expect(store.getState().heldDrafts).toEqual({ limit: "2.5" });
    await store.getState().invoke();
    expect(store.getState().argumentError).toBe(
      "Fix or discard the unfinished values first: limit.",
    );
    expect(live.calls).toEqual([]);
    store.getState().setMode("json");
    store.getState().setMode("form");
    expect(store.getState().heldDrafts).toEqual({ limit: "2.5" });

    // Valid edit to limit clears limit and Call sends the corrected values without Discard.
    store.getState().setFormValue("limit", "3");
    expect(store.getState().heldDrafts).toEqual({});
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ message: "still-kept", times: "2", limit: "3" });

    // Now test JSON-only allOf editor with multi-field held drafts.
    live.tools.b = schema({ type: "integer" }, { type: "integer" });
    await store.getState().loadTools();
    store.getState().selectTool("echo");
    store.getState().setFormValue("message", "kept");
    store.getState().setFormValue("times", "1.5");
    store.getState().setFormValue("limit", "2.5");
    live.tools.b = schema({ type: "integer" }, { type: "integer" }, { allOf: [{}] });
    await store.getState().loadTools();
    expect([store.getState().mode, store.getState().heldDrafts]).toEqual([
      "json",
      { times: "1.5", limit: "2.5" },
    ]);

    // Invalid JSON, wrong type, non-integer, null, or absent key never clear held items.
    for (const bad of [
      "{",
      '{"message":"kept","times":"two"}',
      '{"message":"kept","times":1.5}',
      '{"message":"kept","times":null}',
      '{"message":"edited"}',
    ]) {
      store.getState().setJsonText(bad);
      expect(store.getState().heldDrafts).toEqual({ times: "1.5", limit: "2.5" });
    }

    // Valid integer for times clears ONLY times; limit survives another allOf refresh.
    store.getState().setJsonText('{"message":"kept","times":2}');
    expect(store.getState().heldDrafts).toEqual({ limit: "2.5" });
    live.tools.b = schema({ type: "integer" }, { type: "integer" }, { allOf: [{}, {}] });
    await store.getState().loadTools();
    expect(store.getState().heldDrafts).toEqual({ limit: "2.5" });
    await store.getState().invoke();
    expect(store.getState().argumentError).toBe(
      "Fix or discard the unfinished values first: limit.",
    );

    // Valid integer for limit clears limit and Call sends the corrected JSON.
    store.getState().setJsonText('{"message":"kept","times":2,"limit":4}');
    expect(store.getState().heldDrafts).toEqual({});
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ message: "kept", times: 2, limit: 4 });
  });

  test("local call refusal shows attempted tool and error on initiating owner, clears prior success, and never contaminates another thread", async () => {
    const live = liveHost(["connect"], { generations: true });
    live.tools.b = [
      { name: "echo", inputSchema: { type: "object", properties: {} } },
      { name: "inspect", inputSchema: { type: "object", properties: {} } },
    ];
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    const conn = store.getState().connect();
    const r0 = await live.fake.next("connect");
    r0.reply(live.handlers.connect!(r0.body));
    await conn;

    // Prior agent call echo succeeds.
    await handleToolCall("call_tool", { tool: "echo" }, store);
    expect(store.getState().agentNote).toBe("An agent called echo on b.");
    expect(store.getState().invocation.status).toBe("done");

    // Case 1: Session replaced -> local refusal of inspect updates UI, clears echo, zero dispatches.
    live.replace("b");
    await store.getState().loadServers();
    const callsBefore = agentCalls(live).length;
    await expect(handleToolCall("call_tool", { tool: "inspect" }, store)).rejects.toThrow(
      "Nothing ran.",
    );
    expect(agentCalls(live).length).toBe(callsBefore);
    let state = store.getState();
    expect(state.agentNote).toBeNull();
    expect(state.agentError).toContain("inspect");
    expect(state.agentError).toContain("Nothing ran.");
    expect(
      state.invocation.status === "error" && [
        state.invocation.tool,
        state.invocation.byAgent,
        state.invocation.error,
      ],
    ).toEqual(["inspect", true, expect.stringContaining("Nothing ran.")]);

    // Switching to another thread clears the error and never contaminates thread B.
    store.getState().setContext({ ownerKey: "other", projectId: "p", workspaceRoot: "/one" });
    state = store.getState();
    expect([state.agentNote, state.agentError, state.invocation.status]).toEqual([
      null,
      null,
      "idle",
    ]);

    // Case 2: Reconnect in flight -> local refusal of inspect clears prior echo success too.
    const c2 = store.getState().connect();
    const r1 = await live.fake.next("connect");
    r1.reply(live.handlers.connect!(r1.body));
    await c2;
    await handleToolCall("call_tool", { tool: "echo" }, store);
    expect(store.getState().agentNote).toBe("An agent called echo on b.");
    const pendingConn = store.getState().connect();
    const r2 = await live.fake.next("connect");
    await expect(handleToolCall("call_tool", { tool: "inspect" }, store)).rejects.toThrow(
      "Nothing ran.",
    );
    state = store.getState();
    expect(state.agentNote).toBeNull();
    expect(state.agentError).toContain("inspect");
    expect(state.invocation.status === "error" && state.invocation.tool).toBe("inspect");
    r2.reply(live.handlers.connect!(r2.body));
    await pendingConn;

    // Case 3: Owner changes while waiting for readiness -> refusal ignores new owner's UI.
    const isolated2 = createMcpPanelStore();
    isolated2.getState().setContext({ ownerKey: "owner-A", projectId: "p", workspaceRoot: "/one" });
    const delayed = handleToolCall("call_tool", { tool: "inspect" }, isolated2);
    isolated2.getState().setContext({ ownerKey: "owner-B", projectId: "p", workspaceRoot: "/one" });
    isolated2.getState().setBridge(BRIDGE);
    await expect(delayed).rejects.toThrow("moved to another thread");
    expect([isolated2.getState().agentError, isolated2.getState().invocation.status]).toEqual([
      null,
      "idle",
    ]);
  });

  test("cross-guard preserves unrelated validation across ambiguous/named connects and remote 502s across roots", async () => {
    const live = liveHost(["agentConnect"], { generations: true });
    const fake = fakeHost({
      ...live.handlers,
      agentConnect: undefined,
    });
    using _fetch = withFetch(fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect(); // stdio b validated in /one, gen 1

    // 1. Ambiguous named connect rejected before running: while in flight B stops; after refusal B keeps gen 1.
    const ambig = handleToolCall("connect_server", { server: "both" }, store);
    const rAmbig = await fake.next("agentConnect");
    await expect(
      handleToolCall("call_tool", { serverId: "b", tool: "deploy" }, store),
    ).rejects.toThrow("Nothing ran.");
    rAmbig.reply({
      body: {
        error: "More than one saved MCP server matches. Pass serverId for one of: a, b.",
        result: null,
        durationMs: 0,
      },
    });
    await expect(ambig).rejects.toThrow("More than one");
    await handleToolCall(
      "call_tool",
      { serverId: "b", tool: "deploy", arguments: { port: 1 } },
      store,
    );
    expect(
      fake.requests
        .map((r) => r.body)
        .filter((b) => b.action === "agentCall")
        .at(-1)!.generation,
    ).toBe(1);

    // 2. Named connect resolving to A succeeds: B still keeps its validated gen 1!
    const namedA = handleToolCall("connect_server", { server: "A" }, store);
    const rNamedA = await fake.next("agentConnect");
    rNamedA.reply(live.handlers.agentConnect!(rNamedA.body));
    await namedA;
    await handleToolCall(
      "call_tool",
      { serverId: "b", tool: "deploy", arguments: { port: 2 } },
      store,
    );
    expect(
      fake.requests
        .map((r) => r.body)
        .filter((b) => b.action === "agentCall")
        .at(-1)!.generation,
    ).toBe(1);

    // 3. Post-side-effect 502 on remote HTTP A: A stops in BOTH /one and /two, named stops, while B keeps gen 1!
    const failA = handleToolCall("connect_server", { serverId: "a" }, store);
    const rFailA = await fake.next("agentConnect");
    live.handlers.agentConnect!(rFailA.body); // host opened replacement for A
    rFailA.reply({ status: 502, body: { error: "gateway lost reply" } });
    await expect(failA).rejects.toThrow("gateway lost reply");

    // B still runs with gen 1 in /one!
    await handleToolCall(
      "call_tool",
      { serverId: "b", tool: "deploy", arguments: { port: 3 } },
      store,
    );
    expect(
      fake.requests
        .map((r) => r.body)
        .filter((b) => b.action === "agentCall")
        .at(-1)!.generation,
    ).toBe(1);
    // Remote A stops in /one AND after switching to /two; named targets stop too.
    await expect(
      handleToolCall("call_tool", { serverId: "a", tool: "add" }, store),
    ).rejects.toThrow("Nothing ran.");
    await expect(handleToolCall("call_tool", { server: "A", tool: "add" }, store)).rejects.toThrow(
      "Nothing ran.",
    );
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/two" });
    await expect(
      handleToolCall("call_tool", { serverId: "a", tool: "add" }, store),
    ).rejects.toThrow("Nothing ran.");
    await expect(handleToolCall("call_tool", { server: "A", tool: "add" }, store)).rejects.toThrow(
      "Nothing ran.",
    );
    // Stdio B still opens intentionally in /two.
    await handleToolCall(
      "call_tool",
      { serverId: "b", tool: "deploy", arguments: { port: 4 } },
      store,
    );
    expect(live.calls.at(-1)).toEqual({ serverId: "b", root: "/two", arguments: { port: 4 } });
  });
});

describe("review 4370 invariants", () => {
  const agentCalls = (live: ReturnType<typeof liveHost>) =>
    live.fake.requests.map((r) => r.body).filter((b) => b.action === "agentCall");

  test.each([
    ["manual connect", "manual", true],
    ["by-ID connect_server", "id", true],
    ["by-name connect_server", "name", true],
    ["manual connect (legacy host)", "manual", false],
    ["by-name connect_server (legacy host)", "name", false],
  ] as const)(
    "single saved server recovers named calls after a named 502 via %s",
    async (_label, recovery, generations) => {
      const live = liveHost(["agentConnect"], { generations });
      live.servers.splice(0, 1); // single saved server: [b]
      using _fetch = withFetch(live.fake.impl);
      const store = await openPanel(live, "/one");
      await store.getState().connect();

      // Named reconnect opens replacement and returns HTTP 502.
      const fail = handleToolCall("connect_server", { server: "B" }, store);
      const failReq = await live.fake.next("agentConnect");
      live.handlers.agentConnect!(failReq.body);
      failReq.reply({ status: 502, body: { error: "gateway lost reply" } });
      await expect(fail).rejects.toThrow("gateway lost reply");
      await expect(
        handleToolCall("call_tool", { server: "B", tool: "deploy" }, store),
      ).rejects.toThrow("Nothing ran.");
      expect(agentCalls(live)).toEqual([]);

      // Recover via manual, by-ID, or by-name reconnect.
      if (recovery === "manual") {
        await store.getState().connect();
      } else {
        const args = recovery === "id" ? { serverId: "b" } : { server: "B" };
        const rec = handleToolCall("connect_server", args, store);
        const recReq = await live.fake.next("agentConnect");
        recReq.reply(live.handlers.agentConnect!(recReq.body));
        await rec;
      }
      expect(store.getState().connection.status).toBe("connected");

      // Both ID-targeted and named calls now run once.
      await handleToolCall(
        "call_tool",
        { serverId: "b", tool: "deploy", arguments: { port: 1 } },
        store,
      );
      await handleToolCall(
        "call_tool",
        { server: "B", tool: "deploy", arguments: { port: 2 } },
        store,
      );
      expect(live.calls.map((c) => [c.serverId, c.arguments])).toEqual([
        ["b", { port: 1 }],
        ["b", { port: 2 }],
      ]);
      const sent = agentCalls(live);
      expect(sent.length).toBe(2);
      if (generations) {
        expect(sent[0]!.generation).toBe(live.gens.get("b"));
        expect("generation" in sent[1]!).toBe(false);
      } else {
        expect(sent.every((b) => !("generation" in b))).toBe(true);
      }
    },
  );

  test("multi-server wildcard 502 restores named calls only after all saved servers are accounted for, and respects reload errors and thread ownership", async () => {
    const live = liveHost(["agentConnect"], { generations: true });
    let failServers = false;
    const fake = fakeHost({
      ...live.handlers,
      agentConnect: undefined,
      servers: (b) =>
        failServers ? { status: 502, body: { error: "catalog down" } } : live.handlers.servers!(b),
    });
    using _fetch = withFetch(fake.impl);
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "owner-A", projectId: "p", workspaceRoot: "/one" });
    await until(store, (s) => s.servers.status === "ready");
    await store.getState().connect();

    // Thread A hits named 502 affecting [a, b].
    const fail = handleToolCall("connect_server", { server: "hidden" }, store);
    const rFail = await fake.next("agentConnect");
    live.handlers.connect!({
      action: "connect",
      projectKey: "p",
      serverId: "b",
      workspaceRoot: "/one",
    });
    rFail.reply({ status: 502, body: { error: "lost reply" } });
    await expect(fail).rejects.toThrow("lost reply");

    // Switch to Thread B (same project): no error banner leaked, but uncertainty still protects B.
    store.getState().setContext({ ownerKey: "owner-B", projectId: "p", workspaceRoot: "/one" });
    expect(store.getState().agentError).toBeNull();
    await expect(
      handleToolCall("call_tool", { server: "B", tool: "deploy" }, store),
    ).rejects.toThrow("Nothing ran.");

    // Reconnect only B -> B works by ID & picker, but A and named calls stay blocked!
    await store.getState().connect();
    await handleToolCall("call_tool", { tool: "deploy", arguments: { port: 1 } }, store);
    await expect(
      handleToolCall("call_tool", { serverId: "a", tool: "add" }, store),
    ).rejects.toThrow("Nothing ran.");
    await expect(
      handleToolCall("call_tool", { server: "B", tool: "deploy" }, store),
    ).rejects.toThrow("Nothing ran.");

    // Reconnect A while catalog reload is failing -> named calls stay blocked without authoritative catalog.
    failServers = true;
    await store.getState().loadServers();
    expect(store.getState().servers.status).toBe("error");
    const recA = handleToolCall("connect_server", { serverId: "a" }, store);
    const rA = await fake.next("agentConnect");
    rA.reply(live.handlers.agentConnect!(rA.body));
    await recA;
    await expect(
      handleToolCall("call_tool", { server: "B", tool: "deploy" }, store),
    ).rejects.toThrow("Nothing ran.");

    // Authoritative catalog succeeds -> both A and B are confirmed -> named calls now work once!
    failServers = false;
    await store.getState().loadServers();
    await handleToolCall(
      "call_tool",
      { server: "B", tool: "deploy", arguments: { port: 2 } },
      store,
    );
    await handleToolCall("call_tool", { server: "A", tool: "add", arguments: { a: 5 } }, store);
    expect(live.calls.map((c) => [c.serverId, c.arguments])).toEqual([
      ["b", { port: 1 }],
      ["b", { port: 2 }],
      ["a", { a: 5 }],
    ]);
  });

  test("single stdio server allows named call in an untainted new root while keeping the tainted root blocked", async () => {
    const live = liveHost(["agentConnect"], { generations: true });
    live.servers.splice(0, 1); // single stdio server [b]
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();

    const fail = handleToolCall("connect_server", { server: "B" }, store);
    const req = await live.fake.next("agentConnect");
    live.handlers.agentConnect!(req.body);
    req.reply({ status: 502, body: { error: "lost" } });
    await expect(fail).rejects.toThrow("lost");

    // In /two (new root for stdio), named call opens cleanly in /two.
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/two" });
    await handleToolCall(
      "call_tool",
      { server: "B", tool: "deploy", arguments: { port: 3 } },
      store,
    );
    expect(live.calls).toEqual([{ serverId: "b", root: "/two", arguments: { port: 3 } }]);
  });

  test("invalid edit or Form mode switch never releases a held value (object vs primitive, const, minimum, property allOf)", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const makeTools = (timesSpec: unknown, extra: Record<string, unknown> = {}) => [
      {
        name: "echo",
        inputSchema: {
          type: "object",
          properties: {
            message: { type: "string" },
            times: timesSpec,
            limit: { type: "integer", minimum: 1 },
          },
          required: ["message"],
          ...extra,
        },
      },
    ];
    live.tools.b = makeTools({ type: "integer" });
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("echo");
    store.getState().setFormValue("message", "kept");
    store.getState().setFormValue("times", "1.5");

    // 1. Retype times -> { type: "object" }: JSON blocks times: 2, AND switching to Form MUST NOT release it!
    live.tools.b = makeTools({ type: "object" });
    await store.getState().loadTools();
    expect(store.getState().heldDrafts).toEqual({ times: "1.5" });
    store.getState().setJsonText('{"message":"kept","times":2}');
    expect(store.getState().heldDrafts).toEqual({ times: "1.5" });
    store.getState().setMode("form");
    expect(store.getState().heldDrafts).toEqual({ times: "1.5" });
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    // Direct Form entry of a number for an object must also keep times held.
    store.getState().setFormValue("times", "3");
    expect(store.getState().heldDrafts).toEqual({ times: "1.5" });
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    // Valid JSON object in Form releases times and dispatches once.
    store.getState().setFormValue("times", '{"ok":true}');
    expect(store.getState().heldDrafts).toEqual({});
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ message: "kept", times: { ok: true } });

    // 2. Retype times -> { type: "string", const: "exact" }: conflicting string in Form stays held!
    live.tools.b = makeTools({ type: "integer" });
    await store.getState().loadTools();
    store.getState().selectTool("echo");
    store.getState().setFormValue("message", "kept");
    store.getState().setFormValue("times", "1.5");
    live.tools.b = makeTools({ type: "string", const: "exact" });
    await store.getState().loadTools();
    store.getState().setMode("form");
    store.getState().setFormValue("times", "wrong");
    expect(store.getState().heldDrafts).toEqual({ times: "1.5" });
    await store.getState().invoke();
    expect(live.calls.length).toBe(1);
    store.getState().setFormValue("times", "exact");
    expect(store.getState().heldDrafts).toEqual({});
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ message: "kept", times: "exact" });

    // 3. JSON-only allOf: below minimum, above root-allOf maximum, and string under property allOf all stay held;
    //    valid correction releases ONLY times even when required sibling limit is held/missing!
    live.tools.b = makeTools({ type: "integer" });
    await store.getState().loadTools();
    store.getState().selectTool("echo");
    store.getState().setFormValue("message", "kept");
    store.getState().setFormValue("times", "1.5");
    store.getState().setFormValue("limit", "2.5");
    live.tools.b = makeTools(
      { allOf: [{ type: "integer" }, { minimum: 1 }] },
      { required: ["message", "limit"], allOf: [{ properties: { times: { maximum: 10 } } }] },
    );
    await store.getState().loadTools();
    expect(store.getState().heldDrafts).toEqual({ times: "1.5", limit: "2.5" });

    for (const invalidJson of [
      '{"message":"kept","times":0}',
      '{"message":"kept","times":11}',
      '{"message":"kept","times":"abc"}',
    ]) {
      store.getState().setJsonText(invalidJson);
      expect(store.getState().heldDrafts).toEqual({ times: "1.5", limit: "2.5" });
      await store.getState().invoke();
      expect(live.calls.length).toBe(2);
    }

    // Genuine valid times: 2 releases ONLY times while required sibling limit stays held & missing.
    store.getState().setJsonText('{"message":"kept","times":2}');
    expect(store.getState().heldDrafts).toEqual({ limit: "2.5" });
    await store.getState().invoke();
    expect(live.calls.length).toBe(2);

    // Invalid limit: 0 (below minimum: 1) keeps limit held; valid limit: 4 releases & dispatches!
    store.getState().setJsonText('{"message":"kept","times":2,"limit":0}');
    expect(store.getState().heldDrafts).toEqual({ limit: "2.5" });
    store.getState().setJsonText('{"message":"kept","times":2,"limit":4}');
    expect(store.getState().heldDrafts).toEqual({});
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ message: "kept", times: 2, limit: 4 });
  });

  test("unsupported schema dialect and external $ref stay held honestly without network calls; explicit Discard works", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const base = {
      name: "echo",
      inputSchema: {
        type: "object",
        properties: { message: { type: "string" }, times: { type: "integer" } },
        required: ["message"],
      },
    };
    for (const unprovableSchema of [
      {
        $schema: "https://example.com/custom-dialect/v1",
        type: "object",
        properties: { message: { type: "string" }, times: { type: "integer" } },
      },
      {
        type: "object",
        properties: {
          message: { type: "string" },
          times: { $ref: "https://example.com/times.json" },
        },
        allOf: [{}],
      },
    ]) {
      live.calls.length = 0;
      live.tools.b = [base];
      const store = await openPanel(live, "/one");
      await store.getState().connect();
      store.getState().selectTool("echo");
      store.getState().setFormValue("message", "kept");
      store.getState().setFormValue("times", "1.5");

      live.tools.b = [{ name: "echo", inputSchema: unprovableSchema }];
      await store.getState().loadTools();
      const reqsBefore = live.fake.requests.length;

      store.getState().setJsonText('{"message":"kept","times":2}');
      expect(store.getState().heldDrafts).toEqual({ times: "1.5" });
      expect(live.fake.requests.length).toBe(reqsBefore); // zero network ref fetches
      await store.getState().invoke();
      expect(live.calls).toEqual([]);

      store.getState().discardHeld("times");
      await store.getState().invoke();
      expect(live.calls).toEqual([
        { serverId: "b", root: "/one", arguments: { message: "kept", times: 2 } },
      ]);
    }
  });
});

describe("review 4378 invariants", () => {
  const agentCalls = (live: ReturnType<typeof liveHost>) =>
    live.fake.requests.map((r) => r.body).filter((b) => b.action === "agentCall");

  test.each([
    ["manual connect", "manual", true],
    ["by-ID connect_server", "id", true],
    ["by-name connect_server", "name", true],
    ["manual connect (legacy)", "manual", false],
    ["by-ID connect_server (legacy)", "id", false],
    ["by-name connect_server (legacy)", "name", false],
  ] as const)(
    "reconnecting B during an outstanding post-502 catalog reload must not clear uncertainty about newly added A (%s)",
    async (_label, recovery, generations) => {
      const live = liveHost(["servers", "agentConnect"], { generations });
      const serverA = live.servers.shift()!; // initial catalog lists only [b]
      using _fetch = withFetch(live.fake.impl);
      const store = createMcpPanelStore();
      store.getState().setBridge(BRIDGE);
      store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/one" });
      (await live.fake.next("servers")).reply(
        live.handlers.servers!({ action: "servers", projectKey: "p" }),
      );
      await until(store, (s) => s.servers.status === "ready");
      await store.getState().connect(); // b connected
      (await live.fake.next("servers")).reply(
        live.handlers.servers!({ action: "servers", projectKey: "p" }),
      );

      // A is added on the host; named Connect opens A and returns HTTP 502.
      live.servers.unshift(serverA);
      const fail = handleToolCall("connect_server", { server: "A" }, store);
      const failReq = await live.fake.next("agentConnect");
      live.handlers.agentConnect!(failReq.body); // opens A on host
      failReq.reply({ status: 502, body: { error: "gateway lost reply" } });
      await expect(fail).rejects.toThrow("gateway lost reply");
      // Automatic post-502 catalog reload is still outstanding!
      const autoReload = await live.fake.next("servers");

      // Reconnect B while the post-502 catalog reload is still in flight.
      if (recovery === "manual") {
        await store.getState().connect();
      } else {
        const args = recovery === "id" ? { serverId: "b" } : { server: "B" };
        const rec = handleToolCall("connect_server", args, store);
        const recReq = await live.fake.next("agentConnect");
        recReq.reply(live.handlers.agentConnect!(recReq.body));
        await rec;
      }
      const postRecReload = await live.fake.next("servers");

      // While post-502 catalog is still in flight, named call to A MUST stop.
      await expect(
        handleToolCall("call_tool", { server: "A", tool: "add", arguments: { a: 1 } }, store),
      ).rejects.toThrow("Nothing ran.");

      // Fresh catalog now arrives displaying both [a, b]. A is STILL unrecovered -> named call MUST stop!
      autoReload.reply(live.handlers.servers!(autoReload.body));
      postRecReload.reply(live.handlers.servers!(postRecReload.body));
      await until(store, (s) => s.servers.status === "ready" && s.servers.value.length === 2);

      await expect(
        handleToolCall("call_tool", { server: "A", tool: "add", arguments: { a: 1 } }, store),
      ).rejects.toThrow("Nothing ran.");
      await expect(
        handleToolCall("call_tool", { server: "B", tool: "deploy", arguments: { port: 1 } }, store),
      ).rejects.toThrow("Nothing ran.");
      expect(agentCalls(live)).toEqual([]);
      expect(live.calls).toEqual([]);

      // Unaffected explicit serverId "b" works once (bound on modern host).
      await handleToolCall(
        "call_tool",
        { serverId: "b", tool: "deploy", arguments: { port: 1 } },
        store,
      );
      expect(live.calls).toEqual([{ serverId: "b", root: "/one", arguments: { port: 1 } }]);
      if (generations) {
        expect(agentCalls(live).at(-1)!.generation).toBe(live.gens.get("b"));
      }

      // Recover A explicitly -> now all saved servers [a, b] are confirmed -> named call to A runs once!
      const recA = handleToolCall("connect_server", { serverId: "a" }, store);
      const recAReq = await live.fake.next("agentConnect");
      recAReq.reply(live.handlers.agentConnect!(recAReq.body));
      await recA;
      await handleToolCall("call_tool", { server: "A", tool: "add", arguments: { a: 2 } }, store);
      expect(live.calls.at(-1)).toEqual({ serverId: "a", root: "/one", arguments: { a: 2 } });
    },
  );

  test("pre-failure in-flight and out-of-order catalog snapshots never discharge wildcard uncertainty", async () => {
    const live = liveHost(["servers", "agentConnect"], { generations: true });
    const serverA = live.servers.shift()!; // initially only [b]
    using _fetch = withFetch(live.fake.impl);
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/one" });
    (await live.fake.next("servers")).reply(
      live.handlers.servers!({ action: "servers", projectKey: "p" }),
    );
    await until(store, (s) => s.servers.status === "ready");
    await store.getState().connect();
    (await live.fake.next("servers")).reply(
      live.handlers.servers!({ action: "servers", projectKey: "p" }),
    );

    // Start two pre-failure reloads capturing stale [b] (one arrives before post-502, one after).
    const staleSnapshot = live.handlers.servers!({ action: "servers", projectKey: "p" });
    const preFailureReload = store.getState().loadServers();
    const preReq = await live.fake.next("servers");
    const latePreFailureReload = store.getState().loadServers();
    const latePreReq = await live.fake.next("servers");

    // Add A on host and hit named 502.
    live.servers.unshift(serverA);
    const fail = handleToolCall("connect_server", { server: "A" }, store);
    const failReq = await live.fake.next("agentConnect");
    live.handlers.agentConnect!(failReq.body);
    failReq.reply({ status: 502, body: { error: "lost" } });
    await expect(fail).rejects.toThrow("lost");
    const postReq = await live.fake.next("servers");

    // Reconnect B.
    await store.getState().connect();
    const afterConnectReq = await live.fake.next("servers");

    // Pre-failure snapshot [b] arrives first -> MUST NOT discharge wildcard uncertainty!
    preReq.reply(staleSnapshot);
    await preFailureReload;
    await expect(
      handleToolCall("call_tool", { server: "A", tool: "add", arguments: { a: 1 } }, store),
    ).rejects.toThrow("Nothing ran.");

    // Post-failure snapshot [a, b] arrives -> A is unrecovered -> STILL blocked!
    postReq.reply(live.handlers.servers!(postReq.body));
    afterConnectReq.reply(live.handlers.servers!(afterConnectReq.body));
    await until(store, (s) => s.servers.status === "ready" && s.servers.value.length === 2);

    // Second pre-failure snapshot [b] arrives late out-of-order -> MUST be dropped, keeping [a, b]!
    latePreReq.reply(staleSnapshot);
    await latePreFailureReload;
    expect(
      store.getState().servers.status === "ready" && store.getState().servers.value.length,
    ).toBe(2);
    await expect(
      handleToolCall("call_tool", { server: "A", tool: "add", arguments: { a: 1 } }, store),
    ).rejects.toThrow("Nothing ran.");
    expect(live.calls).toEqual([]);
  });

  test("valid prefix (ok -> okay) never permanently clears held validation in Form, JSON, across modes, or across schema revisions", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const makeTools = (spec: unknown) => [
      { name: "echo", inputSchema: { type: "object", properties: { n: spec } } },
    ];

    // 1. Form typing: o -> ok -> oka -> okay -> Ctrl+Enter MUST block; backspacing to ok dispatches once.
    live.tools.b = makeTools({ type: "integer" });
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("echo");
    store.getState().setFormValue("n", "1.5");
    live.tools.b = makeTools({ type: "string", const: "ok" });
    await store.getState().loadTools();
    store.getState().setMode("form");

    for (const typed of ["o", "ok", "oka", "okay"]) {
      store.getState().setFormValue("n", typed);
    }
    expect(store.getState().heldDrafts).toEqual({ n: "1.5" });
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    // Switching Form -> JSON -> Form preserves the block.
    store.getState().setMode("json");
    store.getState().setMode("form");
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    // Fixing back to "ok" dispatches once.
    store.getState().setFormValue("n", "ok");
    await store.getState().invoke();
    expect(live.calls).toEqual([{ serverId: "b", root: "/one", arguments: { n: "ok" } }]);

    // 2. JSON typing: {"n":"o"} -> {"n":"ok"} -> {"n":"oka"} -> {"n":"okay"} -> MUST block!
    live.calls.length = 0;
    live.tools.b = makeTools({ type: "integer" });
    await store.getState().loadTools();
    store.getState().selectTool("echo");
    store.getState().setFormValue("n", "1.5");
    live.tools.b = makeTools({ type: "string", const: "ok" });
    await store.getState().loadTools();
    for (const typed of ['{"n":"o"}', '{"n":"ok"}', '{"n":"oka"}', '{"n":"okay"}']) {
      store.getState().setJsonText(typed);
    }
    expect(store.getState().heldDrafts).toEqual({ n: "1.5" });
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    store.getState().setJsonText('{"n":"ok"}');
    await store.getState().invoke();
    expect(live.calls).toEqual([{ serverId: "b", root: "/one", arguments: { n: "ok" } }]);

    // 3. Schema revision after valid prefix re-blocks until new schema is satisfied.
    live.calls.length = 0;
    live.tools.b = makeTools({ type: "string", const: "yes" });
    await store.getState().loadTools();
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    store.getState().setJsonText('{"n":"yes"}');
    await store.getState().invoke();
    expect(live.calls).toEqual([{ serverId: "b", root: "/one", arguments: { n: "yes" } }]);
  });

  test("final-document validation preserves root const/allOf-enum and local #/properties/base refs, while preserving raw JSON fallback when nothing was held", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live, "/one");
    await store.getState().connect();

    // 1. Root const: { n: 2 } rejects {"n": 3} and accepts {"n": 2}.
    live.tools.b = [
      { name: "echo", inputSchema: { type: "object", properties: { n: { type: "integer" } } } },
    ];
    await store.getState().loadTools();
    store.getState().selectTool("echo");
    store.getState().setFormValue("n", "1.5");
    live.tools.b = [
      {
        name: "echo",
        inputSchema: {
          type: "object",
          properties: { n: { type: "integer" } },
          const: { n: 2 },
        },
      },
    ];
    await store.getState().loadTools();
    store.getState().setMode("json");
    store.getState().setJsonText('{"n":3}');
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    store.getState().setJsonText('{"n":2}');
    await store.getState().invoke();
    expect(live.calls).toEqual([{ serverId: "b", root: "/one", arguments: { n: 2 } }]);

    // 2. Root allOf enum allowing only { n: 2 } or { n: 4 } rejects { n: 3 } and accepts { n: 4 }.
    live.calls.length = 0;
    live.tools.b = [
      { name: "echo", inputSchema: { type: "object", properties: { n: { type: "integer" } } } },
    ];
    await store.getState().loadTools();
    store.getState().selectTool("echo");
    store.getState().setFormValue("n", "1.5");
    live.tools.b = [
      {
        name: "echo",
        inputSchema: {
          type: "object",
          properties: { n: { type: "integer" } },
          allOf: [{ enum: [{ n: 2 }, { n: 4 }] }],
        },
      },
    ];
    await store.getState().loadTools();
    store.getState().setJsonText('{"n":3}');
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    store.getState().setJsonText('{"n":4}');
    await store.getState().invoke();
    expect(live.calls).toEqual([{ serverId: "b", root: "/one", arguments: { n: 4 } }]);

    // 3. Local ref to #/properties/base (integer, minimum: 1): rejects { n: 0 }, accepts { n: 2 }!
    live.calls.length = 0;
    live.tools.b = [
      { name: "echo", inputSchema: { type: "object", properties: { n: { type: "integer" } } } },
    ];
    await store.getState().loadTools();
    store.getState().selectTool("echo");
    store.getState().setFormValue("n", "1.5");
    live.tools.b = [
      {
        name: "echo",
        inputSchema: {
          type: "object",
          properties: {
            base: { type: "integer", minimum: 1 },
            n: { $ref: "#/properties/base" },
          },
          allOf: [{}],
        },
      },
    ];
    await store.getState().loadTools();
    store.getState().setJsonText('{"n":0}');
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    store.getState().setJsonText('{"n":2}');
    await store.getState().invoke();
    expect(live.calls).toEqual([{ serverId: "b", root: "/one", arguments: { n: 2 } }]);

    // 4. Ordinary raw JSON fallback (NO held history) still dispatches arbitrary valid JSON objects.
    live.calls.length = 0;
    live.tools.b = [
      {
        name: "echo",
        inputSchema: {
          type: "object",
          properties: { n: { type: "integer" } },
          const: { n: 2 },
        },
      },
    ];
    await store.getState().loadTools();
    store.getState().selectTool("echo");
    store.getState().setMode("json");
    store.getState().setJsonText('{"n":3}');
    await store.getState().invoke();
    expect(live.calls).toEqual([{ serverId: "b", root: "/one", arguments: { n: 3 } }]);
  });
});

describe("review 4386 invariants", () => {
  test("same-type Form restoration retains validation history across 15 -> 150 in Form and 151 in JSON until fixed or discarded", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    live.tools.b = [
      {
        name: "echo",
        inputSchema: {
          type: "object",
          properties: { n: { type: "integer", minimum: 10, maximum: 20 } },
        },
      },
    ];
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("echo");

    // 1. Enter 1.5 -> JSON -> 150 blocked.
    store.getState().setFormValue("n", "1.5");
    store.getState().setMode("json");
    store.getState().setJsonText('{"n":150}');
    await store.getState().invoke();
    expect(live.calls).toEqual([]);

    // 2. Restore {} to Form -> type 15 then 0 (150) -> MUST block!
    store.getState().setJsonText("{}");
    store.getState().setMode("form");
    expect([
      store.getState().mode,
      store.getState().formValues.n,
      store.getState().heldDrafts,
    ]).toEqual(["form", "1.5", {}]);
    store.getState().setFormValue("n", "15");
    store.getState().setFormValue("n", "150");
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    expect(store.getState().argumentError).toContain("20");

    // 3. Switch back to JSON and edit to 151 -> MUST still block!
    store.getState().setMode("json");
    store.getState().setJsonText('{"n":151}');
    await store.getState().invoke();
    expect(live.calls).toEqual([]);

    // 4. Valid 15 in JSON dispatches once.
    store.getState().setJsonText('{"n":15}');
    await store.getState().invoke();
    expect(live.calls).toEqual([{ serverId: "b", root: "/one", arguments: { n: 15 } }]);

    // 5. Back in Form: invalid 150 blocks, valid 16 dispatches once.
    store.getState().setMode("form");
    store.getState().setFormValue("n", "150");
    await store.getState().invoke();
    expect(live.calls.length).toBe(1);
    store.getState().setFormValue("n", "16");
    await store.getState().invoke();
    expect(live.calls.at(-1)!.arguments).toEqual({ n: 16 });
  });

  test("a corrected held field is not blamed for an unrelated missing required sibling in Form or JSON", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const makeTools = (nSpec: unknown) => [
      {
        name: "echo",
        inputSchema: {
          type: "object",
          properties: { n: nSpec, limit: { type: "integer" } },
          required: ["n", "limit"],
        },
      },
    ];
    live.tools.b = makeTools({ type: "integer" });
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("echo");
    store.getState().setFormValue("n", "1.5");

    // Retype n -> string const "ok" while required limit is empty.
    live.tools.b = makeTools({ type: "string", const: "ok" });
    await store.getState().loadTools();
    store.getState().setJsonText('{"n":"ok"}');

    // In JSON: n is valid so heldDrafts must NOT blame n; invoke blocks identifying missing limit.
    expect(store.getState().heldDrafts).toEqual({});
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    expect(store.getState().argumentError).toContain("limit");
    expect(store.getState().heldDrafts).toEqual({});

    // In Form: n is "ok" and limit is empty -> heldDrafts is {}, invoke reports "limit is required."
    store.getState().setMode("form");
    expect(store.getState().heldDrafts).toEqual({});
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    expect(store.getState().argumentError).toBe("limit is required.");
    expect(store.getState().heldDrafts).toEqual({});

    // Invalid n ("okay") with missing limit DOES blame n again.
    store.getState().setFormValue("n", "okay");
    expect(store.getState().heldDrafts).toEqual({ n: "1.5" });
    store.getState().setFormValue("n", "ok");
    expect(store.getState().heldDrafts).toEqual({});

    // Entering limit: 3 without touching n succeeds once.
    store.getState().setFormValue("limit", "3");
    await store.getState().invoke();
    expect(live.calls).toEqual([{ serverId: "b", root: "/one", arguments: { n: "ok", limit: 3 } }]);
  });

  test("valid exact numeric siblings (9007199254740992 and 1.5e300) send intact alongside corrected held n in Form and JSON; precision loss and numeric strings still block", async () => {
    const live = liveHost();
    const rawBodies: string[] = [];
    const impl = ((input: string | URL | globalThis.Request, init?: RequestInit) => {
      if (typeof init?.body === "string") rawBodies.push(init.body);
      return live.fake.impl(input, init);
    }) as typeof fetch;
    using _fetch = withFetch(impl);
    const makeTools = (nSpec: unknown) => [
      {
        name: "echo",
        inputSchema: {
          type: "object",
          properties: { n: nSpec, amount: { type: "number" } },
          required: ["n"],
        },
      },
    ];
    live.tools.b = makeTools({ type: "integer" });
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("echo");
    store.getState().setFormValue("n", "1.5");
    live.tools.b = makeTools({ type: "string", const: "ok" });
    await store.getState().loadTools();

    // JSON mode: exact 9007199254740992 and 1.5e300 send as numeric values.
    for (const [text, expected, wireToken] of [
      ['{"n":"ok","amount":9007199254740992}', 9007199254740992, '"amount":9007199254740992'],
      ['{"n":"ok","amount":1.5e300}', 1.5e300, '"amount":1.5e+300'],
    ] as const) {
      store.getState().setJsonText(text);
      expect(store.getState().heldDrafts).toEqual({});
      await store.getState().invoke();
      const last = live.calls.at(-1)!.arguments as Record<string, unknown>;
      expect(last).toEqual({ n: "ok", amount: expected });
      expect(typeof last.amount).toBe("number");
      expect(rawBodies.at(-1)).toContain(wireToken);
    }

    // Form mode: exact 9007199254740992 and 1.5e300 send as numeric values.
    store.getState().setMode("form");
    for (const [text, expected, wireToken] of [
      ["9007199254740992", 9007199254740992, '"amount":9007199254740992'],
      ["1.5e300", 1.5e300, '"amount":1.5e+300'],
    ] as const) {
      store.getState().setFormValue("amount", text);
      expect(store.getState().heldDrafts).toEqual({});
      await store.getState().invoke();
      const last = live.calls.at(-1)!.arguments as Record<string, unknown>;
      expect(last).toEqual({ n: "ok", amount: expected });
      expect(typeof last.amount).toBe("number");
      expect(rawBodies.at(-1)).toContain(wireToken);
    }
    expect(live.calls.length).toBe(4);

    // Genuine precision loss (9007199254740993, 1e309) and numeric string ("9007199254740992") still block!
    store.getState().setFormValue("amount", "9007199254740993");
    await store.getState().invoke();
    store.getState().setFormValue("amount", "1e309");
    await store.getState().invoke();
    store.getState().setMode("json");
    store.getState().setJsonText('{"n":"ok","amount":9007199254740993}');
    await store.getState().invoke();
    store.getState().setJsonText('{"n":"ok","amount":"9007199254740992"}');
    await store.getState().invoke();
    expect(live.calls.length).toBe(4);
  });
});

describe("review 4393 invariants", () => {
  function rawSchemaFetch(
    rawToolsJson: () => string,
    calls: Array<{ tool: string; rawBody: string; arguments: Record<string, unknown> }>,
  ) {
    let connected = false;
    return (async (_input: string | URL | globalThis.Request, init?: RequestInit) => {
      const rawBody = String(init?.body ?? "");
      const body = JSON.parse(rawBody) as Record<string, unknown>;
      const action = body.action as string;
      if (action === "servers") {
        return new Response(
          JSON.stringify({
            durationMs: 1,
            result: {
              servers: [
                {
                  id: "b",
                  label: "B",
                  transport: "http",
                  url: "http://example.test/mcp",
                  headerNames: [],
                  envNames: [],
                  selected: true,
                  connected,
                  ...(connected ? { generation: 1 } : {}),
                },
              ],
            },
          }),
          { status: 200 },
        );
      }
      if (action === "connect") {
        connected = true;
        return new Response(
          `{"durationMs":1,"generation":1,"result":{"serverId":"b","info":{"name":"B"},"tools":${rawToolsJson()}}}`,
          { status: 200 },
        );
      }
      if (action === "agentConnect") {
        connected = true;
        return new Response(
          JSON.stringify({
            durationMs: 1,
            generation: 1,
            result: { serverId: "b", agent: { connected: true } },
          }),
          { status: 200 },
        );
      }
      if (action === "tools") {
        return new Response(
          `{"durationMs":1,"generation":1,"result":{"tools":${rawToolsJson()}}}`,
          { status: 200 },
        );
      }
      if (action === "call") {
        const args = (body.arguments ?? {}) as Record<string, unknown>;
        calls.push({ tool: String(body.tool), rawBody, arguments: args });
        return new Response(
          JSON.stringify({
            durationMs: 1,
            generation: 1,
            result: { content: [{ type: "text", text: "ok" }] },
          }),
          { status: 200 },
        );
      }
      return new Response(JSON.stringify({ error: `unexpected ${action}` }), { status: 400 });
    }) as typeof fetch;
  }

  test("host lossy numeric schema constraints block invalid calls in Form and JSON (held + cold manual/agent) while allowing valid exact large numbers and unrelated tools", async () => {
    const calls: Array<{ tool: string; rawBody: string; arguments: Record<string, unknown> }> = [];
    let rawTools = "[]";
    using _fetch = withFetch(rawSchemaFetch(() => rawTools, calls));

    const makePair = (nSpec: string, amountConstraint: string) =>
      `[
        {"name":"capped","inputSchema":{"type":"object","properties":{"n":${nSpec},"amount":{"type":"number",${amountConstraint}}},"required":["n"]}},
        {"name":"nested_cap","inputSchema":{"type":"object","$defs":{"cap":{"type":"number","maximum":9223372036854775807}},"properties":{"n":${nSpec},"amount":{"$ref":"#/$defs/cap"}}}},
        {"name":"mult_cap","inputSchema":{"type":"object","properties":{"n":${nSpec},"amount":{"type":"number","multipleOf":9007199254740993}}}},
        {"name":"free_tool","inputSchema":{"type":"object","properties":{"amount":{"type":"number"}}}}
      ]`;

    const openStore = async (discovery: "manual" | "agent") => {
      const store = createMcpPanelStore();
      store.getState().setBridge(BRIDGE);
      store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/one" });
      await until(store, (s) => s.servers.status === "ready");
      if (discovery === "manual") {
        await store.getState().connect();
      } else {
        await handleToolCall("connect_server", { serverId: "b" }, store);
        await until(store, (s) => s.tools.status === "ready");
      }
      return store;
    };

    // 1. maximum: 9223372036854775807 vs 9223372036854776000 (held + cold manual + cold agent).
    for (const [constraint, badAmount, okAmount] of [
      ['"maximum":9223372036854775807', "9223372036854776000", "9007199254740992"],
      ['"minimum":9007199254740993', "9007199254740992", "1.5e300"],
      ['"const":9007199254740993', "9007199254740992", null],
      ['"enum":[9007199254740993]', "9007199254740992", null],
    ] as const) {
      calls.length = 0;
      rawTools = makePair('{"type":"integer"}', constraint);
      const store = await openStore("manual");
      store.getState().selectTool("capped");
      store.getState().setFormValue("n", "1.5");
      rawTools = makePair('{"type":"string","const":"ok"}', constraint);
      await store.getState().loadTools();

      // JSON mode with corrected held n: badAmount MUST block with 0 calls.
      store.getState().setJsonText(`{"n":"ok","amount":${badAmount}}`);
      await store.getState().invoke();
      expect(calls).toEqual([]);
      expect(store.getState().argumentError).toBeTruthy();

      // Numeric string for const/enum 9007199254740993 MUST also block (no string conflation).
      store.getState().setJsonText('{"n":"ok","amount":"9007199254740993"}');
      await store.getState().invoke();
      expect(calls).toEqual([]);

      // Form mode with corrected held n: badAmount MUST block with 0 calls.
      store.getState().setJsonText('{"n":"ok"}');
      store.getState().setMode("form");
      store.getState().setFormValue("amount", badAmount);
      await store.getState().invoke();
      expect(calls).toEqual([]);

      // Valid large exact amount (allowed by the host constraint) still succeeds in Form and JSON.
      if (okAmount !== null) {
        store.getState().setFormValue("amount", okAmount);
        await store.getState().invoke();
        expect(calls.length).toBe(1);
        expect(typeof calls[0]!.arguments.amount).toBe("number");
        store.getState().setMode("json");
        store.getState().setJsonText(`{"n":"ok","amount":${okAmount}}`);
        await store.getState().invoke();
        expect(calls.length).toBe(2);
      }
    }

    // 2. Cold manual and cold agent discovery (no held field) still block lossy maximum 9223372036854775807
    //    and nested $ref cap, while unrelated free_tool sends 9007199254740992 and 1.5e300 cleanly.
    for (const discovery of ["manual", "agent"] as const) {
      calls.length = 0;
      rawTools = makePair('{"type":"string","const":"ok"}', '"maximum":9223372036854775807');
      const store = await openStore(discovery);
      store.getState().selectTool("capped");
      store.getState().setFormValue("n", "ok");
      store.getState().setFormValue("amount", "9223372036854776000");
      await store.getState().invoke();
      expect(calls).toEqual([]);

      store.getState().setMode("json");
      store.getState().setJsonText('{"n":"ok","amount":9223372036854776000}');
      await store.getState().invoke();
      expect(calls).toEqual([]);

      // Nested $ref cap blocks 9223372036854776000 too.
      store.getState().selectTool("nested_cap");
      store.getState().setFormValue("n", "ok");
      store.getState().setFormValue("amount", "9223372036854776000");
      await store.getState().invoke();
      expect(calls).toEqual([]);

      // Unprovable lossy multipleOf blocks conservatively with pointer + raw text.
      store.getState().selectTool("mult_cap");
      store.getState().setFormValue("n", "ok");
      store.getState().setFormValue("amount", "9007199254740992");
      await store.getState().invoke();
      expect(calls).toEqual([]);
      expect(store.getState().argumentError).toContain("#/properties/amount/multipleOf");
      expect(store.getState().argumentError).toContain("9007199254740993");

      // Unrelated tool in the same response is NOT affected and sends exact large values.
      store.getState().selectTool("free_tool");
      store.getState().setFormValue("amount", "9007199254740992");
      await store.getState().invoke();
      store.getState().setFormValue("amount", "1.5e300");
      await store.getState().invoke();
      expect(calls.map((c) => c.arguments)).toEqual([
        { amount: 9007199254740992 },
        { amount: 1.5e300 },
      ]);
    }
  });

  test("JSON precision, overflow, and syntax errors attribute to the offending field on the first attempt without blaming valid corrected n", async () => {
    const live = liveHost();
    using _fetch = withFetch(live.fake.impl);
    const makeTools = (nSpec: unknown, mSpec: unknown) => [
      {
        name: "echo",
        inputSchema: {
          type: "object",
          properties: { n: nSpec, m: mSpec, amount: { type: "number" } },
          required: ["n"],
        },
      },
    ];
    live.tools.b = makeTools({ type: "integer" }, { type: "integer" });
    const store = await openPanel(live, "/one");
    await store.getState().connect();
    store.getState().selectTool("echo");
    store.getState().setFormValue("n", "1.5");
    store.getState().setFormValue("m", "2.5");

    // Retype n -> string const "ok", m -> string -> both held in JSON.
    live.tools.b = makeTools({ type: "string", const: "ok" }, { type: "string" });
    await store.getState().loadTools();
    expect(store.getState().heldDrafts).toEqual({ n: "1.5", m: "2.5" });

    // Correct n and m, then enter precision-losing 9007199254740993 and overflow 1e309 for amount.
    for (const [badToken, text] of [
      ["9007199254740993", '{"n":"ok","m":"good","amount":9007199254740993}'],
      ["1e309", '{"n":"ok","m":"good","amount":1e309}'],
    ] as const) {
      store.getState().setJsonText(text);
      expect(store.getState().heldDrafts).toEqual({});
      await store.getState().invoke();
      expect(live.calls).toEqual([]);
      expect(store.getState().heldDrafts).toEqual({});
      expect(store.getState().argumentError).toContain("amount");
      expect(store.getState().argumentError).toContain(badToken);
      expect(store.getState().argumentError).not.toContain("Fix or discard");
    }

    // With unrelated m STILL genuinely missing/held, valid n is NOT blamed, m stays held,
    // and first invoke still surfaces the amount precision error with zero dispatch.
    store.getState().setJsonText('{"n":"ok","amount":9007199254740993}');
    expect(store.getState().heldDrafts).toEqual({ m: "2.5" });
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    expect(store.getState().argumentError).toContain("amount");
    expect(store.getState().argumentError).toContain("9007199254740993");

    // Incomplete JSON surfaces JSON syntax error on first attempt (not generic held-draft blame).
    store.getState().setJsonText('{"n":"ok","m":"good","amount":');
    await store.getState().invoke();
    expect(live.calls).toEqual([]);
    expect(store.getState().argumentError).toContain("not valid JSON");

    // Fixing amount (and keeping n untouched) restores successful invocation immediately.
    store.getState().setJsonText('{"n":"ok","m":"good","amount":9007199254740992}');
    expect(store.getState().heldDrafts).toEqual({});
    await store.getState().invoke();
    expect(live.calls).toEqual([
      { serverId: "b", root: "/one", arguments: { n: "ok", m: "good", amount: 9007199254740992 } },
    ]);
  });
});

describe("review 4401 invariants", () => {
  function rawWireFetch(
    rawToolsJson: () => string,
    calls: Array<{ tool: string; rawBody: string; arguments: Record<string, unknown> }>,
  ) {
    let connected = false;
    return (async (_input: string | URL | globalThis.Request, init?: RequestInit) => {
      const rawBody = String(init?.body ?? "");
      const body = JSON.parse(rawBody) as Record<string, unknown>;
      const action = body.action as string;
      if (action === "servers") {
        return new Response(
          JSON.stringify({
            durationMs: 1,
            result: {
              servers: [
                {
                  id: "b",
                  label: "B",
                  transport: "http",
                  url: "http://example.test/mcp",
                  headerNames: [],
                  envNames: [],
                  selected: true,
                  connected,
                  ...(connected ? { generation: 1 } : {}),
                },
              ],
            },
          }),
          { status: 200 },
        );
      }
      if (action === "connect") {
        connected = true;
        return new Response(
          `{"durationMs":1,"generation":1,"result":{"serverId":"b","info":{"name":"B"},"tools":${rawToolsJson()}}}`,
          { status: 200 },
        );
      }
      if (action === "tools") {
        return new Response(
          `{"durationMs":1,"generation":1,"result":{"tools":${rawToolsJson()}}}`,
          { status: 200 },
        );
      }
      if (action === "call") {
        const args = (body.arguments ?? {}) as Record<string, unknown>;
        calls.push({ tool: String(body.tool), rawBody, arguments: args });
        return new Response(
          JSON.stringify({
            durationMs: 1,
            generation: 1,
            result: { content: [{ type: "text", text: "ok" }] },
          }),
          { status: 200 },
        );
      }
      return new Response(JSON.stringify({ error: `unexpected ${action}` }), { status: 400 });
    }) as typeof fetch;
  }

  test("combined inclusive and lossy exclusive bounds hold regardless of JSON member order in Form and JSON", async () => {
    const calls: Array<{ tool: string; rawBody: string; arguments: Record<string, unknown> }> = [];
    const rawTools = `[
      {"name":"upper_excl_first","inputSchema":{"type":"object","properties":{"amount":{"type":"number","exclusiveMaximum":9007199254740993,"maximum":10000000000000000}}}},
      {"name":"upper_incl_first","inputSchema":{"type":"object","properties":{"amount":{"type":"number","maximum":10000000000000000,"exclusiveMaximum":9007199254740993}}}},
      {"name":"lower_excl_first","inputSchema":{"type":"object","properties":{"amount":{"type":"number","exclusiveMinimum":9007199254740993,"minimum":0}}}},
      {"name":"lower_incl_first","inputSchema":{"type":"object","properties":{"amount":{"type":"number","minimum":0,"exclusiveMinimum":9007199254740993}}}}
    ]`;
    using _fetch = withFetch(rawWireFetch(() => rawTools, calls));
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/one" });
    await until(store, (s) => s.servers.status === "ready");
    await store.getState().connect();

    // Upper bound pair: 9007199254740994 MUST be refused in either order; 9007199254740992 succeeds.
    for (const toolName of ["upper_excl_first", "upper_incl_first"] as const) {
      calls.length = 0;
      store.getState().selectTool(toolName);
      store.getState().setFormValue("amount", "9007199254740994");
      await store.getState().invoke();
      expect(calls).toEqual([]);
      expect(store.getState().argumentError).toContain("9007199254740993");

      store.getState().setMode("json");
      store.getState().setJsonText('{"amount":9007199254740994}');
      await store.getState().invoke();
      expect(calls).toEqual([]);

      store.getState().setJsonText('{"amount":9007199254740992}');
      await store.getState().invoke();
      expect(calls.length).toBe(1);
      expect(calls[0]!.arguments).toEqual({ amount: 9007199254740992 });
    }

    // Lower bound pair: 9007199254740992 MUST be refused in either order; 9007199254740994 succeeds.
    for (const toolName of ["lower_excl_first", "lower_incl_first"] as const) {
      calls.length = 0;
      store.getState().selectTool(toolName);
      store.getState().setFormValue("amount", "9007199254740992");
      await store.getState().invoke();
      expect(calls).toEqual([]);
      expect(store.getState().argumentError).toContain("9007199254740993");

      store.getState().setMode("json");
      store.getState().setJsonText('{"amount":9007199254740992}');
      await store.getState().invoke();
      expect(calls).toEqual([]);

      store.getState().setJsonText('{"amount":9007199254740994}');
      await store.getState().invoke();
      expect(calls.length).toBe(1);
      expect(calls[0]!.arguments).toEqual({ amount: 9007199254740994 });
    }
  });

  test("$ref error diagnostics identify the actual failing constraint instead of quoting an unrelated sibling limit", async () => {
    const calls: Array<{ tool: string; rawBody: string; arguments: Record<string, unknown> }> = [];
    const rawTools = `[
      {
        "name":"job",
        "inputSchema":{
          "type":"object",
          "$defs":{"retryLimit":{"type":"integer","maximum":10}},
          "properties":{
            "retries":{"$ref":"#/$defs/retryLimit"},
            "directCap":{"type":"integer","maximum":5},
            "siblingRef":{"$ref":"#/properties/directCap"},
            "budget":{"type":"number","maximum":9223372036854775807},
            "budgetRef":{"$ref":"#/properties/budget"}
          }
        }
      }
    ]`;
    using _fetch = withFetch(rawWireFetch(() => rawTools, calls));
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/one" });
    await until(store, (s) => s.servers.status === "ready");
    await store.getState().connect();
    store.getState().selectTool("job");

    // retries=11 fails $defs/retryLimit (max 10) -> MUST report retries + 10, NEVER budget's 9223372036854775807!
    store.getState().setMode("json");
    store.getState().setJsonText('{"retries":11}');
    await store.getState().invoke();
    expect(calls).toEqual([]);
    expect(store.getState().argumentError).toContain("retries");
    expect(store.getState().argumentError).toContain("10");
    expect(store.getState().argumentError).not.toContain("9223372036854775807");

    // siblingRef=6 fails #/properties/directCap (max 5) -> reports siblingRef + 5, NEVER 9223372036854775807.
    store.getState().setJsonText('{"siblingRef":6}');
    await store.getState().invoke();
    expect(calls).toEqual([]);
    expect(store.getState().argumentError).toContain("siblingRef");
    expect(store.getState().argumentError).toContain("5");
    expect(store.getState().argumentError).not.toContain("9223372036854775807");

    // directCap=6 (direct unchanged constraint) -> reports directCap + 5, NEVER 9223372036854775807.
    store.getState().setJsonText('{"directCap":6}');
    await store.getState().invoke();
    expect(calls).toEqual([]);
    expect(store.getState().argumentError).toContain("directCap");
    expect(store.getState().argumentError).toContain("5");
    expect(store.getState().argumentError).not.toContain("9223372036854775807");

    // budgetRef=9223372036854776000 (real $ref to lossy budget) -> DOES report budgetRef + 9223372036854775807.
    store.getState().setJsonText('{"budgetRef":9223372036854776000}');
    await store.getState().invoke();
    expect(calls).toEqual([]);
    expect(store.getState().argumentError).toContain("budgetRef");
    expect(store.getState().argumentError).toContain("9223372036854775807");

    // Valid retries=10 dispatches cleanly once.
    store.getState().setJsonText('{"retries":10}');
    await store.getState().invoke();
    expect(calls.length).toBe(1);
    expect(calls[0]!.arguments).toEqual({ retries: 10 });
  });
});

describe("review 4405 invariants", () => {
  test("embedded schema with its own $id (or draft-04 id) reports its own failing limit instead of an outer identically-spelled $defs pointer", async () => {
    const calls: Array<{ tool: string; rawBody: string; arguments: Record<string, unknown> }> = [];
    let connected = false;
    const rawTools = `[
      {
        "name":"job_embedded_id",
        "inputSchema":{
          "type":"object",
          "$defs":{"limit":{"type":"number","maximum":9223372036854775807}},
          "properties":{
            "budget":{"$ref":"#/$defs/limit"},
            "retries":{
              "$id":"https://example.test/retries.json",
              "$defs":{"limit":{"type":"integer","maximum":10}},
              "$ref":"#/$defs/limit"
            }
          }
        }
      },
      {
        "name":"job_draft4_id",
        "inputSchema":{
          "$schema":"http://json-schema.org/draft-04/schema#",
          "type":"object",
          "definitions":{"limit":{"type":"number","maximum":9223372036854775807}},
          "properties":{
            "budget":{"$ref":"#/definitions/limit"},
            "retries":{
              "id":"https://example.test/retries-d4.json",
              "definitions":{"limit":{"type":"integer","maximum":10}},
              "$ref":"#/definitions/limit"
            }
          }
        }
      }
    ]`;
    using _fetch = withFetch((async (
      _input: string | URL | globalThis.Request,
      init?: RequestInit,
    ) => {
      const rawBody = String(init?.body ?? "");
      const body = JSON.parse(rawBody) as Record<string, unknown>;
      const action = body.action as string;
      if (action === "servers") {
        return new Response(
          JSON.stringify({
            durationMs: 1,
            result: {
              servers: [
                {
                  id: "b",
                  label: "B",
                  transport: "http",
                  url: "http://example.test/mcp",
                  headerNames: [],
                  envNames: [],
                  selected: true,
                  connected,
                  ...(connected ? { generation: 1 } : {}),
                },
              ],
            },
          }),
          { status: 200 },
        );
      }
      if (action === "connect") {
        connected = true;
        return new Response(
          `{"durationMs":1,"generation":1,"result":{"serverId":"b","info":{"name":"B"},"tools":${rawTools}}}`,
          { status: 200 },
        );
      }
      if (action === "tools") {
        return new Response(`{"durationMs":1,"generation":1,"result":{"tools":${rawTools}}}`, {
          status: 200,
        });
      }
      if (action === "call") {
        const args = (body.arguments ?? {}) as Record<string, unknown>;
        calls.push({ tool: String(body.tool), rawBody, arguments: args });
        return new Response(
          JSON.stringify({
            durationMs: 1,
            generation: 1,
            result: { content: [{ type: "text", text: "ok" }] },
          }),
          { status: 200 },
        );
      }
      return new Response(JSON.stringify({ error: `unexpected ${action}` }), { status: 400 });
    }) as typeof fetch);

    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/one" });
    await until(store, (s) => s.servers.status === "ready");
    await store.getState().connect();

    for (const toolName of ["job_embedded_id", "job_draft4_id"] as const) {
      calls.length = 0;
      store.getState().selectTool(toolName);
      store.getState().setMode("json");

      // retries=11 -> 0 calls, names retries + 10, NEVER outer budget's 9223372036854775807.
      store.getState().setJsonText('{"retries":11}');
      await store.getState().invoke();
      expect(calls).toEqual([]);
      expect(store.getState().argumentError).toContain("retries");
      expect(store.getState().argumentError).toContain("10");
      expect(store.getState().argumentError).not.toContain("9223372036854775807");

      // Outer same-resource ref budget=9223372036854776000 STILL reports budget + 9223372036854775807.
      store.getState().setJsonText('{"budget":9223372036854776000}');
      await store.getState().invoke();
      expect(calls).toEqual([]);
      expect(store.getState().argumentError).toContain("budget");
      expect(store.getState().argumentError).toContain("9223372036854775807");

      // retries=10 dispatches cleanly once.
      store.getState().setJsonText('{"retries":10}');
      await store.getState().invoke();
      expect(calls.length).toBe(1);
      expect(calls[0]!.arguments).toEqual({ retries: 10 });
    }
  });
});

describe("native MCP catalog and server controls", () => {
  test("browses scoped opaque records without reading them and preserves independent list errors", async () => {
    const fake = fakeHost({
      resources: () =>
        ok({
          resources: [],
          resourcesError: "List refused",
          resourceTemplates: [
            {
              id: "opaque-1",
              name: "Routes",
              uriTemplate: "example://{+path}",
              variables: ["path"],
            },
          ],
          templatesError: null,
        }),
      prompts: () =>
        ok({
          prompts: [{ id: "opaque-2", name: "Name", arguments: [{ name: "x", required: true }] }],
        }),
      readResource: () => ok({ contents: [{ text: "ok" }] }),
      getPrompt: () => ok({ messages: [] }),
    });
    const h = createBridgeHost(BRIDGE, fake.impl);
    const scope = ["p1", "owner", "server", 7] as const;
    const resources = await h.catalog!("resources", ...scope);
    expect(resources.value.resourcesError).toBe("List refused");
    expect(resources.value.templatesError).toBeUndefined();
    expect(resources.value.items[0]?.variables).toEqual(["path"]);
    const prompts = await h.catalog!("prompts", ...scope);
    expect(fake.actions()).toEqual(["resources@p1", "prompts@p1"]);
    await h.read!("readResource", ...scope, resources.value.items[0]!.id, { path: "test" });
    await h.read!("getPrompt", ...scope, prompts.value.items[0]!.id, { x: "ask" });
    for (const r of fake.requests)
      expect(r.body).toMatchObject({
        projectKey: "p1",
        ownerKey: "owner",
        serverId: "server",
        generation: 7,
      });
    expect(fake.requests.slice(2).map((r) => [r.body.id, r.body.arguments])).toEqual([
      ["opaque-1", { path: "test" }],
      ["opaque-2", { x: "ask" }],
    ]);
  });

  test("snapshot and partial edits carry no saved secrets, and distinguish clearing from omission", async () => {
    const server = {
      id: "s",
      name: "Test",
      label: "Test",
      cwd: "/typed",
      transport: "stdio",
      command: "test",
      commandLine: "test --private",
      headers: [],
      env: [{ id: "r", name: "TOKEN", enabled: true, hasValue: true, value: "private" }],
    };
    const snapshot = { servers: [server], imports: [] };
    const fake = fakeHost({
      serverConfig: () => ok(snapshot),
      configureServer: () => ok(snapshot),
    });
    const h = createBridgeHost(BRIDGE, fake.impl);
    const list = await h.config!("default", "general");
    expect(JSON.stringify(list.value)).not.toContain("private");
    const row = { op: "editRow", serverId: "s", kind: "env", rowId: "r" } as const;
    await h.config!("default", "general", { ...row, name: "NEW" });
    await h.config!("default", "general", { ...row, value: "" });
    expect(fake.requests.map((r) => r.body)).toEqual([
      { action: "serverConfig", projectKey: "default", ownerKey: "general" },
      {
        action: "configureServer",
        projectKey: "default",
        ownerKey: "general",
        change: { ...row, name: "NEW" },
      },
      {
        action: "configureServer",
        projectKey: "default",
        ownerKey: "general",
        change: { ...row, value: "" },
      },
    ]);
  });

  test("retains per-kind partial status on the calling thread only", async () => {
    const live = liveHost(["connect"], { generations: true });
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live);
    const pending = store.getState().connect();
    const req = await live.fake.next("connect");
    const reply = live.handlers.connect!(req.body);
    const body = reply.body as { result: Record<string, unknown> };
    const catalog = {
      tools: { status: "ok", count: 1 },
      resources: { status: "error", count: 0, error: "first owner only" },
      prompts: { status: "unsupported", count: 0 },
    };
    Object.assign(body.result, { catalog, status: "partial" });
    req.reply(reply);
    await pending;
    expect(store.getState().connection).toMatchObject({ status: "connected", catalog });
    store.getState().setContext({ ...store.getState().context!, ownerKey: "other" });
    expect(JSON.stringify(store.getState().connection)).not.toContain("first owner only");
  });

  test("an acknowledged cancellation cannot adopt its delayed opening reply", async () => {
    const live = liveHost(["connect"], { generations: true });
    using _fetch = withFetch(live.fake.impl);
    const store = await openPanel(live);
    const opened = store.getState().connect(),
      req = await live.fake.next("connect");
    const old = live.handlers.connect!(req.body);
    await store.getState().disconnect(true);
    req.reply(old);
    await opened;
    expect(store.getState().catalogGeneration()).toBeUndefined();
    expect(store.getState().connection.status).toBe("disconnected");
    expect(live.calls).toEqual([]);
  });

  test.each([
    ["success on a modern host", "success", true],
    ["failure on a modern host", "failure", true],
    ["success on a legacy host", "success", false],
    ["failure on a legacy host", "failure", false],
  ] as const)(
    "a failed cancellation keeps a reconnect uncertain after its delayed %s",
    async (_label, outcome, generations) => {
      const live = liveHost(["connect", "disconnect"], { generations });
      using _fetch = withFetch(live.fake.impl);
      const store = await openPanel(live);
      const first = store.getState().connect();
      const initial = await live.fake.next("connect");
      initial.reply(live.handlers.connect!(initial.body));
      await first;
      expect(store.getState().catalogGeneration()).toBe(generations ? 1 : undefined);

      const opening = store.getState().connect();
      const request = await live.fake.next("connect");
      // The host may have opened a replacement even if its answer is lost.
      const reply = live.handlers.connect!(request.body);
      const cancelling = store.getState().disconnect(true);
      (await live.fake.next("disconnect")).reply({ status: 500, body: "cancel failed" });
      await cancelling;
      request.reply(outcome === "success" ? reply : { status: 500, body: "connect reply lost" });
      await opening;
      await store.getState().loadServers();
      store.getState().selectServer("a");
      store.getState().selectServer("b");

      expect(store.getState().connection.status).toBe("disconnected");
      expect(store.getState().catalogGeneration()).toBeUndefined();
      await expect(
        handleToolCall("call_tool", { serverId: "b", tool: "deploy" }, store),
      ).rejects.toThrow("connect it again first");
      expect(live.fake.requests.filter((r) => r.body.action === "agentCall")).toEqual([]);

      const retry = store.getState().connect();
      const retried = await live.fake.next("connect");
      retried.reply(live.handlers.connect!(retried.body));
      await retry;
      expect(store.getState().connection.status).toBe("connected");
      expect(store.getState().catalogGeneration()).toBe(generations ? 3 : undefined);
    },
  );

  test("selectServer publishes the generation it adopts from a remote catalog entry", async () => {
    const live = liveHost(["servers"], { generations: true });
    using _fetch = withFetch(live.fake.impl);
    const store = createMcpPanelStore();
    store.getState().setBridge(BRIDGE);
    store.getState().setContext({ ownerKey: "o", projectId: "p", workspaceRoot: "/w1" });
    const initial = await live.fake.next("servers");
    initial.reply(live.handlers.servers!(initial.body));
    await until(store, (s) => s.servers.status === "ready");

    live.sessions.set("a", undefined);
    live.replace("a");
    const loading = store.getState().loadServers();
    const catalog = await live.fake.next("servers");
    const snapshot = live.handlers.servers!(catalog.body);
    // Connecting B makes the in-flight list too old to seed session records for A.
    await store.getState().connect();
    catalog.reply(snapshot);
    await loading;
    store.getState().selectServer("a");
    expect(store.getState().connection).toMatchObject({
      status: "connected",
      serverId: "a",
      generation: live.gens.get("a"),
    });
    expect(store.getState().catalogGeneration()).toBe(live.gens.get("a"));
    const refresh = await live.fake.next("servers");
    refresh.reply(live.handlers.servers!(refresh.body));
    await until(store, (s) => s.tools.status === "ready");
  });
});

describe("Edit blur", () => {
  test.each([
    ["Replace URL", "", "https://saved.test", false],
    ["Replace command", "", "saved-command", false],
    ["Replace value for TOKEN", "", "Saved value", true],
    ["Name", "Saved name", undefined, false],
  ] as const)("%s preserves replacements and allows ordinary fields to clear", async (label, value, placeholder, secret) => {
    const window = new Window();
    const globals = { window, document: window.document, IS_REACT_ACT_ENVIRONMENT: true };
    const original = Object.getOwnPropertyDescriptors(globalThis);
    for (const [key, value] of Object.entries(globals)) {
      Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
    }
    // React DOM must initialize after the DOM exists for input event support.
    const { createRoot } = await import("react-dom/client");
    const container = window.document.createElement("div");
    window.document.body.append(container);
    const root = createRoot(container as unknown as HTMLElement);
    const saved: string[] = [];
    try {
      await act(async () => {
        root.render(createElement(Edit, {
          label,
          value,
          placeholder,
          secret,
          onSave: async (next) => {
            saved.push(next);
            return true;
          },
        }));
      });
      const input = container.querySelector("input")!;
      const change = async (value: string) => {
        await act(async () => {
          // Use the native setter to model typing, bypassing React's value tracker.
          const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value")!.set!;
          setter.call(input, value);
          input.dispatchEvent(new window.Event("input", { bubbles: true }));
        });
      };
      const blur = async () => {
        await act(async () => {
          input.dispatchEvent(new window.FocusEvent("focusout", { bubbles: true }));
        });
      };
      await blur();
      expect(saved).toEqual([]);
      await change("replacement");
      await change("");
      await blur();
      expect(saved).toEqual(value === "" ? [] : [""]);
      // Resetting the draft restores the displayed value after the blur.
      expect(input.value).toBe(value);
      expect(input.placeholder).toBe(placeholder ?? "");
      await change("replacement");
      await blur();
      expect(saved.at(-1)).toBe("replacement");
    } finally {
      await act(async () => root.unmount());
      await window.happyDOM.close();
      for (const key of Object.keys(globals)) {
        if (original[key]) Object.defineProperty(globalThis, key, original[key]!);
        else Reflect.deleteProperty(globalThis, key);
      }
    }
  });
});

test("binds the protocol log and clear to the owner's log generation after disconnect", async () => {
  const entry = {
    id: 19,
    at: 1,
    kind: "closed",
    rpcId: null,
    method: null,
    isError: false,
    message: null,
    text: null,
  };
  const fake = fakeHost({
    servers: () =>
      ok({ servers: [{ id: "s", transport: "stdio", connected: false, logGeneration: 8 }] }),
    protocolLog: () => ({ body: { error: null, result: { entries: [entry] }, generation: 8 } }),
    clearProtocolLog: () => ({ body: { error: null, result: { entries: [] }, generation: 8 } }),
  });
  const host = createBridgeHost(BRIDGE, fake.impl);
  const [s] = (await host.servers("default")).value;
  expect(s!.generation).toBeUndefined();
  expect(s!.logGeneration).toBe(8);
  const scope = ["default", "owner", s!.id, s!.logGeneration!] as const;
  expect((await host.log!("protocolLog", ...scope)).value).toEqual([entry]);
  expect((await host.log!("clearProtocolLog", ...scope)).value).toEqual([]);
  expect(fake.requests.slice(1).map((r) => r.body)).toEqual(
    ["protocolLog", "clearProtocolLog"].map((action) => ({
      action,
      projectKey: "default",
      ownerKey: "owner",
      serverId: "s",
      generation: 8,
    })),
  );
});
