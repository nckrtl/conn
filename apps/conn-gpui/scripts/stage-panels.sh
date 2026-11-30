#!/usr/bin/env bash
# Builds every web panel in apps/panels/bundled-panels.txt and stages it at <dest>/<manifest id>
# (conn-panel.json plus dist/). Each panel builds with the Bun its package.json pins, from its
# frozen lockfile. <dest> is replaced only after every panel builds, so a failed build leaves the
# previous panels in place.
#
#   scripts/stage-panels.sh <dest>    # e.g. "Conn GPUI.app/Contents/Resources/panels"
#
# Set CONN_BUN to a Bun binary when `bun` on PATH is not the pinned version.
set -euo pipefail
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
LIST="$REPO_ROOT/apps/panels/bundled-panels.txt"
DEST="${1:?usage: stage-panels.sh <dest>}"
DEST="${DEST%/}"
BUN_BIN="${CONN_BUN:-bun}"

die() {
  echo "stage-panels: $*" >&2
  exit 1
}

[[ -f "$LIST" ]] || die "missing panel list $LIST"
mkdir -p "$(dirname "$DEST")"
STAGING="$(mktemp -d "$(dirname "$DEST")/.panels-staging.XXXXXX")"
trap 'rm -rf "$STAGING"' EXIT

json_field() {
  "$BUN_BIN" -e 'const v = JSON.parse(require("fs").readFileSync(process.argv.at(-2), "utf8"))[process.argv.at(-1)]; console.log(typeof v === "string" ? v : "")' "$1" "$2"
}

while IFS= read -r line || [[ -n "$line" ]]; do
  folder="${line%%#*}"
  folder="$(echo "$folder" | xargs)"
  [[ -n "$folder" ]] || continue
  src="$REPO_ROOT/$folder"
  [[ -f "$src/package.json" && -f "$src/conn-panel.json" ]] \
    || die "$folder needs package.json and conn-panel.json"

  pinned="$(sed -n 's/.*"packageManager": *"bun@\([^"]*\)".*/\1/p' "$src/package.json")"
  found="$("$BUN_BIN" --version 2>/dev/null || true)"
  if [[ -z "$pinned" || "$found" != "$pinned" ]]; then
    die "$folder needs bun ${pinned:-<unpinned>} (found ${found:-none}); set CONN_BUN"
  fi
  (cd "$src" && "$BUN_BIN" install --frozen-lockfile && "$BUN_BIN" run build) \
    || die "failed to build $folder"

  id="$(json_field "$src/conn-panel.json" id)"
  [[ "$id" =~ ^[a-z0-9][a-z0-9-]{0,47}$ ]] || die "$folder/conn-panel.json has an invalid id '$id'"
  [[ ! -e "$STAGING/$id" ]] || die "$folder repeats panel id '$id'"
  entry="$(json_field "$src/conn-panel.json" entry)"
  [[ "$entry" == dist/* && "$entry" != *..* && -f "$src/$entry" ]] \
    || die "$folder built no entry '$entry' under dist/"

  mkdir "$STAGING/$id"
  cp "$src/conn-panel.json" "$STAGING/$id/conn-panel.json"
  cp -R "$src/dist" "$STAGING/$id/dist"
done < "$LIST"

if [[ -e "$DEST" ]]; then
  mv "$DEST" "$STAGING/.previous"
fi
mv "$STAGING" "$DEST"
rm -rf "$DEST/.previous"
trap - EXIT
