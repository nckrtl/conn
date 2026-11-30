import { describe, expect, test } from "bun:test";

import { t, ToolArgumentError } from "@conn/panel-sdk";

const input = t.object({
  text: t.string({ minLength: 1, maxLength: 5 }),
  tone: t.default(t.enum(["info", "warning"]), "info"),
  count: t.optional(t.number({ integer: true, minimum: 0 })),
  tags: t.optional(t.array(t.string(), { maxItems: 2 })),
  pinned: t.optional(t.boolean()),
});

describe("t schema", () => {
  test("emits the JSON Schema Conn advertises to agents", () => {
    expect(input.json).toEqual({
      type: "object",
      properties: {
        text: { type: "string", minLength: 1, maxLength: 5 },
        tone: { type: "string", enum: ["info", "warning"], default: "info" },
        count: { type: "integer", minimum: 0 },
        tags: { type: "array", items: { type: "string" }, maxItems: 2 },
        pinned: { type: "boolean" },
      },
      required: ["text"],
      additionalProperties: false,
    });
  });

  test("fills defaults and keeps omitted optionals absent", () => {
    expect(input.parse({ text: "hi" }, "args")).toEqual({ text: "hi", tone: "info" });
    expect(input.parse({ text: "hi", tone: "warning", count: 2, tags: ["a"] }, "args")).toEqual({
      text: "hi",
      tone: "warning",
      count: 2,
      tags: ["a"],
    });
  });

  test.each([
    [null, "args must be an object"],
    [[], "args must be an object"],
    [{}, "args.text is required"],
    [{ text: 1 }, "args.text must be a string"],
    [{ text: "" }, "args.text must not be empty"],
    [{ text: "toolong" }, "args.text must be at most 5 characters"],
    [{ text: "a", tone: "loud" }, 'args.tone must be one of "info", "warning"'],
    [{ text: "a", count: 1.5 }, "args.count must be an integer"],
    [{ text: "a", count: -1 }, "args.count must be >= 0"],
    [{ text: "a", tags: ["x", 2] }, "args.tags[1] must be a string"],
    [{ text: "a", tags: ["x", "y", "z"] }, "args.tags must have at most 2 items"],
    [{ text: "a", pinned: "yes" }, "args.pinned must be a boolean"],
    [{ text: "a", colour: "red" }, "args.colour is not a known argument"],
  ])("rejects %j", (value, message) => {
    expect(() => input.parse(value, "args")).toThrow(new ToolArgumentError(message));
  });
});
