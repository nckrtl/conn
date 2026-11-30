#!/usr/bin/env bash
# Builds every web panel in apps/panels/bundled-panels.txt and stages it at <dest>/<manifest id>
# (conn-panel.json plus dist/). Each panel builds with the Bun its package.json pins, from its
# bun.lock (frozen). `--publish` copies an already staged tree into an app bundle. Either way <dest>
# is swapped in whole: a failed or interrupted run leaves the previous <dest> in place.
#
#   scripts/stage-panels.sh <dest>                   # build into a cache, e.g. target/debug/bundled-panels
#   scripts/stage-panels.sh --publish <src> <dest>   # e.g. into "Conn GPUI.app/Contents/Resources/panels"
#
# Set CONN_BUN to a Bun binary when `bun` on PATH is not the pinned version.
set -euo pipefail
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
LIST="$REPO_ROOT/apps/panels/bundled-panels.txt"
BUN_BIN="${CONN_BUN:-bun}"

die() {
  echo "stage-panels: $*" >&2
  exit 1
}

PUBLISH_SRC=""
if [[ "${1:-}" == "--publish" ]]; then
  PUBLISH_SRC="${2:?usage: stage-panels.sh --publish <src> <dest>}"
  shift 2
fi
DEST="${1:?usage: stage-panels.sh [--publish <src>] <dest>}"
DEST="${DEST%/}"
STAGING=""
BACKUP=""

# Puts the previous tree back if the swap did not finish, then drops the leftovers.
cleanup() {
  if [[ -n "$BACKUP" && -e "$BACKUP" && ! -e "$DEST" ]]; then
    mv "$BACKUP" "$DEST" || {
      echo "stage-panels: could not restore $DEST; the previous panels are at $BACKUP" >&2
      BACKUP=""
    }
  fi
  if [[ -n "$BACKUP" && -e "$BACKUP" && -e "$DEST" ]]; then
    rm -rf "$BACKUP"
  fi
  if [[ -n "$STAGING" ]]; then
    rm -rf "$STAGING"
  fi
}
trap cleanup EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
trap 'exit 129' HUP

mkdir -p "$(dirname "$DEST")"
STAGING="$(mktemp -d "$(dirname "$DEST")/.panels-staging.XXXXXX")"

# Swaps the finished $STAGING in for $DEST, readable by every account (the app may run as another).
publish() {
  chmod -R u+rwX,go+rX,go-w "$STAGING"
  if [[ -e "$DEST" || -L "$DEST" ]]; then
    BACKUP="$(dirname "$DEST")/.panels-previous.$$"
    rm -rf "$BACKUP"
    mv "$DEST" "$BACKUP" || die "could not move the previous $DEST aside"
  fi
  mv "$STAGING" "$DEST" || die "could not publish $DEST"
  STAGING=""
}

# Reads conn-panel.json the way conn-app's add-on loader does and prints `<id>\n<entry>`, the entry
# trimmed and normalized. Only dist/ is staged, so the entry must live there.
read_manifest() {
  "$BUN_BIN" -e '
    const fail = (m) => { console.error(m); process.exit(1); };
    let m;
    try { m = JSON.parse(require("fs").readFileSync(process.argv.at(-1), "utf8")); }
    catch (e) { fail(`invalid JSON: ${e.message}`); }
    if (typeof m?.id !== "string" || !/^[a-z0-9][a-z0-9-]{0,47}$/.test(m.id))
      fail(`invalid id ${JSON.stringify(m?.id)}`);
    const raw = typeof m.entry === "string" ? m.entry.trim() : "";
    if (!raw) fail("no entry");
    if (/[\u0000-\u001f\\]/.test(raw) || raw.startsWith("/")) fail(`illegal entry ${JSON.stringify(raw)}`);
    const parts = raw.split("/").filter((p) => p !== "" && p !== ".");
    if (parts.includes("..")) fail(`entry ${JSON.stringify(raw)} leaves the panel folder`);
    if (parts[0] !== "dist" || parts.length < 2) fail(`entry ${JSON.stringify(raw)} is not under dist/`);
    console.log(`${m.id}\n${parts.join("/")}`);
  ' "$1" < /dev/null
}

# The entry must resolve to a regular file inside the staged panel, symlinks included.
check_entry() {
  local root="$1" entry="$2" real_root real_entry
  real_root="$(cd -P "$root" && pwd)"
  real_entry="$(realpath "$root/$entry" 2>/dev/null)" || return 1
  [[ "$real_entry" == "$real_root/"* && -f "$real_entry" ]]
}

if [[ -n "$PUBLISH_SRC" ]]; then
  [[ -d "$PUBLISH_SRC" && -r "$PUBLISH_SRC" && -x "$PUBLISH_SRC" ]] \
    || die "no staged panels to publish at $PUBLISH_SRC"
  cp -R "$PUBLISH_SRC/." "$STAGING/" || die "could not copy $PUBLISH_SRC"
  publish
  exit 0
fi

[[ -f "$LIST" ]] || die "missing panel list $LIST"
# The list reads on its own descriptor, and builds get no stdin, so no build eats later lines.
exec 3< "$LIST"
while IFS= read -r line <&3 || [[ -n "$line" ]]; do
  folder="${line%%#*}"
  folder="$(echo "$folder" | xargs)"
  [[ -n "$folder" ]] || continue
  src="$REPO_ROOT/$folder"
  [[ -f "$src/package.json" && -f "$src/conn-panel.json" ]] \
    || die "$folder needs package.json and conn-panel.json"
  [[ -f "$src/bun.lock" ]] || die "$folder has no bun.lock"

  pinned="$(sed -n 's/.*"packageManager": *"bun@\([^"]*\)".*/\1/p' "$src/package.json")"
  found="$("$BUN_BIN" --version 2> /dev/null < /dev/null || true)"
  if [[ -z "$pinned" || "$found" != "$pinned" ]]; then
    die "$folder needs bun ${pinned:-<unpinned>} (found ${found:-none}); set CONN_BUN"
  fi
  manifest="$(read_manifest "$src/conn-panel.json")" || die "$folder/conn-panel.json is not a valid panel manifest"
  id="${manifest%%$'\n'*}"
  entry="${manifest#*$'\n'}"
  [[ ! -e "$STAGING/$id" ]] || die "$folder repeats panel id '$id'"

  (cd "$src" && "$BUN_BIN" install --frozen-lockfile && "$BUN_BIN" run build) < /dev/null \
    || die "failed to build $folder"

  mkdir "$STAGING/$id"
  cp "$src/conn-panel.json" "$STAGING/$id/conn-panel.json"
  cp -R "$src/dist" "$STAGING/$id/dist"
  check_entry "$STAGING/$id" "$entry" || die "$folder built no entry '$entry' inside its staged panel"
done
exec 3<&-

publish
