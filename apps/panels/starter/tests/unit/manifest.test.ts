import { describe, expect, test } from "bun:test";

import { panel } from "@/panel";
import { type AnyTool, validateManifest } from "@conn/panel-sdk";

const onDisk = await Bun.file(new URL("../../conn-panel.json", import.meta.url)).json();

describe("conn-panel.json", () => {
  test("is exactly what src/panel.ts generates", () => {
    expect(onDisk).toEqual(JSON.parse(JSON.stringify(panel.manifest)));
  });

  test("passes the checks Conn applies when loading it", () => {
    expect(validateManifest(onDisk)).toEqual([]);
  });

  test("declares exactly the tools the handler registry implements", () => {
    const declared = (onDisk.tools as { name: string }[]).map((tool) => tool.name);
    const tools: Record<string, AnyTool> = panel.definition.tools;
    expect(declared).toEqual(Object.keys(tools));
    for (const tool of onDisk.tools as { name: string; inputSchema: unknown }[]) {
      expect(tool.inputSchema).toEqual(tools[tool.name]!.input.json);
    }
  });

  test("every enum value the schema advertises is accepted by the handler", async () => {
    const tone = onDisk.tools[0].inputSchema.properties.tone;
    for (const value of tone.enum as string[]) {
      const result = await panel.run(
        "add_note",
        { text: "x", tone: value },
        {
          context: { ownerKey: `enum-${value}` },
          bridge: null,
          source: "agent",
        },
      );
      expect(result).toMatchObject({ note: { tone: value } });
    }
  });

  test.each([
    [{ id: "Bad_Id", name: "x", entry: "dist/index.html", tools: [] }, "id must match"],
    [{ id: "x", name: " ", entry: "dist/index.html", tools: [] }, "name must be a non-empty"],
    [{ id: "x", name: "x", tools: [] }, "declare at least one of entry"],
    [{ id: "x", name: "x", entry: "../outside.html", tools: [] }, "entry must be a relative"],
    [{ id: "x", name: "x", devUrl: "http://example.com", tools: [] }, "devUrl must be http://"],
    [
      { id: "x", name: "x", entry: "a.html", tools: [{ name: "t", description: "d" }] },
      'inputSchema must be a JSON Schema with type "object"',
    ],
  ])("rejects an invalid manifest", (manifest, message) => {
    expect(validateManifest(manifest).join("; ")).toContain(message);
  });
});
