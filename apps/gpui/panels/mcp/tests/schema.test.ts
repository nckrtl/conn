import { describe, expect, test } from "bun:test";

import { imageDataUrl, prettyJsonText, readCallResult } from "../src/results";
import {
  argumentsFromFields,
  argumentsFromJson,
  detectSchemaDraft,
  draftFromFields,
  evaluateHeldFields,
  fieldsFromSchema,
  findLossySchemaConstraints,
  formFromArguments,
  inspectJsonArguments,
  isValidJsonValueForSchema,
  parseWireJson,
  schemaLossySignature,
  schemaNeedsJson,
  setOwn,
  unsafeIntegerIn,
  unsafeNumberPath,
  validateArgumentsDocument,
  validateHeldProperty,
} from "../src/schema";

const schema = {
  type: "object",
  properties: {
    message: { type: "string", description: "Text" },
    times: { type: "integer", default: 2 },
    ratio: { type: ["number", "null"] },
    shout: { type: "boolean" },
    tone: { enum: ["plain", "warm"] },
    meta: { type: "object", default: { a: 1 } },
  },
  required: ["message", "times"],
};

describe("tool forms", () => {
  test("fields follow the native client's rules", () => {
    const fields = fieldsFromSchema(schema);
    expect(fields.map((f) => [f.name, f.fieldType, f.required, f.defaultText])).toEqual([
      ["message", "string", true, ""],
      ["times", "integer", true, "2"],
      ["ratio", "number", false, ""],
      ["shout", "boolean", false, ""],
      ["tone", "enum", false, ""],
      ["meta", "json", false, '{\n  "a": 1\n}'],
    ]);
    expect(fields[4]!.options).toEqual(["plain", "warm"]);
  });

  test("arguments convert, skip empty optionals and report bad input by field", () => {
    const fields = fieldsFromSchema(schema);
    expect(
      argumentsFromFields(fields, { message: "hi", times: "3", shout: "true", meta: "" }),
    ).toEqual({
      ok: true,
      arguments: { message: "hi", times: 3, shout: true },
    });
    expect(argumentsFromFields(fields, { message: "", times: "1.5" })).toEqual({
      ok: false,
      error: "times must be a whole number.",
    });
    expect(argumentsFromFields(fields, { message: "x", times: "" })).toEqual({
      ok: false,
      error: "times is required.",
    });
    expect(argumentsFromFields(fields, { message: "x", times: "1", meta: "{" })).toEqual({
      ok: false,
      error: "meta must be valid JSON.",
    });
  });

  test("JSON fallback round-trips with the form and rejects non-objects", () => {
    const fields = fieldsFromSchema(schema);
    expect(formFromArguments(fields, { message: "hi", times: 2, meta: [1] })).toEqual({
      ok: true,
      values: { message: "hi", times: "2", ratio: "", shout: "", tone: "", meta: "[\n  1\n]" },
    });
    // Leaving out a required field, adding an unknown one, or a value the form would coerce
    // keeps the arguments in JSON instead of changing them.
    // A missing required field shows empty; Call reports it and nothing is sent.
    expect(formFromArguments(fields, { message: "hi" })).toEqual({
      ok: true,
      values: { message: "hi", times: "", ratio: "", shout: "", tone: "", meta: "" },
    });
    expect(argumentsFromFields(fields, { message: "hi", times: "" }).ok).toBe(false);
    expect(formFromArguments(fields, { message: "hi", times: 1, region: "west" }).ok).toBe(false);
    expect(formFromArguments(fields, { message: "hi", times: 1, shout: null }).ok).toBe(false);
    expect(formFromArguments(fields, { message: "hi", times: 1, tone: "loud" }).ok).toBe(false);
    expect(argumentsFromJson("[1]")).toEqual({
      ok: false,
      error: "Arguments must be a JSON object.",
    });
    expect(argumentsFromJson("")).toEqual({ ok: true, arguments: {} });
    expect(schemaNeedsJson({ anyOf: [] })).toBe(true);
    expect(schemaNeedsJson(schema)).toBe(false);
  });

  test("results expose errors, structured content and only safe images", () => {
    const read = readCallResult({
      isError: true,
      content: [
        { type: "text", text: "boom" },
        { type: "image", data: "AA", mimeType: "image/png" },
        { type: "image", data: "AA", mimeType: "image/svg+xml" },
        { type: "resource", resource: { uri: "x", text: "inner" } },
      ],
      structuredContent: { ok: false },
    });
    expect(read.isError).toBe(true);
    expect(read.hasStructuredContent).toBe(true);
    expect(read.blocks.map((b) => b.text)).toEqual(["boom", undefined, undefined, "inner"]);
    expect(imageDataUrl(read.blocks[1]!)).toBe("data:image/png;base64,AA");
    expect(imageDataUrl(read.blocks[2]!)).toBeNull();

    const same = { type: "text", text: "dup" };
    const raw = { content: [same, same, { type: "image", data: "AA", mimeType: "image/png" }] };
    const first = readCallResult(raw);
    const second = readCallResult(raw);
    const ids = [...first.blocks, ...second.blocks].map((b) => b.id);
    expect(new Set(ids).size).toBe(6);
    expect(ids.every((id) => id.length < 16)).toBe(true);
    expect(raw.content[0]).toEqual({ type: "text", text: "dup" });
  });
});

describe("review regressions", () => {
  test("property names such as __proto__ and toString stay ordinary own data", () => {
    const fields = fieldsFromSchema({
      type: "object",
      properties: JSON.parse(
        '{"__proto__":{"type":"string"},"toString":{"type":"string"},"n":{"type":"integer"}}',
      ),
    });
    expect(fields.map((f) => f.name)).toEqual(["__proto__", "toString", "n"]);
    const values: Record<string, string> = {};
    setOwn(values, "__proto__", "p");
    setOwn(values, "n", "1");
    const args = argumentsFromFields(fields, values);
    expect(args.ok).toBe(true);
    if (!args.ok) return;
    expect(Object.hasOwn(args.arguments, "__proto__")).toBe(true);
    expect(Object.hasOwn(args.arguments, "toString")).toBe(false);
    expect(JSON.stringify(args.arguments)).toBe('{"__proto__":"p","n":1}');
    expect(Object.getPrototypeOf(args.arguments)).toBe(Object.prototype);
    const back = formFromArguments(fields, args.arguments);
    expect(back.ok && JSON.stringify(back.values)).toBe('{"__proto__":"p","toString":"","n":"1"}');
  });

  test("integers JavaScript cannot hold exactly are rejected before a call and shown as sent", () => {
    const fields = fieldsFromSchema({
      type: "object",
      properties: { id: { type: "integer" }, ratio: { type: "number" }, meta: { type: "object" } },
    });
    expect(argumentsFromFields(fields, { id: "9007199254740993" })).toEqual({
      ok: false,
      error:
        "id: 9007199254740993 cannot be sent exactly (finite numbers only, whole numbers within ±9007199254740991).",
    });
    expect(argumentsFromFields(fields, { ratio: "9007199254740993" }).ok).toBe(false);
    expect(argumentsFromFields(fields, { meta: '{"id":9007199254740993}' }).ok).toBe(false);
    expect(argumentsFromFields(fields, { id: "9007199254740991" })).toEqual({
      ok: true,
      arguments: { id: 9007199254740991 },
    });
    expect(argumentsFromJson('{"id": 9007199254740993}').ok).toBe(false);
    expect(argumentsFromJson('{"id": "9007199254740993", "x": 1.5e300}').ok).toBe(true);
    expect(unsafeIntegerIn('{"a":"12345678901234567890","b":-9007199254740993}')).toBe(
      "-9007199254740993",
    );
    expect(unsafeIntegerIn('{"b":-9007199254740992,"c":1.5e300,"d":0.1}')).toBeNull();
    for (const token of [
      "9007199254740993.0",
      "9.007199254740993e15",
      "1e309",
      "-1e309",
      "1e-400",
    ]) {
      expect(argumentsFromFields(fields, { ratio: token }).ok).toBe(false);
      expect(argumentsFromJson(`{"a":{"b":[${token}]}}`).ok).toBe(false);
      expect(argumentsFromFields(fields, { meta: `{"x":[${token}]}` }).ok).toBe(false);
    }
    expect(argumentsFromFields(fields, { id: "9007199254740993.0" }).ok).toBe(false);
    expect(argumentsFromFields(fields, { ratio: "0x10" }).ok).toBe(false);
    expect(argumentsFromFields(fields, { ratio: "Infinity" }).ok).toBe(false);
    expect(argumentsFromFields(fields, { ratio: "1.5e300" })).toEqual({
      ok: true,
      arguments: { ratio: 1.5e300 },
    });
    expect(unsafeNumberPath(JSON.parse('{"a":[1,{"b":9007199254740993}]}'))).toBe("$.a[1].b");
    expect(unsafeNumberPath({ a: [1, 0.5, "9007199254740993"] })).toBeNull();
    expect(prettyJsonText('{"id":9.007199254740993e15}')).toBeNull();
    const text = '{"id":9007199254740993}';
    expect(prettyJsonText(text)).toBeNull();
    expect(prettyJsonText('{"id":7}')).toBe('{\n  "id": 7\n}');
  });

  test("a draft opens in JSON before it is valid, leaving out only what is not valid yet", () => {
    const fields = fieldsFromSchema({
      type: "object",
      properties: {
        port: { type: "integer" },
        on: { type: "boolean" },
        meta: { type: "object" },
        name: { type: "string" },
      },
      required: ["port", "on", "meta"],
    });
    expect(draftFromFields(fields, { port: "", on: "", meta: "", name: "x" })).toEqual({
      arguments: { name: "x" },
      leftOut: [],
    });
    expect(draftFromFields(fields, { port: "8a", on: "", meta: "{", name: "" })).toEqual({
      arguments: {},
      leftOut: ["port", "meta"],
    });
  });

  test("JSON property validation checks top-level and allOf schemas without accepting invalid types", () => {
    const combined = {
      type: "object",
      properties: {
        times: { type: "integer" },
        ratio: { type: ["number", "null"] },
        tone: { enum: ["plain", "warm"] },
      },
      allOf: [{ properties: { limit: { type: "integer" } } }],
    };
    expect(isValidJsonValueForSchema(combined, "times", 2)).toBe(true);
    expect(isValidJsonValueForSchema(combined, "times", 1.5)).toBe(false);
    expect(isValidJsonValueForSchema(combined, "times", "2")).toBe(false);
    expect(isValidJsonValueForSchema(combined, "times", null)).toBe(false);
    expect(isValidJsonValueForSchema(combined, "ratio", null)).toBe(true);
    expect(isValidJsonValueForSchema(combined, "ratio", 1.5)).toBe(true);
    expect(isValidJsonValueForSchema(combined, "tone", "warm")).toBe(true);
    expect(isValidJsonValueForSchema(combined, "tone", "loud")).toBe(false);
    expect(isValidJsonValueForSchema(combined, "limit", 4)).toBe(true);
    expect(isValidJsonValueForSchema(combined, "limit", 4.5)).toBe(false);
  });

  test("validateHeldProperty enforces JSON Schema dialects, bounds, const, nested allOf, local refs, and unprovable schemas", () => {
    expect(detectSchemaDraft(undefined)).toBe("2020-12");
    expect(detectSchemaDraft("https://json-schema.org/draft/2020-12/schema")).toBe("2020-12");
    expect(detectSchemaDraft("https://json-schema.org/draft/2019-09/schema")).toBe("2019-09");
    expect(detectSchemaDraft("http://json-schema.org/draft-07/schema#")).toBe("7");
    expect(detectSchemaDraft("http://json-schema.org/draft-04/schema#")).toBe("4");
    expect(detectSchemaDraft("https://example.com/custom/v1")).toBeNull();

    const rich = {
      $schema: "https://json-schema.org/draft/2020-12/schema",
      $defs: { posInt: { type: "integer", minimum: 1 } },
      type: "object",
      properties: {
        obj: { type: "object", required: ["id"], properties: { id: { type: "integer" } } },
        exact: { type: "string", const: "yes" },
        bounded: { allOf: [{ $ref: "#/$defs/posInt" }, { maximum: 5 }] },
      },
      allOf: [{ properties: { bounded: { multipleOf: 2 } } }],
      additionalProperties: false,
    };
    expect(validateHeldProperty(rich, "obj", 2).ok).toBe(false);
    expect(validateHeldProperty(rich, "obj", {}).ok).toBe(false);
    expect(validateHeldProperty(rich, "obj", { id: 1 }).ok).toBe(true);
    expect(validateHeldProperty(rich, "exact", "no").ok).toBe(false);
    expect(validateHeldProperty(rich, "exact", "yes").ok).toBe(true);
    expect(validateHeldProperty(rich, "bounded", "2").ok).toBe(false);
    expect(validateHeldProperty(rich, "bounded", 0).ok).toBe(false);
    expect(validateHeldProperty(rich, "bounded", 3).ok).toBe(false); // fails multipleOf 2 from root allOf
    expect(validateHeldProperty(rich, "bounded", 6).ok).toBe(false); // fails maximum 5
    expect(validateHeldProperty(rich, "bounded", 4).ok).toBe(true);
    expect(validateHeldProperty(rich, "extra", 1).ok).toBe(false); // additionalProperties: false

    const draft7 = {
      $schema: "http://json-schema.org/draft-07/schema#",
      definitions: { n: { type: "integer", minimum: 2 } },
      type: "object",
      properties: { times: { $ref: "#/definitions/n" } },
    };
    expect(validateHeldProperty(draft7, "times", 1).ok).toBe(false);
    expect(validateHeldProperty(draft7, "times", 2).ok).toBe(true);

    const custom = {
      $schema: "https://example.com/custom/v1",
      type: "object",
      properties: { a: { type: "integer" } },
    };
    expect(schemaNeedsJson(custom)).toBe(true);
    expect(validateHeldProperty(custom, "a", 1)).toMatchObject({ ok: false, unprovable: true });

    const externalRef = {
      type: "object",
      properties: { a: { $ref: "https://example.com/a.json" } },
    };
    expect(validateHeldProperty(externalRef, "a", 1)).toMatchObject({
      ok: false,
      unprovable: true,
    });

    const oneOfRoot = {
      oneOf: [
        { type: "object", properties: { mode: { const: "fast" } }, required: ["mode"] },
        { type: "object", properties: { mode: { const: "safe" } }, required: ["mode"] },
      ],
    };
    expect(validateHeldProperty(oneOfRoot, "mode", "invalid", { mode: "invalid" }).ok).toBe(false);
    expect(validateHeldProperty(oneOfRoot, "mode", "fast", { mode: "fast" }).ok).toBe(true);

    // Full-document semantics: root const, root allOf enum, and local #/properties/base anchors.
    const rootConst = { type: "object", properties: { n: { type: "integer" } }, const: { n: 2 } };
    expect(validateArgumentsDocument(rootConst, { n: 3 }).ok).toBe(false);
    expect(validateArgumentsDocument(rootConst, { n: 2 }).ok).toBe(true);

    const rootAllOfEnum = {
      type: "object",
      properties: { n: { type: "integer" } },
      allOf: [{ enum: [{ n: 2 }, { n: 4 }] }],
    };
    expect(validateArgumentsDocument(rootAllOfEnum, { n: 3 }).ok).toBe(false);
    expect(validateArgumentsDocument(rootAllOfEnum, { n: 4 }).ok).toBe(true);

    const propRef = {
      type: "object",
      properties: { base: { type: "integer", minimum: 1 }, n: { $ref: "#/properties/base" } },
    };
    expect(validateArgumentsDocument(propRef, { n: 0 }).ok).toBe(false);
    expect(validateArgumentsDocument(propRef, { n: 2 }).ok).toBe(true);

    const tracked = new Map([
      ["n", "1.5"],
      ["m", "2.5"],
    ]);
    const twoReq = {
      type: "object",
      properties: {
        n: { $ref: "#/properties/base" },
        base: { type: "integer", minimum: 1 },
        m: { type: "integer", minimum: 1 },
      },
      required: ["n", "m"],
    };
    expect(evaluateHeldFields(twoReq, { n: 2 }, tracked).heldDrafts).toEqual({ m: "2.5" });
    expect(evaluateHeldFields(twoReq, { n: 0 }, tracked).heldDrafts).toEqual({
      n: "1.5",
      m: "2.5",
    });
    expect(evaluateHeldFields(twoReq, { n: 2, m: 3 }, tracked).heldDrafts).toEqual({});

    // Valid corrected held field is not blamed for an unrelated missing required sibling.
    const heldWithReqSibling = {
      type: "object",
      properties: {
        n: { type: "string", const: "ok" },
        limit: { type: "integer" },
        amount: { type: "number" },
      },
      required: ["limit"],
    };
    const trackedN = new Map([["n", "1.5"]]);
    expect(evaluateHeldFields(heldWithReqSibling, { n: "ok" }, trackedN).heldDrafts).toEqual({});
    expect(evaluateHeldFields(heldWithReqSibling, { n: "okay" }, trackedN).heldDrafts).toEqual({
      n: "1.5",
    });

    // Exact round-trippable finite numbers pass full-document validation; non-finite & strings fail.
    expect(
      validateArgumentsDocument(heldWithReqSibling, {
        n: "ok",
        limit: 1,
        amount: 9007199254740992,
      }).ok,
    ).toBe(true);
    expect(
      validateArgumentsDocument(heldWithReqSibling, {
        n: "ok",
        limit: 1,
        amount: 1.5e300,
      }).ok,
    ).toBe(true);
    expect(
      validateArgumentsDocument(heldWithReqSibling, {
        n: "ok",
        limit: 1,
        amount: Number.POSITIVE_INFINITY,
      }).ok,
    ).toBe(false);
    expect(
      validateArgumentsDocument(heldWithReqSibling, {
        n: "ok",
        limit: 1,
        amount: "9007199254740992",
      }).ok,
    ).toBe(false);
  });

  test("wire-parsed lossy schema constraints enforce exact numeric bounds and pinpoint JSON argument precision failures", () => {
    const wire = (json: string) => parseWireJson(json);

    // 1. Host maximum 9223372036854775807 rejects 9223372036854776000 and allows 9007199254740992.
    const maxSchema = wire(
      '{"type":"object","properties":{"amount":{"type":"number","maximum":9223372036854775807}}}',
    );
    expect(findLossySchemaConstraints(maxSchema)).toEqual([
      { pointer: "#/properties/amount/maximum", raw: "9223372036854775807", fromWire: true },
    ]);
    expect(validateArgumentsDocument(maxSchema, { amount: 9223372036854776000 })).toMatchObject({
      ok: false,
      unprovable: false,
    });
    expect(validateArgumentsDocument(maxSchema, { amount: 9007199254740992 }).ok).toBe(true);

    // 2. Host minimum, const, and enum 9007199254740993 reject 9007199254740992 and string "9007199254740993".
    for (const raw of [
      '{"type":"object","properties":{"amount":{"type":"number","minimum":9007199254740993}}}',
      '{"type":"object","properties":{"amount":{"type":"number","const":9007199254740993}}}',
      '{"type":"object","properties":{"amount":{"type":"number","enum":[9007199254740993]}}}',
    ]) {
      const s = wire(raw);
      expect(validateArgumentsDocument(s, { amount: 9007199254740992 }).ok).toBe(false);
      expect(validateArgumentsDocument(s, { amount: "9007199254740993" }).ok).toBe(false);
    }
    const minSchema = wire(
      '{"type":"object","properties":{"amount":{"type":"number","minimum":9007199254740993}}}',
    );
    expect(validateArgumentsDocument(minSchema, { amount: 1.5e300 }).ok).toBe(true);

    // 3. Exact large schemas, pure default annotations, and unrelated sibling tools are unaffected.
    const envelope = wire(
      '{"tools":[{"inputSchema":{"type":"object","properties":{"a":{"type":"number","maximum":9223372036854775807}}}},{"inputSchema":{"type":"object","properties":{"a":{"type":"number","maximum":1.5e300,"default":9007199254740993}}}}]}',
    ) as { tools: Array<{ inputSchema: unknown }> };
    expect(findLossySchemaConstraints(envelope.tools[0]!.inputSchema).length).toBe(1);
    expect(findLossySchemaConstraints(envelope.tools[1]!.inputSchema)).toEqual([]);
    expect(validateArgumentsDocument(envelope.tools[1]!.inputSchema, { a: 1.5e300 }).ok).toBe(true);

    // 4. Schema lossy signature detects exact 2^53 -> lossy 2^53+1 changes despite identical JS numbers.
    const exactMin = wire('{"type":"object","properties":{"a":{"minimum":9007199254740992}}}');
    const lossyMin = wire('{"type":"object","properties":{"a":{"minimum":9007199254740993}}}');
    expect(schemaLossySignature(exactMin)).not.toBe(schemaLossySignature(lossyMin));

    // 5. Sourceless JS schema with > 2^53 constraint and lossy multipleOf fail conservatively.
    expect(
      validateArgumentsDocument(
        { type: "object", properties: { a: { maximum: 9223372036854776000 } } },
        { a: 1 },
      ),
    ).toMatchObject({ ok: false, unprovable: true });
    const multSchema = wire(
      '{"type":"object","properties":{"a":{"type":"number","multipleOf":9007199254740993}}}',
    );
    expect(validateArgumentsDocument(multSchema, { a: 9007199254740992 })).toMatchObject({
      ok: false,
      unprovable: true,
    });

    // 6. inspectJsonArguments attributes precision and overflow errors to the offending property/path.
    const prec = inspectJsonArguments('{"n":"ok","amount":9007199254740993}');
    expect(prec.ok).toBe(false);
    if (!prec.ok) {
      expect(prec.error).toContain("amount: 9007199254740993");
      expect(prec.inexact).toEqual([{ topKey: "amount", path: "amount", raw: "9007199254740993" }]);
      expect(prec.parsed).toMatchObject({ n: "ok" });
    }
    const over = inspectJsonArguments('{"n":"ok","nested":{"items":[1,1e309]}}');
    expect(over.ok).toBe(false);
    if (!over.ok) {
      expect(over.error).toContain("nested.items[1]: 1e309");
      expect(over.inexact).toEqual([{ topKey: "nested", path: "nested.items[1]", raw: "1e309" }]);
    }

    // 7. Order-independent conjunctive bounds, intersections, and draft-04 boolean exclusivity.
    for (const raw of [
      '{"type":"object","properties":{"n":{"type":"number","exclusiveMaximum":9007199254740993,"maximum":10000000000000000}}}',
      '{"type":"object","properties":{"n":{"type":"number","maximum":10000000000000000,"exclusiveMaximum":9007199254740993}}}',
    ]) {
      const s = wire(raw);
      expect(validateArgumentsDocument(s, { n: 9007199254740994 }).ok).toBe(false);
      expect(validateArgumentsDocument(s, { n: 9007199254740992 }).ok).toBe(true);
    }
    for (const raw of [
      '{"type":"object","properties":{"n":{"type":"number","exclusiveMinimum":9007199254740993,"minimum":0}}}',
      '{"type":"object","properties":{"n":{"type":"number","minimum":0,"exclusiveMinimum":9007199254740993}}}',
    ]) {
      const s = wire(raw);
      expect(validateArgumentsDocument(s, { n: 9007199254740992 }).ok).toBe(false);
      expect(validateArgumentsDocument(s, { n: 9007199254740994 }).ok).toBe(true);
    }
    for (const raw of [
      '{"type":"object","properties":{"n":{"type":"number","minimum":9007199254740993,"maximum":9007199254740993}}}',
      '{"type":"object","properties":{"n":{"type":"number","maximum":9007199254740993,"minimum":9007199254740993}}}',
    ]) {
      const s = wire(raw);
      expect(validateArgumentsDocument(s, { n: 9007199254740992 }).ok).toBe(false);
      expect(validateArgumentsDocument(s, { n: 9007199254740994 }).ok).toBe(false);
    }
    for (const raw of [
      '{"type":"object","properties":{"n":{"type":"number","exclusiveMaximum":9007199254740993,"minimum":9007199254740992}}}',
      '{"type":"object","properties":{"n":{"type":"number","minimum":9007199254740992,"exclusiveMaximum":9007199254740993}}}',
    ]) {
      const s = wire(raw);
      expect(validateArgumentsDocument(s, { n: 9007199254740992 }).ok).toBe(true);
      expect(validateArgumentsDocument(s, { n: 9007199254740991 }).ok).toBe(false);
      expect(validateArgumentsDocument(s, { n: 9007199254740994 }).ok).toBe(false);
    }
    for (const raw of [
      '{"$schema":"http://json-schema.org/draft-04/schema#","type":"object","properties":{"n":{"type":"number","exclusiveMaximum":true,"maximum":9223372036854775807}}}',
      '{"$schema":"http://json-schema.org/draft-04/schema#","type":"object","properties":{"n":{"type":"number","maximum":9223372036854775807,"exclusiveMaximum":true}}}',
    ]) {
      const s = wire(raw);
      expect(validateArgumentsDocument(s, { n: 9223372036854776000 }).ok).toBe(false);
      expect(validateArgumentsDocument(s, { n: 9007199254740992 }).ok).toBe(true);
    }

    // 8. $ref error diagnostics map only to the actual failing canonical pointer.
    const refSchema = wire(
      '{"type":"object","$defs":{"retry":{"type":"integer","maximum":10},"chain":{"$ref":"#/$defs/retry"}},"properties":{"retries":{"$ref":"#/$defs/chain"},"budget":{"type":"number","maximum":9223372036854775807},"budgetRef":{"$ref":"#/properties/budget"}}}',
    );
    const retryErr = validateArgumentsDocument(refSchema, { retries: 11 });
    expect(retryErr.ok).toBe(false);
    if (!retryErr.ok) {
      expect(retryErr.reason).toContain("retries");
      expect(retryErr.reason).toContain("10");
      expect(retryErr.reason).not.toContain("9223372036854775807");
    }
    const budgetErr = validateArgumentsDocument(refSchema, { budgetRef: 9223372036854776000 });
    expect(budgetErr.ok).toBe(false);
    if (!budgetErr.ok) {
      expect(budgetErr.reason).toContain("budgetRef");
      expect(budgetErr.reason).toContain("9223372036854775807");
    }

    // 9. Embedded schema with its own $id resets #/$defs/limit base and never quotes outer budget limit.
    const embeddedIdSchema = wire(
      '{"$id":"https://example.test/outer.json","type":"object","$defs":{"limit":{"type":"number","maximum":9223372036854775807}},"properties":{"budget":{"$ref":"#/$defs/limit"},"retries":{"$id":"https://example.test/retries.json","$defs":{"limit":{"type":"integer","maximum":10}},"$ref":"#/$defs/limit"}}}',
    );
    const embRetry = validateArgumentsDocument(embeddedIdSchema, { retries: 11 });
    expect(embRetry.ok).toBe(false);
    if (!embRetry.ok) {
      expect(embRetry.reason).toContain("retries");
      expect(embRetry.reason).toContain("10");
      expect(embRetry.reason).not.toContain("9223372036854775807");
    }
    expect(validateArgumentsDocument(embeddedIdSchema, { retries: 10 }).ok).toBe(true);
    const embBudget = validateArgumentsDocument(embeddedIdSchema, {
      budget: 9223372036854776000,
    });
    expect(embBudget.ok).toBe(false);
    if (!embBudget.ok) {
      expect(embBudget.reason).toContain("budget");
      expect(embBudget.reason).toContain("9223372036854775807");
    }
  });
});
