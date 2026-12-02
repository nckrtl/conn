import { useEffect, useRef, useState } from "react";
import type { CatalogPage, Item } from "@/catalog";
import { projectKeyOf, useMcpPanelStore } from "@/store";
import type { Timed } from "@/host";
import { ResponseView } from "./ResponseView";
import { Empty, Rail, Tabs } from "./Chrome";
import { Icon } from "./Icon";

export type ListKind = "resources" | "prompts";
export interface Page {
  data?: CatalogPage;
  error?: string;
  loading?: boolean;
}
export function useCatalog(kind: ListKind, offered: boolean, revision: number): Page {
  const { host, context, connection, catalogGeneration } = useMcpPanelStore();
  const project = projectKeyOf({ context });
  const owner = context?.ownerKey;
  const server = connection.status === "connected" ? connection.serverId : null;
  const generation = catalogGeneration();
  const binding = JSON.stringify([
    useMcpPanelStore((s) => s.scope),
    owner,
    project,
    server,
    generation,
    kind,
    offered,
  ]);
  const [page, update] = useState<Page & { binding?: string; revision?: number }>({});

  useEffect(() => {
    let current = true;
    const setPage = (p: Page) => update({ ...p, binding, revision });
    if (!offered || !host?.catalog || !server || !project || !owner || generation === undefined)
      return;

    host
      .catalog(kind, project, owner, server, generation)
      .then((reply) => {
        if (current && (reply.generation === undefined || reply.generation === generation))
          setPage({ data: reply.value });
      })
      .catch((e) => {
        if (current)
          setPage({
            error: /unknown variant/.test(String(e.message))
              ? "This host does not expose the " + kind + " list."
              : String(e.message ?? e),
          });
      });
    return () => {
      current = false;
    };
  }, [kind, host, project, owner, server, generation, offered, revision, binding]);
  return page.binding === binding
    ? { ...page, loading: page.loading || page.revision !== revision }
    : {
        loading:
          offered &&
          !!host?.catalog &&
          !!server &&
          !!project &&
          !!owner &&
          generation !== undefined,
      };
}

interface DetailMode {
  play: boolean;
  setPlay: (value: boolean) => void;
}

export function CatalogBrowser({
  kind,
  page,
  error,
  canRead,
  play,
  setPlay,
}: DetailMode & {
  kind: ListKind;
  page: Page;
  error?: string;
  canRead: boolean;
}) {
  const items = page.data?.items ?? [];
  const [selected, select] = useState<string>();
  const item = items.find((i) => i.id === selected) ?? items[0];
  const title = kind === "resources" ? "Resources" : "Prompts";
  return (
    <div className="split">
      <Rail
        kind={title}
        items={items.map((i) => ({
          id: i.id,
          label: i.title || i.name,
          detail: i.uri ?? i.uriTemplate ?? i.description,
        }))}
        selected={item?.id}
        select={select}
        templates={items.find((i) => i.uriTemplate)?.id}
        error={[error, page.data?.resourcesError, page.data?.templatesError, page.error]
          .filter((v, i, a) => v && a.indexOf(v) === i)
          .join("\n")}
        loading={page.loading}
      />
      {item ? (
        <CatalogDetail
          key={item.id}
          play={play}
          setPlay={setPlay}
          kind={kind}
          item={item}
          canRead={canRead && !page.loading}
        />
      ) : (
        <Empty>
          {page.loading
            ? "Listing " + kind + "…"
            : page.error || page.data?.resourcesError || page.data?.templatesError || error
              ? "The " + kind + " list is unavailable."
              : "This server has no " + kind + "."}
        </Empty>
      )}
    </div>
  );
}
function CatalogDetail({
  kind,
  item,
  canRead,
  play,
  setPlay,
}: DetailMode & { kind: ListKind; item: Item; canRead: boolean }) {
  const [values, setValues] = useState<Record<string, string>>({});
  const [result, setResult] = useState<Timed<unknown>>();
  const [error, setError] = useState<string>();
  const [busy, setBusy] = useState(false);
  const pending = useRef(false);
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  const fields =
    item.arguments ??
    (item.variables ?? []).map((name) => ({ name, required: true, description: undefined }));
  const binding = useMcpPanelStore((s) =>
    JSON.stringify([
      s.scope,
      s.context?.ownerKey,
      s.context?.workspaceRoot,
      s.selectedServerId,
      s.catalogGeneration(),
    ]),
  );
  const resource = kind === "resources",
    verb = resource ? "Read" : "Get";
  async function run() {
    const s = useMcpPanelStore.getState(),
      gen = s.catalogGeneration(),
      project = projectKeyOf(s);
    const owner = s.context?.ownerKey;
    if (
      !owner ||
      binding !==
        JSON.stringify([s.scope, owner, s.context?.workspaceRoot, s.selectedServerId, gen])
    )
      return;
    if (
      !s.host?.read ||
      !project ||
      gen === undefined ||
      s.connection.status !== "connected" ||
      !canRead ||
      pending.current
    )
      return;
    pending.current = true;
    setBusy(true);
    setError(undefined);
    setResult(undefined);
    try {
      const r = await s.host.read(
        resource ? "readResource" : "getPrompt",
        project,
        owner,
        s.connection.serverId,
        gen,
        item.id,
        values,
      );
      if (mounted.current && (r.generation === undefined || r.generation === gen)) setResult(r);
    } catch (e) {
      if (mounted.current) setError(e instanceof Error ? e.message : String(e));
    } finally {
      pending.current = false;
      if (mounted.current) setBusy(false);
    }
  }
  return (
    <section className="detail">
      <Tabs
        label="Item detail"
        items={[{ id: "Overview" }, { id: "Playground" }]}
        active={play ? "Playground" : "Overview"}
        onSelect={(t) => setPlay(t === "Playground")}
      />
      {!play ? (
        <div className="overview">
          <div>
            <header>
              <strong>{item.title || item.name}</strong>
              {!resource && item.title && item.title !== item.name && <code>{item.name}</code>}
              {item.mimeType && <i className="badge">{item.mimeType}</i>}
            </header>
            {item.description && <p>{item.description}</p>}
          </div>
          {resource ? (
            <code>{item.uri ?? item.uriTemplate}</code>
          ) : (
            !!fields.length && (
              <div className="field-list">
                {fields.map((f) => (
                  <div className="field-info" key={f.name}>
                    <code>{f.name}</code> <small>string {f.required && "required"}</small>
                    {f.description && <p>{f.description}</p>}
                  </div>
                ))}
              </div>
            )
          )}
        </div>
      ) : (
        <>
          <form
            className="play-form"
            onSubmit={(e) => {
              e.preventDefault();
              void run();
            }}
          >
            <header>
              <code>{item.name}</code>
              <button className="run" disabled={!canRead || busy}>
                <Icon name="play" />
                {verb}
              </button>
            </header>
            {fields.length === 0 && (
              <p>This {resource ? "resource" : "prompt"} takes no arguments.</p>
            )}
            {fields.map((f) => (
              <label className="pair-field" key={f.name}>
                <span>
                  <code>{f.name}</code>
                  {f.required && " *"}
                  <small>{f.description || "string"}</small>
                </span>
                <input
                  required={f.required}
                  value={Object.hasOwn(values, f.name) ? values[f.name] : ""}
                  onChange={(e) => setValues({ ...values, [f.name]: e.target.value })}
                />
              </label>
            ))}
          </form>
          {error ? (
            <p className="warning" role="alert">
              {error}
            </p>
          ) : result !== undefined ? (
            <ResponseView
              value={result.value}
              rawReply={result.rawReply}
              durationMs={result.durationMs}
            />
          ) : (
            <Empty>
              {busy
                ? "Running…"
                : resource
                  ? "Read the resource to see its contents."
                  : "Get the prompt to see its messages."}
            </Empty>
          )}
        </>
      )}
    </section>
  );
}
