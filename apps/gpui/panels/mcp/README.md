# MCP Client panel

A web panel over the native MCP client (`crates/conn-mcp-client`). The page holds no MCP
transport and no credentials: it asks the panel bridge, which connects through the same
stdio, Streamable HTTP and SSE client the native MCP panel uses, against the native panel's
saved servers.

## Recover saved servers after an upgrade

If a scratch/General thread no longer shows its saved servers, call `assign_legacy_servers`
with `{"source":"default"}` in that thread. Check the returned count, environment and
project, then call it with `{"source":"default","confirm":true}` to move the old servers
into that thread's environment and project. The preview does not expose server settings or
change storage. Recovery preserves server IDs, selection and credentials, refuses entries
owned by another environment, and never overwrites a destination that already has servers.
The old shared bucket cannot identify its owner when no ownership was recorded; select the
intended thread before confirming. Omit `source` (or use `"project"`) for old project entries.

## Bridge contract

`POST {bridge}/mcp` with `Authorization: Bearer {token}` (from `window.__connPanel.setBridge`,
as in `apps/gpui/panels/api`) and one JSON action. Types: `crates/conn-mcp-client/src/bridge.rs`.
Only the panel the app bundle carries (`<App>.app/Contents/Resources/panels/<dir>` with id
`mcp-addon`), served from its own files, holds `mcp.*` grants. The bundled MCP Client takes precedence over a user copy. Profile panels and pages served
from loopback, dev or remote URLs cannot acquire its grants.

| `action`                          | Fields                                                                      | Capability                                |
| --------------------------------- | --------------------------------------------------------------------------- | ----------------------------------------- |
| `servers`                         | `projectKey`                                                                | `mcp.servers`                             |
| `connect`                         | `projectKey`, `serverId`, `workspaceRoot?`                                  | `mcp.connect`                             |
| `tools`                           | `projectKey`, `serverId`                                                    | `mcp.connect`                             |
| `disconnect`                      | `projectKey`, `serverId`                                                    | `mcp.connect`                             |
| `call`                            | `projectKey`, `serverId`, `tool`, `arguments`                               | `mcp.call`                                |
| `agentConnect`                    | `projectKey`, `serverId?`, `server?`, `workspaceRoot?`                      | `mcp.connect`                             |
| `agentCall`                       | `projectKey`, `serverId?`, `server?`, `tool`, `arguments`, `workspaceRoot?` | `mcp.call` (and `mcp.connect` to connect) |
| `resources`, `prompts`            | `ownerKey`, `projectKey`, `serverId`, `generation`                          | `mcp.connect`                             |
| `protocolLog`, `clearProtocolLog` | `ownerKey`, `projectKey`, `serverId`, `generation`                          | `mcp.connect`                             |
| `readResource`, `getPrompt`       | Same fields plus `id`, `arguments?: Record<string,string>`                  | `mcp.call`                                |
| `serverConfig`                    | `ownerKey`, `projectKey`                                                    | `mcp.configure`                           |
| `configureServer`                 | `ownerKey`, `projectKey`, `change`                                          | `mcp.configure`                           |

Every answer is HTTP 200 with `{ error, result, durationMs }`; `error` is a string when the
action failed. HTTP 400 is a malformed action, 401 a bad token, and 403 a panel without the
action's capability in the table. An `agentCall` that has to connect first and lacks
`mcp.connect` is decided after the lookup, so it answers HTTP 200 with an `error` naming
`mcp.connect`, and starts nothing.

- `servers` returns `{ servers: [{ id, label, transport, url?, command?, headerNames,
  envNames, selected, connected }] }`. Header and env values, URL user info, query and
  fragment, and command arguments never leave the host, in results or in errors, so Vault
  references stay in the native store. `connected` means connected with the current saved
  settings.
- `connect` returns `{ serverId, generation, status, info, tools, toolsError, catalog }`; `call` returns the
  `tools/call` result (`content`, `structuredContent`, `isError`) as sent. An `isError`
  result keeps its MCP shape without saved values. A `content` block of a known type
  (`text`, `image`, `audio`, `resource_link`, `resource`) keeps `type`, `mimeType`, media
  `data` and a resource's `blob` as sent and has its own text fields redacted. Every other
  member, at the top level, in a block or in an embedded resource (`structuredContent`,
  `_meta`, `annotations`, anything else), is kept whole when neither its name nor its value
  quotes a saved value and dropped when either does. A block of an unknown type that quotes
  one becomes `{ type: "text", text: "[redacted]" }`. A
  JSON-RPC error keeps its `MCP error <code>:` prefix; a message that cannot be cut cleanly
  is replaced with a generic one.
- Session generations: each connect, by the page or an agent, opens a new session generation
  and ends the one before it. `connect`, `agentConnect`, `tools`, `call` and `agentCall`
  answers carry it as `generation` (and `servers` rows that are connected). Send the
  generation the page validated back as `generation` on `tools`, `call` and `agentCall`: the
  host then runs the request on that generation's own session, and refuses it with an error
  ("…was replaced or closed. Nothing ran…") when another connect replaced it, even while the
  request is under way. `agentCall` with a `generation` never connects. Without
  `generation` (legacy callers) a request takes the current session.
- Connect catalog: `connect` and `agentConnect` list tools, resources and prompts
  concurrently on the new session (matching native discovery; an unadvertised kind that
  returns JSON-RPC `-32601` Method not found is reported as `unsupported`, while other
  discovery failures are preserved as `error`) and answer with `status` (`connected`, or
  `partial` when a list failed), `toolsError`, and `catalog`: per kind
  `{ status: "ok" | "unsupported" | "error", count, error? }`. `agent.resourceCount` and
  `agent.promptCount` are always present, as the native panel reports them. After a
  successful initialization, `agentConnect` delivers the typed `partial` `result` without a
  top-level `error` so legacy callers do not discard it. A cold `agentCall` loads only
  `tools/list` so it never waits on slow resource or prompt catalogs.
- Ownership: the newest connect, a per-row disconnect, or whole-bridge teardown owns a
  server through catalog completion. A connect that finishes after any of those ends the
  session it opened and fails ("…replaced this … connection…"), so no server process
  outlives its owner.
- `call` and `tools` need a session that still matches the saved server. A deleted or
  changed server's session is ended with an error. A call runs once; nothing reruns it.
- `workspaceRoot` applies only to a stdio server without its own saved folder; there, one
  that is not a folder is an error. Without one, a connect or reconnect keeps the folder
  that server last ran in. HTTP and SSE servers never depend on it.
- A failed `tools` refresh forgets the previous list, so no call runs against it.
- Diagnostics quote URLs without user info, query or fragment, so a negotiated SSE
  endpoint's session stays on the host.
- `agentConnect` and `agentCall` back the manifest tools `connect_server` and `call_tool`:
  the page's `handleToolCall` sends them, shows the call in its form and result, and returns
  `result.agent` to the agent. They pick the server by `serverId` (its exact saved id), else
  `server`: a name (case-insensitive, first match, as before), then an id, then a saved URL or the picker's
  URL or command in exact case, which must match one row or the action fails before it
  runs, then a saved URL in any case, which must also match one row. An ambiguous match
  names the rows by public label and id, never what was asked. Without either, they use the server this panel
  connected last, the native selection, or the first. After initialization, `agentConnect`
  returns the typed `connected` or `partial` result (with `toolsError` and `catalog` when a
  list fails, and always reporting `resourceCount` and `promptCount`). `agentCall` connects
  first (in tools-only mode, skipping unrelated catalogs), with `mcp.connect`, when the server
  is not connected with its current settings, and lists the tools again when the tool is
  missing from a stale list.

`projectKey` is the native panel's project key; a missing or blank one (a General thread, with
no project) means the app-wide `default` servers the native panel uses there. Each scope keeps
its own selection, sessions and generations, so a generation from one never runs in another.
The saved servers are read fresh on every action. The native `mcp` tab and the host `mcp_connect`/`mcp_call` tools are unchanged.

### Resource and prompt catalogs

Use `ownerKey` and `projectId` from the last desktop context as `ownerKey` and `projectKey`.
Both wide and compact views use the same rows. `resources` returns `resources`,
`resourceTemplates`, `resourcesError` and `templatesError`. Each list follows all MCP pages.
A missing optional templates method produces an empty list. Add the lengths of both lists for
the native Resources tab count. `prompts` returns `prompts`, including each prompt's arguments.

Each row has an opaque `id` and native display fields. Templates also have `variables` in
form order. Send the ID to `readResource` or `getPrompt` only when the user runs the item.
The host retains the original URI, URI template or prompt name, expands template fields with
the native RFC 6570 helper and validates required arguments. The results contain MCP
`contents` or `messages`. Saved private settings and private literal URI components are
removed before display. A reconnect invalidates IDs. Refreshing a catalog keeps selection
for surviving entries, and list-change notifications invalidate that catalog.

### Protocol Log and Cancel

Use the selected picker's `logGeneration` for `protocolLog` and `clearProtocolLog`.
It identifies the newest connection attempt for that row and desktop owner, including after
a failed connect or disconnect. A missing value shows an empty log. Both actions require
the visible panel and return `{ entries }` for that generation. Discard replies when the
owner, server or generation changes.

Entries use the native Log tab fields `id`, `at` (Unix milliseconds), `kind`
(`send`, `receive`, `stderr`, `closed`), `method`, `rpcId`, `isError`, `message` and `text`.
The native reducer pairs requests and responses, bounds the list and keeps row IDs stable
across a clear. Expand a non-null message to show its redacted JSON-RPC envelope.
The bridge retains protocol method names and host request numbers. It redacts arguments,
results, errors, extension method names and stderr before storing rows. A reassigned
desktop page stops recording the previous owner's generation.

While connecting, Cancel sends `disconnect` for that server. A cancelled connect's late
reply must never restore the Connected state. Neither Log action starts a connection.

### Server settings

`serverConfig` returns `{ servers, imports }`. Saved rows extend the public picker row with
`name`, `cwd`, `headers` and `env`. Each header or variable has `{id,name,enabled,hasValue}`.
The page can explicitly replace or clear values. Omitted fields keep their saved values.
Show the public URL or executable as a display value. Submit `url` or `commandLine` only
when the user edits that target. Import rows contain `{id,name,transport}` from the host
workspace's `.mcp.json`. The native importer reads the Mac filesystem. Linked projects have no owning-environment import source and return an empty import list.

`configureServer` returns the updated snapshot after a successful disk commit.
The visible bundled panel sends one native edit in `change`:

| `op`                                      | Fields                                                                |
| ----------------------------------------- | --------------------------------------------------------------------- |
| `create`                                  | None                                                                  |
| `select`, `duplicate`, `delete`, `import` | `serverId`                                                            |
| `edit`                                    | `serverId`; optional `name`, `transport`, `url`, `commandLine`, `cwd` |
| `addRow`                                  | `serverId`, `kind` (`headers` or `env`)                               |
| `editRow`                                 | `serverId`, `kind`, `rowId`; optional `name`, `value`, `enabled`      |
| `removeRow`                               | `serverId`, `kind`, `rowId`                                           |

Loading an empty project leaves the store untouched. Show an unsaved blank STDIO editor
there and create the row on the first explicit edit. Deletion selects the saved neighbor,
or returns an empty list for the blank editor. Changing effective connection settings or
deleting a server retires its session. These actions never start a server or call a tool.
