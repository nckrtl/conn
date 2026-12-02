import type { McpHost } from "@/host";
import type { McpServerEntry, McpTool } from "@/types";

const TOOLS: McpTool[] = [
  {
    name: "echo",
    description: "Returns the message it was given.",
    inputSchema: {
      type: "object",
      properties: {
        message: { type: "string", description: "Text to echo." },
        times: { type: "integer", default: 1 },
        shout: { type: "boolean" },
        tone: { type: "string", enum: ["plain", "warm"] },
        meta: { type: "object", description: "Any JSON." },
      },
      required: ["message"],
    },
    annotations: { readOnlyHint: true },
  },
  {
    name: "weather",
    description: "Structured weather for a city.",
    inputSchema: { type: "object", properties: { city: { type: "string" } }, required: ["city"] },
  },
  {
    name: "fail",
    description: "Always reports a tool error.",
    inputSchema: { type: "object", properties: {} },
    annotations: { destructiveHint: true },
  },
];

function run(name: string, args: Record<string, unknown>): unknown {
  switch (name) {
    case "echo": {
      const text = String(args.message ?? "").repeat(Number(args.times ?? 1));
      return { content: [{ type: "text", text: args.shout ? text.toUpperCase() : text }] };
    }
    case "weather":
      return {
        content: [{ type: "text", text: JSON.stringify({ city: args.city, tempC: 18 }) }],
        structuredContent: { city: args.city, tempC: 18, sky: "clear" },
      };
    case "fail":
      return { isError: true, content: [{ type: "text", text: "The fixture tool failed." }] };
    default:
      throw new Error(`Unknown tool: ${name}`);
  }
}

const INFO = { name: "fixture", version: "1.0.0", protocolVersion: "2025-06-18" };

/** An in-page MCP host for `vite` dev with `?fixture=1`. No network, no credentials. */
export function createFixtureHost(): McpHost {
  const connected = new Set<string>();
  const timed = <T>(value: T) => Promise.resolve({ value, durationMs: 3 });
  const servers = (): McpServerEntry[] => [
    {
      id: "fixture-everything",
      label: "Fixture server",
      transport: "stdio",
      command: "fixture --in-page",
      headerNames: [],
      envNames: ["FIXTURE_TOKEN"],
      selected: true,
      connected: connected.has("fixture-everything"),
    },
    {
      id: "fixture-down",
      label: "Unreachable server",
      transport: "http",
      url: "https://mcp.invalid/",
      headerNames: ["Authorization"],
      envNames: [],
      selected: false,
      connected: false,
    },
  ];
  const open = (serverId: string) => {
    if (serverId !== "fixture-everything") throw new Error("Connection refused (fixture).");
    connected.add(serverId);
  };
  const ensure = (serverId: string) => {
    if (!connected.has(serverId)) throw new Error("Not connected.");
  };
  return {
    kind: "fixture",
    servers: () => timed(servers()),
    connect: async (_p, serverId) => {
      open(serverId);
      return timed({ serverId, info: INFO, tools: TOOLS, toolsError: null });
    },
    tools: async (_p, serverId) => {
      ensure(serverId);
      return timed(TOOLS);
    },
    call: async (_p, serverId, tool, args) => {
      ensure(serverId);
      return timed(run(tool, args));
    },
    disconnect: async (_p, serverId) => {
      connected.delete(serverId);
      return timed({ disconnected: true });
    },
    agentConnect: async (_p, input) => {
      const serverId = input.serverId ?? input.server ?? "fixture-everything";
      open(serverId);
      return timed({
        serverId,
        agent: { server: serverId, tools: TOOLS.map((t) => ({ name: t.name })) },
      });
    },
    agentCall: async (_p, input) => {
      const serverId = input.serverId ?? input.server ?? "fixture-everything";
      open(serverId);
      const args = input.arguments ?? {};
      const result = run(input.tool, args);
      return timed({
        serverId,
        params: { name: input.tool, arguments: args },
        result,
        agent: result,
      });
    },
  };
}
