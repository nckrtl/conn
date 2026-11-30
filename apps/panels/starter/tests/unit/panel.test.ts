import { describe, expect, test } from "bun:test";

import { connectConnPanel, definePanel, defineTool, type JsonValue, t } from "@conn/panel-sdk";

const env = { context: { ownerKey: "o" }, bridge: null, source: "agent" } as const;

function panelReturning(result: () => unknown) {
  return definePanel({
    id: "result-test",
    name: "Result test",
    entry: "dist/index.html",
    tools: {
      // The cast lets the test return values the handler type would reject.
      probe: defineTool({
        description: "Probe.",
        input: t.object({}),
        handler: result as () => JsonValue,
      }),
    },
  });
}

describe("tool results", () => {
  test("UI and agent calls receive the same plain JSON copy", async () => {
    const value = { list: [1, "a", true, null], nested: { keep: 1, drop: undefined } };
    const panel = panelReturning(() => value);
    const win = { location: { search: "" } } as unknown as Window;
    const client = connectConnPanel(panel, { window: win, applyTheme: false });
    const fromUi = await client.call("probe", {});
    const fromAgent = await client.api.handleToolCall("probe", {});
    expect(fromUi).toEqual({ list: [1, "a", true, null], nested: { keep: 1 } });
    expect(fromAgent).toEqual(fromUi);
    expect(fromUi).not.toBe(value);
  });

  test("a handler that returns nothing yields null", async () => {
    await expect(panelReturning(() => undefined).run("probe", {}, env)).resolves.toBeNull();
  });

  test.each<[string, () => unknown, string]>([
    ["a Date", () => ({ at: new Date(0) }), "probe result.at is a Date"],
    ["a Map", () => new Map(), "probe result is a Map"],
    ["NaN", () => ({ n: Number.NaN }), "probe result.n must be a finite number"],
    ["a bigint", () => [1n], "probe result[0] is a bigint"],
    ["a function", () => ({ f() {} }), "probe result.f is a function"],
    ["undefined in an array", () => [undefined], "probe result[0] is undefined"],
    [
      "a cycle",
      () => {
        const loop: Record<string, unknown> = {};
        loop.self = loop;
        return loop;
      },
      "probe result.self is a circular reference",
    ],
  ])("rejects %s instead of changing it silently", async (_label, result, message) => {
    await expect(panelReturning(result).run("probe", {}, env)).rejects.toThrow(message);
  });

  test("shared references that are not cycles are fine", async () => {
    const shared = { a: 1 };
    await expect(panelReturning(() => [shared, shared]).run("probe", {}, env)).resolves.toEqual([
      { a: 1 },
      { a: 1 },
    ]);
  });
});
