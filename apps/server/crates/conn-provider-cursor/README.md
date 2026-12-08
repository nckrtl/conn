# conn-provider-cursor

The Grok Build provider. Its driver kind is `cursor` and its label is "Grok Build". On
2026-11-30 SpaceX renamed Cursor to Grok Build. The SDK still ships as `@cursor/sdk` and still
reads `CURSOR_API_KEY`, and T3 kept the `cursor` ids (T3 #46363). This crate ports T3's
`packages/provider-cursor` as it stands on T3 main (checkpoint `ab30ad7e92`).

## How it runs

- The SDK runs in the SDK host's `cursor` driver (`helpers/sdk-host/drivers/cursor.mjs`). That
  driver ports T3's `CursorAgentSdk.ts` runner and `CursorAgentSdkWorker.ts`. One host session
  is one SDK agent. Rust sends the whole `AgentOptions` object; the driver adds the `onDelta`
  callback, the shared SQLite store, and the hooks from T3's patch.
- The host runs Grok Build in its own process, apart from Claude's (`cursor_host`). T3 also
  runs the Cursor SDK in a worker process of its own: the SDK sets process-wide state.
- `@cursor/sdk` is pinned at 1.5.5 and zod at 4.6.7, as T3 locks them. T3's
  `patches/@cursor__sdk@1.5.5.patch` is applied unchanged by `helpers/sdk-host/prepare-cursor.mjs`.
  The same script installs the SDK's platform package (`@cursor/sdk-<platform>-<arch>`)
  from the lockfile. `tools/sdk-pin.mjs` compares the pin and the patch with T3's.
- The API key is the instance's or the server's `CURSOR_API_KEY`. It goes only to the SDK
  (`apiKey`), as T3 passes it. The server never calls Cursor's API itself: the status check
  reads the account and models through the SDK (`Cursor.me`, `Cursor.models.list`). T3 reads
  the same two routes over HTTP.

## Port map

| T3 (`packages/provider-cursor/src/server`) | Here |
| --- | --- |
| `CursorAgentSdk.ts`, `CursorAgentSdkWorker.ts`, `CursorAgentSdkWorkerProtocol.ts`, `sdk.ts` | `drivers/cursor.mjs` (host) |
| `adapter.ts`: capabilities, `openSession`, `openAgent`, `startTurn`, `steerTurn`, `interruptTurn`, `resumeTurn`, `compactThread`, `rollbackThread`, `readThreadSnapshot`, background shells | `session.rs`, `lib.rs` |
| `adapter.ts`: `handleInteractionUpdate`, `emitToolArtifacts`, `emitSubagent`, `finalizeTurn` | `mapper.rs`, `tools.rs` |
| `adapter.ts`: `makeCursorAgentOptions`, `cursorRuntimeAgentPolicy`, `cursorMcpServers` | `options.rs` |
| `adapter.ts`: `resolveUserMessage`, `t3OrchestrationPrompt`, `buildRuntimeInstructions` | `prompt.rs` |
| `sdkModel.ts`, `status.ts` (`buildCursorCapabilitiesFromSdkModel`, ...) | `model.rs` |
| `status.ts`, `CursorSdkCatalog.ts`, `driver.ts` (`stampSnapshot`) | `status.rs` |
| `transportFailure.ts` | `transport.rs` |
| `adapter.test.ts` | `replay_tests.rs` with `testdata/stub-host.mjs`, and each module's tests |

## Behaviour

- **Turns:** each turn resumes the thread's agent (`Agent.resume`, or the store platform of
  the thread's first folder) and sends one run with the model, the mode and the MCP servers.
  Conn's `conn` server takes T3's `t3-code` place. Text, reasoning, tools, todos, plans,
  `task` subagents (as read-only child threads), shell output, usage and context fill
  follow T3's projection.
- **Permissions:** there are no approval prompts. Supervised and Auto turn on the SDK's
  Auto-review and sandbox, as in T3. Full access turns both off and loads project settings.
- **Interrupt:** cancels the run and waits 10 s for its end, then ends it as interrupted. A
  request Cursor dropped before its first checkpoint goes again with the next message, under
  T3's preamble.
- **Resume:** a restart continuation (`restartContinuationOfRunId`) resumes natively
  (`agent.resumeTurn`) when the run checkpointed, replays a dropped request, and otherwise
  sends the message as a new turn.
- **Steer:** `run.steer`. A declined steer runs as a follow-up.
- **Compaction:** `/compact` (and T3's `/compress`) runs `agent.summarize()`.
- **Rollback:** `rewindAfterRun` re-saves the checkpoint before the next run. Rolling back to
  the thread's start opens a new agent.
- **Background shells:** these use T3's patch hooks. A shell outlives its run, is listed in
  `pendingBackgroundTasks`, can be awaited (`conn_background_wait`) or stopped, and its exit
  wakes the thread with T3's notice.
- **MCP team policy:** when Cursor's team policy blocks inline servers, the run starts again
  without them and shows T3's notice.
- **Status:** the entry follows T3's: disabled, "Sign in with Grok Build or add
  CURSOR_API_KEY", an authentication, plan or timeout error, or ready with the account's
  models (with custom models added). `CONN_CURSOR_STATUS_PROBE=off` skips the SDK read.

## Not ported (known differences)

- **Browser sign-in** (`auth.ts`, `credentialStore.ts`): Conn serves no browser sign-in for
  any provider. Set `CURSOR_API_KEY` on the instance (Orbit can post it as a sensitive
  instance variable).
- **Usage limits and account usage** (`usageLimits.ts`, `accountUsage.ts`,
  `CursorUsageAccounts.ts`): these read Cursor's API over HTTP, which the server does not do.
- **Skills** (`skills.ts`), **workspace MCP expansion** (`workspaceMcpServers.ts`) and **text
  generation** (`textGeneration.ts`): not ported yet. The SDK still loads `mcp.json` itself
  through its setting sources. Thread titles fall back as for any provider without text
  generation.
- **Startup phases:** the driver forwards them, but Conn's `ProviderSession` contract has no
  `startupPhase` field, so they are not shown.
- **Windows:** not a Conn platform. Its sandbox exception is left out.
