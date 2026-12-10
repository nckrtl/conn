import { Fragment, useState } from "react";
import { FilterPopover, ListHeader } from "../components/FilteredListHeader";
import { ProviderIcon } from "../components/Icon";
import { StatusBadge, glyph, type BadgeState } from "../components/StatusDot";
import { ProjectListRow } from "../components/ProjectListRow";
import type { ListSubagent, ListThread } from "../data/fixtures";
import { PIN_STYLES, useUrlChoice } from "../labChoice";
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
  const [pins] = useUrlChoice("pins", PIN_STYLES);
  const [project, setProject] = useState("");
  const [environment, setEnvironment] = useState("");
  const search = query.trim().toLowerCase();
  const visibleRows = rows.filter(
    (row) =>
      (!project || row.project === project) &&
      (!environment || environments[row.machine] === environment) &&
      [row.title, row.project, row.branch].join(" ").toLowerCase().includes(search),
  );
  // Pinned threads lead the list.
  const sorted = [...visibleRows.filter((r) => r.pinned), ...visibleRows.filter((r) => !r.pinned)];
  const pinnedCount = sorted.filter((r) => r.pinned).length;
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
        {sorted.map((t, index) => {
          // Idle subagents stay out of the list: only working or waiting ones show.
          const active = (t.subagents ?? []).filter((a) => a.state !== "idle");
          const lost = t.state === "disconnected";
          return (
            <Fragment key={t.key ?? t.title}>
              {/* Option A: small caps group headings with a hairline and the group's count. */}
              {pins === "section" && index === 0 && t.pinned && (
                <GroupHeading label="Pinned" count={pinnedCount} />
              )}
              {pins === "section" && !t.pinned && index === pinnedCount && (
                <GroupHeading label="Active" count={sorted.length - pinnedCount} />
              )}
              <div className="m-thread-group" data-pins={pins}>
                <ProjectListRow
                  project={t.project}
                  light={light}
                  title={t.title}
                  onOpen={() => open(t)}
                  statusBadge={<StatusBadge state={rowStatus(t, active)} />}
                  titleTrailing={
                    pins === "right" &&
                    t.pinned && (
                      <span
                        className="m-row-pin"
                        aria-label="Pinned"
                        dangerouslySetInnerHTML={{ __html: glyph.pin! }}
                      />
                    )
                  }
                />
                {active.flatMap((a) => [
                  <button className="m-subagent" key={a.key} onClick={() => openSubagent(t, a)}>
                    <span className="m-subagent-mark">
                      <ProviderIcon provider={a.provider} size={18} />
                      <StatusBadge
                        state={lost ? "disconnected" : a.state === "working" ? "working" : "waiting"}
                        {...(!lost && a.state === "waiting" && { label: "Waiting on another subagent" })}
                      />
                    </span>
                    <span className="m-subagent-title">{a.title}</span>
                  </button>,
                  // Its own working subagents fold into one deeper row: agent icon, "N subagents".
                  a.activeSubagents ? (
                    <button
                      className="m-subagent m-subagent-nested"
                      key={a.key + "-nested"}
                      onClick={() => openSubagent(t, a)}
                    >
                      <span className="m-subagent-mark">
                        <span
                          className="m-nested-agent-icon"
                          dangerouslySetInnerHTML={{ __html: glyph.agent! }}
                        />
                        <StatusBadge state={lost ? "disconnected" : "working"} />
                      </span>
                      <span className="m-subagent-title">
                        {a.activeSubagents} {a.activeSubagents === 1 ? "subagent" : "subagents"}
                      </span>
                    </button>
                  ) : null,
                ])}
              </div>
              {/* A hairline between the Pinned and the other threads, as on desktop. */}
              {pins === "right" && t.pinned && sorted[index + 1] && !sorted[index + 1]!.pinned && (
                <div className="m-pinned-divider" role="separator" />
              )}
            </Fragment>
          );
        })}
      </div>
    </div>
  );
}


/** Desktop's `thread_status`: disconnected, approval, question, a goal's own state and failed win;
 *  otherwise a working subagent turns the row Waiting. Done draws nothing. */
function rowStatus(t: ListThread, active: readonly ListSubagent[]): BadgeState {
  if (t.state !== "working" && t.state !== "done") return t.state;
  if (active.some((a) => a.state === "working")) return "waiting";
  return t.state;
}

function GroupHeading({ label, count }: { label: string; count: number }) {
  return (
    <div className="m-pinned-heading" role="heading" aria-level={2}>
      <span>{label}</span>
      <span className="m-pinned-heading-rule" />
      <span className="m-pinned-heading-count">{count}</span>
    </div>
  );
}
