// Re-indents JSON text without parsing values: number and string literals are copied
// verbatim and object keys keep their source order, so 9007199254740993, 1e400 and
// duplicate or numeric keys survive exactly. Returns null for anything that is not JSON.

const WS = new Set([" ", "\t", "\n", "\r"]);
const NUMBER = /-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?/y;
const STRING = /"(?:[^"\\\u0000-\u001f]|\\(?:["\\/bfnrt]|u[0-9a-fA-F]{4}))*"/y;
const LITERAL = /true|false|null/y;

export function prettyJson(text: string, indent = "  "): string | null {
  let pos = 0;
  const skip = () => {
    while (pos < text.length && WS.has(text[pos]!)) pos += 1;
  };
  const token = (pattern: RegExp): string | null => {
    pattern.lastIndex = pos;
    const match = pattern.exec(text);
    if (!match) return null;
    pos = pattern.lastIndex;
    return match[0];
  };

  const value = (depth: number): string | null => {
    skip();
    const ch = text[pos];
    if (ch === "{" || ch === "[") {
      const close = ch === "{" ? "}" : "]";
      pos += 1;
      skip();
      if (text[pos] === close) {
        pos += 1;
        return ch + close;
      }
      const inner = indent.repeat(depth + 1);
      const parts: string[] = [];
      for (;;) {
        let entry = "";
        if (ch === "{") {
          skip();
          const key = token(STRING);
          if (key === null) return null;
          skip();
          if (text[pos] !== ":") return null;
          pos += 1;
          entry = `${key}: `;
        }
        const item = value(depth + 1);
        if (item === null) return null;
        parts.push(inner + entry + item);
        skip();
        if (text[pos] === ",") {
          pos += 1;
          continue;
        }
        if (text[pos] === close) {
          pos += 1;
          break;
        }
        return null;
      }
      return `${ch}\n${parts.join(",\n")}\n${indent.repeat(depth)}${close}`;
    }
    if (ch === '"') return token(STRING);
    if (ch === "-" || (ch !== undefined && ch >= "0" && ch <= "9")) return token(NUMBER);
    return token(LITERAL);
  };

  const result = value(0);
  skip();
  return result !== null && pos === text.length ? result : null;
}

/** The request editor's Format JSON: only whitespace changes, and text that is not JSON
 * comes back unchanged. */
export function formatRequestBody(body: string): string {
  return prettyJson(body) ?? body;
}
