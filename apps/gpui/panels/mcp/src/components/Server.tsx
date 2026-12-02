import { useState, useEffect, useRef, useCallback } from "react";
import type { Change, ServerConfig, RowKind, Snapshot } from "@/catalog";
import { projectKeyOf, useMcpPanelStore } from "@/store";
import type { McpServerEntry, McpServerInfo } from "@/types";

export function useConfiguration() {
  const { host, context, scope } = useMcpPanelStore();
  const project = projectKeyOf({ context }),
    owner = context?.ownerKey;
  const [snapshot, setSnapshot] = useState<Snapshot>();
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const locked = useRef(false),
    mounted = useRef(false);
  function current() {
    const s = useMcpPanelStore.getState();
    return (
      mounted.current &&
      s.scope === scope &&
      s.context?.ownerKey === owner &&
      s.context?.workspaceRoot === context?.workspaceRoot
    );
  }
  const version = useRef(0);
  const refresh = useCallback(async () => {
    if (!host?.config || !owner || !project || locked.current) return;
    const request = ++version.current;
    try {
      const answer = await host.config(project, owner);
      if (request === version.current) {
        setSnapshot(answer.value);
        setError("");
      }
    } catch (e) {
      if (request === version.current)
        setError(
          e instanceof Error && /unknown variant/.test(e.message)
            ? "This host exposes saved servers read-only."
            : e instanceof Error
              ? e.message
              : String(e),
        );
    }
  }, [host, owner, project]);
  useEffect(() => {
    mounted.current = true;
    // Synchronize this mounted owner with the native saved-server store.
    // oxlint-disable-next-line react/set-state-in-effect -- refresh publishes the asynchronous host response.
    void refresh();
    const onServersChanged = () => {
      void refresh();
      void useMcpPanelStore.getState().loadServers();
    };
    window.addEventListener("conn-mcp-servers-changed", onServersChanged);
    return () => {
      window.removeEventListener("conn-mcp-servers-changed", onServersChanged);
      mounted.current = false;
      version.current++;
    };
  }, [refresh]);
  async function change(input: Change) {
    if (!snapshot || locked.current || !host?.config || !owner || !project || !current())
      return false;
    locked.current = true;
    version.current++;
    setBusy(true);
    setError("");
    try {
      let operation = input;
      if (
        "serverId" in operation &&
        operation.serverId === "" &&
        !snapshot.servers.length &&
        (operation.op === "edit" || operation.op === "addRow")
      ) {
        const created = await host.config(project, owner, { op: "create" });
        if (!current()) return false;
        setSnapshot(created.value);
        const id = created.value.servers.find((s) => s.selected)?.id;
        if (!id) throw Error("The host created no selected server.");
        useMcpPanelStore.getState().selectServer(id);
        operation = { ...operation, serverId: id };
      }
      const r = await host.config(project, owner, operation);
      if (!current()) return false;
      setSnapshot(r.value);
      const s = useMcpPanelStore.getState();
      if (["create", "select", "duplicate", "delete", "import"].includes(input.op))
        s.selectServer(r.value.servers.find((i) => i.selected)?.id ?? null);
      await s.loadServers();
      return true;
    } catch (e) {
      if (current()) {
        setError(e instanceof Error ? e.message : String(e));
        await useMcpPanelStore.getState().loadServers();
      }
      return false;
    } finally {
      locked.current = false;
      if (current()) setBusy(false);
    }
  }
  return { snapshot, error, busy, change, refresh };
}
export type Configuration = ReturnType<typeof useConfiguration>;

// Display-only targets and secret values are replaced only after the user types a new value.
export function Edit({
  label,
  value,
  placeholder,
  secret,
  disabled,
  onSave,
}: {
  label: string;
  value: string;
  placeholder?: string;
  secret?: boolean;
  disabled?: boolean;
  onSave: (v: string) => Promise<boolean>;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  const saving = useRef(false),
    cancelled = useRef(false);
  async function save() {
    if (cancelled.current) {
      cancelled.current = false;
      return;
    }
    if (draft === null || saving.current) return;
    saving.current = true;
    try {
      if (await onSave(draft)) setDraft(null);
    } finally {
      saving.current = false;
    }
  }
  return (
    <input
      aria-label={label}
      type={secret ? "password" : "text"}
      autoComplete="off"
      disabled={disabled}
      placeholder={placeholder}
      value={draft ?? value}
      onChange={(e) => setDraft(e.target.value)}
      onBlur={() => void save()}
      onKeyDown={(e) => {
        if (e.key === "Escape") {
          e.preventDefault();
          cancelled.current = true;
          setDraft(null);
          e.currentTarget.blur();
        } else if (e.key === "Enter" && !e.metaKey && !e.ctrlKey) {
          e.preventDefault();
          e.currentTarget.blur();
        }
      }}
    />
  );
}
export function ServerTab({
  server,
  config,
  configuration,
  info,
}: {
  server?: McpServerEntry;
  config?: ServerConfig;
  configuration: Configuration;
  info?: McpServerInfo | null;
}) {
  const { change, busy, error } = configuration;
  const [reveal, setReveal] = useState(false);
  return (
    <div className="server-settings">
      {info && (
        <section>
          <header>
            <strong>{info.title || info.name}</strong> <code>{info.version}</code>{" "}
            <small>{info.protocolVersion}</small>
          </header>
          <div className="badges">
            {Object.entries(info.capabilities ?? {})
              .filter(([, v]) => v)
              .map(([k]) => (
                <i key={k}>{k}</i>
              ))}
          </div>
          {info.instructions && <p>{info.instructions}</p>}
        </section>
      )}
      {error && (
        <p role="status" className="warning">
          {error}
        </p>
      )}
      {server && (
        <>
          <section className="settings-fields">
            {(["name", "cwd"] as const)
              .filter((key) => key === "name" || server.transport === "stdio")
              .map((key) => (
                <label key={key}>
                  {key === "name" ? "Name" : "Folder on this machine"}
                  {config ? (
                    <Edit
                      label={key}
                      value={config[key]}
                      disabled={busy}
                      onSave={(v) => change({ op: "edit", serverId: server.id, [key]: v })}
                    />
                  ) : (
                    <span>{key === "name" ? server.label : "Unavailable on this host"}</span>
                  )}
                </label>
              ))}
          </section>
          {(server.transport === "stdio" ? ["env"] : ["headers"]).map((k) => {
            const kind = k as RowKind,
              title = k === "env" ? "Environment variables" : "Headers";
            return (
              <section key={k} className="settings-rows">
                <small>{title}</small>
                {config
                  ? config[kind].map((row) => (
                      <div className="config-row" key={row.id}>
                        <input
                          type="checkbox"
                          aria-label={"Enable " + row.name}
                          checked={row.enabled}
                          disabled={busy}
                          onChange={(e) =>
                            void change({
                              op: "editRow",
                              serverId: server.id,
                              kind,
                              rowId: row.id,
                              enabled: e.target.checked,
                            })
                          }
                        />
                        <Edit
                          label="Row name"
                          value={row.name}
                          disabled={busy}
                          onSave={(v) =>
                            change({
                              op: "editRow",
                              serverId: server.id,
                              kind,
                              rowId: row.id,
                              name: v,
                            })
                          }
                        />
                        <Edit
                          label={"Replace value for " + row.name}
                          value=""
                          placeholder={row.hasValue ? "Saved value" : "Value"}
                          secret={!reveal}
                          disabled={busy}
                          onSave={(v) =>
                            change({
                              op: "editRow",
                              serverId: server.id,
                              kind,
                              rowId: row.id,
                              value: v,
                            })
                          }
                        />
                        {row.hasValue && (
                          <button
                            aria-label="Clear saved value"
                            disabled={busy}
                            onClick={() =>
                              void change({
                                op: "editRow",
                                serverId: server.id,
                                kind,
                                rowId: row.id,
                                value: "",
                              })
                            }
                          >
                            Clear
                          </button>
                        )}
                        <button
                          aria-label={"Remove " + row.name}
                          disabled={busy}
                          onClick={() =>
                            void change({
                              op: "removeRow",
                              serverId: server.id,
                              kind,
                              rowId: row.id,
                            })
                          }
                        >
                          ×
                        </button>
                      </div>
                    ))
                  : (kind === "env" ? server.envNames : server.headerNames).map((n) => (
                      <p key={n}>{n}</p>
                    ))}
                {config && (
                  <button
                    className="add-row"
                    aria-label={kind === "env" ? "Add variable" : "Add header"}
                    disabled={busy}
                    onClick={() => void change({ op: "addRow", serverId: server.id, kind })}
                  >
                    {kind === "env" ? "Add variable" : "Add header"}
                  </button>
                )}
                {config && config[kind].length > 0 && (
                  <label>
                    <input
                      type="checkbox"
                      checked={reveal}
                      onChange={(e) => setReveal(e.target.checked)}
                    />
                    Show typed values
                  </label>
                )}
              </section>
            );
          })}
        </>
      )}
    </div>
  );
}
