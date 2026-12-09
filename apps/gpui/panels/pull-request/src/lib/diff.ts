import type {
  PullRequestDiffResult,
  PullRequestFileViewedState,
  ReviewDiffChangeType,
} from "@/types";

export interface DiffLine {
  kind: "context" | "added" | "deleted";
  oldLine: number | null;
  newLine: number | null;
  text: string;
}

export interface DiffHunk {
  header: string;
  oldStart: number;
  oldCount: number;
  newStart: number;
  newCount: number;
  lines: DiffLine[];
}

export interface ParsedDiffFile {
  oldPath: string | null;
  newPath: string | null;
  displayPath: string;
  hunks: DiffHunk[];
  additions: number;
  deletions: number;
  isBinary: boolean;
  approximate?: boolean;
}

export interface CodeFileEntry {
  path: string;
  oldPath: string;
  changeType: ReviewDiffChangeType;
  additions: number;
  deletions: number;
  hasHostCounts: boolean;
  patch: ParsedDiffFile | null;
}

/**
 * Unquotes a git C-style quoted path (handling octal UTF-8 byte sequences like `\303\251`
 * and standard escape codes `\a \b \f \n \r \t \v \\ \"`).
 */
export function unquoteGitPath(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed.startsWith('"') || !trimmed.endsWith('"') || trimmed.length < 2) {
    return trimmed;
  }
  const inner = trimmed.slice(1, -1);
  const bytes: number[] = [];
  for (let i = 0; i < inner.length; i++) {
    const ch = inner[i];
    if (ch !== "\\") {
      const encoded = new TextEncoder().encode(ch);
      for (const b of encoded) bytes.push(b);
      continue;
    }
    const next = inner[i + 1];
    if (next === undefined) {
      bytes.push(0x5c);
      break;
    }
    if (next >= "0" && next <= "7") {
      let oct = next;
      if (inner[i + 2] >= "0" && inner[i + 2] <= "7") {
        oct += inner[i + 2];
        i++;
        if (inner[i + 2] >= "0" && inner[i + 2] <= "7") {
          oct += inner[i + 2];
          i++;
        }
      }
      bytes.push(Number.parseInt(oct, 8) & 0xff);
      i++;
      continue;
    }
    i++;
    switch (next) {
      case "a":
        bytes.push(0x07);
        break;
      case "b":
        bytes.push(0x08);
        break;
      case "f":
        bytes.push(0x0c);
        break;
      case "n":
        bytes.push(0x0a);
        break;
      case "r":
        bytes.push(0x0d);
        break;
      case "t":
        bytes.push(0x09);
        break;
      case "v":
        bytes.push(0x0b);
        break;
      case "\\":
        bytes.push(0x5c);
        break;
      case '"':
        bytes.push(0x22);
        break;
      default: {
        const encoded = new TextEncoder().encode(next);
        for (const b of encoded) bytes.push(b);
        break;
      }
    }
  }
  return new TextDecoder("utf-8", { fatal: false }).decode(new Uint8Array(bytes));
}

function stripDiffPrefix(raw: string, prefix: "a/" | "b/"): string | null {
  const cleaned = unquoteGitPath(raw.split("\t")[0] ?? raw);
  if (cleaned === "/dev/null") return null;
  return cleaned.startsWith(prefix) ? cleaned.slice(2) : cleaned;
}

function parseDiffGitHeader(line: string): [string | null, string | null] {
  const rest = line.slice("diff --git ".length).trim();
  const tokens: string[] = [];
  let i = 0;
  while (i < rest.length && tokens.length < 2) {
    while (i < rest.length && rest[i] === " ") i++;
    if (i >= rest.length) break;
    if (rest[i] === '"') {
      const start = i;
      i++;
      while (i < rest.length) {
        if (rest[i] === "\\" && i + 1 < rest.length) {
          i += 2;
        } else if (rest[i] === '"') {
          i++;
          break;
        } else {
          i++;
        }
      }
      tokens.push(rest.slice(start, i));
    } else {
      const start = i;
      while (i < rest.length && rest[i] !== " ") i++;
      tokens.push(rest.slice(start, i));
    }
  }
  if (tokens.length === 2) {
    return [stripDiffPrefix(tokens[0], "a/"), stripDiffPrefix(tokens[1], "b/")];
  }
  return [null, null];
}

const HUNK_RE = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@(.*)$/;

export function parseUnifiedDiff(patch: string): ParsedDiffFile[] {
  if (!patch.trim()) return [];
  const lines = patch.split(/\r?\n/);
  const files: ParsedDiffFile[] = [];
  let current: ParsedDiffFile | null = null;
  let currentHunk: DiffHunk | null = null;
  let oldLine = 0;
  let newLine = 0;

  const finalizeFile = (): void => {
    if (!current) return;
    current.displayPath = current.newPath ?? current.oldPath ?? "(unknown)";
    files.push(current);
    current = null;
    currentHunk = null;
  };

  for (const line of lines) {
    if (line.startsWith("diff --git ")) {
      finalizeFile();
      const [oldPath, newPath] = parseDiffGitHeader(line);
      current = {
        oldPath,
        newPath,
        displayPath: newPath ?? oldPath ?? "(unknown)",
        hunks: [],
        additions: 0,
        deletions: 0,
        isBinary: false,
      };
      continue;
    }

    if (!current) {
      if (line.startsWith("--- ")) {
        current = {
          oldPath: stripDiffPrefix(line.slice(4), "a/"),
          newPath: null,
          displayPath: "(unknown)",
          hunks: [],
          additions: 0,
          deletions: 0,
          isBinary: false,
        };
      }
      continue;
    }

    if (line.startsWith("--- ") && !currentHunk) {
      current.oldPath = stripDiffPrefix(line.slice(4), "a/");
      continue;
    }
    if (line.startsWith("+++ ") && !currentHunk) {
      current.newPath = stripDiffPrefix(line.slice(4), "b/");
      continue;
    }
    if (line.startsWith("rename from ") && !currentHunk) {
      current.oldPath = unquoteGitPath(line.slice("rename from ".length));
      continue;
    }
    if (line.startsWith("rename to ") && !currentHunk) {
      current.newPath = unquoteGitPath(line.slice("rename to ".length));
      continue;
    }
    if ((line.startsWith("Binary files ") || line === "GIT binary patch") && !currentHunk) {
      current.isBinary = true;
      continue;
    }

    const hunkMatch = HUNK_RE.exec(line);
    if (hunkMatch) {
      oldLine = Number.parseInt(hunkMatch[1], 10);
      const oldCount = hunkMatch[2] ? Number.parseInt(hunkMatch[2], 10) : 1;
      newLine = Number.parseInt(hunkMatch[3], 10);
      const newCount = hunkMatch[4] ? Number.parseInt(hunkMatch[4], 10) : 1;
      currentHunk = {
        header: line,
        oldStart: oldLine,
        oldCount,
        newStart: newLine,
        newCount,
        lines: [],
      };
      current.hunks.push(currentHunk);
      continue;
    }

    if (!currentHunk) continue;
    if (line.startsWith("+")) {
      currentHunk.lines.push({
        kind: "added",
        oldLine: null,
        newLine,
        text: line.slice(1),
      });
      newLine++;
      current.additions++;
    } else if (line.startsWith("-")) {
      currentHunk.lines.push({
        kind: "deleted",
        oldLine,
        newLine: null,
        text: line.slice(1),
      });
      oldLine++;
      current.deletions++;
    } else if (line.startsWith(" ")) {
      currentHunk.lines.push({
        kind: "context",
        oldLine,
        newLine,
        text: line.slice(1),
      });
      oldLine++;
      newLine++;
    } else if (line.startsWith("\\ No newline")) {
      // Metadata marker inside unified diff; skip line numbering
    }
  }

  finalizeFile();
  return files;
}

export function extractFilesFromDiffPage(page: PullRequestDiffResult): CodeFileEntry[] {
  const omitted = new Map<string, { additions: number; deletions: number }>();
  for (const stat of page.omittedFileStats ?? []) {
    omitted.set(stat.path, { additions: stat.additions, deletions: stat.deletions });
  }

  const rows: CodeFileEntry[] = [];
  for (const parsed of parseUnifiedDiff(page.patch)) {
    const path = parsed.newPath ?? parsed.oldPath ?? parsed.displayPath;
    const oldPath = parsed.oldPath ?? path;
    let changeType: ReviewDiffChangeType = "change";
    if (parsed.oldPath === null && parsed.newPath !== null) {
      changeType = "new";
    } else if (parsed.oldPath !== null && parsed.newPath === null) {
      changeType = "deleted";
    } else if (parsed.oldPath !== null && parsed.newPath !== null && parsed.oldPath !== parsed.newPath) {
      changeType = "rename-changed";
    }

    const withheld = omitted.get(path);
    if (withheld) {
      omitted.delete(path);
    }
    rows.push({
      path,
      oldPath,
      changeType,
      additions: withheld ? withheld.additions : parsed.additions,
      deletions: withheld ? withheld.deletions : parsed.deletions,
      hasHostCounts: true,
      patch: withheld ? null : parsed,
    });
  }

  for (const [path, stat] of omitted.entries()) {
    rows.push({
      path,
      oldPath: path,
      changeType: "change",
      additions: stat.additions,
      deletions: stat.deletions,
      hasHostCounts: true,
      patch: null,
    });
  }

  return rows;
}

export function mergeCodeFiles(
  viewedFiles: Array<{ path: string; state: PullRequestFileViewedState }> | null,
  hostFiles: CodeFileEntry[],
  reviewThreadPaths: string[],
): { files: CodeFileEntry[]; viewedMap: Record<string, PullRequestFileViewedState> } {
  const viewedMap: Record<string, PullRequestFileViewedState> = {};
  const orderedPaths: string[] = [];

  if (viewedFiles) {
    for (const file of viewedFiles) {
      orderedPaths.push(file.path);
      viewedMap[file.path] = file.state;
    }
  }

  const byPath = new Map<string, CodeFileEntry>();
  for (const file of hostFiles) {
    orderedPaths.push(file.path);
    if (!byPath.has(file.path)) {
      byPath.set(file.path, file);
    }
  }
  for (const path of reviewThreadPaths) {
    orderedPaths.push(path);
  }

  const seen = new Set<string>();
  const files: CodeFileEntry[] = [];
  for (const path of orderedPaths) {
    if (seen.has(path)) continue;
    seen.add(path);
    const existing = byPath.get(path);
    if (existing) {
      files.push(existing);
    } else {
      files.push({
        path,
        oldPath: path,
        changeType: "change",
        additions: 0,
        deletions: 0,
        hasHostCounts: false,
        patch: null,
      });
    }
  }

  return { files, viewedMap };
}

const MAX_EXACT_DIFF_LINES = 800;

export function buildUnifiedDiffFromContents(
  oldPath: string,
  newPath: string,
  oldContents: string,
  newContents: string,
): ParsedDiffFile {
  const splitLines = (text: string): string[] => {
    if (!text) return [];
    const parts = text.split("\n");
    if (parts.length > 0 && parts[parts.length - 1] === "") {
      parts.pop();
    }
    return parts;
  };

  const oldLines = splitLines(oldContents);
  const newLines = splitLines(newContents);

  // Trim shared prefix & suffix first so large files with localized edits stay fast and exact.
  let prefix = 0;
  const maxPrefix = Math.min(oldLines.length, newLines.length);
  while (prefix < maxPrefix && oldLines[prefix] === newLines[prefix]) {
    prefix++;
  }
  let suffix = 0;
  const maxSuffix = Math.min(oldLines.length - prefix, newLines.length - prefix);
  while (
    suffix < maxSuffix &&
    oldLines[oldLines.length - 1 - suffix] === newLines[newLines.length - 1 - suffix]
  ) {
    suffix++;
  }

  const oldMid = oldLines.slice(prefix, oldLines.length - suffix);
  const newMid = newLines.slice(prefix, newLines.length - suffix);

  if (oldMid.length === 0 && newMid.length === 0) {
    return {
      oldPath,
      newPath,
      displayPath: newPath || oldPath,
      hunks: [],
      additions: 0,
      deletions: 0,
      isBinary: false,
      approximate: false,
    };
  }

  const edits: DiffLine[] = [];
  let approximate = false;

  if (oldMid.length + newMid.length <= MAX_EXACT_DIFF_LINES) {
    // Classic LCS DP over trimmed changed middle.
    const n = oldMid.length;
    const m = newMid.length;
    const dp: Int32Array[] = Array.from({ length: n + 1 }, () => new Int32Array(m + 1));
    for (let i = n - 1; i >= 0; i--) {
      for (let j = m - 1; j >= 0; j--) {
        if (oldMid[i] === newMid[j]) {
          dp[i][j] = dp[i + 1][j + 1] + 1;
        } else {
          dp[i][j] = dp[i + 1][j] >= dp[i][j + 1] ? dp[i + 1][j] : dp[i][j + 1];
        }
      }
    }
    let i = 0;
    let j = 0;
    while (i < n || j < m) {
      if (i < n && j < m && oldMid[i] === newMid[j]) {
        edits.push({
          kind: "context",
          oldLine: prefix + i + 1,
          newLine: prefix + j + 1,
          text: oldMid[i],
        });
        i++;
        j++;
      } else if (i < n && (j === m || dp[i + 1][j] >= dp[i][j + 1])) {
        edits.push({
          kind: "deleted",
          oldLine: prefix + i + 1,
          newLine: null,
          text: oldMid[i],
        });
        i++;
      } else {
        edits.push({
          kind: "added",
          oldLine: null,
          newLine: prefix + j + 1,
          text: newMid[j],
        });
        j++;
      }
    }
  } else {
    approximate = true;
    for (let i = 0; i < oldMid.length; i++) {
      edits.push({
        kind: "deleted",
        oldLine: prefix + i + 1,
        newLine: null,
        text: oldMid[i],
      });
    }
    for (let j = 0; j < newMid.length; j++) {
      edits.push({
        kind: "added",
        oldLine: null,
        newLine: prefix + j + 1,
        text: newMid[j],
      });
    }
  }

  const contextCount = 3;
  const leadingContext: DiffLine[] = [];
  for (let k = Math.max(0, prefix - contextCount); k < prefix; k++) {
    leadingContext.push({
      kind: "context",
      oldLine: k + 1,
      newLine: k + 1,
      text: oldLines[k],
    });
  }
  const trailingContext: DiffLine[] = [];
  const trailingStartOld = oldLines.length - suffix;
  const trailingStartNew = newLines.length - suffix;
  for (let k = 0; k < Math.min(contextCount, suffix); k++) {
    trailingContext.push({
      kind: "context",
      oldLine: trailingStartOld + k + 1,
      newLine: trailingStartNew + k + 1,
      text: oldLines[trailingStartOld + k],
    });
  }

  const allLines = [...leadingContext, ...edits, ...trailingContext];
  let additions = 0;
  let deletions = 0;
  for (const line of allLines) {
    if (line.kind === "added") additions++;
    else if (line.kind === "deleted") deletions++;
  }

  const oldStart = Math.max(1, prefix - leadingContext.length + 1);
  const newStart = Math.max(1, prefix - leadingContext.length + 1);
  const oldCount = leadingContext.length + oldMid.length + trailingContext.length;
  const newCount = leadingContext.length + newMid.length + trailingContext.length;

  return {
    oldPath,
    newPath,
    displayPath: newPath || oldPath,
    hunks: [
      {
        header: `@@ -${oldStart},${oldCount} +${newStart},${newCount} @@`,
        oldStart,
        oldCount,
        newStart,
        newCount,
        lines: allLines,
      },
    ],
    additions,
    deletions,
    isBinary: false,
    approximate,
  };
}
