// The Cursor driver of the SDK host: the official Grok Build SDK (`@cursor/sdk`, still published
// under Cursor's name), used as the T3 server's Cursor SDK worker uses it
// (`CursorAgentSdk.ts` and `CursorAgentSdkWorker.ts` in T3's `packages/provider-cursor`).
//
// One host session is one SDK agent. The Rust side sends the whole `AgentOptions` object
// (`makeCursorAgentOptions`), the send options and the method calls; this module adds what JSON
// cannot carry: the `onDelta` callback, the local store, the startup-phase and background-shell
// hooks of T3's `@cursor/sdk` patch, and the run handles.

import { AsyncLocalStorage } from "node:async_hooks";
import * as NodeFS from "node:fs";
import { createRequire } from "node:module";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";

// T3's `sdk.ts`: createRequire keeps the SDK's adjacent Webpack chunks and native modules on
// disk, also when this module is bundled.
const requireCursorSdk = createRequire(import.meta.url);
let sdk;
let sqlite;

/** T3's `CLOSE_GRACE`: how long a close or a cancel may take before the session moves on. */
const CLOSE_GRACE_MS = 3_000;
/** T3's `MAX_ERROR_CAUSE_DEPTH`. */
const MAX_ERROR_CAUSE_DEPTH = 8;

// ---- loading (T3's CursorSdk layer) ----

/**
 * T3's `readCursorCliUseHttp1ForAgent`: proxies without HTTP/2 need the Cursor CLI's
 * `network.useHttp1ForAgent`, which the SDK never reads itself.
 */
function readUseHttp1ForAgent() {
  const env = process.env;
  const dir = env.CURSOR_CONFIG_DIR?.trim()
    ? env.CURSOR_CONFIG_DIR
    : env.XDG_CONFIG_HOME?.trim()
      ? NodePath.join(env.XDG_CONFIG_HOME, "cursor")
      : NodePath.join(NodeOS.homedir(), ".cursor");
  try {
    const config = JSON.parse(NodeFS.readFileSync(NodePath.join(dir, "cli-config.json"), "utf8"));
    return config?.network?.useHttp1ForAgent === true;
  } catch {
    return false;
  }
}

function loadSdk() {
  if (sdk !== undefined) return sdk;
  sdk = requireCursorSdk("@cursor/sdk");
  // The SDK picks the agent transport per process, so no provider instance can own this.
  if (readUseHttp1ForAgent()) sdk.Cursor.configure({ local: { useHttp1ForAgent: true } });
  return sdk;
}

function loadSqlite() {
  sqlite ??= requireCursorSdk("@cursor/sdk/sqlite");
  return sqlite;
}

// ---- errors (T3's CursorAgentSdkWorkerProtocol) ----

function safeGet(target, key) {
  try {
    return Reflect.get(target, key);
  } catch {
    return undefined;
  }
}

function sdkErrorKind(cause) {
  if (sdk === undefined) return undefined;
  try {
    if (cause instanceof sdk.AuthenticationError) return "AuthenticationError";
    if (cause instanceof sdk.ConfigurationError) return "ConfigurationError";
    if (cause instanceof sdk.CursorSdkError) return "CursorSdkError";
  } catch {}
  return undefined;
}

function blockedServers(value) {
  if (!Array.isArray(value)) return undefined;
  const names = value.flatMap((server) => {
    const name = typeof server === "object" && server !== null ? safeGet(server, "name") : undefined;
    return typeof name === "string" ? [name] : [];
  });
  return names.length === 0 ? undefined : names;
}

/** T3's `serializeWorkerError`, without the stack (the server shows none). */
export function serializeError(cause, depth = 0, seen = new Set()) {
  if (typeof cause !== "object" || cause === null) {
    let message;
    try {
      message = String(cause);
    } catch {
      message = "[Unserializable error]";
    }
    return { name: "Error", message };
  }
  if (seen.has(cause)) return { name: "Error", message: "[Circular error cause]" };
  seen.add(cause);
  const name = safeGet(cause, "name");
  const message = safeGet(cause, "message");
  const code = safeGet(cause, "code");
  const status = safeGet(cause, "status");
  const servers = blockedServers(safeGet(cause, "servers"));
  const inner = depth < MAX_ERROR_CAUSE_DEPTH ? safeGet(cause, "cause") : undefined;
  const kind = sdkErrorKind(cause);
  return {
    name: typeof name === "string" && name.length > 0 ? name : "Error",
    message: typeof message === "string" ? message : String(cause),
    ...(typeof code === "string" ? { code } : {}),
    ...(typeof status === "number" ? { status } : {}),
    ...(kind === undefined ? {} : { sdkErrorKind: kind }),
    ...(servers === undefined ? {} : { servers }),
    ...(inner === undefined ? {} : { cause: serializeError(inner, depth + 1, seen) }),
  };
}

/** T3's `jsonReplacer`: SDK values may hold bigints and byte arrays. */
function jsonReplacer(_key, value) {
  if (typeof value === "bigint") return value.toString();
  if (value instanceof Uint8Array) {
    return Buffer.from(value.buffer, value.byteOffset, value.byteLength).toString("base64");
  }
  return value;
}

function plain(value) {
  return value === undefined ? null : JSON.parse(JSON.stringify(value, jsonReplacer));
}

/** T3's `serializeRunResult`. */
function serializeRunResult(result) {
  const out = plain(result);
  if (result?.error !== undefined && out !== null) out.error = serializeError(result.error);
  return out;
}

/** A call that failed, as the Rust side reads it: the SDK method and the cause. */
class CallFailure extends Error {
  constructor(method, cause) {
    super(`Cursor Agent SDK ${method} failed.`);
    this.method = method;
    this.failure = serializeError(cause);
  }
}

async function attempt(method, run) {
  try {
    return await run();
  } catch (cause) {
    throw cause instanceof CallFailure ? cause : new CallFailure(method, cause);
  }
}

function isCancellation(cause) {
  const seen = new Set();
  for (let current = cause; typeof current === "object" && current !== null && !seen.has(current); ) {
    if (safeGet(current, "name") === "AbortError") return true;
    seen.add(current);
    current = safeGet(current, "cause");
  }
  return false;
}

const withTimeout = (ms, promise) =>
  Promise.race([promise, new Promise((resolve) => setTimeout(resolve, ms).unref())]);

// ---- the @cursor/sdk patch hooks (T3's CursorAgentSdk.ts) ----

// The SDK names no step while it prepares a run, which can take minutes, so T3's @cursor/sdk patch
// calls this hook as it enters each one. The hook is global: async context finds the send.
const STARTUP_PHASE_HOOK = Symbol.for("@cursor/sdk.startupPhase");
const startupPhaseListener = new AsyncLocalStorage();

function listeningForStartupPhases(listener, start) {
  globalThis[STARTUP_PHASE_HOOK] ??= (phase) => {
    if (typeof phase === "string") startupPhaseListener.getStore()?.(phase);
  };
  return startupPhaseListener.run(listener, start);
}

// The SDK kills an agent's background shells when its run ends and reports their exit to no one.
// The patch offers each new one to this hook; true keeps it past the run.
const BACKGROUND_SHELL_HOOK = Symbol.for("@cursor/sdk.backgroundShell");
const backgroundShellListeners = new Map();

function listenForBackgroundShells(agentId, listener) {
  globalThis[BACKGROUND_SHELL_HOOK] ??= ({ conversationId, command, shell }) => {
    const notify = typeof conversationId === "string" ? backgroundShellListeners.get(conversationId) : undefined;
    if (notify === undefined) return false;
    const ref = {
      id: String(shell.id),
      pid: typeof shell.pid === "number" ? shell.pid : undefined,
      command: typeof command === "string" ? command : "",
    };
    notify({ ...ref, type: "started", stop: () => shell.abort() });
    shell.onComplete((completion) =>
      notify({
        ...ref,
        type: "ended",
        stopped: completion.aborted === true,
        exitCode: typeof completion.code === "number" ? completion.code : undefined,
        outputPath: typeof completion.outputPath === "string" ? completion.outputPath : undefined,
      }),
    );
    return true;
  };
  backgroundShellListeners.set(agentId, listener);
}

// ---- shared state (T3's makeCursorAgentSdkRunner) ----

// Prime with cursorsandbox before any Full access run; the SDK caches sandbox support per process.
let sandboxPrime;
function primeSandboxSupport(options) {
  sandboxPrime ??= (async () => {
    try {
      const cwd = typeof options.local?.cwd === "string" ? options.local.cwd : undefined;
      const platform = await loadSdk().createAgentPlatform(cwd === undefined ? {} : { workspaceRef: cwd });
      const release = await platform.prewarmLocalWorkspace({
        ...(options.apiKey === undefined ? {} : { apiKey: options.apiKey }),
        local: { ...(cwd === undefined ? {} : { cwd }), settingSources: [], sandboxOptions: { enabled: true } },
      });
      await release();
    } catch {}
  })();
  return sandboxPrime;
}

// One SqliteLocalAgentStore per workspace, shared by its sessions and disposed with the last one.
const workspaceStores = new Map();
let storeLock = Promise.resolve();
function locked(task) {
  const next = storeLock.then(task, task);
  storeLock = next.then(
    () => undefined,
    () => undefined,
  );
  return next;
}

function isDisposableStore(value) {
  return (
    typeof value === "object" &&
    value !== null &&
    "agents" in value &&
    "runs" in value &&
    "checkpoints" in value &&
    "runEvents" in value &&
    typeof value.dispose === "function"
  );
}

function acquireStore(workspaceRef) {
  return locked(async () => {
    const existing = workspaceStores.get(workspaceRef);
    if (existing !== undefined) {
      existing.users += 1;
      return existing;
    }
    const opened = await loadSqlite().SqliteLocalAgentStore.open({ workspaceRef });
    if (!isDisposableStore(opened)) return undefined;
    // T3 persists its own event log and does not tail SDK run events.
    const lease = { store: Object.assign(opened, { persistRunEvents: false }), users: 1 };
    workspaceStores.set(workspaceRef, lease);
    return lease;
  });
}

function releaseStore(workspaceRef, lease) {
  return locked(async () => {
    lease.users -= 1;
    if (lease.users > 0) return;
    if (workspaceStores.get(workspaceRef) === lease) workspaceStores.delete(workspaceRef);
    try {
      await lease.store.dispose();
    } catch {}
  });
}

// ---- one session ----

async function openAgent(session, command) {
  const { Agent, createAgentPlatform } = loadSdk();
  const operation = command.operation === "resume" ? "resume" : "create";
  const options = command.options ?? {};
  const state = session.state;
  if (options.local?.sandboxOptions?.enabled === false) await primeSandboxSupport(options);
  // Cursor uses cwd for both execution and store lookup; a moved thread keeps its original store.
  const cwd = typeof options.local?.cwd === "string" ? options.local.cwd : options.local?.cwd?.[0];
  const storeCwd = typeof command.storeCwd === "string" ? command.storeCwd : undefined;
  const storeWorkspace = operation === "resume" && storeCwd !== undefined ? storeCwd : cwd;
  state.cwd = cwd;
  if (options.local?.store === undefined && storeWorkspace !== undefined) {
    state.lease = await acquireStore(storeWorkspace);
    state.storeWorkspace = storeWorkspace;
  }
  const store = state.lease?.store;
  state.store = store;
  const effective = store === undefined ? options : { ...options, local: { ...options.local, store } };
  if (operation === "resume" && storeCwd !== undefined && storeCwd !== options.local?.cwd) {
    state.storePlatform = await createAgentPlatform({
      workspaceRef: storeCwd,
      ...(store === undefined ? {} : { localStore: store }),
    });
  }
  if (operation === "create") return Agent.create(effective);
  if (typeof command.agentId !== "string") throw new Error("A resume needs the agent id.");
  return state.storePlatform === undefined
    ? Agent.resume(command.agentId, effective)
    : state.storePlatform.resumeAgent(command.agentId, effective);
}

async function storeView(state) {
  return (
    state.storePlatform ??
    (await loadSdk().createAgentPlatform({
      ...(state.cwd === undefined ? {} : { workspaceRef: state.cwd }),
      ...(state.store === undefined ? {} : { localStore: state.store }),
    }))
  );
}

async function listAllRuns(store, agentId) {
  const runs = [];
  let cursor;
  do {
    const page = await store.listRuns(agentId, cursor === undefined ? {} : { cursor });
    runs.push(...page.items);
    cursor = page.nextCursor;
  } while (cursor !== undefined);
  return runs;
}

function releaseState(state) {
  if (state.lease === undefined || state.released) return Promise.resolve();
  state.released = true;
  return releaseStore(state.storeWorkspace, state.lease);
}

/** T3's `session.send` and the worker's `send` handler. */
async function send(session, input) {
  const state = session.state;
  const agent = state.agent;
  if (agent === undefined || state.closing) throw new CallFailure("run.start", new Error("Cursor SDK session is not open."));
  const resume = input?.resume === true;
  const method = resume ? "run.resume" : "run.start";
  const { Agent } = loadSdk();
  if (input?.listenBackgroundShells === true) {
    state.shellListener = (event) => {
      if (event.type === "started") {
        state.shellStops.set(event.id, event.stop);
        const { stop: _stop, ...rest } = event;
        session.emit({ type: "backgroundShell", event: rest });
        return;
      }
      state.shellStops.delete(event.id);
      session.emit({ type: "backgroundShell", event: plain(event) });
    };
    listenForBackgroundShells(agent.agentId, state.shellListener);
  }
  let runId;
  const pending = [];
  let starting = true;
  const startSdkRun = () => {
    if (input?.summarize === true) return agent.summarize();
    const options = {
      ...(input?.options ?? {}),
      onDelta: async ({ update }) => {
        if (runId === undefined) {
          pending.push(update);
          return;
        }
        if (state.closing) return;
        // The SDK awaits onDelta, so a full stdout slows the run instead of queueing updates.
        const wait = session.emit({ type: "delta", runId, update: plain(update) });
        if (wait) await wait;
      },
    };
    if (!resume) return agent.send(input?.message ?? "", options);
    if (agent.resumeTurn === undefined) throw new Error("This Cursor SDK agent cannot resume.");
    return agent.resumeTurn(options);
  };
  const startRun = () =>
    attempt(method, () =>
      listeningForStartupPhases((phase) => {
        if (starting && !state.closing) session.emit({ type: "startupPhase", phase });
      }, startSdkRun),
    );
  let run;
  try {
    run = await startRun();
  } catch (failure) {
    const message = failure?.failure?.message ?? "";
    if (resume || !state.abandonedRunRecovery || !/already has active run/i.test(message)) throw failure;
    state.abandonedRunRecovery = false;
    // Local stores list runs oldest first, so the active run is on the last page.
    const runOptions = { runtime: "local", ...(state.cwd === undefined ? {} : { cwd: state.cwd }), ...(state.store === undefined ? {} : { store: state.store }) };
    let active;
    let cursor;
    do {
      const page = await attempt("agent.listRuns", () =>
        state.storePlatform === undefined
          ? Agent.listRuns(agent.agentId, { ...runOptions, ...(cursor === undefined ? {} : { cursor }) })
          : state.storePlatform.listRuns(agent.agentId, cursor === undefined ? {} : { cursor }),
      );
      active = page.items.findLast((candidate) => candidate.status === "running") ?? active;
      cursor = page.nextCursor;
    } while (cursor !== undefined);
    if (active === undefined) throw failure;
    await attempt("agent.cancelRun", () =>
      state.storePlatform === undefined ? Agent.cancelRun(active.id, runOptions) : state.storePlatform.cancelRun(active.id),
    );
    run = await startRun();
  } finally {
    starting = false;
  }
  state.abandonedRunRecovery = false;
  // Session closed or cancel arrived while send was starting: stop the run at once.
  const cancelled = state.pendingCancel;
  state.pendingCancel = false;
  if (state.closing || cancelled) {
    await withTimeout(CLOSE_GRACE_MS, run.cancel().catch(() => {}));
    const aborted = Object.assign(new Error("Cursor run was cancelled while starting."), { name: "AbortError" });
    throw new CallFailure(method, aborted);
  }
  state.runs.set(run.id, run);
  session.emit({ type: "runStarted", runId: run.id, agentId: run.agentId });
  // Updates that came before the start go first. While a flush waits on stdout, new ones
  // still join `pending`, so the order holds; `runId` is set only once it is empty.
  while (pending.length > 0) {
    const wait = session.emit({ type: "delta", runId: run.id, update: plain(pending.shift()) });
    if (wait) await wait;
  }
  runId = run.id;
  run.wait().then(
    (result) => {
      state.runs.delete(run.id);
      session.emit({ type: "runDone", runId: run.id, ok: true, result: serializeRunResult(result) });
    },
    (cause) => {
      state.runs.delete(run.id);
      session.emit({ type: "runDone", runId: run.id, ok: false, method: "run.wait", error: serializeError(cause) });
    },
  );
  return { runId: run.id, agentId: run.agentId };
}

const CALLS = {
  send: (session, [input]) => send(session, input),
  async steer(session, [runId, text]) {
    const run = session.state.runs.get(runId);
    if (run?.steer === undefined) return "revert_to_followup";
    return attempt("run.steer", () => run.steer(String(text)));
  },
  async cancel(session, [runId]) {
    const run = session.state.runs.get(runId);
    if (run === undefined) {
      // A run still starting is cancelled as soon as it starts.
      if (runId === null || runId === undefined) session.state.pendingCancel = true;
      return null;
    }
    await attempt("run.cancel", async () => {
      try {
        await run.cancel();
      } catch (cause) {
        if (!isCancellation(cause)) throw cause;
      }
    });
    return null;
  },
  async listMessages(session) {
    const state = session.state;
    const { Agent } = loadSdk();
    const messages = await attempt("agent.messages.list", () =>
      state.storePlatform === undefined
        ? Agent.messages.list(state.agent.agentId, {
            runtime: "local",
            ...(state.cwd === undefined ? {} : { cwd: state.cwd }),
            ...(state.store === undefined ? {} : { store: state.store }),
          })
        : state.storePlatform.getAgentMessages(state.agent.agentId),
    );
    return plain(messages);
  },
  async readContextUsage(session) {
    const state = session.state;
    const checkpoint = await attempt("agent.checkpoint.load", async () =>
      (await storeView(state)).checkpointStore.loadLatest(state.agent.agentId),
    );
    const details = checkpoint?.tokenDetails;
    const used = Number(details?.usedTokens);
    const max = Number(details?.maxTokens);
    // An unset protobuf message reads as zeros.
    if (!Number.isSafeInteger(used) || !Number.isSafeInteger(max) || used < 0 || max <= 0) return null;
    return { usedTokens: used, maxTokens: max };
  },
  async runCheckpointed(session, [runId]) {
    const state = session.state;
    return attempt("agent.run.get", async () => {
      const { store } = await storeView(state);
      let run;
      if (typeof runId === "string") {
        run = await store.getRun(state.agent.agentId, runId);
      } else {
        for (const candidate of await listAllRuns(store, state.agent.agentId)) {
          if (!run || candidate.turnNumber >= run.turnNumber) run = candidate;
        }
      }
      const checkpoint = run?.latestCheckpointRef?.blobId;
      return checkpoint !== undefined && checkpoint !== run?.startCheckpointRef?.blobId;
    });
  },
  async rewindAfterRun(session, [runId]) {
    const state = session.state;
    const agentId = state.agent.agentId;
    await attempt("agent.rewind", async () => {
      const { store, checkpointStore } = await storeView(state);
      const runs = await listAllRuns(store, agentId);
      const kept = runs.find((candidate) => candidate.runId === runId);
      if (kept === undefined) throw new Error(`Cursor agent ${agentId} has no run ${runId}.`);
      const unwound = runs
        .filter((candidate) => candidate.turnNumber > kept.turnNumber)
        .toSorted((a, b) => a.turnNumber - b.turnNumber)[0];
      if (unwound === undefined) return;
      const anchor = unwound.startCheckpointRef?.blobId;
      if (anchor === undefined) throw new Error(`Cursor run ${unwound.runId} has no starting checkpoint.`);
      const blobStore = await checkpointStore.getBlobStore(agentId);
      const getBlob = typeof blobStore === "object" && blobStore !== null ? Reflect.get(blobStore, "getBlob") : undefined;
      if (typeof getBlob !== "function") throw new Error("Cursor's checkpoint store cannot read blobs.");
      const bytes = await getBlob.call(blobStore, undefined, Buffer.from(anchor, "hex"));
      if (!(bytes instanceof Uint8Array)) throw new Error(`Cursor checkpoint ${anchor} is missing.`);
      // Checkpoints are content-addressed, so re-saving the anchor's bytes moves the agent's
      // head back to that exact root, like cursor-agent's latestRootBlobId reset.
      await checkpointStore.saveCheckpoint(agentId, { toBinary: () => bytes });
    });
    return null;
  },
  async stopBackgroundShell(session, [shellId]) {
    const stop = session.state.shellStops.get(String(shellId));
    session.state.shellStops.delete(String(shellId));
    try {
      stop?.();
    } catch {}
    return null;
  },
};

/** Calls answer `{ok, value}` or `{ok: false, method, error}`: the server keeps the SDK's error. */
async function call(session, method, args) {
  const handler = CALLS[method];
  if (handler === undefined) throw new Error(`unknown Cursor call ${String(method)}`);
  await session.state.opening;
  if (session.state.agent === undefined) {
    return { ok: false, method, error: { name: "Error", message: "Cursor SDK session is not open." } };
  }
  try {
    return { ok: true, value: (await handler(session, args)) ?? null };
  } catch (cause) {
    const failure = cause instanceof CallFailure ? cause : new CallFailure(method, cause);
    return { ok: false, method: failure.method, error: failure.failure };
  }
}

async function closeSession(session) {
  const state = session.state;
  if (state.closing) return state.closed;
  state.closing = true;
  state.closed = (async () => {
    await state.opening;
    const agent = state.agent;
    let error;
    if (agent !== undefined) {
      // A resumed session may already listen for this agent.
      if (backgroundShellListeners.get(agent.agentId) === state.shellListener) {
        backgroundShellListeners.delete(agent.agentId);
      }
      state.shellStops.clear();
      try {
        agent.close();
      } catch (cause) {
        error = serializeError(cause);
      }
    }
    await withTimeout(CLOSE_GRACE_MS, releaseState(state));
    session.end(error === undefined ? {} : { error: { ...error, method: "agent.close" } });
  })();
  return state.closed;
}

// ---- account and catalog (T3's CursorSdkCatalog, through the SDK) ----

async function catalog(apiKey) {
  const { Cursor } = loadSdk();
  const options = typeof apiKey === "string" && apiKey.length > 0 ? { apiKey } : {};
  const [user, models] = await Promise.allSettled([Cursor.me(options), Cursor.models.list(options)]);
  return {
    user: user.status === "fulfilled" ? { ok: true, value: plain(user.value) } : { ok: false, error: serializeError(user.reason) },
    models: models.status === "fulfilled" ? { ok: true, value: plain(models.value) } : { ok: false, error: serializeError(models.reason) },
  };
}

export function createDriver() {
  return {
    open(session, command) {
      session.state = {
        agent: undefined,
        runs: new Map(),
        shellStops: new Map(),
        shellListener: undefined,
        closing: false,
        pendingCancel: false,
        abandonedRunRecovery: command.operation === "resume",
      };
      session.state.opening = (async () => {
        try {
          const agent = await openAgent(session, command);
          session.state.agent = agent;
          session.emit({ type: "opened", agentId: agent.agentId });
        } catch (cause) {
          await releaseState(session.state);
                    // The SDK method rides on the error: the host's `end` carries only `error`.
          session.end({ error: { ...serializeError(cause), method: `agent.${command.operation === "resume" ? "resume" : "create"}` } });
        }
      })();
    },
    input() {
      return Promise.reject(new Error("the cursor driver takes no input; use send"));
    },
    call,
    close: closeSession,
    fn(name, args) {
      if (name === "catalog") return catalog(args[0]?.apiKey);
      return Promise.reject(new Error(`unknown Cursor function ${String(name)}`));
    },
  };
}
