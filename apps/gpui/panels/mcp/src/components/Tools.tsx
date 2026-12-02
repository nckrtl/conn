import { useId, useMemo, useEffect, type ReactNode } from "react";

import { ResponseView } from "./ResponseView";
import { fieldsFromSchema, getOwn, prettyJson, type McpField } from "@/schema";
import { selectedToolOf, useMcpPanelStore } from "@/store";
import type { McpTool } from "@/types";

import { Empty, Rail, Tabs } from "./Chrome";
import { Icon } from "./Icon";
import { record } from "@/catalog";

const control =
  "h-7 rounded-control border border-border bg-shell-field px-2 text-ui text-foreground outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:opacity-50";
const buttonBase =
  "h-7 shrink-0 rounded-control border border-border px-2.5 text-ui text-foreground outline-none hover:bg-accent focus-visible:ring-2 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50";
const button = `${buttonBase} bg-shell-control`;
function ErrorText({ children }: { children: ReactNode }) {
  return (
    <p role="alert" className="whitespace-pre-wrap break-words text-ui text-destructive-foreground">
      {children}
    </p>
  );
}

function FieldInput({
  field,
  value,
  onChange,
}: {
  field: McpField;
  value: string;
  onChange: (v: string) => void;
}) {
  const id = useId();
  const descId = useId();
  const described = field.description ? descId : undefined;
  let input: ReactNode;
  switch (field.fieldType) {
    case "boolean":
      input = (
        <input
          id={id}
          type="checkbox"
          className="bool"
          aria-label={field.name}
          aria-describedby={described}
          checked={value === "true"}
          onChange={(e) => onChange(String(e.target.checked))}
        />
      );
      break;
    case "enum":
      input = (
        <select
          id={id}
          className={control}
          value={value}
          aria-label={field.name}
          aria-describedby={described}
          onChange={(e) => onChange(e.target.value)}
        >
          <option value="">(unset)</option>
          {field.options.map((option) => (
            <option key={option} value={option}>
              {option}
            </option>
          ))}
        </select>
      );
      break;
    case "json":
      input = (
        <textarea
          id={id}
          className={`${control} h-20 resize-y py-1 font-mono`}
          spellCheck={false}
          value={value}
          aria-label={field.name}
          aria-describedby={described}
          onChange={(e) => onChange(e.target.value)}
        />
      );
      break;
    default:
      input = (
        <input
          id={id}
          className={control}
          inputMode={field.fieldType === "string" ? undefined : "decimal"}
          value={value}
          aria-label={field.name}
          aria-describedby={described}
          aria-required={field.required}
          onChange={(e) => onChange(e.target.value)}
        />
      );
  }
  return (
    <div className="pair-field">
      <label htmlFor={id} className="field-label">
        <span className="font-mono">{field.name}</span>
        {field.required && <span className="text-destructive-foreground">*</span>}
        <small>{field.fieldType}</small>
      </label>
      {input}
      {field.description && (
        <p id={descId} className="text-[12px] text-muted-foreground">
          {field.description}
        </p>
      )}
      {field.defaultDropped && (
        <p className="text-[12px] text-warning-foreground">
          Its default holds a number this page cannot send exactly, so none is filled in.
        </p>
      )}
    </div>
  );
}

function InvokeSection() {
  const state = useMcpPanelStore();
  const tool = selectedToolOf(state);
  const fields = useMemo(() => fieldsFromSchema(tool?.inputSchema), [tool]);
  const jsonId = useId();

  if (state.connection.status !== "connected" || !tool) return null;
  const running = state.invocation.status === "running";

  return (
    <form
      className="play-form"
      onSubmit={(e) => {
        e.preventDefault();
        void state.invoke();
      }}
    >
      <header>
        <code>{tool.name}</code>
        <span className="play-controls">
          <button
            type="button"
            className="editor-mode"
            aria-label={
              state.mode === "form" ? "Edit arguments as JSON" : "Edit arguments as a form"
            }
            onClick={() => state.setMode(state.mode === "form" ? "json" : "form")}
          >
            <Icon name="code" />
          </button>
          <button type="submit" className="run" disabled={running}>
            <Icon name="play" />
            {running ? "Calling…" : "Call"}
          </button>
        </span>
      </header>
      {state.mode === "form" ? (
        fields.length === 0 ? (
          <p className="text-ui text-muted-foreground">This tool takes no arguments.</p>
        ) : (
          fields.map((field) => (
            <FieldInput
              key={field.name}
              field={field}
              value={getOwn(state.formValues, field.name) ?? ""}
              onChange={(value) => state.setFormValue(field.name, value)}
            />
          ))
        )
      ) : (
        <div className="flex flex-col gap-1">
          <label htmlFor={jsonId} className="text-ui">
            Arguments (JSON object)
          </label>
          <textarea
            id={jsonId}
            className={`${control} h-40 resize-y py-1 font-mono`}
            spellCheck={false}
            value={state.jsonText}
            onChange={(e) => state.setJsonText(e.target.value)}
          />
          {tool.inputSchema !== undefined && (
            <details className="text-[12px] text-muted-foreground">
              <summary className="cursor-pointer rounded-sm outline-none focus-visible:ring-2 focus-visible:ring-ring">
                Input schema
              </summary>
              <pre className="mt-1 overflow-x-auto rounded-sm bg-code-background p-2 font-mono">
                {prettyJson(tool.inputSchema)}
              </pre>
            </details>
          )}
        </div>
      )}
      {state.editorNote && (
        <p role="status" className="text-ui text-warning-foreground">
          {state.editorNote}
        </p>
      )}
      {Object.entries(state.heldDrafts).map(([name, text]) => (
        <div key={name} className="flex flex-col gap-1 rounded-sm border border-warning/40 p-2">
          <span className="text-[12px] text-warning-foreground">
            Unfinished <span className="font-mono">{name}</span>, kept aside as typed (enter a valid
            value or discard it):
          </span>
          <pre className="overflow-x-auto whitespace-pre-wrap break-all rounded-sm bg-code-background p-2 font-mono text-[12px]">
            {text}
          </pre>
          <button
            type="button"
            className={`${button} self-start`}
            onClick={() => state.discardHeld(name)}
          >
            Discard {name}
          </button>
        </div>
      ))}
      {state.argumentError && <ErrorText>{state.argumentError}</ErrorText>}
    </form>
  );
}

function ResultSection() {
  const invocation = useMcpPanelStore((s) => s.invocation);
  if (invocation.status === "idle") return <Empty>Call the tool to see its result.</Empty>;
  if (invocation.status === "running") return <Empty>Running…</Empty>;
  if (invocation.status === "error") return <ErrorText>{invocation.error}</ErrorText>;
  return (
    <ResponseView
      value={invocation.raw}
      rawReply={invocation.rawReply}
      durationMs={invocation.durationMs}
    />
  );
}

function Overview({ tool }: { tool: McpTool }) {
  const hints = tool.annotations ?? {};
  const fields = fieldsFromSchema(tool.inputSchema);
  const schema = record(tool.inputSchema) ? tool.inputSchema : {};
  const props = record(schema.properties) ? schema.properties : {};
  const examples = Array.isArray(schema.examples)
    ? Array.from(new Set(schema.examples.map(prettyJson)))
    : [];
  return (
    <section className="overview">
      <div>
        <header>
          <strong>{tool.title || hints.title || tool.name}</strong>
          {(tool.title || hints.title) && <code>{tool.name}</code>}
          {(
            [
              [hints.readOnlyHint, "read-only"],
              [hints.destructiveHint, "destructive"],
              [hints.idempotentHint, "idempotent"],
              [hints.openWorldHint, "open world"],
            ] as const
          ).map(
            ([v, h]) =>
              v && (
                <i className="badge" data-hint={h} key={h}>
                  {h}
                </i>
              ),
          )}
        </header>
        {tool.description && <p>{tool.description}</p>}
      </div>
      {!!fields.length && (
        <div>
          <small>Input</small>
          <div className="field-list">
            {fields.map((f) => {
              const prop = props[f.name];
              return (
                <div key={f.name} className="field-info">
                  <code>{f.name}</code>{" "}
                  <small>
                    {f.fieldType} {f.required && " required"}
                  </small>
                  {f.description && <p>{f.description}</p>}
                  {record(prop) &&
                    Array.isArray(prop.examples) &&
                    Array.from(new Set(prop.examples.map(prettyJson))).map((v) => (
                      <pre key={v}>{v}</pre>
                    ))}
                </div>
              );
            })}
          </div>
        </div>
      )}
      {!!examples.length && (
        <details>
          <summary>Example inputs ({examples.length})</summary>
          {examples.map((v) => (
            <pre key={v}>{v}</pre>
          ))}
        </details>
      )}
    </section>
  );
}
export function Tools({ play, setPlay }: { play: boolean; setPlay: (v: boolean) => void }) {
  const s = useMcpPanelStore();
  const items = s.tools.status === "ready" ? s.tools.value : [];
  const tool = selectedToolOf(s);
  const first = items[0]?.name;
  const { selectedTool, selectTool } = s;
  useEffect(() => {
    if (!selectedTool && first) selectTool(first);
  }, [first, selectedTool, selectTool]);
  return (
    <div className="split">
      <Rail
        kind="Tools"
        items={items.map((t) => ({
          id: t.name,
          label: t.title || t.annotations?.title || t.name,
          detail: t.description,
        }))}
        selected={s.selectedTool}
        select={s.selectTool}
        error={s.tools.status === "error" ? s.tools.error : undefined}
        loading={s.tools.status === "loading"}
      />
      {tool ? (
        <section className="detail">
          <Tabs
            label="Item detail"
            items={[{ id: "Overview" }, { id: "Playground" }]}
            active={play ? "Playground" : "Overview"}
            onSelect={(t) => setPlay(t === "Playground")}
          />
          {play ? (
            <>
              <InvokeSection />
              <ResultSection key={s.invocation.status === "idle" ? "idle" : s.invocation.id} />
            </>
          ) : (
            <Overview tool={tool} />
          )}
        </section>
      ) : (
        <Empty>
          {s.tools.status === "ready"
            ? "This server has no tools."
            : s.tools.status === "loading"
              ? "Listing tools…"
              : "Tools unavailable."}
        </Empty>
      )}
    </div>
  );
}
