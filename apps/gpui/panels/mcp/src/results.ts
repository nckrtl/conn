import { unsafeIntegerIn } from "@/schema";

/** How a call's result is read for display, as `crates/conn-mcp-client/src/results.rs`. */
export interface ResultBlock {
  /** Unique per block of each read result, so equal blocks still get distinct React keys. */
  readonly id: string;
  readonly type: string;
  readonly text?: string;
  readonly mimeType?: string;
  readonly data?: string;
  readonly uri?: string;
  readonly raw: unknown;
}

export interface ReadResult {
  readonly isError: boolean;
  readonly blocks: readonly ResultBlock[];
  readonly structuredContent: unknown;
  readonly hasStructuredContent: boolean;
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * The text pretty-printed when it is a JSON object or array, else `null`. Text holding an
 * integer JavaScript cannot represent exactly is left as the tool sent it.
 */
export function prettyJsonText(text: string): string | null {
  if (!/^\s*[[{]/.test(text) || unsafeIntegerIn(text)) return null;
  try {
    return JSON.stringify(JSON.parse(text), null, 2);
  } catch {
    return null;
  }
}

let readCount = 0;

function readBlock(raw: unknown, id: string): ResultBlock {
  if (!isObject(raw)) return { id, type: "unknown", raw };
  const resource = isObject(raw.resource) ? raw.resource : null;
  const text =
    typeof raw.text === "string"
      ? raw.text
      : resource && typeof resource.text === "string"
        ? resource.text
        : undefined;
  const str = (v: unknown) => (typeof v === "string" ? v : undefined);
  return {
    id,
    type: str(raw.type) ?? "unknown",
    text,
    mimeType: str(raw.mimeType) ?? (resource ? str(resource.mimeType) : undefined),
    data: str(raw.data),
    uri: str(raw.uri) ?? (resource ? str(resource.uri) : undefined),
    raw,
  };
}

export function readCallResult(result: unknown): ReadResult {
  const obj = isObject(result) ? result : {};
  const content = Array.isArray(obj.content) ? obj.content : [];
  readCount += 1;
  const read = readCount;
  return {
    isError: obj.isError === true,
    blocks: content.map((block, index) => readBlock(block, `${read}:${index}`)),
    structuredContent: obj.structuredContent,
    hasStructuredContent: obj.structuredContent !== undefined && obj.structuredContent !== null,
  };
}

const SAFE_IMAGE = /^image\/(png|jpeg|gif|webp)$/;

/** A data URL for an image block, only for raster types a page can show safely. */
export function imageDataUrl(block: ResultBlock): string | null {
  if (block.type !== "image" || !block.data || !block.mimeType) return null;
  if (!SAFE_IMAGE.test(block.mimeType)) return null;
  return `data:${block.mimeType};base64,${block.data}`;
}

export function formatMs(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "0 ms";
  if (ms < 1000) return `${ms.toFixed(2)} ms`;
  return `${(ms / 1000).toFixed(2)} s`;
}
