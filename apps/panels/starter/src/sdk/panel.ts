import type { ConnPanelBridgeConfig, ConnPanelContext } from "./protocol";
import type { InferShape, InferShapeInput, JsonSchema, ObjectSchema, Schema } from "./schema";
import { ToolArgumentError } from "./schema";

type AnyShape = Record<string, Schema<unknown>>;

/** What a handler can read about where it runs. Identical for UI and agent calls. */
export interface ToolCallEnv {
  readonly context: ConnPanelContext;
  readonly bridge: ConnPanelBridgeConfig | null;
  readonly source: "ui" | "agent";
}

export interface ToolDefinition<S extends AnyShape, R> {
  readonly description: string;
  readonly input: ObjectSchema<S>;
  readonly handler: (args: InferShape<S>, env: ToolCallEnv) => R | Promise<R>;
}

/** Keeps a tool's handler argument type tied to its input schema. */
export function defineTool<S extends AnyShape, R>(
  tool: ToolDefinition<S, R>,
): ToolDefinition<S, R> {
  return tool;
}

// oxlint-disable-next-line typescript/no-explicit-any -- a registry of heterogeneous tool types.
export type AnyTool = ToolDefinition<any, unknown>;

export interface PanelDefinition<Tools extends Record<string, AnyTool>> {
  readonly id: string;
  readonly name: string;
  readonly icon?: string;
  readonly needsProject?: boolean;
  readonly entry?: string;
  readonly devUrl?: string;
  readonly url?: string;
  readonly capabilities?: readonly string[];
  readonly tools: Tools;
}

export type ToolInput<T> = T extends ToolDefinition<infer S, unknown> ? InferShapeInput<S> : never;
export type ToolResult<T> = T extends { handler: (...args: never[]) => infer R }
  ? Awaited<R>
  : never;

export interface ConnPanelManifestTool {
  readonly name: string;
  readonly description: string;
  readonly inputSchema: JsonSchema;
}

/** The `conn-panel.json` shape Conn reads (`PanelAddonManifest` in panels/addons.rs). */
export interface ConnPanelManifest {
  readonly id: string;
  readonly name: string;
  readonly icon?: string;
  readonly needsProject?: boolean;
  readonly entry?: string;
  readonly devUrl?: string;
  readonly url?: string;
  readonly capabilities?: readonly string[];
  readonly tools: readonly ConnPanelManifestTool[];
}

export class UnknownToolError extends Error {
  override name = "UnknownToolError";
}

export interface ConnPanel<Tools extends Record<string, AnyTool>> {
  readonly definition: PanelDefinition<Tools>;
  readonly manifest: ConnPanelManifest;
  /** Validates `args` against the tool's schema, then runs its handler. */
  run(tool: string, args: unknown, env: ToolCallEnv): Promise<unknown>;
}

export function definePanel<Tools extends Record<string, AnyTool>>(
  definition: PanelDefinition<Tools>,
): ConnPanel<Tools> {
  const manifest = buildManifest(definition);
  const problems = validateManifest(manifest);
  if (problems.length > 0) {
    throw new Error(`Invalid Conn panel "${definition.id}": ${problems.join("; ")}`);
  }
  return {
    definition,
    manifest,
    async run(tool, args, env) {
      if (!Object.hasOwn(definition.tools, tool)) {
        const known = Object.keys(definition.tools).join(", ") || "none";
        throw new UnknownToolError(`Unknown tool "${tool}". Available tools: ${known}.`);
      }
      const spec = definition.tools[tool]!;
      const parsed = spec.input.parse(args ?? {}, tool);
      return spec.handler(parsed, env);
    },
  };
}

function buildManifest<Tools extends Record<string, AnyTool>>(
  definition: PanelDefinition<Tools>,
): ConnPanelManifest {
  const { tools, ...rest } = definition;
  return {
    ...rest,
    tools: Object.entries(tools).map(([name, tool]) => ({
      name,
      description: tool.description,
      inputSchema: tool.input.json,
    })),
  };
}

const ID_PATTERN = /^[a-z0-9][a-z0-9-]{0,47}$/;
const TOOL_NAME_PATTERN = /^[a-zA-Z0-9_-]{1,64}$/;

function isLoopback(host: string): boolean {
  return host === "127.0.0.1" || host === "localhost" || host === "[::1]";
}

/**
 * Mirrors the checks Conn applies when it loads `conn-panel.json` (`load_addon_dir`), plus the
 * tool-schema rules agents rely on. Returns human-readable problems; empty means valid.
 */
export function validateManifest(value: unknown): string[] {
  const problems: string[] = [];
  if (value === null || typeof value !== "object" || Array.isArray(value)) {
    return ["manifest must be a JSON object"];
  }
  const manifest = value as Record<string, unknown>;
  if (typeof manifest.id !== "string" || !ID_PATTERN.test(manifest.id)) {
    problems.push("id must match ^[a-z0-9][a-z0-9-]{0,47}$");
  }
  if (typeof manifest.name !== "string" || manifest.name.trim() === "") {
    problems.push("name must be a non-empty string");
  }
  const entry = typeof manifest.entry === "string" ? manifest.entry.trim() : "";
  const devUrl = typeof manifest.devUrl === "string" ? manifest.devUrl.trim() : "";
  const url = typeof manifest.url === "string" ? manifest.url.trim() : "";
  if (!entry && !devUrl && !url) {
    problems.push("declare at least one of entry, devUrl, or url");
  }
  if (entry && (entry.startsWith("/") || entry.split(/[\\/]/).includes(".."))) {
    problems.push("entry must be a relative path inside the panel folder");
  }
  if (devUrl) {
    try {
      const parsed = new URL(devUrl);
      const host = parsed.hostname;
      const ok =
        (parsed.protocol === "http:" && (isLoopback(host) || host.endsWith(".test"))) ||
        (parsed.protocol === "https:" && (host.endsWith(".test") || host.endsWith(".orbit")));
      if (!ok || parsed.username || parsed.password) {
        problems.push("devUrl must be http:// loopback, http(s)://*.test, or https://*.orbit");
      }
    } catch {
      problems.push("devUrl must be a URL");
    }
  }
  if (manifest.capabilities !== undefined) {
    const caps = manifest.capabilities;
    if (!Array.isArray(caps) || caps.some((cap) => typeof cap !== "string")) {
      problems.push("capabilities must be an array of strings");
    }
  }
  if (!Array.isArray(manifest.tools)) {
    problems.push("tools must be an array");
    return problems;
  }
  const seen = new Set<string>();
  for (const [index, raw] of manifest.tools.entries()) {
    const tool = (raw ?? {}) as Record<string, unknown>;
    const label = typeof tool.name === "string" ? tool.name : `tools[${index}]`;
    if (typeof tool.name !== "string" || !TOOL_NAME_PATTERN.test(tool.name)) {
      problems.push(`${label}: name must match ^[a-zA-Z0-9_-]{1,64}$`);
    } else if (seen.has(tool.name)) {
      problems.push(`${label}: duplicate tool name`);
    } else {
      seen.add(tool.name);
    }
    if (typeof tool.description !== "string" || tool.description.trim() === "") {
      problems.push(`${label}: description must be a non-empty string`);
    }
    const schema = tool.inputSchema as Record<string, unknown> | undefined;
    if (!schema || schema.type !== "object") {
      problems.push(`${label}: inputSchema must be a JSON Schema with type "object"`);
    }
  }
  return problems;
}

export { ToolArgumentError };
