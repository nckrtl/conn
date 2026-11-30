#!/usr/bin/env bash
# Checks stage-panels.sh, the one routine that builds the bundled web panels for bundle-app.sh and
# dev-hot.sh. Fixture cases run with a stub `bun` (node answers its `-e` JSON reads); the DX case
# runs dev-hot.sh with stub `dx`, `cargo` and real codesign. When the pinned Bun is installed, it
# also builds and stages the real apps/panels list. Runs on Linux.
set -euo pipefail
SCRIPTS="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SCRIPTS/../../.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

FAILURES=0
fail() {
  echo "FAIL: $*" >&2
  FAILURES=$((FAILURES + 1))
}

# Writes a fixture panel at <root>/apps/panels/<folder> with manifest id <id> pinning bun <version>.
panel() {
  local root="$1" folder="$2" id="$3" version="${4:-1.4.3}"
  mkdir -p "$root/apps/panels/$folder"
  printf '{ "name": "%s", "private": true, "packageManager": "bun@%s" }\n' "$folder" "$version" \
    > "$root/apps/panels/$folder/package.json"
  printf '{ "id": "%s", "name": "%s", "entry": "dist/index.html" }\n' "$id" "$folder" \
    > "$root/apps/panels/$folder/conn-panel.json"
}

# Scratch repo with the scripts, a stub bun and a panel list of the given folders.
setup() {
  local root="$WORK/$1"
  shift
  mkdir -p "$root/apps/conn-gpui/scripts/dx-codesign" "$root/stubs" "$root/apps/panels"
  cp "$SCRIPTS/stage-panels.sh" "$SCRIPTS/dev-hot.sh" "$root/apps/conn-gpui/scripts/"
  cp "$SCRIPTS/dx-codesign/codesign" "$root/apps/conn-gpui/scripts/dx-codesign/codesign"
  {
    echo "# fixture list"
    echo
    for folder in "$@"; do echo "apps/panels/$folder  # one panel"; done
  } > "$root/apps/panels/bundled-panels.txt"
  # Stub bun: version 1.4.3, logs cwd and args; `run build` writes dist/ unless FAIL_BUILD exists.
  cat > "$root/stubs/bun" <<'STUB'
#!/usr/bin/env bash
if [[ "$1" == "--version" ]]; then echo 1.4.3; exit 0; fi
if [[ "$1" == "-e" ]]; then exec node "$@"; fi
echo "$PWD|$*" >> "$STUB_BUN_LOG"
if [[ "$*" == "run build" ]]; then
  [[ -e FAIL_BUILD ]] && exit 1
  [[ -e NO_ENTRY ]] && { mkdir -p dist; exit 0; }
  mkdir -p dist/assets
  printf '<!doctype html>' > dist/index.html
  printf '' > dist/assets/index.js
fi
STUB
  chmod +x "$root/stubs/bun"
  echo "$root"
}

stage() {
  local root="$1" dest="$2"
  env -u CONN_BUN PATH="$root/stubs:$PATH" STUB_BUN_LOG="$root/bun.log" \
    "$root/apps/conn-gpui/scripts/stage-panels.sh" "$dest" > "$root/out.log" 2>&1
}

# An existing staged dir that a failed run must leave exactly as it was.
seed_previous() {
  mkdir -p "$1/old-panel"
  echo keep > "$1/old-panel/marker"
}

expect_untouched() {
  local name="$1" root="$2" dest="$3" message="$4"
  if stage "$root" "$dest"; then
    fail "$name: stage-panels.sh succeeded"
  elif ! grep -q "$message" "$root/out.log"; then
    fail "$name: expected '$message', got: $(cat "$root/out.log")"
  fi
  [[ "$(cat "$dest/old-panel/marker" 2>/dev/null)" == keep && "$(ls "$dest")" == old-panel ]] \
    || fail "$name: the previous panels changed: $(ls "$dest")"
  if compgen -G "$(dirname "$dest")/.panels-staging.*" > /dev/null; then
    fail "$name: left a staging directory behind"
  fi
}

# Every listed panel lands at <dest>/<manifest id>; a stale panel disappears.
root="$(setup stages alpha beta)"
panel "$root" alpha alpha-panel
panel "$root" beta beta
dest="$root/App.app/Contents/Resources/panels"
seed_previous "$dest"
if ! stage "$root" "$dest"; then
  fail "stages: stage-panels.sh failed: $(cat "$root/out.log")"
else
  for pair in alpha:alpha-panel beta:beta; do
    folder="${pair%%:*}" id="${pair#*:}"
    cmp -s "$dest/$id/conn-panel.json" "$root/apps/panels/$folder/conn-panel.json" \
      || fail "stages: $folder manifest not at $dest/$id"
    [[ -f "$dest/$id/dist/index.html" && -f "$dest/$id/dist/assets/index.js" ]] \
      || fail "stages: $folder dist not at $dest/$id/dist"
  done
  [[ "$(ls -A "$dest" | sort | xargs)" == "alpha-panel beta" ]] \
    || fail "stages: expected only alpha-panel and beta, got: $(ls -A "$dest" | xargs)"
  want="$root/apps/panels/alpha|install --frozen-lockfile
$root/apps/panels/alpha|run build
$root/apps/panels/beta|install --frozen-lockfile
$root/apps/panels/beta|run build"
  [[ "$(cat "$root/bun.log")" == "$want" ]] \
    || fail "stages: expected frozen install + build per panel, got: $(cat "$root/bun.log")"
fi

# Any failing panel stops the run and leaves the previous panels in place.
root="$(setup wrong-bun alpha beta)"
panel "$root" alpha alpha
panel "$root" beta beta 1.0.0
seed_previous "$root/panels"
expect_untouched wrong-bun "$root" "$root/panels" "apps/panels/beta needs bun 1.0.0 (found 1.4.3)"

root="$(setup unpinned alpha)"
panel "$root" alpha alpha
printf '{ "name": "alpha" }\n' > "$root/apps/panels/alpha/package.json"
seed_previous "$root/panels"
expect_untouched unpinned "$root" "$root/panels" "needs bun <unpinned>"

root="$(setup build-fails alpha beta)"
panel "$root" alpha alpha
panel "$root" beta beta
touch "$root/apps/panels/beta/FAIL_BUILD"
seed_previous "$root/panels"
expect_untouched build-fails "$root" "$root/panels" "failed to build apps/panels/beta"

root="$(setup no-entry alpha)"
panel "$root" alpha alpha
touch "$root/apps/panels/alpha/NO_ENTRY"
seed_previous "$root/panels"
expect_untouched no-entry "$root" "$root/panels" "built no entry 'dist/index.html'"

root="$(setup bad-id alpha)"
panel "$root" alpha "../Escape"
seed_previous "$root/panels"
expect_untouched bad-id "$root" "$root/panels" "invalid id '../Escape'"

root="$(setup duplicate-id alpha beta)"
panel "$root" alpha same
panel "$root" beta same
seed_previous "$root/panels"
expect_untouched duplicate-id "$root" "$root/panels" "repeats panel id 'same'"

# DX: dev-hot.sh stages once before `dx serve`; the codesign wrapper copies the panels into each
# rebuilt bundle before it signs, and a rebuild never runs Bun again.
dx_setup() {
  local root
  root="$(setup "$1" alpha)"
  panel "$root" alpha alpha
  # Stub dx: `serve` builds the bundle twice (start, then a full rebuild that wipes Resources) and
  # has `codesign` (the wrapper, first on PATH) sign it each time, as dx does before launching.
  cat > "$root/stubs/dx" <<'STUB'
#!/usr/bin/env bash
if [[ "$1" == "--version" ]]; then echo "dioxus 0.7.10"; exit 0; fi
echo "serve" >> "$STUB_DX_LOG"
bundle="$CONN_DX_SIGN_BUNDLE"
for _ in 1 2; do
  rm -rf "$bundle/Contents/Resources"
  mkdir -p "$bundle/Contents/MacOS"
  printf '#!/bin/sh\n' > "$bundle/Contents/MacOS/conn-app"
  codesign --force --sign "$CONN_DX_SIGN_IDENTITY" "$bundle" || exit 1
done
STUB
  # Stub real codesign: records each target and whether the panel was sealed in at signing time.
  cat > "$root/stubs/real-codesign" <<'STUB'
#!/usr/bin/env bash
target="${@: -1}"
state=binary
if [[ -d "$target" ]]; then
  state=missing
  [[ -f "$target/Contents/Resources/panels/alpha/dist/index.html" ]] && state=staged
fi
echo "$(basename "$target")|$state" >> "$STUB_SIGN_LOG"
STUB
  printf '#!/bin/sh\nexit 0\n' > "$root/stubs/cargo"
  chmod +x "$root/stubs/"*
  mkdir -p "$root/Applications"
  echo "$root"
}

dev_hot() {
  local root="$1"
  env -u CONN_BUN -u CONN_DX_PANELS PATH="$root/stubs:$PATH" STUB_BUN_LOG="$root/bun.log" \
    STUB_DX_LOG="$root/dx.log" STUB_SIGN_LOG="$root/sign.log" DX_BIN="$root/stubs/dx" \
    CONN_DX_REAL_CODESIGN="$root/stubs/real-codesign" CONN_DEV_SIGNING_IDENTITY=TESTID \
    CONN_DEV_APP_INSTALL_PATH="$root/Applications/Conn.app" \
    "$root/apps/conn-gpui/scripts/dev-hot.sh" --live < /dev/null > "$root/out.log" 2>&1
}

root="$(dx_setup dx)"
if ! dev_hot "$root"; then
  fail "dx: dev-hot.sh failed: $(cat "$root/out.log")"
else
  installed="$root/Applications/Conn.app/Contents/Resources/panels/alpha"
  cmp -s "$installed/conn-panel.json" "$root/apps/panels/alpha/conn-panel.json" \
    || fail "dx: panel manifest not in the installed dev app"
  [[ "$(grep -c 'run build' "$root/bun.log")" == 1 ]] \
    || fail "dx: expected one panel build for two dx builds, got: $(cat "$root/bun.log")"
  want="conn-app|binary
Conn.app|staged
conn-app|binary
Conn.app|staged"
  [[ "$(cat "$root/sign.log")" == "$want" ]] \
    || fail "dx: expected both builds signed with the panel staged, got: $(cat "$root/sign.log")"
fi

root="$(dx_setup dx-build-fails)"
touch "$root/apps/panels/alpha/FAIL_BUILD"
mkdir -p "$root/Applications/Conn.app/Contents/Resources/panels/alpha"
echo keep > "$root/Applications/Conn.app/Contents/Resources/panels/alpha/marker"
if dev_hot "$root"; then
  fail "dx-build-fails: dev-hot.sh succeeded with a failing panel build"
elif [[ -s "$root/dx.log" || -s "$root/sign.log" ]]; then
  fail "dx-build-fails: dx serve or codesign ran after the panel build failed"
elif [[ "$(cat "$root/Applications/Conn.app/Contents/Resources/panels/alpha/marker")" != keep ]]; then
  fail "dx-build-fails: the installed dev app changed"
fi

# Real Bun: build the real list with the real panels when the pinned Bun is installed.
pinned="$(sed -n 's/.*"packageManager": *"bun@\([^"]*\)".*/\1/p' "$REPO/apps/panels/api/package.json")"
if [[ "$("${CONN_BUN:-bun}" --version 2>/dev/null || true)" == "$pinned" ]]; then
  dest="$WORK/real/Conn GPUI.app/Contents/Resources/panels"
  if ! "$SCRIPTS/stage-panels.sh" "$dest" > "$WORK/real.log" 2>&1; then
    fail "real: stage-panels.sh failed: $(tail -20 "$WORK/real.log")"
  else
    cmp -s "$dest/api-addon/conn-panel.json" "$REPO/apps/panels/api/conn-panel.json" \
      || fail "real: API Client manifest not staged at api-addon"
    grep -q '\./assets/' "$dest/api-addon/dist/index.html" 2>/dev/null \
      || fail "real: API Client dist/index.html missing or not relative to the panel"
    echo "real bun $pinned: staged $(ls "$dest" | xargs)"
  fi
else
  echo "SKIP real: bun $pinned not installed (set CONN_BUN)"
fi

if [[ "$FAILURES" -gt 0 ]]; then
  echo "$FAILURES stage-panels.sh check(s) failed" >&2
  exit 1
fi
echo "stage-panels.sh checks passed"
