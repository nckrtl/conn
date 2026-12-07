# Orbit sidecar API

Read routes for a process on the same host as a Conn Server: Orbit's agent (`orbit-agent`) in
a task instance. The agent follows the server's events, pulls usage, line diffs and unpushed
work, and relays them to the Gateway over NATS. **The Conn Server never calls the Gateway for
these.** Code: `crates/conn-server/src/routes/orbit.rs` and `src/orbit_events.rs`;
`crates/conn-engine/src/usage.rs` and `checkpoint.rs` (`line_diff`);
`crates/conn-vcs/src/work.rs`.

## Access

- Every route needs `Authorization: Bearer <session token>` with the `orchestration:read`
  scope. Orbit's held session for the Instance has it.
- No bearer or an unknown one: `401` with `{"_tag": "EnvironmentAuthInvalidError",
  "code": "auth_invalid", "reason": "missing_credential" | "invalid_credential"}`.
- A session without the scope: `403` with `"requiredPermission": "orchestration:read"`.
- Answers hold IDs, counts, times, model and provider names, error classes and codes, branch
  names, paths and commit subjects. They never hold message text, thread titles, error
  messages or credentials. The server logs no token.

## 1. Events: `GET /api/orbit/events`

A server-sent event stream (`text/event-stream`). Each event is one frame:

```text
id: <eventId>
event: <type>
data: <one-line JSON>
```

A `: keep-alive` comment comes every 15 s. On connect the server sends the current state of
every followed thread with `initial: true`, then one `synchronized` event, then live events
with `initial: false`. After a disconnect, reconnect: the current state comes again. Event
IDs are stable, `<threadId>:<type>:<runId or requestId>`, so drop a repeated ID.

Followed threads: every live thread except provider subagents, side chats and archived
threads. A delegated thread is followed and has `delegated: true`.

Fields on every thread event:

| Field | Meaning |
| --- | --- |
| `version` | `1`. A change to an event's shape raises it. |
| `eventId` | Stable ID, as above. |
| `type` | See below. |
| `threadId`, `projectId` | The thread and its project. |
| `delegated` | The thread was started by another thread. |
| `occurredAt` | RFC 3339: when the run started, the request was made or the run ended; the send time when unknown. |
| `initial` | Part of the state sent on connect. |

| `type` | Extra fields | When |
| --- | --- | --- |
| `turn_started` | `runId` | A run starts: the thread's active run, or its latest run while it starts, runs or captures its result. A queued follow-up does not count until it starts. |
| `waiting_for_input` | `kind` (`approval` or `input`), `requestId`, `runId` | The run waits on an approval, a question or a secret. |
| `input_resolved` | `requestId` | That request was answered or dropped. |
| `turn_finished` | `runId` | The run completed with nothing pending. A run whose completion a Monitor holds back is not finished yet. |
| `turn_failed` | `runId`, `errorClass`, `errorCode` | The run failed. No error message is sent. |
| `turn_interrupted` | `runId` | A run was interrupted, cancelled or rolled back after it started, or after a `turn_started` was sent for it (a run stopped while it prepared has no start time). |
| `synchronized` | (only `version`, `eventId`, `type`, `occurredAt`) | The initial state is complete. |

Every `turn_started` is followed by exactly one end event (`turn_finished`, `turn_failed` or
`turn_interrupted`) for the same `runId`, before the next run's `turn_started`. When a
follow-up was queued, the shell row names the queued run as its latest run, so the row no
longer shows how the earlier run ended. The server then reads that run's stored state and
sends its end event, with its `errorClass` and `errorCode` and its own `occurredAt`.
A run that is still preparing counts as started (`occurredAt` is the send time, as it has no
start time yet), so stopping it, or archiving its thread, still sends `turn_interrupted`.
An archived thread's open run gets its end event before the thread stops being followed.

`waiting_for_input`, `turn_finished` and `turn_failed` follow the attention rules
(`conn_engine::shell_need`), the same moments that raise an iOS push; snooze and "opened"
do not apply. The stream reads the shell stream (`orchestration.subscribeShell`), so it adds
no state to the engine. Each connection holds one small entry per followed thread.

## 2a. Usage: `GET /api/orbit/threads/{threadId}/usage`

```json
{
  "threadId": "t1",
  "totals": {"inputTokens": 2400, "cachedInputTokens": 1600, "cacheCreationTokens": 200,
             "outputTokens": 600, "reasoningTokens": 100,
             "otherInputTokens": 0, "otherOutputTokens": 0, "turns": 2},
  "models": [{"provider": "claudeAgent", "model": "claude-opus-5-5", "inputTokens": 2400,
              "cachedInputTokens": 1600, "cacheCreationTokens": 200, "outputTokens": 600,
              "reasoningTokens": 100, "otherInputTokens": 0, "otherOutputTokens": 0,
              "turns": 2}],
  "turnsWithoutUsage": 0,
  "costUsd": null,
  "costSource": "unreported"
}
```

- Tokens are the sum of each provider turn's `turnTokenUsage`. `inputTokens` includes cached
  and cache-creation tokens, as the providers report it. `other*` is usage the provider
  counted apart from the main agent (subagents, background work).
- `models` has one row per provider (`driver`) and model; `"unknown"` when a turn named none.
- `turnsWithoutUsage`: turns still running, or whose provider reported no usage.
- `costUsd` is the sum of USD costs providers reported (ACP providers do); `costSource` is
  `provider_reported`. Claude and Codex report none, so `costUsd` is `null` and `costSource` is
  `unreported`: the Gateway prices the tokens with its model prices.
- `404` with `"reason": "thread_not_found"` for an unknown or deleted thread.

## 2b. Line diff: `GET /api/orbit/threads/{threadId}/line-diff`

```json
{"threadId": "t1", "turns": 2, "files": 2, "additions": 3, "deletions": 1}
```

Lines added and removed from before the thread's first turn to its latest completed turn,
from the thread's git checkpoints (the range `orchestration.getFullThreadDiff` shows).
Committed and uncommitted changes both count; files a pull brought in do not. `turns` is the
latest completed turn with a checkpoint; `0` (and zero counts) before the first one or in a
folder that is not a git repository. `404` as above.

## 3. Unpushed work: `GET /api/orbit/work`

Served by the Instance's own Conn Server. It reads every checkout that may hold work, at
most 64:

- each project's root;
- every git worktree of each project root (`git worktree list`), including worktrees made
  outside Conn and folders git still lists after they were removed;
- the worktree of every live, archived and deleted thread. Worktree cleanup is off by
  default, so these folders stay on disk after their thread is archived or deleted. A
  folder that only a thread names and that no longer exists is left out before the limit
  counts, so old deleted threads never fill it.

Checkouts are keyed by their real path and listed in path order. `threadIds` lists the
live, archived and deleted threads that work in a checkout; it is empty for a worktree no
thread names. A deleted thread is named only when it kept a branch; its detached worktree
is still listed through `git worktree list`.

```json
{
  "readAt": "2026-12-07T10:00:00.000Z",
  "state": "dirty",
  "truncated": false,
  "checkouts": [{
    "path": "/home/agent/app",
    "projectId": "…",
    "threadIds": [],
    "reason": null,
    "work": {
      "state": "dirty",
      "branch": "task/42",
      "headCommit": "<sha>",
      "hasRemote": true,
      "hasUpstream": false,
      "aheadOfUpstream": 0,
      "behindUpstream": 0,
      "unpushed": {"count": 3, "head": 2,
                   "branches": [{"name": "task/42", "count": 2}, {"name": "side", "count": 1}],
                   "commits": [{"sha": "<sha>", "subject": "Fix the build"}],
                   "truncated": false},
      "uncommitted": {"files": 2, "insertions": 5, "deletions": 1,
                      "paths": ["src/lib.rs", "new.txt"], "truncated": false},
      "stashes": 1
    }
  }]
}
```

- Unpushed means on a local branch and on no remote-tracking branch (`--not --remotes`).
  Nothing is fetched first. With no remote, every commit is unpushed.
- `unpushed.count` covers every local branch; `head` only HEAD. `branches` checks at most 50
  branches; `commits` lists HEAD's newest 20.
- `uncommitted` counts changed and untracked paths (at most 100 listed).
- A checkout's `state` is `dirty` when it has unpushed commits (a detached HEAD's commits
  count), uncommitted changes or stashes. The top `state` is `dirty` when any checkout is.
  It is `unknown` when none is but a checkout could not be read, a project's worktrees could
  not be listed, or more than 64 checkouts exist (`truncated: true`). Otherwise `clean`, which
  therefore means every checkout was read and none holds work.
- `work` is `null` with `reason` `missing` (a folder git still lists as a worktree is gone;
  `git worktree prune` removes it), `not_a_repository` or
  `git_failed` when a checkout cannot be read. A missing folder does not make the state
  `unknown`: nothing is left there to lose.
