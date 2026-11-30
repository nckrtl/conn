import { afterEach, beforeEach, describe, expect, test } from "bun:test";

import { handleToolCall } from "../src/bridge";
import { createDraft, DEFAULT_OWNER_KEY, useApiPanelStore } from "../src/store/apiStore";
import {
  savedRequestsIdle,
  startSavedRequestsSync,
  stopSavedRequestsSync,
} from "../src/store/savedRequests";

const originalFetch = globalThis.fetch;
const BRIDGE = { url: "http://127.0.0.1:49999", token: "tok" };

// The native panel's file as an upgraded profile has it: no web-only fields.
const NATIVE = {
  "proj-a": {
    requests: [
      {
        id: "req00001",
        method: "POST",
        url: "https://a.test/items?page=1",
        headers: [
          { id: "hdr00001", name: "Accept", value: "application/json", enabled: true },
          { id: "hdr00002", name: "X-Debug", value: "1", enabled: false },
        ],
        body: '{"a":1}',
      },
      { id: "req00002", method: "GET", url: "https://a.test/", headers: [], body: "" },
    ],
    selectedId: "req00002",
  },
  "proj-b": {
    requests: [{ id: "req00003", method: "GET", url: "https://b.test/", headers: [], body: "" }],
    selectedId: "req00003",
  },
};

type Project = (typeof NATIVE)["proj-a"];

// Stands in for the host's `/api/requests`: it answers for the project the host shows and
// accepts writes only for projects it has shown.
function fakeHost() {
  const file: Record<string, unknown> = structuredClone(NATIVE);
  const host = {
    file,
    scope: null as string | null,
    held: new Set<string>(),
    posts: [] as { scope: string; project: Project }[],
    urls: [] as string[],
    gate: null as Promise<void> | null,
    show(project: string | null) {
      host.scope = project;
      if (project) host.held.add(project);
    },
  };
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    host.urls.push(url);
    if (url !== `${BRIDGE.url}/api/requests`) return new Response("{}", { status: 404 });
    if (new Headers(init?.headers).get("authorization") !== `Bearer ${BRIDGE.token}`) {
      return new Response("{}", { status: 401 });
    }
    if ((init?.method ?? "GET") === "GET") {
      const scope = host.scope;
      if (host.gate) await host.gate;
      return Response.json({ scope, project: scope ? (file[scope] ?? null) : null });
    }
    const save = JSON.parse(String(init?.body)) as { scope: string; project: Project };
    if (!host.held.has(save.scope)) return new Response("{}", { status: 409 });
    host.posts.push(save);
    file[save.scope] = save.project;
    return Response.json({ ok: true });
  }) as typeof fetch;
  return host;
}

function resetStore() {
  const initial = createDraft();
  useApiPanelStore.setState({
    activeOwnerKey: DEFAULT_OWNER_KEY,
    context: { ownerKey: DEFAULT_OWNER_KEY },
    bridge: null,
    byOwner: { [DEFAULT_OWNER_KEY]: { tabs: [initial], activeTabId: initial.id } },
    results: {},
  });
}

function open(owner: string, projectId: string | null) {
  useApiPanelStore.getState().setContext({ ownerKey: owner, projectId, threadId: owner });
}

function shown(owner: string) {
  const bucket = useApiPanelStore.getState().byOwner[owner];
  return { bucket, active: bucket.tabs.find((tab) => tab.id === bucket.activeTabId) };
}

describe("saved requests", () => {
  beforeEach(() => {
    resetStore();
  });

  afterEach(() => {
    stopSavedRequestsSync();
    globalThis.fetch = originalFetch;
  });

  test("an upgraded project's requests load, and an edit survives a reload", async () => {
    const host = fakeHost();
    host.show("proj-a");
    useApiPanelStore.getState().setBridge(BRIDGE);
    open("env:thread-1", "proj-a");
    startSavedRequestsSync();
    await savedRequestsIdle();

    const { bucket, active } = shown("env:thread-1");
    expect(bucket.tabs.map((tab) => tab.id)).toEqual(["req00001", "req00002"]);
    expect(active?.id).toBe("req00002");
    expect(bucket.tabs[0].headers.map((h) => [h.id, h.enabled])).toEqual([
      ["hdr00001", true],
      ["hdr00002", false],
    ]);
    expect(bucket.tabs[0].params.map((p) => [p.name, p.value])).toEqual([["page", "1"]]);
    expect(host.posts).toEqual([]);

    const store = useApiPanelStore.getState();
    store.selectTab("env:thread-1", "req00001");
    store.updateTab("env:thread-1", "req00001", { body: '{"a":2}', bodyMode: "raw" });
    const params = shown("env:thread-1").active!.params;
    store.updateParams("env:thread-1", "req00001", [
      ...params,
      { id: "prm00009", name: "debug", value: "on", enabled: false },
    ]);
    await savedRequestsIdle();
    expect(host.posts.length).toBe(1);
    expect(host.posts[0].scope).toBe("proj-a");
    expect(JSON.stringify(host.file["proj-a"])).not.toContain("token");
    expect(host.file["proj-b"]).toEqual(NATIVE["proj-b"]);

    // Reload: a fresh page in the same project reads back the same drafts.
    stopSavedRequestsSync();
    resetStore();
    useApiPanelStore.getState().setBridge(BRIDGE);
    open("env:thread-1", "proj-a");
    startSavedRequestsSync();
    await savedRequestsIdle();
    const reloaded = shown("env:thread-1");
    expect(reloaded.active?.id).toBe("req00001");
    expect(reloaded.active?.body).toBe('{"a":2}');
    expect(reloaded.active?.bodyMode).toBe("raw");
    expect(reloaded.active?.url).toBe("https://a.test/items?page=1");
    expect(reloaded.active?.params.map((p) => [p.id, p.name, p.enabled])).toEqual([
      [params[0].id, "page", true],
      ["prm00009", "debug", false],
    ]);
    expect(reloaded.active?.headers[1]).toEqual({
      id: "hdr00002",
      name: "X-Debug",
      value: "1",
      enabled: false,
    });
  });

  test("switching projects flushes the edit to its own project and never bleeds", async () => {
    const host = fakeHost();
    host.show("proj-a");
    useApiPanelStore.getState().setBridge(BRIDGE);
    open("env:thread-1", "proj-a");
    startSavedRequestsSync();
    await savedRequestsIdle();

    useApiPanelStore.getState().updateUrl("env:thread-1", "req00002", "https://a.test/edited");
    host.show("proj-b");
    open("env:thread-2", "proj-b");
    await savedRequestsIdle();

    expect(host.posts.map((post) => post.scope)).toEqual(["proj-a"]);
    expect((host.file["proj-a"] as Project).requests[1].url).toBe("https://a.test/edited");
    expect(host.file["proj-b"]).toEqual(NATIVE["proj-b"]);
    expect(shown("env:thread-2").bucket.tabs.map((tab) => tab.id)).toEqual(["req00003"]);
  });

  test("a load answered for another project binds nothing and saves nothing", async () => {
    const host = fakeHost();
    host.show("proj-b"); // the host already moved on; the page still has proj-a
    useApiPanelStore.getState().setBridge(BRIDGE);
    open("env:thread-1", "proj-a");
    startSavedRequestsSync();
    await savedRequestsIdle();

    const bucket = shown("env:thread-1").bucket;
    expect(bucket.tabs.some((tab) => tab.id === "req00003")).toBe(false);
    useApiPanelStore.getState().addTab("env:thread-1");
    await savedRequestsIdle();
    expect(host.posts).toEqual([]);
    expect(host.file).toEqual(NATIVE);
  });

  test("an agent's send:false draft made while loading stays active and saves", async () => {
    const host = fakeHost();
    host.show("proj-a");
    let release = () => {};
    host.gate = new Promise((resolve) => {
      release = resolve;
    });
    useApiPanelStore.getState().setBridge(BRIDGE);
    open("env:thread-1", "proj-a");
    startSavedRequestsSync();

    const result = await handleToolCall("api_request", {
      method: "PATCH",
      url: "https://a.test/agent",
      send: false,
    });
    expect(result).toEqual({ populated: true, url: "https://a.test/agent", method: "PATCH" });
    release();
    await savedRequestsIdle();

    const { bucket, active } = shown("env:thread-1");
    expect(active?.url).toBe("https://a.test/agent");
    expect(bucket.tabs.map((tab) => tab.id).slice(0, 2)).toEqual(["req00001", "req00002"]);
    expect(bucket.tabs.length).toBe(3);
    expect(host.posts.length).toBe(1);
    // Only the host's bridge was called: no request reached the agent's URL.
    expect(host.urls.every((url) => url.startsWith(BRIDGE.url))).toBe(true);
  });

  test("projectless and bridgeless panels keep drafts in memory only", async () => {
    const host = fakeHost();
    useApiPanelStore.getState().setBridge(BRIDGE);
    open("env:thread-9", null);
    startSavedRequestsSync();
    useApiPanelStore.getState().addTab("env:thread-9");
    await savedRequestsIdle();

    useApiPanelStore.getState().setBridge(null);
    open("env:thread-8", "proj-a");
    await savedRequestsIdle();
    expect(host.urls).toEqual([]);
  });
});
