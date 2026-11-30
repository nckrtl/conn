// Re-indents JSON text without parsing values: number and string literals are copied
// verbatim and object keys keep their source order, so 9007199254740993, 1e400 and
// duplicate or numeric keys survive exactly. Returns null for anything that is not JSON.
// One linear pass with an explicit stack and no regular expressions, so a multi-megabyte
// string or deep nesting cannot exhaust the regex or call stack.

const QUOTE = 0x22;

function isSpace(code: number): boolean {
  return code === 0x20 || code === 0x09 || code === 0x0a || code === 0x0d;
}

function isDigit(code: number): boolean {
  return code >= 0x30 && code <= 0x39;
}

function isHex(code: number): boolean {
  return isDigit(code) || (code >= 0x41 && code <= 0x46) || (code >= 0x61 && code <= 0x66);
}

/** End index after the string literal starting at `start` (a quote), or -1. */
function scanString(text: string, start: number): number {
  let i = start + 1;
  for (;;) {
    // Jump to the next quote or backslash; check the span between for control characters.
    const quote = text.indexOf('"', i);
    if (quote === -1) return -1;
    let backslash = text.indexOf("\\", i);
    if (backslash === -1 || backslash > quote) backslash = -1;
    const stop = backslash === -1 ? quote : backslash;
    for (let k = i; k < stop; k++) if (text.charCodeAt(k) < 0x20) return -1;
    if (backslash === -1) return quote + 1;
    const next = text.charCodeAt(backslash + 1);
    if (next === 0x75) {
      for (let k = backslash + 2; k < backslash + 6; k++) if (!isHex(text.charCodeAt(k))) return -1;
      i = backslash + 6;
    } else if ('"\\/bfnrt'.includes(text[backslash + 1] ?? "")) {
      i = backslash + 2;
    } else {
      return -1;
    }
  }
}

/** End index after the number literal starting at `start`, or -1. */
function scanNumber(text: string, start: number): number {
  let i = start;
  if (text.charCodeAt(i) === 0x2d) i++;
  if (text.charCodeAt(i) === 0x30) i++;
  else if (isDigit(text.charCodeAt(i))) while (isDigit(text.charCodeAt(i))) i++;
  else return -1;
  if (text.charCodeAt(i) === 0x2e) {
    i++;
    if (!isDigit(text.charCodeAt(i))) return -1;
    while (isDigit(text.charCodeAt(i))) i++;
  }
  const e = text.charCodeAt(i);
  if (e === 0x65 || e === 0x45) {
    i++;
    const sign = text.charCodeAt(i);
    if (sign === 0x2b || sign === 0x2d) i++;
    if (!isDigit(text.charCodeAt(i))) return -1;
    while (isDigit(text.charCodeAt(i))) i++;
  }
  return i;
}

function format(text: string, indent: string): string | null {
  const out: string[] = [];
  const stack: Array<{ readonly close: string; readonly object: boolean; items: number }> = [];
  const newlines: string[] = ["\n"];
  const newline = (depth: number) => (newlines[depth] ??= `\n${indent.repeat(depth)}`);
  let pos = 0;
  const skip = () => {
    while (pos < text.length && isSpace(text.charCodeAt(pos))) pos++;
  };
  let mode: "value" | "item" | "after" = "value";

  for (;;) {
    if (mode === "item") {
      const top = stack[stack.length - 1]!;
      if (top.items > 0) out.push(",");
      out.push(newline(stack.length));
      top.items++;
      if (top.object) {
        skip();
        if (text.charCodeAt(pos) !== QUOTE) return null;
        const end = scanString(text, pos);
        if (end === -1) return null;
        out.push(text.slice(pos, end));
        pos = end;
        skip();
        if (text[pos] !== ":") return null;
        pos++;
        out.push(": ");
      }
      mode = "value";
      continue;
    }

    if (mode === "value") {
      skip();
      const ch = text[pos];
      if (ch === "{" || ch === "[") {
        const close = ch === "{" ? "}" : "]";
        pos++;
        skip();
        if (text[pos] === close) {
          pos++;
          out.push(ch + close);
          mode = "after";
        } else {
          out.push(ch);
          stack.push({ close, object: ch === "{", items: 0 });
          mode = "item";
        }
        continue;
      }
      let end = -1;
      const code = text.charCodeAt(pos);
      if (code === QUOTE) end = scanString(text, pos);
      else if (code === 0x2d || isDigit(code)) end = scanNumber(text, pos);
      else
        for (const literal of ["true", "false", "null"]) {
          if (text.startsWith(literal, pos)) end = pos + literal.length;
        }
      if (end === -1) return null;
      out.push(text.slice(pos, end));
      pos = end;
      mode = "after";
      continue;
    }

    // mode === "after": a value is complete.
    skip();
    const top = stack[stack.length - 1];
    if (!top) return pos === text.length ? out.join("") : null;
    if (text[pos] === ",") {
      pos++;
      mode = "item";
    } else if (text[pos] === top.close) {
      pos++;
      stack.pop();
      out.push(newline(stack.length), top.close);
    } else {
      return null;
    }
  }
}

export function prettyJson(text: string, indent = "  "): string | null {
  try {
    return format(text, indent);
  } catch {
    // Any engine limit (such as an allocation failure) leaves the original text in place.
    return null;
  }
}

/** The request editor's Format JSON: only whitespace changes, and text that is not JSON
 * comes back unchanged. */
export function formatRequestBody(body: string): string {
  return prettyJson(body) ?? body;
}
