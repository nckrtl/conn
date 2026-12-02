# MCP Client panel

A web panel over the native MCP client (`crates/conn-mcp-client`). The page holds no MCP
transport and no credentials: it asks the panel bridge, which connects through the same
stdio, Streamable HTTP and SSE client the native MCP panel uses, against the native panel's
saved servers.

## Bridge contract

`POST {bridge}/mcp` with `Authorization: Bearer {token}` (from `window.__connPanel.setBridge`,
as in `apps/gpui/panels/api`) and one JSON action. Types: `crates/conn-mcp-client/src/bridge.rs`.
Only the panel the app bundle carries (`<App>.app/Contents/Resources/panels/<dir>` with id
`mcp-addon`), served from its own files, holds `mcp.*` grants. The app scans that folder before
`~/.conn/panels`, and a user or profile copy with the same id is skipped; another add-on, or this
one at a loopback, dev or remote URL, gets none.

| `action`                          | Fields                                                                            | Capability                                |
| --------------------------------- | --------------------------------------------------------------------------------- | ----------------------------------------- |
| `servers`                         | `projectKey`                                                                      | `mcp.servers`                             |
| `connect`                         | `projectKey`, `serverId`, `workspaceRoot?`                                        | `mcp.connect`                             |
| `tools`                           | `projectKey`, `serverId`                                                          | `mcp.connect`                             |
| `disconnect`                      | `projectKey`, `serverId`                                                          | `mcp.connect`                             |
| `call`                            | `projectKey`, `serverId`, `tool`, `arguments`                                     | `mcp.call`                                |
| `agentConnect`                    | `projectKey`, `serverId?`, `server?`, `workspaceRoot?`                            | `mcp.connect`                             |
| `agentCall`                       | `projectKey`, `serverId?`, `server?`, `tool`, `arguments`, `workspaceRoot?`       | `mcp.call` (and `mcp.connect` to connect) |
| `resources`, `prompts`            | `ownerKey`, `projectKey`, `serverId`, `generation`                                | `mcp.connect`                             |
| `readResource`, `getPrompt`       | Same fields plus `id`, optional string `arguments` map                            | `mcp.call`                                |
| `serverConfig`, `configureServer` | `ownerKey`, `projectKey`, plus `change` for writes                                | `mcp.configure`                           |
| `protocolLog`, `clearProtocolLog` | `ownerKey`, `projectKey`, `serverId`, `generation` from the row's `logGeneration` | `mcp.connect`                             |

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
- `connect` returns `{ serverId, info, tools, toolsError }`; `call` returns the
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
- The Resources and Prompts tabs list without executing. Read and Get use the host's opaque item ID on the mounted owner's session. The Resources tab counts both concrete resources and templates and shows list and template failures independently.
- The Server tab opens an empty scope as an unsaved STDIO draft. The first edit creates the selected server. Replacing a target or a secret sends only the value the user typed. Local project imports come from the host.
- The Log tab shows the host's redacted protocol entries in arrival order. Clear applies to the selected log generation, which can survive disconnect. Configuration and log operations belong to the bundled UI.
- Session generations: each connect, by the page or an agent, opens a new session generation
  and ends the one before it. `connect`, `agentConnect`, `tools`, `call` and `agentCall`
  answers carry it as `generation` (and `servers` rows that are connected). Send the
  generation the page validated back as `generation` on `tools`, `call` and `agentCall`: the
  host then runs the request on that generation's own session, and refuses it with an error
  ("…was replaced or closed. Nothing ran…") when another connect replaced it, even while the
  request is under way. `agentCall` with a `generation` never connects. Without
  `generation` (legacy callers) a request takes the current session.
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
  connected last, the native selection, or the first. `agentConnect` fails when the
  tools cannot be listed, and counts the resources and prompts a server offers (zero for an
  empty list, left out when it offers none). `agentCall` connects first, with `mcp.connect`, when the server is
  not connected with its current settings, and lists the tools again when the tool is
  missing from a stale list.

`projectKey` is the native panel's project key; the saved servers are read fresh on every
action. The native `mcp` tab and the host `mcp_connect`/`mcp_call` tools are unchanged.

## Page

```sh
bun install --frozen-lockfile
bun test
bun run typecheck
bun run build        # dist/index.html is the manifest's entry
bun run dev          # open /?fixture=1 for the in-page development fixture
```

The page sends nothing until it has both a bridge and a thread context, in either order. A
thread without a project (General) uses the `default` project key, the app-wide `mcp.json`
scope the native panel uses, with no workspace root. It drops answers from an earlier project or thread. A stdio server runs in the folder it
connected in, so after `workspaceRoot` changes the page shows it disconnected until the user
connects it again. Integers beyond ±2^53 − 1 are refused before a call; a reply holding them
is shown as the host sent it. The page binds `tools`, `call` and a same-session `agentCall` to the
`generation` it validated, never to one a named selector may reach; a refused stale generation
is shown and not retried. Unfinished form values are kept aside, never put in the JSON, and
block Call until fixed or discarded. The fixture (`?fixture=1`) loads only in `vite` dev builds and
never when a bridge is set.
