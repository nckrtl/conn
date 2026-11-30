// A small JSON Schema subset that is both the MCP `inputSchema` Conn advertises and the runtime
// validator for tool arguments, so the two cannot drift.

export type JsonSchema = { readonly [key: string]: unknown };

export class ToolArgumentError extends Error {
  override name = "ToolArgumentError";
}

export interface Schema<T> {
  readonly json: JsonSchema;
  /** May be omitted by the caller. */
  readonly optional: boolean;
  /** Filled in when omitted, so the handler always sees a value. */
  readonly hasDefault: boolean;
  readonly defaultValue?: T;
  parse(value: unknown, path: string): T;
}

export type Infer<S> = S extends Schema<infer T> ? T : never;

interface Common {
  readonly description?: string;
}

function schema<T>(json: JsonSchema, parse: (value: unknown, path: string) => T): Schema<T> {
  return { json, optional: false, hasDefault: false, parse };
}

function clean(json: Record<string, unknown>): JsonSchema {
  return Object.fromEntries(Object.entries(json).filter(([, value]) => value !== undefined));
}

function fail(path: string, message: string): never {
  throw new ToolArgumentError(`${path} ${message}`);
}

function string(options: Common & { minLength?: number; maxLength?: number } = {}) {
  return schema<string>(clean({ type: "string", ...options }), (value, path) => {
    if (typeof value !== "string") fail(path, "must be a string");
    if (options.minLength !== undefined && value.length < options.minLength) {
      fail(
        path,
        options.minLength === 1
          ? "must not be empty"
          : `must be at least ${options.minLength} characters`,
      );
    }
    if (options.maxLength !== undefined && value.length > options.maxLength) {
      fail(path, `must be at most ${options.maxLength} characters`);
    }
    return value;
  });
}

function number(options: Common & { integer?: boolean; minimum?: number; maximum?: number } = {}) {
  const { integer, ...rest } = options;
  return schema<number>(clean({ type: integer ? "integer" : "number", ...rest }), (value, path) => {
    if (typeof value !== "number" || !Number.isFinite(value)) fail(path, "must be a number");
    if (integer && !Number.isInteger(value)) fail(path, "must be an integer");
    if (options.minimum !== undefined && value < options.minimum) {
      fail(path, `must be >= ${options.minimum}`);
    }
    if (options.maximum !== undefined && value > options.maximum) {
      fail(path, `must be <= ${options.maximum}`);
    }
    return value;
  });
}

function boolean(options: Common = {}) {
  return schema<boolean>(clean({ type: "boolean", ...options }), (value, path) => {
    if (typeof value !== "boolean") fail(path, "must be a boolean");
    return value;
  });
}

function literalUnion<const V extends readonly [string, ...string[]]>(
  values: V,
  options: Common = {},
) {
  return schema<V[number]>(clean({ type: "string", enum: values, ...options }), (value, path) => {
    if (typeof value !== "string" || !values.includes(value)) {
      fail(path, `must be one of ${values.map((v) => JSON.stringify(v)).join(", ")}`);
    }
    return value;
  });
}

function array<T>(items: Schema<T>, options: Common & { maxItems?: number } = {}) {
  return schema<T[]>(clean({ type: "array", items: items.json, ...options }), (value, path) => {
    if (!Array.isArray(value)) fail(path, "must be an array");
    if (options.maxItems !== undefined && value.length > options.maxItems) {
      fail(path, `must have at most ${options.maxItems} items`);
    }
    return value.map((item, index) => items.parse(item, `${path}[${index}]`));
  });
}

type Shape = Record<string, Schema<unknown>>;
type KeysWhere<S extends Shape, Flag extends "optional" | "hasDefault"> = {
  [K in keyof S]: S[K][Flag] extends true ? K : never;
}[keyof S];
type Simplify<T> = { [K in keyof T]: T[K] };
type Partially<S extends Shape, Opt extends keyof S> = Simplify<
  { [K in Exclude<keyof S, Opt>]: Infer<S[K]> } & { [K in Opt]?: Infer<S[K]> }
>;

/** What the handler receives: defaulted fields are always present. */
export type InferShape<S extends Shape> = Partially<
  S,
  Exclude<KeysWhere<S, "optional">, KeysWhere<S, "hasDefault">>
>;

/** What a caller may send: every optional or defaulted field may be left out. */
export type InferShapeInput<S extends Shape> = Partially<S, KeysWhere<S, "optional">>;

export interface ObjectSchema<S extends Shape> extends Schema<InferShape<S>> {
  readonly shape: S;
}

/** Unknown keys are rejected so a typo in an agent's call fails loudly instead of being ignored. */
function object<S extends Shape>(shape: S, options: Common = {}): ObjectSchema<S> {
  const required = Object.entries(shape)
    .filter(([, field]) => !field.optional)
    .map(([key]) => key);
  const json = clean({
    type: "object",
    ...options,
    properties: Object.fromEntries(Object.entries(shape).map(([key, field]) => [key, field.json])),
    required: required.length > 0 ? required : undefined,
    additionalProperties: false,
  });
  const parse = (value: unknown, path: string): InferShape<S> => {
    if (value === null || typeof value !== "object" || Array.isArray(value)) {
      fail(path, "must be an object");
    }
    const input = value as Record<string, unknown>;
    for (const key of Object.keys(input)) {
      if (!(key in shape)) fail(`${path}.${key}`, "is not a known argument");
    }
    const output: Record<string, unknown> = {};
    for (const [key, field] of Object.entries(shape)) {
      const raw = input[key];
      if (raw === undefined || raw === null) {
        if (field.hasDefault) output[key] = field.defaultValue;
        else if (!field.optional) fail(`${path}.${key}`, "is required");
        continue;
      }
      output[key] = field.parse(raw, `${path}.${key}`);
    }
    return output as InferShape<S>;
  };
  return { json, optional: false, hasDefault: false, parse, shape };
}

function optional<T>(inner: Schema<T>): Schema<T> & { readonly optional: true } {
  return { ...inner, optional: true };
}

function withDefault<T>(
  inner: Schema<T>,
  defaultValue: T,
): Schema<T> & { readonly optional: true; readonly hasDefault: true } {
  return {
    ...inner,
    json: { ...inner.json, default: defaultValue },
    optional: true,
    hasDefault: true,
    defaultValue,
  };
}

export const t = {
  string,
  number,
  boolean,
  enum: literalUnion,
  array,
  object,
  optional,
  default: withDefault,
};
