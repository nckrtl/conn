// Creates a new Conn web panel from this starter:
//   bun apps/panels/starter/scripts/create.ts <folder> [--id my-panel] [--name "My Panel"]
// Copies the starter, its SDK (src/sdk) and lockfile into <folder>, renames it, and writes
// conn-panel.json. It needs no network; run `bun install --frozen-lockfile` in the new folder.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeUtil from "node:util";

const STARTER_ID = "starter-panel";
const STARTER_NAME = "Starter Panel";
const RENAMED_FILES = [
  "package.json",
  "bun.lock",
  "index.html",
  "conn-panel.json",
  "README.md",
  "src/panel.ts",
  "src/App.tsx",
];
const SKIPPED = new Set(["node_modules", "dist", "scripts/create.ts"]);

const { values, positionals } = NodeUtil.parseArgs({
  args: Bun.argv.slice(2),
  options: { id: { type: "string" }, name: { type: "string" } },
  allowPositionals: true,
});
const [folder] = positionals;
if (!folder) {
  console.error('Usage: bun create.ts <folder> [--id my-panel] [--name "My Panel"]');
  process.exit(1);
}

const target = NodePath.resolve(folder);
const id =
  values.id ??
  NodePath.basename(target)
    .toLowerCase()
    .replace(/[^a-z0-9-]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 48);
const name =
  values.name ?? id.replace(/-+/g, " ").replace(/\b[a-z]/g, (letter) => letter.toUpperCase());

if (!/^[a-z0-9][a-z0-9-]{0,47}$/.test(id)) {
  console.error(`"${id}" is not a valid panel id. Pass --id matching ^[a-z0-9][a-z0-9-]{0,47}$.`);
  process.exit(1);
}
if (NodeFS.existsSync(target) && NodeFS.readdirSync(target).length > 0) {
  console.error(`${target} already exists and is not empty.`);
  process.exit(1);
}

const starter = NodePath.resolve(import.meta.dir, "..");
NodeFS.cpSync(starter, target, {
  recursive: true,
  filter: (source) => !SKIPPED.has(NodePath.relative(starter, source)),
});

for (const file of RENAMED_FILES) {
  const path = NodePath.join(target, file);
  const text = NodeFS.readFileSync(path, "utf8")
    .replaceAll(STARTER_ID, id)
    .replaceAll(STARTER_NAME, name);
  NodeFS.writeFileSync(path, text);
}

const manifest = Bun.spawnSync(["bun", "scripts/manifest.ts", "--check"], {
  cwd: target,
  stdio: ["ignore", "inherit", "inherit"],
});
if (manifest.exitCode !== 0) process.exit(manifest.exitCode ?? 1);

console.log(`
Created ${name} (${id}) in ${target}

  cd ${NodePath.relative(process.cwd(), target) || "."}
  bun install --frozen-lockfile
  bun run dev        # standalone at http://127.0.0.1:5190
  bun run verify     # typecheck, tests, build, browser test

Install it in Conn by placing or linking the folder at ~/.conn/panels/${id} and running bun run build.
`);
