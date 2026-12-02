import { useCallback, useEffect, useRef, useState } from "react";
import { projectKeyOf, useMcpPanelStore } from "@/store";
import type { LogEntry } from "@/types";
import { prettyJson } from "@/schema";
import { Empty } from "./Chrome";
import { Icon } from "./Icon";

export function useProtocolLog(visible: boolean) {
  const { scope, context, host, selectedServerId, servers, loadServers } = useMcpPanelStore();
  const project = projectKeyOf({ context }),
    owner = context?.ownerKey;
  const generation =
    servers.status === "ready"
      ? servers.value.find((s) => s.id === selectedServerId)?.logGeneration
      : undefined;
  const binding = JSON.stringify([scope, owner, selectedServerId, generation]);
  const [snapshot, setSnapshot] = useState<{
    binding: string;
    entries: LogEntry[];
    error?: string;
  }>();
  const sequence = useRef(0),
    clearing = useRef(false);
  const request = useCallback(
    async (clear = false) => {
      if (
        !host?.log ||
        !project ||
        !owner ||
        !selectedServerId ||
        generation === undefined ||
        clearing.current
      )
        return;
      const token = ++sequence.current;
      if (clear) clearing.current = true;
      try {
        const r = await host.log(
          clear ? "clearProtocolLog" : "protocolLog",
          project,
          owner,
          selectedServerId,
          generation,
        );
        if (sequence.current === token)
          setSnapshot({ binding, entries: r.generation === generation ? r.value : [] });
      } catch (e) {
        if (sequence.current === token)
          setSnapshot({ binding, entries: [], error: e instanceof Error ? e.message : String(e) });
      } finally {
        if (clear) clearing.current = false;
      }
    },
    [host, project, owner, selectedServerId, generation, binding],
  );

  useEffect(() => {
    // Server snapshots, calls and connection transitions can all add native protocol entries.
    const stop = useMcpPanelStore.subscribe((next, previous) => {
      if (
        next.servers !== previous.servers ||
        next.invocation !== previous.invocation ||
        next.connection !== previous.connection
      )
        void request();
    });
    // oxlint-disable-next-line react/set-state-in-effect -- the asynchronous native snapshot supplies the rows.
    void request();
    return () => {
      sequence.current++;
      stop();
    };
  }, [request]);
  useEffect(() => {
    if (!visible) return;
    let active = true;
    let timer: ReturnType<typeof setTimeout>;
    async function refresh() {
      if (document.visibilityState === "visible") await loadServers();
      if (active) timer = setTimeout(() => void refresh(), 1500);
    }
    void refresh();
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [visible, loadServers]);
  return {
    entries: snapshot?.binding === binding ? snapshot.entries : [],
    error: snapshot?.binding === binding ? snapshot.error : undefined,
    clear: () => void request(true),
    binding,
  };
}
export function ProtocolLog({ entries, error }: { entries: LogEntry[]; error?: string }) {
  const [expanded, setExpanded] = useState<ReadonlySet<number>>(new Set());
  if (!entries.length)
    return <Empty>{error || "Messages between the panel and the server appear here."}</Empty>;
  return (
    <section className="log" aria-label="Protocol log">
      {entries.map((e) => {
        const open = expanded.has(e.id),
          expandable = !!e.message;
        const label =
          e.kind === "closed"
            ? "Connection closed"
            : e.kind === "stderr"
              ? e.text?.trimEnd()
              : (e.method ?? "response");
        const content = (
          <>
            <span className="chevron">
              {expandable && <Icon name={open ? "chevron-down" : "chevron-right"} />}
            </span>
            <span className={"direction " + e.kind}>
              <Icon
                name={
                  e.kind === "send"
                    ? "arrow-up-right"
                    : e.kind === "receive"
                      ? "arrow-down-left"
                      : e.kind === "stderr"
                        ? "terminal-window"
                        : "unplug"
                }
              />
            </span>
            <span className="log-label">
              {label}
              {e.kind === "receive" && e.method && e.rpcId !== null && <small> result</small>}
            </span>
            {e.isError && <span className="error-badge">error</span>}
            {e.rpcId !== null && <small>#{e.rpcId}</small>}
            <time>{new Date(e.at).toISOString().slice(11, 23)}</time>
          </>
        );
        return (
          <article key={e.id}>
            {expandable ? (
              <button
                aria-expanded={open}
                onClick={() =>
                  setExpanded((old) => {
                    const next = new Set(old);
                    if (open) next.delete(e.id);
                    else next.add(e.id);
                    return next;
                  })
                }
              >
                {content}
              </button>
            ) : (
              <div>{content}</div>
            )}
            {open && expandable && <pre>{prettyJson(e.message)}</pre>}
          </article>
        );
      })}
    </section>
  );
}
