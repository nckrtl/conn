#!/usr/bin/env node
// Finishes the SDK host's install for the Grok Build SDK (`@cursor/sdk`), after `npm ci`:
//
// 1. Installs the SDK's platform package for this machine (`@cursor/sdk-<platform>-<arch>`: the
//    sandbox helper, ripgrep and the tree-sitter natives its local tools need). `.npmrc` omits
//    optional packages, so the Claude SDK's 340 MB `claude` binaries stay out; this package is
//    the one optional package the host needs. Its version, tarball and integrity come from
//    package-lock.json, and the tarball must match that integrity.
// 2. Applies T3's patch to the SDK (`patches/@cursor__sdk@1.5.5.patch`, copied unchanged from
//    T3's `patches/`): the startup-phase and background-shell hooks and the parent-folder rules.
//
// Usage: node prepare-cursor.mjs   (in helpers/sdk-host, after `npm ci`; runs no install script)
// Idempotent: a second run changes nothing.
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import { fileURLToPath } from "node:url";

const here = NodePath.dirname(fileURLToPath(import.meta.url));
const SDK = "@cursor/sdk";
const PATCH = "patches/@cursor__sdk@1.5.5.patch";
/** Marks an SDK folder this script patched, so a rerun leaves it alone. */
const PATCHED_MARK = ".conn-patched";

function fail(message) {
  console.error(`prepare-cursor: ${message}`);
  process.exit(1);
}

function run(program, args, options = {}) {
  const result = NodeChildProcess.spawnSync(program, args, { encoding: "utf8", ...options });
  if (result.error) fail(`${program}: ${result.error.message}`);
  if (result.status !== 0) fail(`${program} ${args.join(" ")} exited with ${result.status}: ${result.stderr}`);
  return result.stdout;
}

const lock = JSON.parse(NodeFS.readFileSync(NodePath.join(here, "package-lock.json"), "utf8"));
const sdkEntry = lock.packages?.[`node_modules/${SDK}`];
if (sdkEntry === undefined) fail(`package-lock.json has no ${SDK}`);
const sdkDir = NodePath.join(here, "node_modules", SDK);
if (!NodeFS.existsSync(NodePath.join(sdkDir, "package.json"))) fail(`run npm ci first: ${sdkDir} is missing`);

// ---- 1. the platform package ----
const platformName = `${SDK}-${process.platform}-${process.arch}`;
const platformEntry = lock.packages?.[`node_modules/${platformName}`];
const platformDir = NodePath.join(here, "node_modules", platformName);
if (platformEntry === undefined) {
  console.log(`prepare-cursor: ${SDK} has no platform package for ${process.platform}-${process.arch}`);
} else if (
  NodeFS.existsSync(NodePath.join(platformDir, "package.json")) &&
  JSON.parse(NodeFS.readFileSync(NodePath.join(platformDir, "package.json"), "utf8")).version === platformEntry.version
) {
  console.log(`prepare-cursor: ${platformName}@${platformEntry.version} is installed`);
} else {
  const [algorithm, expected] = String(platformEntry.integrity).split("-");
  if (algorithm !== "sha512" || !expected) fail(`no sha512 integrity for ${platformName} in package-lock.json`);
  const work = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "conn-cursor-platform-"));
  try {
    // `npm pack` fetches the exact tarball through npm's own registry settings and proxy.
    const packed = run("npm", ["pack", `${platformName}@${platformEntry.version}`, "--json", "--ignore-scripts", "--pack-destination", work], {
      cwd: work,
    });
    const filename = JSON.parse(packed)?.[0]?.filename;
    if (typeof filename !== "string") fail(`npm pack printed no file name: ${packed}`);
    const tarball = NodePath.join(work, NodePath.basename(filename));
    const actual = NodeCrypto.createHash("sha512").update(NodeFS.readFileSync(tarball)).digest("base64");
    if (actual !== expected) fail(`${platformName} does not match the integrity in package-lock.json`);
    NodeFS.rmSync(platformDir, { recursive: true, force: true });
    NodeFS.mkdirSync(platformDir, { recursive: true });
    run("tar", ["-xzf", tarball, "-C", platformDir, "--strip-components=1"]);
    console.log(`prepare-cursor: installed ${platformName}@${platformEntry.version}`);
  } finally {
    NodeFS.rmSync(work, { recursive: true, force: true });
  }
}

// ---- 2. T3's patch ----
if (NodeFS.existsSync(NodePath.join(sdkDir, PATCHED_MARK))) {
  console.log(`prepare-cursor: ${SDK} is patched`);
} else {
  run("patch", ["-p1", "-N", "-s", "-d", sdkDir, "-i", NodePath.join(here, PATCH)]);
  NodeFS.writeFileSync(NodePath.join(sdkDir, PATCHED_MARK), `${PATCH}\n`);
  console.log(`prepare-cursor: applied ${PATCH}`);
}
