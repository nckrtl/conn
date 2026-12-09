import { afterEach, beforeEach, describe, expect, test } from "bun:test";

import { notesStore } from "@/notes";
import { panel } from "@/panel";
import {
  connectConnPanel,
  definePanel,
  defineTool,
  STANDALONE_OWNER_KEY,
  t,
  validateManifest,
} from "@conn/panel-sdk";

import { hostPanelCallJs, hostToolCallJs, LIGHT_THEME, THREAD_CONTEXT } from "../host-sim";

function fakeRoot() {
  const props = new Map<string, string>();
  const classes = new Set<string>();
  return {
    dataset: {} as Record<string, string>,
    classList: {
      toggle: (name: string, on: boolean) => (on ? classes.add(name) : classes.delete(name)),
      contains: (name: string) => classes.has(name),
    },
    style: {
      colorScheme: "",
      setProperty: (key: string, value: string) => props.set(key, value),
      getPropertyValue: (key: string) => props.get(key) ?? "",
    },
  };
}

/** Installs a minimal `window` so the host's own JS strings can run against it. */
function installWindow(search = "") {
  const root = fakeRoot();
  const win = { location: { search }, document: { documentElement: root } };
  (globalThis as { window?: unknown }).window = win;
  return { win: win as unknown as Window, root };
}

function runHostJs<T = unknown>(code: string): T {
  return (0, eval)(code) as T;
}

beforeEach(() => notesStore.reset());

afterEach(() => {
  delete (globalThis as { window?: unknown }).window;
  notesStore.reset();
});

describe("connectConnPanel", () => {
  test("starts standalone with no host and still runs tools", async () => {
    const { win } = installWindow();
    const client = connectConnPanel(panel, { window: win });
    expect(client.getState().mode).toBe("standalone");
    const result = await client.call("add_note", { text: " Offline " });
    expect(result).toEqual({
      note: { id: 1, text: "Offline", tone: "info" },
      ownerKey: STANDALONE_OWNER_KEY,
      count: 1,
    });
  });

  test("drains calls Conn queued before the module script registered", () => {
    const { win, root } = installWindow();
    runHostJs(hostPanelCallJs("theme", LIGHT_THEME));
    runHostJs(hostPanelCallJs("context", THREAD_CONTEXT));
    runHostJs(hostPanelCallJs("bridge", { url: "http://127.0.0.1:4100", token: "t" }));
    expect(win.__connPanelPending).toHaveLength(3);

    const client = connectConnPanel(panel, { window: win });
    expect(win.__connPanelPending).toEqual([]);
    expect(client.getState()).toEqual({
      mode: "embedded",
      theme: LIGHT_THEME,
      context: THREAD_CONTEXT,
      bridge: { url: "http://127.0.0.1:4100", token: "t" },
    });
    expect(root.dataset.appearance).toBe("light");
    expect(root.classList.contains("dark")).toBe(false);
    expect(root.style.getPropertyValue("--background")).toBe("#fafafa");
  });

  test("reads bridge and owner context from the page URL", () => {
    const { win } = installWindow(
      "?bridge=http%3A%2F%2F127.0.0.1%3A4100&token=tok&ownerKey=env-1%3Athread-9&threadId=thread-9",
    );
    const state = connectConnPanel(panel, { window: win }).getState();
    expect(state.mode).toBe("embedded");
    expect(state.bridge).toEqual({ url: "http://127.0.0.1:4100", token: "tok" });
    expect(state.context).toEqual({
      ownerKey: "env-1:thread-9",
      threadId: "thread-9",
      projectId: null,
      workspaceRoot: null,
    });
  });

  test("live pushes after registration update state and notify subscribers", () => {
    const { win } = installWindow();
    const client = connectConnPanel(panel, { window: win });
    let notified = 0;
    client.subscribe(() => notified++);
    runHostJs(hostPanelCallJs("context", THREAD_CONTEXT));
    runHostJs(hostPanelCallJs("theme", LIGHT_THEME));
    expect(notified).toBe(2);
    expect(client.getState().context.ownerKey).toBe(THREAD_CONTEXT.ownerKey);
  });
});

describe("host tool calls", () => {
  test("handleToolCall runs the shared handler under the thread's owner key", async () => {
    const { win } = installWindow();
    connectConnPanel(panel, { window: win });
    runHostJs(hostPanelCallJs("context", THREAD_CONTEXT));

    const result = await runHostJs<Promise<unknown>>(
      hostToolCallJs("add_note", { text: "From agent", tone: "success" }),
    );
    expect(result).toEqual({
      note: { id: 1, text: "From agent", tone: "success" },
      ownerKey: THREAD_CONTEXT.ownerKey,
      count: 1,
    });
    expect(notesStore.list(THREAD_CONTEXT.ownerKey)).toHaveLength(1);
    expect(notesStore.list(STANDALONE_OWNER_KEY)).toHaveLength(0);
  });

  test("accepts 280 code points of emoji and stores the text trimmed", async () => {
    const { win } = installWindow();
    connectConnPanel(panel, { window: win });
    const text = "🙂".repeat(278);
    const result = await runHostJs<Promise<unknown>>(
      hostToolCallJs("add_note", { text: ` ${text} ` }),
    );
    expect(result).toMatchObject({ note: { text, tone: "info" }, count: 1 });
  });

  test("waits for a panel that registers after the host's call starts", async () => {
    const { win } = installWindow();
    const pending = runHostJs<Promise<unknown>>(hostToolCallJs("add_note", { text: "early" }));
    connectConnPanel(panel, { window: win });
    expect(await pending).toMatchObject({ note: { text: "early" }, count: 1 });
  });

  test.each([
    [
      "unknown tool",
      "delete_everything",
      {},
      'Unknown tool "delete_everything". Available tools: add_note.',
    ],
    ["missing args", "add_note", undefined, "add_note.text is required"],
    ["wrong type", "add_note", { text: 3 }, "add_note.text must be a string"],
    [
      "bad enum",
      "add_note",
      { text: "x", tone: "red" },
      'add_note.tone must be one of "info", "success", "warning"',
    ],
    [
      "extra key",
      "add_note",
      { text: "x", priority: 1 },
      "add_note.priority is not a known argument",
    ],
    ["blank text", "add_note", { text: " \n " }, "add_note.text must not be blank"],
    ["null arguments", "add_note", null, "add_note must be an object"],
    ["null text", "add_note", { text: null }, "add_note.text must be a string"],
    ["too long", "add_note", { text: "é".repeat(281) }, "add_note.text must be at most 280"],
  ])("rejects %s with a readable message", async (_label, tool, args, message) => {
    const { win } = installWindow();
    connectConnPanel(panel, { window: win });
    await expect(runHostJs<Promise<unknown>>(hostToolCallJs(tool, args))).rejects.toThrow(message);
    expect(notesStore.list(STANDALONE_OWNER_KEY)).toHaveLength(0);
  });

  test("registers tools on navigator.modelContext when WebMCP is available", async () => {
    const { win } = installWindow();
    let seenClient: unknown = null;
    const annotatedPanel = definePanel({
      id: "webmcp-test",
      name: "WebMCP Test",
      entry: "dist/index.html",
      webmcp: true,
      tools: {
        ping: defineTool({
          description: "Ping tool",
          annotations: { readOnlyHint: true, idempotentHint: true },
          input: t.object({ message: t.string() }),
          handler: async ({ message }, env) => {
            seenClient = env.client ?? null;
            if (env.client) {
              await env.client.requestUserInteraction(() => "ok");
            }
            return { message, ownerKey: env.context.ownerKey };
          },
        }),
      },
    });
    let registered: Array<{
      name: string;
      description: string;
      inputSchema?: Readonly<Record<string, unknown>>;
      annotations?: Record<string, unknown>;
      execute: (
        input: unknown,
        client: { requestUserInteraction: <T>(cb: () => T | Promise<T>) => Promise<T> },
      ) => Promise<unknown>;
    }> = [];
    (win as unknown as { navigator?: unknown }).navigator = {
      modelContext: {
        registerTool() {},
        unregisterTool() {},
        clearContext() {
          registered = [];
        },
        provideContext(options?: { tools?: typeof registered }) {
          registered = [...(options?.tools ?? [])];
        },
      },
    };

    connectConnPanel(annotatedPanel, { window: win });
    runHostJs(hostPanelCallJs("context", THREAD_CONTEXT));

    expect(registered.map((tool) => tool.name)).toEqual(["ping"]);
    expect(registered[0]?.annotations).toEqual({ readOnlyHint: true, idempotentHint: true });
    let interacted = false;
    const client = {
      requestUserInteraction: async <T>(cb: () => T | Promise<T>) => {
        interacted = true;
        return cb();
      },
    };
    const result = await registered[0]!.execute({ message: "Via WebMCP" }, client);
    expect(interacted).toBe(true);
    expect(seenClient).toBe(client);
    expect(result).toEqual({
      message: "Via WebMCP",
      ownerKey: THREAD_CONTEXT.ownerKey,
    });
  });

  test("falls back to window.__connPanel when navigator.modelContext.provideContext throws", async () => {
    const { win } = installWindow();
    runHostJs(hostPanelCallJs("context", THREAD_CONTEXT));
    (win as unknown as { navigator?: unknown }).navigator = {
      modelContext: {
        registerTool() {},
        unregisterTool() {},
        clearContext() {},
        provideContext() {
          throw new RangeError("quota exceeded");
        },
      },
    };

    const client = connectConnPanel(panel, { window: win });
    expect(client.getState().context).toEqual(THREAD_CONTEXT);
    const result = await runHostJs<Promise<unknown>>(
      hostToolCallJs("add_note", { text: "Fallback still works" }),
    );
    expect(result).toMatchObject({
      ownerKey: THREAD_CONTEXT.ownerKey,
      count: 1,
    });
  });

  test("validateManifest validates webmcp boolean and tool annotations object", () => {
    expect(
      validateManifest({
        id: "demo",
        name: "Demo",
        entry: "dist/index.html",
        webmcp: true,
        tools: [{ name: "ping", description: "Ping", annotations: { readOnlyHint: true } }],
      }),
    ).toEqual([]);
    expect(
      validateManifest({
        id: "demo",
        name: "Demo",
        entry: "dist/index.html",
        webmcp: "yes",
        tools: [{ name: "ping", description: "Ping", annotations: ["bad"] }],
      }),
    ).toEqual(["webmcp must be a boolean", "tools[0].annotations must be an object"]);
  });
});
