// A stand-in SDK host for the `cursor` driver's replay tests: it speaks the host protocol
// (helpers/sdk-host/PROTOCOL.md), answers every call as drivers/cursor.mjs does, and plays the
// SDK updates a fixture lists. Every command it receives goes to the log, one JSON per line.
//
// Usage: node stub-host.mjs <fixture.json> <log>
//
// Fixture: { agentId, runs: [{ runId, early?: [update], updates: [update], result?: RunResult,
//   error?: SerializedError, sendError?: SerializedError, checkpointed?: bool,
//   shellsBefore?: [event], shellsAfter?: [event] }],
//   contextUsage?: {usedTokens, maxTokens}, messages?: [AgentMessage], openError?: error }
// A run without `result` and `error` stays open until `cancel`, then ends `cancelled`.
import * as NodeFS from "node:fs";
import { createInterface } from "node:readline";

const [fixturePath, logPath] = process.argv.slice(2);
const fixture = JSON.parse(NodeFS.readFileSync(fixturePath, "utf8"));
const write = (value) => process.stdout.write(`${JSON.stringify(value)}\n`);
const log = (value) => NodeFS.appendFileSync(logPath, `${JSON.stringify(value)}\n`);
const sessions = new Map();
let nextRun = 0;

function ok(value) {
  return { ok: true, value: value ?? null };
}

function call(session, method, args) {
  const tags = { driver: session.driver, instanceId: session.instanceId, sessionId: session.sessionId };
  const emit = (m) => write({ ch: "sdk", t: "msg", ...tags, m });
  switch (method) {
    case "send": {
      const run = fixture.runs[nextRun++];
      if (run === undefined) return { ok: false, method: "run.start", error: { name: "Error", message: "no more runs" } };
      if (run.sendError) return { ok: false, method: "run.start", error: run.sendError };
      for (const update of run.early ?? []) emit({ type: "delta", runId: run.runId, update });
      // The reply goes out first; the run's own updates follow, as the SDK streams them.
      setImmediate(() => {
        emit({ type: "runStarted", runId: run.runId, agentId: fixture.agentId });
        for (const update of run.updates ?? []) emit({ type: "delta", runId: run.runId, update });
        for (const event of run.shellsBefore ?? []) emit({ type: "backgroundShell", event });
        if (run.result) emit({ type: "runDone", runId: run.runId, ok: true, result: run.result });
        // Shell events after the run: a shell the agent left running ends later.
        if (run.shellsAfter) setTimeout(() => { for (const event of run.shellsAfter) emit({ type: "backgroundShell", event }); }, 50);
        else if (run.error) emit({ type: "runDone", runId: run.runId, ok: false, method: "run.wait", error: run.error });
        else session.open = run;
      });
      session.runs.set(run.runId, run);
      return ok({ runId: run.runId, agentId: fixture.agentId });
    }
    case "cancel": {
      const run = session.open;
      if (run !== undefined && run.runId === args[0]) {
        session.open = undefined;
        setImmediate(() => emit({ type: "runDone", runId: run.runId, ok: true, result: { id: run.runId, status: "cancelled" } }));
      }
      return ok(null);
    }
    case "steer":
      return ok(fixture.steer ?? "complete_delivered");
    case "readContextUsage":
      return ok(fixture.contextUsage ?? null);
    case "runCheckpointed": {
      const run = typeof args[0] === "string" ? session.runs.get(args[0]) : [...session.runs.values()].at(-1);
      return ok(run?.checkpointed === true);
    }
    case "listMessages":
      return ok(fixture.messages ?? []);
    case "rewindAfterRun":
    case "stopBackgroundShell":
      return ok(null);
    default:
      return { ok: false, method, error: { name: "Error", message: `unknown call ${method}` } };
  }
}

write({ ch: "host", t: "ready", protocol: 1, node: process.versions.node });
const input = createInterface({ input: process.stdin });
input.on("line", (line) => {
  const command = JSON.parse(line);
  log(command);
  const tags = { driver: command.driver, instanceId: command.instanceId, sessionId: command.sessionId };
  switch (command.t) {
    case "open": {
      if (fixture.openError) {
        write({ ch: "sdk", t: "end", ...tags, error: fixture.openError });
        return;
      }
      sessions.set(command.sessionId, { ...tags, runs: new Map() });
      write({ ch: "sdk", t: "msg", ...tags, m: { type: "opened", agentId: command.agentId ?? fixture.agentId } });
      return;
    }
    case "call": {
      const session = sessions.get(command.sessionId);
      write({ ch: "reply", id: command.id, ok: true, value: session ? call(session, command.method, command.args) : { ok: false, error: { message: "no session" } } });
      return;
    }
    case "fn":
      write({ ch: "reply", id: command.id, ok: true, value: fixture.catalog ?? null });
      return;
    case "close": {
      const session = sessions.get(command.sessionId);
      sessions.delete(command.sessionId);
      if (session) write({ ch: "sdk", t: "end", driver: session.driver, instanceId: session.instanceId, sessionId: session.sessionId });
      return;
    }
    case "shutdown":
      process.exit(0);
  }
});
input.on("close", () => process.exit(0));
