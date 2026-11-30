# Starter Panel

A Conn web panel built with Bun, Vite, React 19 and TypeScript. It shows notes for the current
Conn thread and exposes one MCP tool, `add_note`, that agents can call through Conn's
`panel_call_tool`. The UI's **Add note** button and the agent tool run the same handler.

## Create a panel

From a Conn checkout, one command makes a new, independent project:

```sh
bun apps/panels/starter/scripts/create.ts ~/code/my-panel --name "My Panel"
cd ~/code/my-panel
bun install --frozen-lockfile
bun run dev
```

`--id` defaults to the folder name. The new folder carries its own copy of the SDK in `src/sdk`
and its own `bun.lock`, so it builds without the Conn repository and without network access
beyond the npm install.

## Scripts

| Command                | What it does                                                                                    |
| ---------------------- | ----------------------------------------------------------------------------------------------- |
| `bun run dev`          | Vite dev server with hot reload on `http://127.0.0.1:5190` (`PORT` overrides).                  |
| `bun run manifest`     | Regenerates `conn-panel.json` from `src/panel.ts`.                                              |
| `bun run build`        | Fails if `conn-panel.json` is stale, then builds `dist/`.                                       |
| `bun run typecheck`    | `tsc --noEmit`.                                                                                 |
| `bun run test`         | Unit tests: schema validation, the host contract, manifest/schema/handler agreement.            |
| `bun run test:browser` | Drives `dist/` in headless Chrome with no backend. Set `CONN_PANEL_BROWSER` to a Chrome binary. |
| `bun run verify`       | All of the above in order.                                                                      |

## Editing the sample

`src/panel.ts` is the single source of truth. Each tool has a description, an input schema built
with `t`, and a handler:

```ts
add_note: defineTool({
  description: "Add a note ...",
  input: t.object({
    text: t.string({ minLength: 1, maxLength: 280 }),
    tone: t.default(t.enum(["info", "success", "warning"]), "info"),
  }),
  handler({ text, tone }, { context }) { ... },
}),
```

- The schema becomes the tool's `inputSchema` in `conn-panel.json` and validates arguments at
  runtime. Missing, mistyped, out-of-range and unknown arguments reject with a message such as
  `add_note.tone must be one of "info", "success", "warning"`, which the agent sees.
- A tool name the panel does not define rejects with `Unknown tool "<name>". Available tools: ...`.
- The UI calls `client.call("add_note", { text })`. It is typed from the schema, and goes through
  the same validation and handler as an agent call. `env.source` tells the two apart.
- Results must be plain JSON. Conn reads them by value.
- After changing tools, run `bun run manifest`. The build and the tests fail while
  `conn-panel.json` is stale.

Available schema builders: `t.string`, `t.number` (`integer: true` for integers), `t.boolean`,
`t.enum`, `t.array`, `t.object`, `t.optional`, `t.default`.

## How it talks to Conn

`connectConnPanel(panel)` in `src/main.tsx` runs before React renders. It:

- installs `window.__connPanel` with `setTheme`, `setContext`, `setBridge` and `handleToolCall`;
- replays calls Conn queued on `window.__connPanelPending` before the script loaded;
- reads `bridge`, `token`, `ownerKey`, `threadId`, `projectId` and `workspaceRoot` from the URL;
- applies `setTheme({ appearance, vars })` by setting each CSS variable and the `dark` class on
  `<html>`.

Conn waits up to five seconds for `handleToolCall` to exist after a load, so keep that
registration synchronous and ahead of any slow startup work.

`useConnHost(client)` re-renders on every push and gives `mode` (`standalone` or `embedded`),
`context`, `theme` and `bridge`. The sample keeps notes per `context.ownerKey`, so each thread has
its own list. Outside Conn the owner key is `standalone`.

Panels get `setBridge` credentials only when the manifest declares `capabilities`. The sample
declares none and makes no network requests.

## Theme tokens

Style with Conn's semantic tokens, never fixed colors. Conn sends exactly these, listed in
`CONN_THEME_TOKENS` (`src/sdk/protocol.ts`):

`--background`, `--foreground`, `--muted`, `--muted-foreground`, `--card`, `--card-foreground`,
`--popover`, `--popover-foreground`, `--secondary`, `--secondary-foreground`, `--border`, `--ring`,
`--primary`, `--primary-foreground`, `--accent`, `--accent-foreground`, `--destructive`,
`--destructive-foreground`, `--success`, `--success-foreground`, `--warning`,
`--warning-foreground`, `--info`, `--info-foreground`, `--code-background`, `--shell-field`,
`--shell-control`, `--shell-divider`, `--radius`, `--control-radius`.

`src/index.css` sets Dark Ocean values for standalone use. Inside Conn they are replaced live
when the user changes theme.

## Using @hardimpactdev/conn-panel-ui

The starter does not depend on `@hardimpactdev/conn-panel-ui`, so it installs and builds without
it. To use its components:

1. Add it to the project (`bun add @hardimpactdev/conn-panel-ui`) and commit the updated
   `bun.lock`.
2. Import its stylesheet and components as its own README describes, after `src/index.css`.
3. Keep `connectConnPanel` in `src/main.tsx`. It writes Conn's theme into the token variables
   above on `<html>`, and components that read those variables follow Conn's theme with no
   extra wiring.
4. Leave the token defaults in `src/index.css` so standalone mode still has a theme.

## Standalone and embedded

**Standalone.** `bun run dev` and open `http://127.0.0.1:5190`. The panel works fully offline
with the default theme and the `standalone` owner key. Edits to React components hot-reload in
place. Edits to `src/panel.ts` or the SDK reload the page.

**Embedded with hot reload.** Keep `bun run dev` running and start Conn with the panel's URL
override, which takes precedence over `entry`:

```sh
CONN_WEB_PANEL_STARTER_PANEL_URL=http://127.0.0.1:5190 <start Conn>
```

The variable is `CONN_WEB_PANEL_<ID>_URL`, with the id upper-cased and `-` turned into `_`. You can
instead set `devUrl` in `src/panel.ts`. It must be a loopback `http://` URL (or `*.test`). Conn
pushes theme and context after each load, so a reload caused by an edit keeps the panel's
appearance and thread.

**Installed.** Put or symlink the folder at `~/.conn/panels/<id>` (or under `$CONN_PANELS_DIR`) and
run `bun run build`. Conn serves `dist/index.html` from `entry`, lists the panel in its surface
picker, and offers its tools to agents through `panel_list_tools` and `panel_call_tool`.
