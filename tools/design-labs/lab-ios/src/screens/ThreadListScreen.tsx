import { useState } from "react";
import { FilterPopover, ListHeader } from "../components/FilteredListHeader";
import { ProviderIcon } from "../components/Icon";
import { StatusBadge as SubagentBadge, badgeLabel } from "../components/StatusDot";
import { ProjectListRow } from "../components/ProjectListRow";
import type { ListSubagent, ListThread } from "../data/fixtures";
import "./ThreadListScreen.css";

const environments = { laptop: "Local", server: "Server", cloud: "Cloud" } as const;

export function ThreadListScreen({
  rows,
  open,
  openSubagent,
  query,
  light,
}: {
  rows: readonly ListThread[];
  open: (row: ListThread) => void;
  openSubagent: (parent: ListThread, subagent: ListSubagent) => void;
  query: string;
  light: boolean;
}) {
  const [project, setProject] = useState("");
  const [environment, setEnvironment] = useState("");
  const search = query.trim().toLowerCase();
  const visibleRows = rows.filter(
    (row) =>
      (!project || row.project === project) &&
      (!environment || environments[row.machine] === environment) &&
      [row.title, row.project, row.branch].join(" ").toLowerCase().includes(search),
  );
  const groups = [
    {
      name: "Environments",
      all: "All environments",
      options: [...new Set(rows.map((row) => environments[row.machine]))],
      selected: environment,
      select: setEnvironment,
    },
    {
      name: "Projects",
      all: "All projects",
      options: [...new Set(rows.map((row) => row.project))],
      selected: project,
      select: setProject,
    },
  ];
  return (
    <div className="m-list m-thread-list">
      <div className="m-tasks-scroll m-scroll">
        <ListHeader
          title="Threads"
          subtitle={`${visibleRows.length} ${visibleRows.length === 1 ? "thread" : "threads"}`}
        >
          <FilterPopover filterLabel="Filter threads">
            {(close) =>
              groups.map((group) => (
                <div
                  className="ios-filter-options"
                  role="group"
                  aria-label={group.name}
                  key={group.name}
                >
                  <div className="ios-filter-heading">{group.name}</div>
                  {["", ...group.options].map((option) => (
                    <button
                      key={option}
                      aria-pressed={group.selected === option}
                      onClick={() => {
                        group.select(option);
                        close();
                      }}
                    >
                      {option || group.all}
                      {group.selected === option ? " ✓" : ""}
                    </button>
                  ))}
                </div>
              ))
            }
          </FilterPopover>
        </ListHeader>
        {visibleRows.map((t) => {
          // Idle subagents stay out of the list: only working or waiting ones show.
          const active = (t.subagents ?? []).filter((a) => a.state !== "idle");
          return (
            <div className="m-thread-group" key={t.key ?? t.title}>
              <ProjectListRow
                project={t.project}
                light={light}
                status={t.state}
                title={t.title}
                onOpen={() => open(t)}
                // Same badges as tasks; the clock also shows while a subagent works.
                statusBadge={
                  active.some((a) => a.state === "working") ? (
                    <SubagentBadge state="waiting" label="Waiting on a subagent" />
                  ) : (
                    <SubagentBadge state={t.state} label={badgeLabel[t.state]} />
                  )
                }
              >
                <span className="ios-row-provider"><ProviderIcon provider={t.provider} size={12} /></span> · {t.project}
                {t.branch ? " · " + t.branch : ""} · {t.time}
              </ProjectListRow>
              {active.map((a) => (
                <button className="m-subagent" key={a.key} onClick={() => openSubagent(t, a)}>
                  <span className="m-subagent-mark">
                    <ProviderIcon provider={a.provider} size={18} />
                    <SubagentBadge
                      state={a.state === "working" ? "working" : "waiting"}
                      label={a.state === "working" ? "Working" : "Waiting on another subagent"}
                    />
                  </span>
                  <span className="m-subagent-title">{a.title}</span>
                </button>
              ))}
            </div>
          );
        })}
      </div>
    </div>
  );
}

