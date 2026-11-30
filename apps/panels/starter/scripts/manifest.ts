// Writes conn-panel.json from src/panel.ts. `--check` fails instead when the file is stale.
import { panel } from "../src/panel";
import { validateManifest } from "../src/sdk/panel";

const path = new URL("../conn-panel.json", import.meta.url);
const expected = `${JSON.stringify(panel.manifest, null, 2)}\n`;
const problems = validateManifest(panel.manifest);
if (problems.length > 0) {
  console.error(`conn-panel.json would be invalid:\n- ${problems.join("\n- ")}`);
  process.exit(1);
}

const file = Bun.file(path);
const current = (await file.exists()) ? await file.text() : null;
if (process.argv.includes("--check")) {
  if (current !== expected) {
    console.error("conn-panel.json is out of date with src/panel.ts. Run `bun run manifest`.");
    process.exit(1);
  }
} else if (current !== expected) {
  await Bun.write(path, expected);
  console.log("Wrote conn-panel.json");
}
