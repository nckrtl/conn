import { type ReactNode, useContext, useEffect, useRef, useState } from "react";
import {
  browseTableSql,
  connectionTarget,
  DRIVER_LABELS,
  type DatabaseConnection,
  type DatabaseDriver,
} from "../../../lab-shared/databaseApi";
import vaultIcon from "../../../lab-shared/images/vault-icon.png";
import HighlightedCode from "../../../lab-ios/src/components/HighlightedCode";
import { labDatabaseRun } from "../database";
import {
  describeTable,
  envDatabase,
  tableNames,
  vaultDatabase,
  type LabQueryReply,
} from "./databaseFixture";
import { LabProjectContext } from "./LabProjectContext";
import { Icon, Tool } from "./Icon";
import { EmptyState, EmptyStateList } from "./EmptyState";
import { useLabAction, useLabChoice } from "./labState";
import "./DatabasePanel.css";

type ProjectDatabaseState = {
  saved: DatabaseConnection[];
  selected: string;
  drafts: Record<string, string>;
};
type Scenario = { env: boolean; vault: boolean };
const emptyState = (env: boolean): ProjectDatabaseState => ({
  saved: [],
  selected: env ? envDatabase.id : "",
  drafts: {},
});
const storageKeyFor = (project: string, { env, vault }: Scenario) =>
  "conn.lab.database.v2:" + (env ? "env" : "noenv") + (vault ? "+vault" : "") + ":" + project;
function loadProject(key: string, env: boolean): ProjectDatabaseState {
  try {
    const saved = JSON.parse(localStorage.getItem(key) ?? "null") as ProjectDatabaseState | null;
    if (saved && Array.isArray(saved.saved) && typeof saved.selected === "string" && saved.drafts)
      return saved;
  } catch {
    /* A private browser session can still use temporary connections. */
  }
  return emptyState(env);
}
const defaultQuery = browseTableSql(envDatabase.driver, "tasks");

function ConnectionEditor({
  initial,
  onSave,
  onCancel,
}: {
  initial: DatabaseConnection;
  onSave: (next: DatabaseConnection) => void;
  onCancel: () => void;
}) {
  const [draft, setDraft] = useState(initial);
  const driverMenu = useRef<HTMLDivElement>(null);
  function field(
    key: "name" | "host" | "database" | "username" | "password",
    label: string,
    placeholder = "",
  ) {
    return (
      <label>
        {label}
        <input
          value={draft[key]}
          type={key === "password" ? "password" : "text"}
          autoComplete="off"
          placeholder={placeholder}
          onChange={(e) => setDraft({ ...draft, [key]: e.target.value })}
        />
      </label>
    );
  }
  return (
    <form
      className="lab-db-form"
      aria-label="Database connection settings"
      onSubmit={(e) => {
        e.preventDefault();
        onSave({ ...draft, name: draft.name.trim() || connectionTarget(draft), password: "" });
      }}
    >
      {field("name", "Name", draft.database.trim() ? connectionTarget(draft) : "My database")}
      <label>
        Driver
        <button
          type="button"
          className="lab-db-select"
          popoverTarget="lab-db-driver-menu"
          aria-haspopup="listbox"
        >
          <span>{DRIVER_LABELS[draft.driver]}</span>
          <Icon name="chevron-down" />
        </button>
      </label>
      <div
        popover="auto"
        ref={driverMenu}
        id="lab-db-driver-menu"
        className="lab-db-menu lab-db-driver-menu"
        role="listbox"
        aria-label="Driver"
      >
        {(Object.keys(DRIVER_LABELS) as DatabaseDriver[]).map((driver) => (
          <button
            type="button"
            key={driver}
            role="option"
            aria-selected={draft.driver === driver}
            onClick={() => {
              driverMenu.current?.hidePopover();
              setDraft({ ...draft, driver, port: null });
            }}
          >
            <span>{DRIVER_LABELS[driver]}</span>
            {draft.driver === driver && <Icon name="check" />}
          </button>
        ))}
      </div>
      {draft.driver === "sqlite" ? (
        field("database", "File on this Mac", "/Users/me/app/database/database.sqlite")
      ) : (
        <>
          <div className="lab-db-address">
            {field("host", "Host", "127.0.0.1")}
            <label>
              Port
              <input
                type="number"
                min={1}
                max={65535}
                value={draft.port ?? ""}
                placeholder={draft.driver === "pgsql" ? "5432" : "3306"}
                onChange={(e) =>
                  setDraft({ ...draft, port: e.target.value ? Number(e.target.value) : null })
                }
              />
            </label>
          </div>
          {field("database", "Database")}
          {field("username", "Username")}
          {field("password", "Password")}
        </>
      )}
      <div className="lab-db-form-actions">
        <button type="button" onClick={onCancel}>
          Cancel
        </button>
        <button type="submit" disabled={!draft.database.trim()}>
          Save connection
        </button>
      </div>
    </form>
  );
}

function ProjectDatabase({ project, scenario }: { project: string; scenario: Scenario }) {
  const noEnv = !scenario.env;
  const vaultList = scenario.vault ? [vaultDatabase] : [];
  const storageKey = storageKeyFor(project, scenario);
  const [state, setState] = useState(() => loadProject(storageKey, scenario.env));
  const [editing, setEditing] = useState<DatabaseConnection | null>(null);
  const [tables, setTables] = useState(() => tableNames(envDatabase));
  const menu = useRef<HTMLDivElement>(null);
  // The menu filters by name and target, and the arrows move a highlight.
  const [query, setQuery] = useState("");
  const [highlight, setHighlight] = useState(0);
  const envList = noEnv ? [] : [envDatabase];
  // An empty selection means the user disconnected; a stale id falls back to the .env database.
  const connection: DatabaseConnection | null = state.selected
    ? ([...envList, ...state.saved, ...vaultList].find((c) => c.id === state.selected) ??
      envList[0] ??
      null)
    : null;
  function update(next: ProjectDatabaseState) {
    try {
      localStorage.setItem(storageKey, JSON.stringify(next));
    } catch {
      /* Keep the current draft in memory. */
    }
    setState(next);
  }
  function select(id: string) {
    menu.current?.hidePopover();
    setEditing(null);
    update({ ...state, selected: id });
  }
  function edit(copy: boolean) {
    menu.current?.hidePopover();
    setEditing(
      copy
        ? {
            ...envDatabase,
            ...(noEnv ? { host: "", port: null, database: "", username: "" } : {}),
            id:
              "manual-" +
              (state.saved.length
                ? Math.max(...state.saved.map((c) => Number(c.id.slice(7)) || 0)) + 1
                : 1),
            name: "",
            source: "manual",
          }
        : connection!,
    );
  }
  const q = query.trim().toLowerCase();
  const matches = (item: DatabaseConnection) =>
    !q || (item.name + " " + connectionTarget(item)).toLowerCase().includes(q);
  const shownConnections = [...envList, ...state.saved].filter(matches);
  const shownVault = vaultList.filter(matches);
  const shown = [...shownConnections, ...shownVault];
  function connectionOption(item: DatabaseConnection) {
    return (
      <button
        key={item.id}
        type="button"
        aria-pressed={connection?.id === item.id}
        data-highlighted={shown[highlight]?.id === item.id || undefined}
        data-tip={item.name + " · " + connectionTarget(item)}
        onClick={() => select(item.id)}
      >
        {item.source === "vault" && <img src={vaultIcon} alt="" />}
        <span>{item.name}</span>
        {item.source !== "vault" && <small>{connectionTarget(item)}</small>}
        {connection?.id === item.id && <Icon name="check" />}
      </button>
    );
  }
  const connectionTools = (
    <>
      <button
        type="button"
        className="lab-db-picker"
        popoverTarget="lab-db-connections"
        aria-label="Database connection"
      >
        {connection?.source === "vault" ? (
          <img src={vaultIcon} alt="Vault" />
        ) : (
          <Icon name="database" />
        )}
        <strong>{connection?.name ?? "Choose a connection"}</strong>
        {connection && connection.source !== "vault" && (
          <span>{connectionTarget(connection)}</span>
        )}
        <Icon name="chevron-down" />
      </button>
      <div
        popover="auto"
        ref={menu}
        id="lab-db-connections"
        className="lab-db-menu"
        onToggle={(event) => {
          if (!event.currentTarget.matches(":popover-open")) return;
          setQuery("");
          setHighlight(0);
          event.currentTarget.querySelector("input")?.focus();
        }}
      >
        <label className="lab-db-menu-search">
          <Icon name="search" />
          <input
            aria-label="Search connections"
            placeholder="Search connections…"
            value={query}
            onChange={(event) => {
              setQuery(event.target.value);
              setHighlight(0);
            }}
            onKeyDown={(event) => {
              if (event.key === "Escape" && query) {
                event.preventDefault();
                event.stopPropagation();
                setQuery("");
              } else if ((event.key === "ArrowDown" || event.key === "ArrowUp") && shown.length) {
                event.preventDefault();
                setHighlight(
                  (highlight + (event.key === "ArrowDown" ? 1 : -1) + shown.length) % shown.length,
                );
              } else if (event.key === "Enter" && shown[highlight]) {
                select(shown[highlight].id);
              }
            }}
          />
        </label>
        <div className="lab-db-menu-list">
          {shownConnections.length > 0 && <div className="lab-db-menu-label">Connections</div>}
          {shownConnections.map(connectionOption)}
          {shownVault.length > 0 && <div className="lab-db-menu-label">Vault</div>}
          {shownVault.map(connectionOption)}
          {!shown.length && <p className="lab-db-menu-empty">No matches</p>}
        </div>
        <div className="lab-db-menu-actions">
          <button onClick={() => edit(true)}>Add connection…</button>
          {connection && connection.source !== "vault" && (
            <button onClick={() => edit(connection.source === "env")}>
              {connection.source === "env" ? "Copy to a new connection…" : "Edit connection…"}
            </button>
          )}
          {connection?.source === "manual" && (
            <button
              onClick={() => {
                menu.current?.hidePopover();
                setEditing(null);
                const drafts = { ...state.drafts };
                delete drafts[connection.id];
                update({
                  saved: state.saved.filter((c) => c.id !== connection.id),
                  drafts,
                  selected: envList[0]?.id ?? "",
                });
              }}
            >
              Delete connection
            </button>
          )}
        </div>
      </div>
      {connection ? (
        <Tool icon="refresh" label="Refresh" onClick={() => setTables(tableNames(connection))} />
      ) : (
        <Tool icon="add" label="Add connection" onClick={() => edit(true)} />
      )}
    </>
  );
  return (
    <section className="lab-db" aria-label="Database panel">
      {editing ? (
        <>
          <header className="lab-db-toolbar">{connectionTools}</header>
          <ConnectionEditor
            key={editing.id}
            initial={editing}
            onCancel={() => setEditing(null)}
            onSave={(saved) => {
              update({
                ...state,
                saved: [...state.saved.filter((c) => c.id !== saved.id), saved],
                selected: saved.id,
              });
              setEditing(null);
            }}
          />
        </>
      ) : !connection ? (
        <>
          <header className="lab-db-toolbar">{connectionTools}</header>
          <NoConnection
            known={[...envList, ...state.saved]}
            vault={vaultList}
            onAdd={() => edit(true)}
            onPick={select}
          />
        </>
      ) : (
        <DatabaseWorkspace
          key={connection.id}
          connectionTools={connectionTools}
          onDisconnect={() => select("")}
          tableList={tables}
          connection={connection}
          sql={state.drafts[connection.id] ?? (connection.source === "env" ? defaultQuery : "")}
          setSql={(sql) => update({ ...state, drafts: { ...state.drafts, [connection.id]: sql } })}
        />
      )}
    </section>
  );
}
function NoConnection({
  known,
  vault,
  onAdd,
  onPick,
}: {
  known: readonly DatabaseConnection[];
  vault: readonly DatabaseConnection[];
  onAdd: () => void;
  onPick: (id: string) => void;
}) {
  const row = (item: DatabaseConnection) => (
    <button type="button" key={item.id} onClick={() => onPick(item.id)}>
      {item.source === "vault" ? <img src={vaultIcon} alt="" /> : <Icon name="database" />}
      <span>{item.name}</span>
      <small>{item.source === "vault" ? item.database : connectionTarget(item)}</small>
      <Icon name="chevron-right" />
    </button>
  );
  // The empty state is only for a project with no database at all; otherwise list what can connect.
  if (!known.length && !vault.length)
    return (
      <EmptyState
        icon="database"
        title="No database connected"
        action={{ label: "Add connection", icon: "add", onClick: onAdd }}
      >
        This project's <code>.env</code> has no <code>DB_CONNECTION</code>. Connect a database to
        browse its tables and run read-only queries.
      </EmptyState>
    );
  return (
    <div className="lab-db-pick">
      {known.length > 0 && <EmptyStateList label="Connections">{known.map(row)}</EmptyStateList>}
      {vault.length > 0 && <EmptyStateList label="Vault">{vault.map(row)}</EmptyStateList>}
    </div>
  );
}
function DatabaseWorkspace({
  connectionTools,
  onDisconnect,
  tableList,
  connection,
  sql,
  setSql,
}: {
  connection: DatabaseConnection;
  connectionTools: ReactNode;
  onDisconnect: () => void;
  tableList: readonly string[];
  sql: string;
  setSql: (sql: string) => void;
}) {
  const [selected, setSelected] = useState<string | null>(sql === defaultQuery ? "tasks" : null);
  const [tab, setTab] = useState<"Rows" | "Structure">("Rows");
  const [filter, setFilter] = useState("");
  const [running, setRunning] = useState(false);
  const [reply, setReply] = useState<LabQueryReply | null>(() => {
    if (sql !== defaultQuery) return null;
    const data = labDatabaseRun({ connection, operation: "query", sql });
    return {
      result: {
        columns: [...data.resultColumns],
        rows: data.rows.map((row) =>
          data.resultColumns.map((col) => {
            const value = row[col];
            return typeof value === "boolean" ? Number(value) : (value ?? null);
          }),
        ),
        truncated: data.truncated,
        durationMs: data.durationMs,
      },
    };
  });
  const worker = useRef<Worker | null>(null);
  const overlay = useRef<HTMLPreElement>(null);
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- Dispose the query worker when its connection leaves the panel.
  useEffect(() => () => worker.current?.terminate(), []);
  function run(statement: string) {
    if (!statement.trim()) return;
    worker.current?.terminate();
    setRunning(true);
    setTab("Rows");
    setReply(null);
    const queryWorker = new Worker(new URL("./databaseQuery.worker.ts", import.meta.url), {
      type: "module",
    });
    worker.current = queryWorker;
    function finish(value: LabQueryReply) {
      queryWorker.terminate();
      if (worker.current === queryWorker) {
        worker.current = null;
        setReply(value);
        setRunning(false);
      }
    }
    queryWorker.onmessage = (event: MessageEvent<LabQueryReply>) => finish(event.data);
    queryWorker.onerror = (e) =>
      finish({ error: e.message || "Unable to open the preview database." });
    // oxlint-disable-next-line unicorn/require-post-message-target-origin -- Posts to this dedicated SQL worker.
    queryWorker.postMessage(statement);
  }
  const tables = tableList.filter((t) => t.includes(filter.trim().toLowerCase()));
  const columns = selected ? describeTable(connection, selected) : [];
  const result = reply && "result" in reply ? reply.result : null;
  return (
    <>
      <header className="lab-db-toolbar">
        {connectionTools}
        <button className="lab-db-run" disabled={running || !sql.trim()} onClick={() => run(sql)}>
          <Icon name="play" />
          Run
        </button>
        <Tool icon="unplug" label="Disconnect" onClick={onDisconnect} />
      </header>
      <div
        className="lab-db-workspace"
        onKeyDown={(e) => {
          if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
            e.preventDefault();
            run(sql);
          }
        }}
      >
        <aside className="lab-db-tables" aria-label="Database tables">
          <label className="lab-db-search">
            <Icon name="search" />
            <input
              aria-label="Filter tables"
              placeholder="Tables"
              value={filter}
              onChange={(e) => setFilter(e.target.value)}
            />
          </label>
          <div className="lab-db-table-list">
            {tables.map((name) => (
              <button
                key={name}
                aria-pressed={name === selected}
                onClick={() => {
                  const next = browseTableSql(connection.driver, name);
                  setSelected(name);
                  setSql(next);
                  run(next);
                }}
              >
                {name}
              </button>
            ))}
            {!tables.length && <p>No tables</p>}
          </div>
        </aside>
        <div className="lab-db-main">
          <div className="lab-db-editor">
            <pre ref={overlay} aria-hidden="true">
              <HighlightedCode language="sql" code={sql} />
              {"\u200b"}
            </pre>
            <textarea
              aria-label="SQL query"
              spellCheck={false}
              placeholder="select * from users limit 100"
              value={sql}
              onScroll={(e) => {
                if (overlay.current) overlay.current.scrollTop = e.currentTarget.scrollTop;
              }}
              onChange={(e) => setSql(e.target.value)}
            />
            {result && (
              <small className="lab-db-duration">
                {result.truncated ? "First 500 rows · " : ""}
                {result.durationMs} ms
              </small>
            )}
          </div>
          <div className="lab-db-resultbar">
            <nav aria-label="Database result sections">
              {(["Rows", "Structure"] as const).map((name) => (
                <button key={name} aria-pressed={name === tab} onClick={() => setTab(name)}>
                  {name}{" "}
                  <small>
                    {name === "Rows" ? result?.rows.length : selected ? columns.length : ""}
                  </small>
                </button>
              ))}
            </nav>
          </div>
          <div className="lab-db-results" aria-live="polite" aria-busy={running}>
            {tab === "Structure" ? (
              selected ? (
                <dl>
                  {columns.map((c) => (
                    <div key={c.name}>
                      <dt>
                        {c.name}{" "}
                        {c.primary && (
                          <span aria-label="Primary key" role="img">
                            <Icon name="lock" />
                          </span>
                        )}
                      </dt>
                      <dd>
                        {c.type}
                        {c.nullable ? " · nullable" : ""}
                        {c.default !== null ? " · default " + c.default : ""}
                      </dd>
                    </div>
                  ))}
                </dl>
              ) : (
                <p>Pick a table to see its columns.</p>
              )
            ) : reply && "error" in reply ? (
              <p role="alert" className="lab-db-notice">
                {reply.error}
              </p>
            ) : result ? (
              <table>
                <thead>
                  <tr>
                    {result.columns.map((c, i) => (
                      // oxlint-disable-next-line react/no-array-index-key -- Query results replace the whole grid and allow duplicate columns and rows.
                      <th key={i}>{c}</th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {result.rows.map((row, i) => (
                    // oxlint-disable-next-line react/no-array-index-key -- Query results replace the whole grid and allow duplicate columns and rows.
                    <tr key={i}>
                      {row.map((v, j) => (
                        // oxlint-disable-next-line react/no-array-index-key -- Query results replace the whole grid and allow duplicate columns and rows.
                        <td key={j}>{v === null ? <i>NULL</i> : String(v)}</td>
                      ))}
                    </tr>
                  ))}
                </tbody>
              </table>
            ) : (
              <p>{running ? "Running…" : "Pick a table, or write a query and press ⌘↵."}</p>
            )}
          </div>
        </div>
      </div>
    </>
  );
}
export function DatabasePanel() {
  const project = useContext(LabProjectContext);
  const env = useLabChoice("Database", "env", ".env database", ["on", "off"]) === "on";
  const vault = useLabChoice("Database", "vault", "Vault", ["databases", "none"]) === "databases";
  const [generation, setGeneration] = useState(0);
  const scenario = { env, vault };
  const key = storageKeyFor(project, scenario);
  useLabAction(
    "Database",
    "reset",
    "Forget saved connections",
    () => {
      try {
        localStorage.removeItem(key);
      } catch {
        /* Nothing was stored. */
      }
      setGeneration((g) => g + 1);
    },
    "Forget saved connections, the selection and query drafts for this state",
  );
  return <ProjectDatabase key={key + generation} project={project} scenario={scenario} />;
}
