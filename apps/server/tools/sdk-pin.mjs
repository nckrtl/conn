#!/usr/bin/env node
// The Claude Agent SDK version (AGENTS.md: the same SDK version as the T3 server). T3 pins a
// range in apps/server/package.json; its pnpm lockfile holds the version it runs. Fails when
// helpers/sdk-host pins another. An audit tool (tools/audit.sh); reads no node_modules.
//
//   node tools/sdk-pin.mjs
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

import { t3Root, repoRoot } from "./t3.mjs";

const read = (root, rel) => NodeFS.readFileSync(NodePath.join(root, rel), "utf8");
const t3 = [
  ...new Set(
    [
      ...read(t3Root(), "pnpm-lock.yaml").matchAll(
        /\n {2}'?@anthropic-ai\/claude-agent-sdk@([0-9][^':(]*)'?:/g,
      ),
    ].map((m) => m[1]),
  ),
];
const hostLock = JSON.parse(read(repoRoot, "helpers/sdk-host/package-lock.json"));
const ours = [
  JSON.parse(read(repoRoot, "helpers/sdk-host/package.json")).dependencies?.[
    "@anthropic-ai/claude-agent-sdk"
  ],
  hostLock.packages?.["node_modules/@anthropic-ai/claude-agent-sdk"]?.version,
];
if (t3.length !== 1) {
  console.log(`FAIL one claude-agent-sdk version in pnpm-lock.yaml, found ${t3.join(", ")}`);
  process.exitCode = 1;
} else if (ours[0] !== t3[0] || ours[1] !== t3[0]) {
  console.log(`FAIL helpers/sdk-host pins ${ours.join(" / ")}; the T3 server locks ${t3[0]}`);
  process.exitCode = 1;
} else {
  console.log(`ok   helpers/sdk-host claude-agent-sdk ${t3[0]} = the T3 server's locked version`);
}

// The Grok Build SDK (`@cursor/sdk`), which T3 locks with its patch, and the patch itself.
const t3Cursor = [
  ...new Set(
    [...read(t3Root(), "pnpm-lock.yaml").matchAll(/\n {2}'?@cursor\/sdk@([0-9][^':(]*)'?:/g)].map((m) => m[1]),
  ),
];
const oursCursor = [
  JSON.parse(read(repoRoot, "helpers/sdk-host/package.json")).dependencies?.["@cursor/sdk"],
  hostLock.packages?.["node_modules/@cursor/sdk"]?.version,
];
if (t3Cursor.length !== 1) {
  console.log(`FAIL one @cursor/sdk version in pnpm-lock.yaml, found ${t3Cursor.join(", ")}`);
  process.exitCode = 1;
} else if (oursCursor[0] !== t3Cursor[0] || oursCursor[1] !== t3Cursor[0]) {
  console.log(`FAIL helpers/sdk-host pins @cursor/sdk ${oursCursor.join(" / ")}; the T3 server locks ${t3Cursor[0]}`);
  process.exitCode = 1;
} else {
  const patch = `patches/@cursor__sdk@${t3Cursor[0]}.patch`;
  const same = (() => {
    try {
      return read(t3Root(), patch) === read(repoRoot, `helpers/sdk-host/${patch}`);
    } catch {
      return false;
    }
  })();
  console.log(
    same
      ? `ok   helpers/sdk-host @cursor/sdk ${t3Cursor[0]} and its patch = the T3 server's`
      : `FAIL helpers/sdk-host/${patch} differs from T3's (or is missing)`,
  );
  if (!same) process.exitCode = 1;
}
