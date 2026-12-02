import { Validator, type Schema, type SchemaDraft } from "@cfworker/json-schema";

/** Tool input forms, the same field rules as `crates/conn-mcp-client/src/servers.rs`. */
export type McpFieldType = "string" | "number" | "integer" | "boolean" | "enum" | "json";

export interface McpField {
  readonly name: string;
  readonly fieldType: McpFieldType;
  readonly required: boolean;
  readonly description: string | null;
  readonly options: readonly string[];
  /** The schema's default, as the form's text. */
  readonly defaultText: string;
  /** The schema had a default this page cannot represent exactly, so none is offered. */
  readonly defaultDropped: boolean;
}

type JsonObject = Record<string, unknown>;

function isObject(value: unknown): value is JsonObject {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Defines an own property, so names like `__proto__` stay data and never touch a prototype. */
export function setOwn<T>(target: Record<string, T>, key: string, value: T): void {
  Object.defineProperty(target, key, {
    value,
    enumerable: true,
    writable: true,
    configurable: true,
  });
}

export function getOwn<T>(source: Readonly<Record<string, T>>, key: string): T | undefined {
  return Object.hasOwn(source, key) ? source[key] : undefined;
}

export function withOwn<T>(
  source: Readonly<Record<string, T>>,
  key: string,
  value: T,
): Record<string, T> {
  const next: Record<string, T> = {};
  for (const [k, v] of Object.entries(source)) setOwn(next, k, v);
  setOwn(next, key, value);
  return next;
}

/** A JSON number, by the full grammar: sign, integer part, fraction, exponent. */
const JSON_NUMBER = /^-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?$/;
const JSON_TOKENS = /"(?:[^"\\]|\\.)*"|-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?/g;

/** True when this number arrives intact: finite, and not a whole number beyond ±(2^53 − 1). */
export function isSafeNumber(value: number): boolean {
  return Number.isFinite(value) && (!Number.isInteger(value) || Number.isSafeInteger(value));
}

interface ParsedDecimal {
  readonly neg: boolean;
  readonly digits: string;
  readonly power: number;
}

function parseDecimal(text: string): ParsedDecimal | null {
  const match = /^(-?)(\d*)(?:\.(\d*))?(?:[eE]([+-]?\d+))?$/.exec(text);
  if (!match) return null;
  const [, sign, whole = "", fraction = "", exponent = "0"] = match;
  let digits = (whole + fraction).replace(/^0+/, "");
  let power = Number(exponent) - fraction.length;
  if (digits === "") return { neg: false, digits: "", power: 0 };
  const trailing = /0*$/.exec(digits)![0].length;
  digits = digits.slice(0, digits.length - trailing);
  power += trailing;
  return { neg: sign === "-", digits, power };
}

/** A decimal number written as sign, significant digits and exponent, for exact comparison. */
function decimalKey(text: string): string {
  const parsed = parseDecimal(text);
  if (!parsed) return text;
  if (parsed.digits === "") return "0";
  return `${parsed.neg ? "-" : ""}${parsed.digits}e${parsed.power}`;
}

/** Exact mathematical comparison of two JSON decimal strings: `-1`, `0`, or `1`. */
function compareDecimal(aText: string, bText: string): -1 | 0 | 1 {
  const a = parseDecimal(aText);
  const b = parseDecimal(bText);
  if (!a || !b) return aText < bText ? -1 : aText > bText ? 1 : 0;
  const aZero = a.digits === "";
  const bZero = b.digits === "";
  if (aZero && bZero) return 0;
  if (aZero) return b.neg ? 1 : -1;
  if (bZero) return a.neg ? -1 : 1;
  if (a.neg !== b.neg) return a.neg ? -1 : 1;
  const aOrder = a.digits.length + a.power;
  const bOrder = b.digits.length + b.power;
  let cmp: -1 | 0 | 1 = 0;
  if (aOrder !== bOrder) cmp = aOrder < bOrder ? -1 : 1;
  else if (a.digits !== b.digits) cmp = a.digits < b.digits ? -1 : 1;
  return a.neg ? ((cmp === 0 ? 0 : -cmp) as -1 | 0 | 1) : cmp;
}

const f64Scratch = new Float64Array(1);
const u64Scratch = new BigUint64Array(f64Scratch.buffer);

function nextUp(x: number): number {
  if (x === Number.POSITIVE_INFINITY) return x;
  if (x === 0) return Number.MIN_VALUE;
  f64Scratch[0] = x;
  u64Scratch[0] = x > 0 ? u64Scratch[0]! + 1n : u64Scratch[0]! - 1n;
  return f64Scratch[0]!;
}

function nextDown(x: number): number {
  if (x === Number.NEGATIVE_INFINITY) return x;
  if (x === 0) return -Number.MIN_VALUE;
  f64Scratch[0] = x;
  u64Scratch[0] = x > 0 ? u64Scratch[0]! - 1n : u64Scratch[0]! + 1n;
  return f64Scratch[0]!;
}

/** Adjacent IEEE-754 bounds enclosing an inexact JSON decimal so `wire(x) <= raw ⇔ x <= lo`. */
function exactDoubleBounds(raw: string): { readonly lo: number; readonly hi: number } {
  const r = Number(raw);
  if (r === Number.POSITIVE_INFINITY) {
    return { lo: Number.MAX_VALUE, hi: Number.POSITIVE_INFINITY };
  }
  if (r === Number.NEGATIVE_INFINITY) {
    return { lo: Number.NEGATIVE_INFINITY, hi: -Number.MAX_VALUE };
  }
  const cmp = compareDecimal(String(r), raw);
  if (cmp < 0) return { lo: r, hi: nextUp(r) };
  if (cmp > 0) return { lo: nextDown(r), hi: r };
  return { lo: r, hi: r };
}

/** True when JSON number text parses to exactly the value it writes; `1e309` and `2^53 + 1` do not. */
export function isExactJsonNumber(token: string): boolean {
  const value = Number(token);
  return Number.isFinite(value) && decimalKey(token) === decimalKey(String(value));
}

/**
 * The first number in JSON text that JavaScript would change (`1e309`, `9007199254740993`,
 * `9.007199254740993e15`, `9007199254740993.0`), or `null`. String contents are skipped.
 */
export function unsafeIntegerIn(text: string): string | null {
  for (const match of text.matchAll(JSON_TOKENS)) {
    const token = match[0];
    if (token.startsWith('"')) continue;
    if (!isExactJsonNumber(token)) return token;
  }
  return null;
}

/** Containers parsed from host text whose subtree held a number JavaScript changed. */
const inexactTrees = new WeakSet<object>();
/** Per parsed container, keys whose number JavaScript changed and their raw JSON spelling. */
const inexactSources = new WeakMap<object, Map<string, string>>();

/**
 * Parses host JSON and records every number whose text JavaScript would change, so later
 * checks judge the wire text, not the rounded value: `9007199254740992` and `1.5e300` stay
 * exact, `9007199254740993` does not.
 */
export function parseWireJson(text: string): unknown {
  return JSON.parse(text, function (this: object, key, value, context?: { source?: string }) {
    if (typeof value === "number") {
      const source = context?.source;
      const exact = source === undefined ? isSafeNumber(value) : isExactJsonNumber(source);
      if (!exact) {
        const sources = inexactSources.get(this) ?? new Map<string, string>();
        sources.set(key, source ?? String(value));
        inexactSources.set(this, sources);
        inexactTrees.add(this);
      }
    } else if (typeof value === "object" && value !== null) {
      wireSeen.add(value);
      if (inexactTrees.has(value)) inexactTrees.add(this);
    }
    return value;
  });
}

/**
 * True when `holder[key]` may not be what the host sent: a number or subtree the wire text
 * marked inexact, or, for values not parsed from host text, a whole number beyond 2^53.
 */
export function isInexactAt(holder: object, key: string): boolean {
  if (inexactSources.get(holder)?.has(key)) return true;
  const value = (holder as Record<string, unknown>)[key];
  if (typeof value === "object" && value !== null) {
    return inexactTrees.has(value) || (!wireParsed(value) && unsafeNumberPath(value) !== null);
  }
  return typeof value === "number" && !wireParsed(holder) && !isSafeNumber(value);
}

/** True when a parsed value may not be what the host sent (see {@link isInexactAt}). */
export function isInexactValue(value: unknown): boolean {
  return isInexactAt({ value }, "value");
}

const wireSeen = new WeakSet<object>();
function wireParsed(value: object): boolean {
  return wireSeen.has(value);
}

/** The path of the first parsed number that may already have been rounded, or `null`. */
export function unsafeNumberPath(value: unknown, path = "$"): string | null {
  if (typeof value === "number") return isSafeNumber(value) ? null : path;
  if (Array.isArray(value)) {
    for (const [index, item] of value.entries()) {
      const found = unsafeNumberPath(item, `${path}[${index}]`);
      if (found) return found;
    }
    return null;
  }
  if (isObject(value)) {
    for (const [key, item] of Object.entries(value)) {
      const found = unsafeNumberPath(item, `${path}.${key}`);
      if (found) return found;
    }
  }
  return null;
}

function fieldType(spec: JsonObject): McpFieldType {
  if (Array.isArray(spec.enum) && spec.enum.every((v) => typeof v === "string")) return "enum";
  const kind = Array.isArray(spec.type) ? spec.type.find((t) => t !== "null") : spec.type;
  switch (kind) {
    case "string":
    case "number":
    case "integer":
    case "boolean":
      return kind;
    default:
      return "json";
  }
}

const pretty = (value: unknown) => JSON.stringify(value, null, 2);

/** One field per top-level property; objects, arrays and unions are edited as JSON. */
export function fieldsFromSchema(schema: unknown): McpField[] {
  if (!isObject(schema) || !isObject(schema.properties)) return [];
  const required = Array.isArray(schema.required)
    ? schema.required.filter((n): n is string => typeof n === "string")
    : [];
  return Object.entries(schema.properties).map(([name, raw]) => {
    const spec = isObject(raw) ? raw : {};
    const type = fieldType(spec);
    return {
      name,
      fieldType: type,
      required: required.includes(name),
      description: typeof spec.description === "string" ? spec.description : null,
      options: type === "enum" ? (spec.enum as string[]) : [],
      // A default the page cannot hold exactly is not offered, so it never becomes an argument.
      defaultText:
        spec.default === undefined || isInexactAt(spec, "default")
          ? ""
          : type === "json"
            ? pretty(spec.default)
            : String(spec.default),
      defaultDropped: spec.default !== undefined && isInexactAt(spec, "default"),
    };
  });
}

/** True when the form cannot express the schema, so the JSON editor is the only honest view. */
export function schemaNeedsJson(schema: unknown): boolean {
  if (schema === undefined || schema === null) return false;
  if (!isObject(schema)) return true;
  if (detectSchemaDraft(schema.$schema) === null) return true;
  if (schema.type !== undefined && schema.type !== "object") return true;
  return ["oneOf", "anyOf", "allOf", "$ref", "patternProperties"].some((k) => k in schema);
}

export type ArgumentsResult =
  | { readonly ok: true; readonly arguments: JsonObject }
  | { readonly ok: false; readonly error: string };

type FieldResult =
  | { ok: true; value: unknown }
  | { ok: false; error: string }
  | { ok: true; skip: true };

function unsafeIntegerError(name: string, token: string): string {
  return `${name}: ${token} cannot be sent exactly (finite numbers only, whole numbers within ±9007199254740991).`;
}

function fieldValue(field: McpField, text: string): FieldResult {
  if (text.trim() === "" && field.fieldType !== "string") {
    return field.required
      ? { ok: false, error: `${field.name} is required.` }
      : { ok: true, skip: true };
  }
  if (text === "" && !field.required) return { ok: true, skip: true };
  switch (field.fieldType) {
    case "string":
      return { ok: true, value: text };
    // A dropdown sends only what it can show; anything else is unfinished, never coerced.
    case "enum":
      return field.options.includes(text)
        ? { ok: true, value: text }
        : { ok: false, error: `${field.name} must be one of ${field.options.join(", ")}.` };
    case "boolean":
      return text === "true" || text === "false"
        ? { ok: true, value: text === "true" }
        : { ok: false, error: `${field.name} must be true or false.` };
    case "number":
    case "integer": {
      const integer = field.fieldType === "integer";
      const trimmed = text.trim();
      if (!JSON_NUMBER.test(trimmed)) {
        return { ok: false, error: `${field.name} must be ${integer ? "a whole" : "a"} number.` };
      }
      const number = Number(trimmed);
      if (!isExactJsonNumber(trimmed)) {
        return { ok: false, error: unsafeIntegerError(field.name, trimmed) };
      }
      if (integer && !Number.isInteger(number)) {
        return { ok: false, error: `${field.name} must be a whole number.` };
      }
      return { ok: true, value: number };
    }
    case "json": {
      const unsafe = unsafeIntegerIn(text);
      if (unsafe) return { ok: false, error: unsafeIntegerError(field.name, unsafe) };
      try {
        return { ok: true, value: JSON.parse(text) };
      } catch {
        return { ok: false, error: `${field.name} must be valid JSON.` };
      }
    }
  }
}

/** What the form shows is what is sent: a field without text is empty, never its default. */
function fieldText(field: McpField, values: Readonly<Record<string, string>>): string {
  return getOwn(values, field.name) ?? "";
}

/** The call's arguments from the form's text values; empty optional fields are left out. */
export function argumentsFromFields(
  fields: readonly McpField[],
  values: Readonly<Record<string, string>>,
): ArgumentsResult {
  const args: JsonObject = {};
  for (const field of fields) {
    const result = fieldValue(field, fieldText(field, values));
    if (!result.ok) return result;
    if ("value" in result) setOwn(args, field.name, result.value);
  }
  return { ok: true, arguments: args };
}

/** What a field puts in the outgoing arguments: nothing, a value, or text that is not one yet. */
export type FieldState =
  | { readonly kind: "absent" }
  | { readonly kind: "value"; readonly value: unknown }
  | { readonly kind: "unfinished" };

/** A field's kind for the form: its type and, for a dropdown, its options. */
export function fieldKind(field: McpField): string {
  return `${field.fieldType}:${JSON.stringify(field.options)}`;
}

export function fieldState(field: McpField, text: string): FieldState {
  if (text.trim() === "" && field.fieldType !== "string") return { kind: "absent" };
  const result = fieldValue(field, text);
  if (!result.ok) return { kind: "unfinished" };
  return "value" in result ? { kind: "value", value: result.value } : { kind: "absent" };
}

/**
 * Splits a form draft for the JSON editor: the values that are finished, and the unfinished
 * texts, kept aside exactly as typed. Unfinished text never enters the JSON, so it can neither
 * run nor change another argument.
 */
export function splitDraft(
  fields: readonly McpField[],
  values: Readonly<Record<string, string>>,
): { arguments: Record<string, unknown>; held: Record<string, string> } {
  const args: Record<string, unknown> = {};
  const held: Record<string, string> = {};
  for (const field of fields) {
    const text = getOwn(values, field.name) ?? "";
    const state = fieldState(field, text);
    if (state.kind === "value") setOwn(args, field.name, state.value);
    else if (state.kind === "unfinished") setOwn(held, field.name, text);
  }
  return { arguments: args, held };
}

/** The form's valid fields, for opening the JSON editor on a draft that is not complete yet. */
export function draftFromFields(
  fields: readonly McpField[],
  values: Readonly<Record<string, string>>,
): { arguments: JsonObject; leftOut: string[] } {
  const args: JsonObject = {};
  const leftOut: string[] = [];
  for (const field of fields) {
    const text = fieldText(field, values);
    const result = fieldValue(field, text);
    if (result.ok && "value" in result) setOwn(args, field.name, result.value);
    else if (!result.ok && text.trim() !== "") leftOut.push(field.name);
  }
  return { arguments: args, leftOut };
}

function canonical(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(canonical).join(",")}]`;
  if (isObject(value)) {
    const keys = Object.keys(value).sort();
    return `{${keys.map((k) => `${JSON.stringify(k)}:${canonical(value[k])}`).join(",")}}`;
  }
  return JSON.stringify(value);
}

export type FormResult =
  | { readonly ok: true; readonly values: Record<string, string> }
  | { readonly ok: false; readonly reason: string };

/**
 * The form's text for exactly these arguments, or why the form cannot hold them. Fields the
 * arguments leave out stay empty, so nothing is restored, dropped or coerced.
 */
export function formFromArguments(fields: readonly McpField[], args: JsonObject): FormResult {
  const known = new Set(fields.map((f) => f.name));
  const extra = Object.keys(args).filter((k) => !known.has(k));
  if (extra.length > 0)
    return { ok: false, reason: `the form has no field for ${extra.join(", ")}` };
  const values: Record<string, string> = {};
  for (const field of fields) {
    if (!Object.hasOwn(args, field.name)) {
      setOwn(values, field.name, "");
      continue;
    }
    const value = args[field.name];
    if (field.fieldType === "enum" && !field.options.includes(value as string)) {
      return { ok: false, reason: `${field.name} is not one of its options` };
    }
    setOwn(
      values,
      field.name,
      field.fieldType === "json" || typeof value === "object" ? pretty(value) : String(value),
    );
  }
  // Round-trip with Call's own rules. Only an empty required non-string field may show as
  // empty (Call reports it and sends nothing); a required string keeps its meaning, so an
  // omitted one never becomes "" and an explicit "" stays "".
  const back = argumentsFromFields(
    fields.map((field) =>
      field.required && field.fieldType !== "string" && !Object.hasOwn(args, field.name)
        ? { ...field, required: false }
        : field,
    ),
    values,
  );
  if (!back.ok || canonical(back.arguments) !== canonical(args)) {
    return { ok: false, reason: "the form would change some values" };
  }
  return { ok: true, values };
}

export interface InexactJsonNumber {
  readonly topKey: string;
  readonly path: string;
  readonly raw: string;
}

export type JsonArgumentsAnalysis =
  | { readonly ok: true; readonly arguments: JsonObject }
  | {
      readonly ok: false;
      readonly error: string;
      readonly parsed: JsonObject | null;
      readonly inexact: readonly InexactJsonNumber[];
    };

function collectInexactNumbers(
  node: unknown,
  topKey: string,
  path: string,
  out: InexactJsonNumber[],
): void {
  if (Array.isArray(node)) {
    const sources = inexactSources.get(node);
    for (const [index, item] of node.entries()) {
      const key = String(index);
      const itemPath = `${path}[${index}]`;
      if (typeof item === "number") {
        const raw =
          sources?.get(key) ?? (!wireParsed(node) && !isSafeNumber(item) ? String(item) : null);
        if (raw !== null) out.push({ topKey, path: itemPath, raw });
      } else if (typeof item === "object" && item !== null) {
        collectInexactNumbers(item, topKey, itemPath, out);
      }
    }
    return;
  }
  if (!isObject(node)) return;
  const sources = inexactSources.get(node);
  for (const [key, item] of Object.entries(node)) {
    const nextTop = topKey === "" ? key : topKey;
    const itemPath = path === "" ? key : `${path}.${key}`;
    if (typeof item === "number") {
      const raw =
        sources?.get(key) ?? (!wireParsed(node) && !isSafeNumber(item) ? String(item) : null);
      if (raw !== null) out.push({ topKey: nextTop, path: itemPath, raw });
    } else if (typeof item === "object" && item !== null) {
      collectInexactNumbers(item, nextTop, itemPath, out);
    }
  }
}

/** Parses JSON arguments and pinpoints the offending property/path for precision or overflow errors. */
export function inspectJsonArguments(text: string): JsonArgumentsAnalysis {
  if (text.trim() === "") return { ok: true, arguments: {} };
  let parsed: unknown;
  try {
    parsed = parseWireJson(text);
  } catch (error) {
    const reason = error instanceof Error ? error.message : String(error);
    return {
      ok: false,
      error: `Arguments are not valid JSON: ${reason}`,
      parsed: null,
      inexact: [],
    };
  }
  if (!isObject(parsed)) {
    return {
      ok: false,
      error: "Arguments must be a JSON object.",
      parsed: null,
      inexact: [],
    };
  }
  const inexact: InexactJsonNumber[] = [];
  collectInexactNumbers(parsed, "", "", inexact);
  if (inexact.length > 0) {
    const first = inexact[0]!;
    return {
      ok: false,
      error: unsafeIntegerError(first.path, first.raw),
      parsed,
      inexact,
    };
  }
  const fallback = unsafeIntegerIn(text);
  if (fallback) {
    return {
      ok: false,
      error: unsafeIntegerError("Arguments", fallback),
      parsed,
      inexact: [],
    };
  }
  return { ok: true, arguments: parsed };
}

/** Arguments typed in the JSON editor; they must be one object. */
export function argumentsFromJson(text: string): ArgumentsResult {
  const analysis = inspectJsonArguments(text);
  return analysis.ok
    ? { ok: true, arguments: analysis.arguments }
    : { ok: false, error: analysis.error };
}

export interface SchemaErrorItem {
  readonly keyword: string;
  readonly instanceLocation: string;
  readonly error: string;
}

export type DocumentValidationResult =
  | { readonly ok: true }
  | { readonly ok: false; readonly unprovable: true; readonly reason: string }
  | {
      readonly ok: false;
      readonly unprovable: false;
      readonly reason: string;
      readonly errors: readonly SchemaErrorItem[];
    };

export type HeldValidationResult =
  | { readonly ok: true }
  | { readonly ok: false; readonly unprovable: boolean; readonly reason: string };

/** Maps supported MCP JSON Schema `$schema` URIs to `@cfworker/json-schema` drafts, or `null`. */
export function detectSchemaDraft(schemaUri: unknown): SchemaDraft | null {
  if (schemaUri === undefined) return "2020-12";
  if (typeof schemaUri !== "string") return null;
  const normalized = schemaUri
    .trim()
    .replace(/#$/, "")
    .replace(/^http:\/\//, "https://");
  switch (normalized) {
    case "https://json-schema.org/draft/2020-12/schema":
      return "2020-12";
    case "https://json-schema.org/draft/2019-09/schema":
      return "2019-09";
    case "https://json-schema.org/draft-07/schema":
      return "7";
    case "https://json-schema.org/draft-04/schema":
      return "4";
    default:
      return null;
  }
}

function escapePointer(segment: string): string {
  return segment.replace(/~/g, "~0").replace(/\//g, "~1");
}

const CONTAINER_KEYWORDS = new Set(["allOf", "$ref", "properties", "patternProperties"]);
const SCHEMA_MAP_KEYS = new Set([
  "properties",
  "patternProperties",
  "$defs",
  "definitions",
  "dependentSchemas",
  "dependencies",
]);
const ANNOTATION_KEYS = new Set(["default", "examples"]);

export interface LossySchemaConstraint {
  readonly pointer: string;
  readonly raw: string;
  readonly fromWire: boolean;
}

function lossySourceAt(
  holder: object,
  key: string,
): { readonly raw: string; readonly fromWire: boolean } | null {
  const recorded = inexactSources.get(holder)?.get(key);
  if (recorded !== undefined) return { raw: recorded, fromWire: true };
  const value = (holder as Record<string, unknown>)[key];
  if (typeof value === "number" && !wireParsed(holder) && !isSafeNumber(value)) {
    return { raw: String(value), fromWire: false };
  }
  return null;
}

function collectLossyData(
  node: unknown,
  pointer: string,
  out: LossySchemaConstraint[],
  seen: Set<object>,
): void {
  if (typeof node !== "object" || node === null || seen.has(node)) return;
  seen.add(node);
  if (Array.isArray(node)) {
    for (const [index, item] of node.entries()) {
      const childPtr = `${pointer}/${index}`;
      if (typeof item === "number") {
        const lossy = lossySourceAt(node, String(index));
        if (lossy) out.push({ pointer: childPtr, ...lossy });
      } else {
        collectLossyData(item, childPtr, out, seen);
      }
    }
    return;
  }
  for (const [key, item] of Object.entries(node)) {
    const childPtr = `${pointer}/${escapePointer(key)}`;
    if (typeof item === "number") {
      const lossy = lossySourceAt(node, key);
      if (lossy) out.push({ pointer: childPtr, ...lossy });
    } else {
      collectLossyData(item, childPtr, out, seen);
    }
  }
}

function collectLossySchema(
  node: unknown,
  pointer: string,
  out: LossySchemaConstraint[],
  seen: Set<object>,
): void {
  if (typeof node !== "object" || node === null || seen.has(node)) return;
  seen.add(node);
  if (Array.isArray(node)) {
    for (const [index, item] of node.entries()) {
      const childPtr = `${pointer}/${index}`;
      if (typeof item === "number") {
        const lossy = lossySourceAt(node, String(index));
        if (lossy) out.push({ pointer: childPtr, ...lossy });
      } else {
        collectLossySchema(item, childPtr, out, seen);
      }
    }
    return;
  }
  for (const [key, value] of Object.entries(node)) {
    if (ANNOTATION_KEYS.has(key)) continue;
    const childPtr = `${pointer}/${escapePointer(key)}`;
    if (typeof value === "number") {
      const lossy = lossySourceAt(node, key);
      if (lossy) out.push({ pointer: childPtr, ...lossy });
    } else if (key === "const" || key === "enum") {
      collectLossyData(value, childPtr, out, seen);
    } else if (SCHEMA_MAP_KEYS.has(key) && isObject(value)) {
      for (const [subKey, subSchema] of Object.entries(value)) {
        collectLossySchema(subSchema, `${childPtr}/${escapePointer(subKey)}`, out, seen);
      }
    } else if (typeof value === "object" && value !== null) {
      collectLossySchema(value, childPtr, out, seen);
    }
  }
}

/** Lists every validation constraint in `schema` whose numeric literal lost precision in JS. */
export function findLossySchemaConstraints(schema: unknown): LossySchemaConstraint[] {
  if (!isObject(schema)) return [];
  if (wireParsed(schema) && !inexactTrees.has(schema)) return [];
  const out: LossySchemaConstraint[] = [];
  collectLossySchema(schema, "#", out, new Set());
  return out;
}

/** Stable signature of a schema's lossy numeric constraints so refreshes detect rounding changes. */
export function schemaLossySignature(schema: unknown): string {
  const lossy = findLossySchemaConstraints(schema);
  return lossy.map((item) => `${item.pointer}=${item.raw}`).join("\n");
}

type ExactifyResult =
  | { readonly ok: true; readonly schema: Schema; readonly labels: ReadonlyMap<string, string> }
  | { readonly ok: false; readonly reason: string };

/**
 * Rewrites wire-proven lossy numeric bounds, `const`, and `enum` into mathematically equivalent
 * exact IEEE-754 constraints; refuses unsupported or sourceless lossy constraints conservatively.
 */
function exactifySchema(root: JsonObject): ExactifyResult {
  const labels = new Map<string, string>();
  let unprovableReason: string | null = null;

  const fail = (pointer: string, raw: string) => {
    unprovableReason ??= `cannot validate the supplied schema constraint at ${pointer} (${raw})`;
  };

  function dataHasLossy(node: unknown, pointer: string): boolean {
    const found: LossySchemaConstraint[] = [];
    collectLossyData(node, pointer, found, new Set());
    for (const item of found) {
      if (!item.fromWire) fail(item.pointer, item.raw);
    }
    return found.length > 0;
  }

  function rewriteNode(node: unknown, pointer: string): unknown {
    if (unprovableReason !== null) return node;
    if (Array.isArray(node)) {
      return node.map((item, i) => {
        if (typeof item === "number") {
          const lossy = lossySourceAt(node, String(i));
          if (lossy) fail(`${pointer}/${i}`, lossy.raw);
          return item;
        }
        return rewriteNode(item, `${pointer}/${i}`);
      });
    }
    if (!isObject(node)) return node;

    const out: JsonObject = {};
    const extraAllOf: Array<{
      readonly sub: JsonObject;
      readonly label: string;
      readonly orderKey: string;
    }> = [];
    const dropKeys = new Set<string>();

    for (const [key, value] of Object.entries(node)) {
      if (unprovableReason !== null) return out;
      if (ANNOTATION_KEYS.has(key)) {
        setOwn(out, key, value);
        continue;
      }
      const childPtr = `${pointer}/${escapePointer(key)}`;

      if (key === "maximum" || key === "exclusiveMaximum") {
        if (typeof value === "number") {
          const lossy = lossySourceAt(node, key);
          if (lossy) {
            if (!lossy.fromWire) {
              fail(childPtr, lossy.raw);
              return out;
            }
            const { lo } = exactDoubleBounds(lossy.raw);
            if (key === "maximum" && typeof node.exclusiveMaximum === "boolean") {
              dropKeys.add("exclusiveMaximum");
            }
            if (lo === Number.NEGATIVE_INFINITY) {
              extraAllOf.push({
                sub: { not: { type: "number" } },
                label: `${key} ${lossy.raw}`,
                orderKey: key,
              });
            } else if (
              !(lo === Number.MAX_VALUE && Number(lossy.raw) === Number.POSITIVE_INFINITY)
            ) {
              if (key === "exclusiveMaximum") {
                extraAllOf.push({
                  sub: { maximum: lo },
                  label: `${key} ${lossy.raw}`,
                  orderKey: key,
                });
              } else {
                setOwn<unknown>(out, "maximum", lo);
                labels.set(`${pointer}/maximum`, `${key} ${lossy.raw}`);
              }
            }
            continue;
          }
        }
        if (!dropKeys.has(key)) setOwn<unknown>(out, key, value);
        continue;
      }

      if (key === "minimum" || key === "exclusiveMinimum") {
        if (typeof value === "number") {
          const lossy = lossySourceAt(node, key);
          if (lossy) {
            if (!lossy.fromWire) {
              fail(childPtr, lossy.raw);
              return out;
            }
            const { hi } = exactDoubleBounds(lossy.raw);
            if (key === "minimum" && typeof node.exclusiveMinimum === "boolean") {
              dropKeys.add("exclusiveMinimum");
            }
            if (hi === Number.POSITIVE_INFINITY) {
              extraAllOf.push({
                sub: { not: { type: "number" } },
                label: `${key} ${lossy.raw}`,
                orderKey: key,
              });
            } else if (
              !(hi === -Number.MAX_VALUE && Number(lossy.raw) === Number.NEGATIVE_INFINITY)
            ) {
              if (key === "exclusiveMinimum") {
                extraAllOf.push({
                  sub: { minimum: hi },
                  label: `${key} ${lossy.raw}`,
                  orderKey: key,
                });
              } else {
                setOwn<unknown>(out, "minimum", hi);
                labels.set(`${pointer}/minimum`, `${key} ${lossy.raw}`);
              }
            }
            continue;
          }
        }
        if (!dropKeys.has(key)) setOwn<unknown>(out, key, value);
        continue;
      }

      if (key === "const") {
        if (typeof value === "number") {
          const lossy = lossySourceAt(node, key);
          if (lossy) {
            if (!lossy.fromWire) {
              fail(childPtr, lossy.raw);
              return out;
            }
            extraAllOf.push({ sub: { not: {} }, label: `const ${lossy.raw}`, orderKey: key });
            continue;
          }
        } else if (typeof value === "object" && value !== null && dataHasLossy(value, childPtr)) {
          if (unprovableReason !== null) return out;
          extraAllOf.push({ sub: { not: {} }, label: `const at ${childPtr}`, orderKey: key });
          continue;
        }
        setOwn<unknown>(out, key, value);
        continue;
      }

      if (key === "enum" && Array.isArray(value)) {
        const kept: unknown[] = [];
        const droppedRaws: string[] = [];
        for (const [i, item] of value.entries()) {
          const itemPtr = `${childPtr}/${i}`;
          if (typeof item === "number") {
            const lossy = lossySourceAt(value, String(i));
            if (lossy) {
              if (!lossy.fromWire) {
                fail(itemPtr, lossy.raw);
                return out;
              }
              droppedRaws.push(lossy.raw);
              continue;
            }
          } else if (typeof item === "object" && item !== null && dataHasLossy(item, itemPtr)) {
            if (unprovableReason !== null) return out;
            droppedRaws.push("lossy value");
            continue;
          }
          kept.push(item);
        }
        if (droppedRaws.length > 0) {
          if (kept.length === 0) {
            extraAllOf.push({
              sub: { not: {} },
              label: `enum [${droppedRaws.join(", ")}]`,
              orderKey: key,
            });
          } else {
            setOwn<unknown>(out, "enum", kept);
            labels.set(childPtr, `enum containing ${droppedRaws.join(", ")}`);
          }
        } else {
          setOwn<unknown>(out, "enum", value);
        }
        continue;
      }

      if (typeof value === "number") {
        const lossy = lossySourceAt(node, key);
        if (lossy) {
          fail(childPtr, lossy.raw);
          return out;
        }
        setOwn<unknown>(out, key, value);
        continue;
      }

      if (SCHEMA_MAP_KEYS.has(key) && isObject(value)) {
        const mapped: JsonObject = {};
        for (const [subKey, subSchema] of Object.entries(value)) {
          setOwn<unknown>(
            mapped,
            subKey,
            rewriteNode(subSchema, `${childPtr}/${escapePointer(subKey)}`),
          );
        }
        setOwn<unknown>(out, key, mapped);
        continue;
      }

      if (typeof value === "object" && value !== null) {
        setOwn<unknown>(out, key, rewriteNode(value, childPtr));
        continue;
      }

      setOwn<unknown>(out, key, value);
    }

    for (const k of dropKeys) delete out[k];

    if (extraAllOf.length > 0) {
      extraAllOf.sort((a, b) => (a.orderKey < b.orderKey ? -1 : a.orderKey > b.orderKey ? 1 : 0));
      const existing = Array.isArray(out.allOf) ? [...out.allOf] : [];
      for (const entry of extraAllOf) {
        const idx = existing.length;
        existing.push(entry.sub);
        const leafKey = Object.keys(entry.sub)[0] ?? "not";
        labels.set(`${pointer}/allOf/${idx}/${leafKey}`, entry.label);
      }
      setOwn<unknown>(out, "allOf", existing);
    }

    return out;
  }

  const rewritten = rewriteNode(root, "#") as Schema;
  if (unprovableReason !== null) return { ok: false, reason: unprovableReason };
  return { ok: true, schema: rewritten, labels };
}

function unescapePointer(segment: string): string {
  return segment.replace(/~1/g, "/").replace(/~0/g, "~");
}

function hasResourceId(node: unknown, draft: SchemaDraft): boolean {
  if (!isObject(node)) return false;
  if (typeof node.$id === "string" && node.$id.trim() !== "") return true;
  return draft === "4" && typeof node.id === "string" && node.id.trim() !== "";
}

function resolveLocalPointer(
  root: unknown,
  ref: string,
  draft: SchemaDraft,
): { readonly node: unknown; readonly canon: string; readonly crossedResource: boolean } | null {
  if (ref === "#") return { node: root, canon: "#", crossedResource: false };
  if (!ref.startsWith("#/")) return null;
  let cur: unknown = root;
  let inMap = false;
  let crossedResource = false;
  const canonParts: string[] = [];
  for (const rawPart of ref.slice(2).split("/")) {
    let decoded = rawPart;
    try {
      decoded = decodeURIComponent(rawPart);
    } catch {
      // Keep raw segment if percent-decoding fails.
    }
    const key = unescapePointer(decoded);
    const isMap: boolean = !inMap && SCHEMA_MAP_KEYS.has(key);
    if (Array.isArray(cur)) {
      const idx = Number(key);
      if (!Number.isInteger(idx) || idx < 0 || idx >= cur.length) return null;
      cur = cur[idx];
      canonParts.push(String(idx));
      inMap = false;
    } else if (isObject(cur) && Object.hasOwn(cur, key)) {
      cur = cur[key];
      canonParts.push(escapePointer(key));
      inMap = isMap;
    } else {
      return null;
    }
    if (!inMap && cur !== root && hasResourceId(cur, draft)) crossedResource = true;
  }
  return { node: cur, canon: `#/${canonParts.join("/")}`, crossedResource };
}

/**
 * Resolves a validator `keywordLocation` to its exact canonical pointer when resource identity
 * is unambiguous; returns `null` when a `$ref` runs inside an embedded `$id`/`id` resource.
 */
function resolveCanonicalKeywordLocation(
  root: unknown,
  keywordLocation: string,
  draft: SchemaDraft,
): string | null {
  if (keywordLocation === "#") return "#";
  if (!keywordLocation.startsWith("#/")) return null;
  let cur: unknown = root;
  let canon = "#";
  let refHops = 0;
  let inMap = false;
  let inEmbeddedResource = false;
  for (const rawPart of keywordLocation.slice(2).split("/")) {
    const key = unescapePointer(rawPart);
    if (key === "$dynamicRef" || key === "$recursiveRef") return null;
    if (key === "$ref") {
      if (inEmbeddedResource || !isObject(cur) || typeof cur.$ref !== "string" || ++refHops > 64) {
        return null;
      }
      const target = resolveLocalPointer(root, cur.$ref, draft);
      if (!target) return null;
      cur = target.node;
      canon = target.canon;
      inMap = false;
      if (target.crossedResource) inEmbeddedResource = true;
      continue;
    }
    const isMap: boolean = !inMap && SCHEMA_MAP_KEYS.has(key);
    if (Array.isArray(cur)) {
      const idx = Number(key);
      if (!Number.isInteger(idx) || idx < 0 || idx >= cur.length) return null;
      cur = cur[idx];
      canon = canon === "#" ? `#/${idx}` : `${canon}/${idx}`;
      inMap = false;
    } else if (isObject(cur) && Object.hasOwn(cur, key)) {
      cur = cur[key];
      const escaped = escapePointer(key);
      canon = canon === "#" ? `#/${escaped}` : `${canon}/${escaped}`;
      inMap = isMap;
    } else {
      return null;
    }
    if (!inMap && cur !== root && hasResourceId(cur, draft)) inEmbeddedResource = true;
  }
  return canon;
}

function hasNonFiniteNumber(value: unknown): boolean {
  if (typeof value === "number") return !Number.isFinite(value);
  if (Array.isArray(value)) return value.some(hasNonFiniteNumber);
  if (isObject(value)) return Object.values(value).some(hasNonFiniteNumber);
  return false;
}

/**
 * Validates the complete serialized arguments object against the original complete tool schema.
 * Rewrites wire-proven lossy numeric constraints into exact IEEE-754 bounds before validating,
 * and refuses unprovable lossy constraints conservatively without comparing rounded values.
 */
export function validateArgumentsDocument(
  schema: unknown,
  args: JsonObject,
): DocumentValidationResult {
  if (hasNonFiniteNumber(args)) {
    const reason = "Arguments hold a non-finite number that JSON cannot represent.";
    return { ok: false, unprovable: false, reason, errors: [] };
  }
  if (schema === undefined || schema === null || schema === true) return { ok: true };
  if (schema === false) {
    const reason = "Schema rejects all arguments.";
    return {
      ok: false,
      unprovable: false,
      reason,
      errors: [{ keyword: "false", instanceLocation: "#", error: reason }],
    };
  }
  if (!isObject(schema)) {
    return { ok: false, unprovable: true, reason: "schema is not an object" };
  }
  const draft = detectSchemaDraft(schema.$schema);
  if (draft === null) {
    return {
      ok: false,
      unprovable: true,
      reason: `unsupported dialect "${String(schema.$schema)}"`,
    };
  }
  let targetSchema = schema as Schema;
  let labels: ReadonlyMap<string, string> | null = null;
  if (findLossySchemaConstraints(schema).length > 0) {
    const exact = exactifySchema(schema);
    if (!exact.ok) return { ok: false, unprovable: true, reason: exact.reason };
    targetSchema = exact.schema;
    labels = exact.labels;
  }
  try {
    const result = new Validator(targetSchema, draft, false).validate(args);
    if (result.valid) return { ok: true };
    const formatError = (e: {
      keyword: string;
      keywordLocation?: string;
      instanceLocation: string;
      error: string;
    }): SchemaErrorItem => {
      const target = e.instanceLocation.startsWith("#/")
        ? e.instanceLocation.slice(2).split("/").map(unescapePointer).join(".")
        : null;
      if (labels && labels.size > 0 && e.keywordLocation) {
        const canon = resolveCanonicalKeywordLocation(targetSchema, e.keywordLocation, draft);
        const label = canon !== null ? labels.get(canon) : undefined;
        if (label) {
          return {
            keyword: e.keyword,
            instanceLocation: e.instanceLocation,
            error: `${target ?? "Arguments"} does not satisfy ${label}.`,
          };
        }
      }
      const message =
        target !== null && !e.error.startsWith(`${target}:`) && !e.error.startsWith(`${target} `)
          ? `${target}: ${e.error}`
          : e.error;
      return { keyword: e.keyword, instanceLocation: e.instanceLocation, error: message };
    };
    const formatted = result.errors.map(formatError);
    const leaf = formatted.find((e) => !CONTAINER_KEYWORDS.has(e.keyword));
    return {
      ok: false,
      unprovable: false,
      reason: leaf?.error ?? formatted[0]?.error ?? "Arguments do not match the tool's schema.",
      errors: formatted,
    };
  } catch (error) {
    return {
      ok: false,
      unprovable: true,
      reason: error instanceof Error ? error.message : String(error),
    };
  }
}

/**
 * Computes which tracked held fields remain visibly held aside given the live full document.
 * Valid corrected held fields are not blamed for unrelated missing, invalid, or inexact siblings.
 */
export function evaluateHeldFields(
  schema: unknown,
  args: JsonObject | null,
  trackedHeld: ReadonlyMap<string, string>,
  explicitlySupplied?: ReadonlySet<string>,
  inFormInput?: ReadonlySet<string>,
  inexactTopKeys?: ReadonlySet<string>,
): { readonly heldDrafts: Record<string, string>; readonly unprovableNote: string | null } {
  const heldDrafts: Record<string, string> = {};
  if (trackedHeld.size === 0) return { heldDrafts, unprovableNote: null };
  if (args === null) {
    for (const [name, text] of trackedHeld) {
      if (!inFormInput?.has(name)) setOwn(heldDrafts, name, text);
    }
    return { heldDrafts, unprovableNote: null };
  }

  const isPresent = (name: string) =>
    !inexactTopKeys?.has(name) &&
    Object.hasOwn(args, name) &&
    (!explicitlySupplied || explicitlySupplied.has(name));
  const missing = [...trackedHeld.keys()].filter(
    (name) => !inFormInput?.has(name) && !isPresent(name),
  );
  const anyPresent = [...trackedHeld.keys()].some((name) => isPresent(name));

  let evalArgs = args;
  if (inexactTopKeys && inexactTopKeys.size > 0) {
    const clean: JsonObject = {};
    for (const [k, v] of Object.entries(args)) {
      if (!inexactTopKeys.has(k)) setOwn(clean, k, v);
    }
    evalArgs = clean;
  }
  const full = validateArgumentsDocument(schema, evalArgs);

  if (!full.ok && full.unprovable) {
    for (const [name, text] of trackedHeld) {
      if (!inFormInput?.has(name)) setOwn(heldDrafts, name, text);
    }
    return {
      heldDrafts,
      unprovableNote: anyPresent
        ? `Cannot verify corrected values against this tool's schema (${full.reason}): discard held values to send.`
        : null,
    };
  }

  if (full.ok) {
    for (const name of missing) setOwn(heldDrafts, name, trackedHeld.get(name)!);
    return { heldDrafts, unprovableNote: null };
  }

  const leafErrors = full.errors.filter((e) => !CONTAINER_KEYWORDS.has(e.keyword));
  const pointsAt = (e: SchemaErrorItem, fieldName: string) => {
    const loc = `#/${escapePointer(fieldName)}`;
    return e.instanceLocation === loc || e.instanceLocation.startsWith(`${loc}/`);
  };
  const isOtherPropertyError = (e: SchemaErrorItem, fieldName: string) =>
    (e.instanceLocation.startsWith("#/") && !pointsAt(e, fieldName)) ||
    (e.keyword === "required" &&
      e.instanceLocation === "#" &&
      e.error !== `Instance does not have required property "${fieldName}".`);

  for (const [name, text] of trackedHeld) {
    if (inFormInput?.has(name)) continue;
    if (!isPresent(name)) {
      setOwn(heldDrafts, name, text);
      continue;
    }
    if (leafErrors.some((e) => pointsAt(e, name))) {
      setOwn(heldDrafts, name, text);
      continue;
    }
    const onlyOtherPropertyErrors =
      leafErrors.length > 0 && leafErrors.every((e) => isOtherPropertyError(e, name));
    if (!onlyOtherPropertyErrors) {
      setOwn(heldDrafts, name, text);
    }
  }

  return { heldDrafts, unprovableNote: null };
}

/** Validates `{ ...fullArgs, [name]: value }` directly against the original complete schema. */
export function validateHeldProperty(
  schema: unknown,
  name: string,
  value: unknown,
  fullArgs?: JsonObject,
): HeldValidationResult {
  if (value === undefined) return { ok: false, unprovable: false, reason: `${name} is missing.` };
  const candidate: JsonObject = {};
  if (fullArgs) {
    for (const [k, v] of Object.entries(fullArgs)) setOwn<unknown>(candidate, k, v);
  }
  setOwn<unknown>(candidate, name, value);
  const result = validateArgumentsDocument(schema, candidate);
  if (result.ok) return { ok: true };
  return { ok: false, unprovable: result.unprovable, reason: result.reason };
}

/** True when `{ [name]: value }` satisfies the original complete tool schema. */
export function isValidJsonValueForSchema(schema: unknown, name: string, value: unknown): boolean {
  return validateHeldProperty(schema, name, value).ok;
}

export { pretty as prettyJson };
