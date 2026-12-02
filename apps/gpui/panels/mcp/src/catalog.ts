import type { McpServerEntry, McpTransport } from "./types";

export type CatalogKind = "tools" | "resources" | "prompts";
export type Catalog = Record<
  CatalogKind,
  { status: "ok" | "unsupported" | "error"; count: number; error?: string }
>;
export interface Item {
  id: string;
  name: string;
  title?: string;
  description?: string;
  uri?: string;
  uriTemplate?: string;
  mimeType?: string;
  variables?: string[];
  arguments?: { name: string; required?: boolean; description?: string }[];
}
export interface CatalogPage {
  items: Item[];
  resourcesError?: string;
  templatesError?: string;
}
export interface ConfigRow {
  id: string;
  name: string;
  enabled: boolean;
  hasValue: boolean;
}
export interface ServerConfig extends McpServerEntry {
  name: string;
  cwd: string;
  headers: ConfigRow[];
  env: ConfigRow[];
}
export interface Snapshot {
  servers: ServerConfig[];
  imports: { id: string; name: string; transport: string }[];
}
export type RowKind = "headers" | "env";
export type Change =
  | { op: "create" }
  | { op: "select" | "duplicate" | "delete" | "import"; serverId: string }
  | {
      op: "edit";
      serverId: string;
      name?: string;
      transport?: McpTransport;
      cwd?: string;
      url?: string;
      commandLine?: string;
    }
  | { op: "addRow"; serverId: string; kind: RowKind }
  | { op: "removeRow"; serverId: string; kind: RowKind; rowId: string }
  | {
      op: "editRow";
      serverId: string;
      kind: RowKind;
      rowId: string;
      name?: string;
      enabled?: boolean;
      value?: string;
    };

export function record(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
