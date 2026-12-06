import { lazy, Suspense, useEffect, useId, useState } from "react";
import { Icon, Tool } from "./Icon";
import { LabActiveContext, useLabChoice, writeChoice } from "./labState";
import { EmptyState } from "./EmptyState";
import { panels, tasks, type Panel } from "./fixtures";
import { useHasProject } from "./LabProjectContext";
import { ZedFileIcon } from "./ZedIcon";
import "./PanelTabs.css";
import { TASKS } from "../../../lab-ios/src/data/fixtures";
import { FilesPanel, type FileLocation, type FileSelection } from "./FilesPanel";
import { PullRequestsPanel } from "./PullRequestsPanel";
import { PullRequestDetailPanel } from "./PullRequestDetailPanel";
import { TaskInsights, metricOptions, periods, type Period } from "./TaskInsights";
import { TaskDetailPanel } from "./TaskDetailPanel";

const ApiPanel = lazy(async () => ({ default: (await import("./ApiPanel")).ApiPanel }));
const McpPanel = lazy(async () => ({ default: (await import("./McpPanel")).McpPanel }));
const DatabasePanel = lazy(async () => ({
  default: (await import("./DatabasePanel")).DatabasePanel,
}));
const workspacePanels = { Database: DatabasePanel, MCP: McpPanel, API: ApiPanel } as const;

const panelIcons: Record<Panel, string> = {
  Tasks: "checklist",
  Files: "files",
  "Pull requests": "pull-request",
  Database: "database",
  MCP: "mcp",
  API: "webhook",
};

type Surface = Panel | `file:${string}`;
const isFile = (tab: Surface): tab is `file:${string}` => tab.startsWith("file:");
const needsProject = (panel: Panel) => panel === "Files" || panel === "MCP" || panel === "API";

export function SidePanel({
  panel,
  maximized,
  onMaximize,
  item,
  section,
  file,
  reveal,
  onAddSelection,
  onFile,
  onTask,
  onPr,
  onSection,
  seam,
  onPanel,
  onClose,
}: {
  panel: Panel;
  maximized: boolean;
  onMaximize: () => void;
  item: string;
  section: string;
  file: string;
  reveal: FileLocation | undefined;
  onFile: (location: FileLocation | null) => void;
  onAddSelection: (selection: FileSelection) => void;
  onTask: (id: number | null) => void;
  onPr: (id: string | null) => void;
  onSection: (section: string, file?: string) => void;
  seam: import("react").ReactNode;
  onPanel: (panel: Panel) => void;
  onClose: () => void;
}) {
  const hasProject = useHasProject();
  // Files, MCP and API belong to a project; a thread without one never offers them.
  const available = panels.filter((p) => hasProject || !needsProject(p));
  const blocked = !available.includes(panel);
  const shown = blocked ? available[0]! : panel;
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- moves the URL off a panel this thread cannot show
  useEffect(() => {
    if (blocked) onPanel(available[0]!);
  }, [blocked]);
  // A file opens as its own tab (`PanelSurface::File`) next to the Files tree tab.
  const activeFile = shown === "Files" && reveal ? reveal.path : null;
  const active: Surface = activeFile ? `file:${activeFile}` : shown;
  const [openTabs, setOpenTabs] = useState<Surface[]>(() => (activeFile ? ["Files", active] : [shown]));
  const missing = [shown, active].filter((tab, i, all) => all.indexOf(tab) === i && !openTabs.includes(tab));
  if (missing.length) setOpenTabs([...openTabs, ...missing]);
  const tabs = openTabs.filter((tab) => (isFile(tab) ? hasProject : available.includes(tab)));
  const [menu, setMenu] = useState(false);
  function select(tab: Surface) {
    if (tab === active) return;
    if (isFile(tab)) onFile({ path: tab.slice(5), start: 1, end: 1 });
    else onPanel(tab);
  }
  function close(tab: Surface) {
    const remaining = openTabs.filter((t) => t !== tab);
    setOpenTabs(remaining);
    if (tab !== active) return;
    const next = remaining.filter((t) => tabs.includes(t)).at(-1);
    if (next) select(next);
    else onClose();
  }
  return (
    <aside className="panel" aria-label="Right panel">
      {seam}
      <header>
        <div className="panel-tabs" role="tablist" aria-label="Right panel tabs">
          {tabs.map((tab) => {
            const label = isFile(tab) ? tab.slice(5).split("/").at(-1)! : tab;
            const file = isFile(tab) ? tab.slice(5) : undefined;
            return (
              <div
                key={tab}
                role="tab"
                tabIndex={0}
                className="panel-tab"
                aria-selected={tab === active}
                data-active={tab === active || undefined}
                onMouseDown={(event) => {
                  if (event.button === 0) select(tab);
                  else if (event.button === 1) {
                    event.preventDefault();
                    close(tab);
                  }
                }}
                onKeyDown={(event) => {
                  if (event.key === "Enter" || event.key === " ") select(tab);
                }}
              >
                <button
                  type="button"
                  className="panel-tab-close"
                  aria-label={"Close " + label}
                  onMouseDown={(event) => {
                    if (event.button !== 0) return;
                    event.stopPropagation();
                    close(tab);
                  }}
                >
                  <span className="panel-tab-glyph">
                    {file ? <ZedFileIcon path={file} /> : <Icon name={panelIcons[tab as Panel]} />}
                  </span>
                  <span className="panel-tab-x">
                    <Icon name="close" />
                  </span>
                </button>
                <span className="panel-tab-label">{label}</span>
              </div>
            );
          })}
        </div>
        <Tool icon="add" label="Add panel" aria-expanded={menu} onClick={() => setMenu(!menu)} />
        <div className="spacer" />
        <Tool
          icon={maximized ? "minimize" : "maximize"}
          label={maximized ? "Restore right panel" : "Maximize right panel"}
          onClick={onMaximize}
        />
        <Tool icon="sidebar-right" label="Close panel" onClick={onClose} />
        {menu && (
          <div className="menu">
            {available.map((p) => (
              <button
                key={p}
                onClick={() => {
                  if (p !== shown || activeFile) onPanel(p);
                  setMenu(false);
                }}
              >
                <Icon name={panelIcons[p]} />
                {p}
              </button>
            ))}
          </div>
        )}
      </header>
      <div className="panel-body">
        {shown === "Tasks" &&
          (item ? (
            <TaskDetailPanel
              key={item}
              id={Number(item)}
              section={section}
              onNavigate={onSection}
              onBack={() => onTask(null)}
              onOpenPr={onPr}
            />
          ) : (
            <TaskBoard onTask={onTask} />
          ))}
        {shown === "Pull requests" &&
          (item ? (
            <PullRequestDetailPanel
              key={item}
              id={item}
              section={section}
              file={file}
              onNavigate={onSection}
              onBack={() => onPr(null)}
              onOpenTask={onTask}
            />
          ) : (
            <PullRequestsPanel onOpen={onPr} />
          ))}
        {shown === "Files" && (
          <FilesPanel file={activeFile} reveal={reveal} onOpen={onFile} onAddSelection={onAddSelection} />
        )}
        {tabs.map((tab) => {
          if (tab !== "Database" && tab !== "MCP" && tab !== "API") return null;
          const Workspace = workspacePanels[tab];
          return (
            <div key={tab} hidden={tab !== shown} className="panel-workspace">
              <LabActiveContext value={tab === shown}>
                <Suspense fallback={null}>
                  <Workspace />
                </Suspense>
              </LabActiveContext>
            </div>
          );
        })}
      </div>
    </aside>
  );
}

const searchTask = tasks[1];
const boardTasks = [
  ...TASKS,
  {
    id: searchTask.id,
    title: searchTask.title,
    project: "Conn",
    lane: searchTask.status,
    subtasks: "2/" + searchTask.subtasks.length,
    node: "beast",
  },
];
const boardLanes = ["Backlog", "To do", "In progress", "In review", "Done"];
type BoardPreferences = { lanes: string[]; metrics: string[]; period: Period };
const boardStorage = "conn.gpui-lab.task-board";
const defaultBoard: BoardPreferences = { lanes: [], metrics: [], period: "30d" };
function readBoard(): BoardPreferences {
  try {
    const saved = JSON.parse(
      localStorage.getItem(boardStorage) ?? "null",
    ) as Partial<BoardPreferences> | null;
    if (!saved) return defaultBoard;
    const lanes = boardLanes.filter(
      (lane) => Array.isArray(saved.lanes) && saved.lanes.includes(lane),
    );
    return {
      lanes: lanes.length < boardLanes.length ? lanes : [],
      metrics: metricOptions
        .map((metric) => metric.id)
        .filter((id) => Array.isArray(saved.metrics) && saved.metrics.includes(id)),
      period: saved.period && Object.hasOwn(periods, saved.period) ? saved.period : "30d",
    };
  } catch {
    return defaultBoard;
  }
}
function TaskBoard({ onTask }: { onTask: (id: number) => void }) {
  const [filter, setFilter] = useState("");
  const menuId = useId();
  const [settings, setSettings] = useState(false);
  const [preferences, setPreferences] = useState(readBoard);
  const data = useLabChoice("Tasks", "data", "Board", taskStates);
  function update(next: BoardPreferences) {
    setPreferences(next);
    try {
      localStorage.setItem(boardStorage, JSON.stringify(next));
    } catch {
      /* Keep preferences in memory when storage is unavailable. */
    }
  }
  function toggle(key: "lanes" | "metrics", id: string) {
    const hidden = preferences[key];
    update({
      ...preferences,
      [key]: hidden.includes(id) ? hidden.filter((v) => v !== id) : [...hidden, id],
    });
  }
  return (
    <div className="task-board">
      <header>
        <label className="search">
          <Icon name="search" />
          <input
            value={filter}
            aria-label="Search tasks"
            placeholder="Search tasks"
            onChange={(e) => setFilter(e.target.value)}
          />
        </label>
        <Tool
          label="Board settings"
          icon="filter"
          aria-expanded={settings}
          popoverTarget={menuId}
        />
        <div
          className="board-settings-menu"
          id={menuId}
          popover="auto"
          onToggle={(e) => setSettings(e.newState === "open")}
        >
          <div className="board-settings-label">Lanes</div>
          {boardLanes.map((lane) => (
            <button
              type="button"
              key={lane}
              aria-pressed={!preferences.lanes.includes(lane)}
              disabled={
                !preferences.lanes.includes(lane) &&
                preferences.lanes.length === boardLanes.length - 1
              }
              onClick={() => toggle("lanes", lane)}
            >
              {lane}
              {!preferences.lanes.includes(lane) && <Icon name="check" />}
            </button>
          ))}
          <div className="board-settings-label">Insights</div>
          {metricOptions.map(({ id, label }) => (
            <button
              type="button"
              key={id}
              aria-pressed={!preferences.metrics.includes(id)}
              onClick={() => toggle("metrics", id)}
            >
              {label}
              {!preferences.metrics.includes(id) && <Icon name="check" />}
            </button>
          ))}
          <div className="board-settings-label">Insights period</div>
          {Object.entries(periods).map(([key, label]) => (
            <button
              type="button"
              key={key}
              aria-pressed={preferences.period === key}
              onClick={() => update({ ...preferences, period: key as Period })}
            >
              {label}
              {preferences.period === key && <Icon name="check" />}
            </button>
          ))}
        </div>
      </header>
      {data !== "tasks" ? (
        <TaskNotice data={data} />
      ) : (
      <div className="board-scroll">
        <TaskInsights period={preferences.period} hidden={preferences.metrics} />
        <div className="board-lanes">
          {boardLanes
            .filter((lane) => !preferences.lanes.includes(lane))
            .map((lane) => {
              const items = boardTasks.filter(
                (t) => t.lane === lane && t.title.toLowerCase().includes(filter.toLowerCase()),
              );
              return (
                <section key={lane}>
                  <header>
                    {lane}
                    <i className="spacer" />
                    {items.length}
                  </header>
                  {!items.length && (
                    <p className="board-lane-empty">{filter.trim() ? "No matches" : "Nothing here"}</p>
                  )}
                  {items.map((t) => (
                    <button className="board-card" key={t.id} onClick={() => onTask(t.id)}>
                      <small>
                        <i className={"mark mark-" + t.project.toLowerCase()}>
                          {t.project === "Conn" ? "CN" : t.project.slice(0, 2).toUpperCase()}
                        </i>{" "}
                        #{t.id}
                      </small>
                      {t.title}
                      <small>
                        {t.subtasks && t.subtasks + " subtasks · "}
                        {t.node}
                      </small>
                    </button>
                  ))}
                </section>
              );
            })}
        </div>
      </div>
      )}
    </div>
  );
}

const taskStates = ["tasks", "none", "loading", "no access", "turned off", "unavailable"] as const;
const retryTasks = () => writeChoice(
  { kind: "choice", section: "Tasks", key: "data", label: "Board", options: taskStates, fallback: "tasks" },
  "tasks",
);
// The board's notices, with GPUI's titles (`conn-orbit` board.rs `tasks_error_notice`) and icons.
function TaskNotice({ data }: { data: string }) {
  if (data === "loading") return <p className="board-loading" role="status">Loading tasks…</p>;
  if (data === "none")
    return (
      <EmptyState icon="checklist" title="No tasks">
        Tasks Orbit runs for this project show here.
      </EmptyState>
    );
  const retry = { label: "Try again", icon: "refresh", onClick: retryTasks };
  if (data === "no access")
    return (
      <EmptyState icon="lock" title="No access to Orbit" action={retry}>
        Orbit turned this device away. Ask an Orbit admin for access, then try again.
      </EmptyState>
    );
  if (data === "turned off")
    return (
      <EmptyState icon="lock" title="Tasks are turned off in Orbit" action={retry}>
        Turn on Tasks for this project in Orbit to see them here.
      </EmptyState>
    );
  return (
    <EmptyState icon="unplug" title="Tasks are unavailable" action={retry}>
      Orbit didn't answer. Check the connection, then try again.
    </EmptyState>
  );
}
