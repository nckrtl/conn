import { useEffect, useRef, useState } from "react";
import { blockedReason, useMcpPanelStore } from "@/store";
import type { CatalogKind, ServerConfig } from "@/catalog";
import { Empty, IconButton, Tabs } from "./Chrome";
import { Icon } from "./Icon";
import { ProtocolLog, useProtocolLog } from "./ProtocolLog";
import { Tools } from "./Tools";
import { CatalogBrowser, useCatalog } from "./CatalogBrowser";
import { Edit, ServerTab, useConfiguration } from "./Server";

const names = { tools: "Tools", resources: "Resources", prompts: "Prompts" } as const;
type Tab = (typeof names)[CatalogKind] | "Log" | "Server";

const blank: ServerConfig = {
  id: "",
  name: "",
  label: "",
  transport: "stdio",
  cwd: "",
  headers: [],
  env: [],
  headerNames: [],
  envNames: [],
  selected: false,
  connected: false,
};

export function McpPanel() {
  const { scope, context } = useMcpPanelStore();
  return <Panel key={JSON.stringify([scope, context?.ownerKey, context?.workspaceRoot])} />;
}
function Panel() {
  const s = useMcpPanelStore(),
    config = useConfiguration();
  const live = s.connection.status === "connected" ? s.connection : null,
    opening = s.connection.status === "connecting";
  const list = s.servers.status === "ready" ? s.servers.value : [];
  const selectedConfig =
    config.snapshot?.servers.find((i) => i.id === s.selectedServerId) ??
    (config.snapshot?.servers.length === 0 && !list.length ? blank : undefined);
  const server = list.find((i) => i.id === s.selectedServerId) ?? selectedConfig;
  const [menu, setMenu] = useState<"servers" | "transport" | null>(null);
  const toolbar = useRef<HTMLElement>(null);
  const [requested, setTab] = useState<Tab>("Tools");
  const [play, setPlay] = useState(false),
    [revision, refresh] = useState(0);
  const allowed = (kind: CatalogKind) =>
    live?.catalog
      ? live.catalog[kind].status !== "unsupported"
      : live?.info?.capabilities
        ? live.info.capabilities[kind]
        : true;
  const resources = useCatalog("resources", !!live && allowed("resources"), revision);
  const prompts = useCatalog("prompts", !!live && allowed("prompts"), revision);
  const count = (kind: CatalogKind) => {
    if (!live) return undefined;
    if (kind === "tools" && s.tools.status === "ready") return s.tools.value.length;
    return (
      (kind === "resources"
        ? resources.data?.items
        : kind === "prompts"
          ? prompts.data?.items
          : undefined
      )?.length ?? live.catalog?.[kind].count
    );
  };
  const tabs: { id: Tab; count?: number }[] = (Object.keys(names) as CatalogKind[])
    .filter(allowed)
    .map((k) => ({ id: names[k], count: count(k) }));
  const log = useProtocolLog(
    requested === "Log" || (!tabs.some((t) => t.id === requested) && requested !== "Server"),
  );
  tabs.push({ id: "Log", count: log.entries.length }, { id: "Server" });
  const tab = tabs.some((t) => t.id === requested) ? requested : "Log";
  useEffect(() => {
    if (!menu) return;
    const dismiss = (e: PointerEvent) => {
      if (!toolbar.current?.contains(e.target as Node)) setMenu(null);
    };
    const escape = (e: globalThis.KeyboardEvent) => {
      if (e.key === "Escape") {
        toolbar.current?.querySelector<HTMLButtonElement>('[aria-expanded="true"]')?.focus();
        setMenu(null);
      }
    };
    document.addEventListener("pointerdown", dismiss);
    document.addEventListener("keydown", escape);
    return () => {
      document.removeEventListener("pointerdown", dismiss);
      document.removeEventListener("keydown", escape);
    };
  }, [menu]);
  useEffect(() => {
    const key = (e: globalThis.KeyboardEvent) => {
      if (e.defaultPrevented || e.repeat || e.key !== "Enter" || (!e.metaKey && !e.ctrlKey) || menu)
        return;
      if (!live && server?.id && !config.busy && !blockedReason(s)) {
        e.preventDefault();
        if (opening) void s.disconnect(true);
        else void s.connect();
      } else if (live && play) {
        const form = toolbar.current
          ?.closest("main")
          ?.querySelector<HTMLFormElement>(".panel-page:not([hidden]) form.play-form");
        if (form && form.querySelector("button.run:enabled")) {
          e.preventDefault();
          form.requestSubmit();
        }
      }
    };
    document.addEventListener("keydown", key);
    return () => document.removeEventListener("keydown", key);
  }, [s, live, server, opening, play, menu, config.busy]);
  useEffect(
    () =>
      useMcpPanelStore.subscribe((next, previous) => {
        const call = next.invocation;
        if (
          call !== previous.invocation &&
          (call.status === "done" || call.status === "error") &&
          call.byAgent
        ) {
          setTab("Tools");
          setPlay(true);
        }
      }),
    [],
  );
  const blocked = blockedReason(s),
    target = server?.url || server?.command || "";
  const choose = (action: () => void) => {
    setMenu(null);
    action();
  };
  const problem =
    blocked ||
    (s.servers.status === "error"
      ? s.servers.error
      : s.connection.status === "error"
        ? s.connection.error
        : null);
  return (
    <main className="mcp" aria-label="MCP Client">
      <header className="toolbar" ref={toolbar}>
        <div className="anchor">
          <div className="pill">
            <IconButton
              icon="list"
              label="Servers"
              expanded={menu === "servers"}
              onClick={() => {
                if (menu !== "servers") {
                  void config.refresh();
                  void s.loadServers();
                }
                setMenu(menu === "servers" ? null : "servers");
              }}
            />
          </div>
          {menu === "servers" && (
            <div className="dropdown" aria-label="Saved MCP servers">
              {list.map((i) => (
                <button
                  key={i.id}
                  disabled={opening || config.busy}
                  aria-pressed={i.id === s.selectedServerId}
                  onClick={() =>
                    choose(() => {
                      if (config.snapshot) void config.change({ op: "select", serverId: i.id });
                      else s.selectServer(i.id);
                    })
                  }
                >
                  {i.label}
                  <code>{i.transport.toUpperCase()}</code>
                </button>
              ))}
              {config.snapshot?.imports.length ? <small>From .mcp.json</small> : null}
              {config.snapshot?.imports.map((i) => (
                <button
                  key={i.id}
                  disabled={config.busy || opening}
                  onClick={() => choose(() => void config.change({ op: "import", serverId: i.id }))}
                >
                  {i.name}
                  <code>{i.transport.toUpperCase()}</code>
                </button>
              ))}
              {config.snapshot && (
                <>
                  <hr />
                  <button
                    disabled={config.busy || opening}
                    onClick={() => choose(() => void config.change({ op: "create" }))}
                  >
                    New server
                  </button>
                  {server?.id &&
                    (["duplicate", "delete"] as const).map((op) => (
                      <button
                        key={op}
                        disabled={config.busy || opening}
                        onClick={() =>
                          choose(() => void config.change({ op, serverId: server.id }))
                        }
                      >
                        {op === "duplicate" ? "Duplicate" : "Delete"}
                      </button>
                    ))}
                </>
              )}
              {!list.length && !config.snapshot && <small>No saved servers</small>}
            </div>
          )}
        </div>
        <div className="target pill">
          <div className="anchor">
            <button
              className="transport"
              aria-label="Transport"
              aria-expanded={menu === "transport"}
              disabled={!selectedConfig || config.busy || opening}
              onClick={() => setMenu(menu === "transport" ? null : "transport")}
            >
              {server?.transport.toUpperCase() ?? "—"}
              <Icon name="chevron-down" />
            </button>
            {menu === "transport" && selectedConfig && (
              <div className="dropdown">
                {(["stdio", "http", "sse"] as const).map((transport) => (
                  <button
                    key={transport}
                    onClick={() =>
                      choose(
                        () =>
                          void config.change({
                            op: "edit",
                            serverId: selectedConfig.id,
                            transport,
                          }),
                      )
                    }
                  >
                    {transport.toUpperCase()}
                    <small>
                      {
                        { stdio: "Local command", http: "Streamable HTTP", sse: "Legacy SSE" }[
                          transport
                        ]
                      }
                    </small>
                  </button>
                ))}
              </div>
            )}
          </div>
          {selectedConfig && server ? (
            <Edit
              key={JSON.stringify([server.id, server.transport])}
              label={server.transport === "stdio" ? "Replace command" : "Replace URL"}
              value=""
              placeholder={target || (server.transport === "stdio" ? "Command" : "URL")}
              disabled={config.busy || opening}
              onSave={(v) =>
                config.change({
                  op: "edit",
                  serverId: server.id,
                  [server.transport === "stdio" ? "commandLine" : "url"]: v,
                })
              }
            />
          ) : (
            <span className="target-text">{target}</span>
          )}
        </div>
        <div className="pill">
          {live && (
            <IconButton
              icon="refresh"
              label="Reload tools, resources and prompts"
              onClick={() => {
                void s.loadTools();
                refresh((n) => n + 1);
              }}
            />
          )}
          <IconButton
            icon={live ? "unplug" : opening ? "spinner" : "plug"}
            label={live ? "Disconnect" : opening ? "Cancel" : "Connect"}
            disabled={!!blocked || !server?.id || config.busy}
            onClick={() => {
              setMenu(null);
              if (live || opening) void s.disconnect(opening);
              else void s.connect();
            }}
          />
        </div>
      </header>
      <Tabs
        label="MCP sections"
        items={tabs}
        active={tab}
        onSelect={(t) => {
          setMenu(null);
          setTab(t);
          if (t === "Server") void config.refresh();
        }}
        trailing={
          tab === "Log" && log.entries.length ? (
            <div className="pill">
              <IconButton icon="delete" label="Clear log" onClick={log.clear} />
            </div>
          ) : (
            live?.info && (
              <span className="connection-name">
                <b />
                {live.info.title || live.info.name}
              </span>
            )
          )
        }
      />
      {s.host?.kind === "fixture" && <p className="notice">Development fixture</p>}
      {problem && (
        <p className="warning" role="alert">
          {problem}
        </p>
      )}
      {s.agentError && (
        <p className="warning" role="alert">
          {s.agentError}
        </p>
      )}
      {s.agentNote && (
        <p className="notice" role="status">
          {s.agentNote}
        </p>
      )}
      {s.connectionNote && <p className="notice">{s.connectionNote}</p>}
      {config.snapshot && config.error && tab !== "Server" && (
        <p className="warning" role="alert">
          {config.error}
        </p>
      )}
      {tab === "Server" ? (
        <ServerTab
          key={server?.id}
          server={server}
          info={live?.info}
          config={selectedConfig}
          configuration={config}
        />
      ) : tab === "Log" ? (
        <ProtocolLog key={log.binding} entries={log.entries} error={log.error} />
      ) : !live ? (
        <Empty>
          {opening ? "Connecting…" : "Connect to the server to see its " + tab.toLowerCase() + "."}
        </Empty>
      ) : null}
      {live && allowed("tools") && (
        <div className="panel-page" hidden={tab !== "Tools"}>
          <Tools play={play} setPlay={setPlay} />
        </div>
      )}
      {live &&
        (["resources", "prompts"] as const).filter(allowed).map((kind) => {
          const page = kind === "resources" ? resources : prompts;
          return (
            <div
              key={JSON.stringify([live.serverId, live.generation, kind])}
              hidden={tab !== names[kind]}
              className="panel-page"
            >
              <CatalogBrowser
                kind={kind}
                play={play}
                setPlay={setPlay}
                page={page}
                error={
                  page.data
                    ? undefined
                    : (live.catalog?.[kind].error ??
                      (live.generation === undefined
                        ? "This host does not expose a session generation."
                        : undefined))
                }
                canRead={!!s.host?.read && s.catalogGeneration() !== undefined}
              />
            </div>
          );
        })}
    </main>
  );
}
