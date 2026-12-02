import { lazy, Suspense, useMemo, useState } from "react";

import { record } from "@/catalog";
import { prettyJson } from "@/schema";
import {
  formatMs,
  readCallResult,
  imageDataUrl,
  prettyJsonText,
  type ResultBlock,
} from "@/results";
import { IconButton, Tabs } from "./Chrome";

const ResultMarkdown = lazy(() => import("./ResultMarkdown"));

function Block({ block, raw }: { block: ResultBlock; raw: boolean }) {
  const image = imageDataUrl(block);
  if (image) return <img src={image} alt={block.mimeType + " result"} />;
  if (block.text === undefined) return <pre>{prettyJson(block.raw)}</pre>;
  const json = prettyJsonText(block.text);
  if (json || raw) return <pre>{json ?? block.text}</pre>;
  return (
    <Suspense fallback={<p>{block.text}</p>}>
      <ResultMarkdown text={block.text} />
    </Suspense>
  );
}

export function ResponseView({
  value,
  rawReply,
  durationMs,
}: {
  value: unknown;
  rawReply?: string | null;
  durationMs: number;
}) {
  const [tab, setTab] = useState<"Result" | "JSON">("Result");
  const [raw, setRaw] = useState(false),
    [copyStatus, setCopyStatus] = useState("");
  const { result, roles } = useMemo(() => {
    const obj = record(value) ? value : {};
    const messages = Array.isArray(obj.messages) ? obj.messages.filter(record) : [];
    const content = Array.isArray(obj.content)
      ? obj.content
      : Array.isArray(obj.contents)
        ? obj.contents
        : messages.map((m) => m.content);
    return {
      result: readCallResult({ ...obj, content }),
      roles: messages.map((m) => (typeof m.role === "string" ? m.role : "message")),
    };
  }, [value]);
  const json = rawReply ?? prettyJson(value);
  const text = result.blocks.map((b) => b.text ?? prettyJson(b.raw));
  if (result.hasStructuredContent) text.push(prettyJson(result.structuredContent));
  const copyText = tab === "JSON" || rawReply || !text.length ? json : text.join("\n\n");
  const canFormat = result.blocks.some((b) => b.text && !prettyJsonText(b.text));
  return (
    <section className="result">
      <Tabs
        label="Response"
        active={tab}
        onSelect={setTab}
        items={[{ id: "Result" }, { id: "JSON" }]}
        trailing={
          <small>
            {result.isError && (
              <b role="alert" className="error-badge">
                Error
              </b>
            )}
            {formatMs(durationMs)}
          </small>
        }
      />
      <div className="response-body">
        <div className="result-scroll">
          {tab === "JSON" ? (
            <pre>{json}</pre>
          ) : (
            <div className="blocks">
              {rawReply && (
                <div role="alert">
                  <p>
                    The reply contains numbers this page cannot represent exactly. Exact host reply
                  </p>
                  <pre>{rawReply}</pre>
                </div>
              )}
              {result.blocks.map((block, i) => (
                <div key={block.id}>
                  {roles[i] && <small>{roles[i]}</small>}
                  <Block block={block} raw={raw} />
                </div>
              ))}
              {result.hasStructuredContent && (
                <div>
                  <small>Structured content</small>
                  <pre>{prettyJson(result.structuredContent)}</pre>
                </div>
              )}
              {!text.length && <p>The server returned no content.</p>}
            </div>
          )}
        </div>
        <div className="result-controls">
          <div className="pill">
            {tab === "Result" && canFormat && (
              <IconButton
                label={raw ? "Show formatted" : "Show raw Markdown"}
                icon="code"
                onClick={() => setRaw(!raw)}
              />
            )}
            <IconButton
              icon={copyStatus === "Copied" ? "check" : "copy"}
              label={tab === "JSON" ? "Copy JSON" : "Copy raw text"}
              onClick={() => {
                void (navigator.clipboard?.writeText(copyText) ?? Promise.reject()).then(
                  () => setCopyStatus("Copied"),
                  () => setCopyStatus("Clipboard unavailable"),
                );
              }}
            />
          </div>
        </div>
        {copyStatus && <small role="status">{copyStatus}</small>}
      </div>
    </section>
  );
}
