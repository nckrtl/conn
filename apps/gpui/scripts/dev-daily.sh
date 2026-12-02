#!/usr/bin/env bash
# Builds Nick's daily Conn with the `dev-daily` Cargo profile and installs it as a real, signed
# `/Applications/Conn.app`. Use it for everyday work; use `scripts/dev-hot.sh` only while
# hot-patching UI (see docs/dev-loop.md for how the two share the app and how the supervisor
# switches).
#
#   scripts/dev-daily.sh          # build, stage, sign, install; prints the bundle path
#   scripts/dev-daily.sh --run    # the same, then runs the app in the foreground (supervisor)
#
# Why not `dev-hot.sh` every day:
# - `dx` builds into `target/dx/.../ConnApp.app`, a symlink to `/Applications/Conn.app`, and
#   starts the app through that link. macOS then fails `sandbox_extension_issue_file_to_process`
#   and Chromium's helper check fails with -67030 (`errSecCSInfoPlistFailed`). This script
#   installs a real folder and runs the binary from its real path.
# - The `dev` profile's opt-level 0 gives conn-app a `__eh_frame` over 16 MiB, past what Apple's
#   arm64 unwinder can address, so `catch_unwind` fails. `dev-daily` stays under it; the build
#   stops here if it ever does not.
#
# The bundle matches the one `dev-hot.sh` installs: name `Conn`, id `com.nckrtl.conn.dev`,
# `icon.icns`, the web panels in `Contents/Resources/panels`, signed with the Developer ID of
# team `9SVJ4SYB9B` without hardened runtime (CEF loads on demand). It also carries
# `conn-browser-panel` beside the app binary, so the app needs no checkout to find it. CEF and
# its helper apps are not bundled: the app installs them under Application Support on first use.
#
# Everything is built, signed and verified in a staging folder beside the destination, then
# exchanged with it in one atomic rename. A failed run leaves the installed app as it was. A
# running app keeps running the old binary, but its old bundle folder is gone; restart it.
#
# Environment:
#   CONN_APP_DEST             bundle to install (default /Applications/Conn.app). Point it at a
#                             scratch path such as /tmp/ConnDailyTest.app to try the script.
#   CONN_DEV_SIGNING_IDENTITY signing identity; `-` signs ad hoc. Default: the team's Developer ID.
#   CONN_DEV_ENTITLEMENTS     entitlements file to sign with (default: none, as dev-hot.sh).
#   CONN_BUNDLE_ID, CONN_APPLE_TEAM_ID, CONN_BUN, CONN_GPUI_EXTRA_FEATURES, CARGO_TARGET_DIR
#                             as in dev-hot.sh, bundle-app.sh and stage-panels.sh.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REPO_ROOT="$(cd "$ROOT/../.." && pwd)"
PROFILE="dev-daily"
# Apple's arm64 compact unwind addresses `__eh_frame` with 24 bits.
EH_FRAME_LIMIT=$((16 * 1024 * 1024))
DEST="${CONN_APP_DEST:-/Applications/Conn.app}"
DEST="${DEST%/}"
TEAM_ID="${CONN_APPLE_TEAM_ID:-9SVJ4SYB9B}"
BUNDLE_ID="${CONN_BUNDLE_ID:-com.nckrtl.conn.dev}"
BUN_BIN="${CONN_BUN:-bun}"

die() {
  echo "dev-daily: $*" >&2
  exit 1
}

RUN=0
for arg in "$@"; do
  case "$arg" in
    --run) RUN=1 ;;
    *)
      echo "usage: $0 [--run]" >&2
      exit 2
      ;;
  esac
done

[[ "$(uname -s)" == "Darwin" ]] || die "builds a macOS app bundle; run it on a Mac"
[[ "$DEST" == /* && "$DEST" == *.app ]] || die "CONN_APP_DEST must be an absolute path ending in .app (got '$DEST')"
# A link here is what breaks the sandbox extension and Chromium's signature check.
[[ ! -L "$DEST" ]] || die "$DEST is a symlink; remove the link so a real bundle can take its place"
[[ ! -e "$DEST" || -d "$DEST" ]] || die "$DEST exists and is not a folder"
# Never replace another app that holds the name. Only read the id of a plist that exists:
# PlistBuddy prints "File Doesn't Exist, Will Create…" on stdout for a missing one.
if [[ -f "$DEST/Contents/Info.plist" ]]; then
  INSTALLED_ID="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$DEST/Contents/Info.plist" 2>/dev/null || true)"
  if [[ -n "$INSTALLED_ID" && "$INSTALLED_ID" != "$BUNDLE_ID" ]]; then
    die "$DEST is $INSTALLED_ID, not $BUNDLE_ID; rename it or set CONN_APP_DEST"
  fi
elif [[ -d "$DEST" && -n "$(ls -A "$DEST")" ]]; then
  die "$DEST is not an app bundle; refusing to replace it"
fi
DEST_PARENT="$(dirname "$DEST")"
[[ -d "$DEST_PARENT" && -w "$DEST_PARENT" ]] || die "cannot write to $DEST_PARENT"

# Build every prerequisite before anything is staged, so a failed build changes nothing.
GIT_SHA="$(git -C "$ROOT" rev-parse --short=12 HEAD 2>/dev/null || true)"
if [[ -n "$GIT_SHA" ]] && ! git -C "$ROOT" diff --quiet HEAD -- 2>/dev/null; then
  GIT_SHA+="-dirty"
fi
APP_BUILD=(cargo build --profile "$PROFILE" -p conn-app)
if [[ -n "${CONN_GPUI_EXTRA_FEATURES:-}" ]]; then
  APP_BUILD+=(--features "$CONN_GPUI_EXTRA_FEATURES")
fi
# The panic log names this commit (`crates/conn-app/src/panic_log.rs`).
if [[ -n "$GIT_SHA" ]]; then
  export CONN_GIT_SHA="$GIT_SHA"
else
  unset CONN_GIT_SHA
fi
(cd "$ROOT" && "${APP_BUILD[@]}") || die "failed to build conn-app ($PROFILE)"
unset CONN_GIT_SHA
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BIN="$TARGET_DIR/$PROFILE/conn-app"
[[ -x "$BIN" ]] || die "missing $BIN after building it"

EH_FRAME_BYTES="$(size -m "$BIN" | awk '$1 == "Section" && $2 == "__eh_frame:" { print $3; exit }')"
[[ "$EH_FRAME_BYTES" =~ ^[0-9]+$ ]] || die "could not read the __eh_frame size of $BIN"
if (( EH_FRAME_BYTES >= EH_FRAME_LIMIT )); then
  die "__eh_frame is $EH_FRAME_BYTES bytes, at or over the $EH_FRAME_LIMIT the arm64 unwinder can address; catch_unwind would fail"
fi
echo "dev-daily: conn-app $(stat -f %z "$BIN") bytes, __eh_frame $EH_FRAME_BYTES bytes (limit $EH_FRAME_LIMIT)" >&2

# The declarative browser's out-of-process child lives in the repo-root workspace, which has no
# `dev-daily` profile; `dev-hot.sh` runs the same debug build.
(cd "$REPO_ROOT" && cargo build -p conn-browser-panel-spike) || die "failed to build conn-browser-panel"
BROWSER_PANEL_BIN=""
for candidate in \
  ${CARGO_TARGET_DIR:+"$CARGO_TARGET_DIR/debug/conn-browser-panel"} \
  "$REPO_ROOT/target/debug/conn-browser-panel" \
  "$ROOT/target/debug/conn-browser-panel"; do
  if [[ -x "$candidate" ]]; then
    BROWSER_PANEL_BIN="$candidate"
    break
  fi
done
[[ -n "$BROWSER_PANEL_BIN" ]] || die "missing conn-browser-panel after building it"

PANEL_CACHE="$TARGET_DIR/$PROFILE/bundled-panels"
"$ROOT/scripts/stage-panels.sh" "$PANEL_CACHE"

pick_signing_identity() {
  if [[ -n "${CONN_DEV_SIGNING_IDENTITY:-}" ]]; then
    echo "$CONN_DEV_SIGNING_IDENTITY"
    return
  fi
  local hash
  hash="$(security find-identity -v -p codesigning 2>/dev/null \
    | awk -v team="(${TEAM_ID})" '/Developer ID Application:/ && index($0, team) { print $2; exit }')"
  if [[ -n "$hash" ]]; then
    echo "$hash"
  else
    echo "-"
  fi
}
IDENTITY="$(pick_signing_identity)"
if [[ "$IDENTITY" == "-" ]]; then
  echo "dev-daily: no Developer ID for team $TEAM_ID; signing ad hoc (Vault's bridge will refuse this app)" >&2
fi

# Stage beside the destination: the exchange below needs both on one volume.
STAGING="$(mktemp -d "$DEST_PARENT/.conn-dev-daily.XXXXXX")"
trap 'rm -rf "$STAGING"' EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
trap 'exit 129' HUP
APP="$STAGING/$(basename "$DEST")"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/conn-app"
cp "$BROWSER_PANEL_BIN" "$APP/Contents/MacOS/conn-browser-panel"
cp "$ROOT/icons/Conn.icns" "$APP/Contents/Resources/icon.icns"
"$ROOT/scripts/stage-panels.sh" --publish "$PANEL_CACHE" "$APP/Contents/Resources/panels"
# The keys and values of the bundle `dev-hot.sh` installs (dx's Info.plist after the codesign
# wrapper's edits), so macOS, Vault and the Dock see the same app.
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDisplayName</key><string>Conn</string>
  <key>CFBundleExecutable</key><string>conn-app</string>
  <key>CFBundleIconFile</key><string>icon.icns</string>
  <key>CFBundleIdentifier</key><string>${BUNDLE_ID}</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>Conn</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>CFBundleVersion</key><string>0.1.0</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
</dict>
</plist>
PLIST
chmod -R u+rwX,go+rX,go-w "$APP"

# Inner binaries first, then the bundle, each with an explicit identifier and no hardened
# runtime, as `scripts/dx-codesign/codesign` and `bundle-app.sh` sign them.
SIGN_ARGS=(--force --sign "$IDENTITY" --timestamp=none)
if [[ -n "${CONN_DEV_ENTITLEMENTS:-}" && -f "${CONN_DEV_ENTITLEMENTS}" ]]; then
  SIGN_ARGS+=(--entitlements "$CONN_DEV_ENTITLEMENTS")
fi
codesign "${SIGN_ARGS[@]}" --identifier "${BUNDLE_ID}.browser-panel" "$APP/Contents/MacOS/conn-browser-panel"
codesign "${SIGN_ARGS[@]}" --identifier "$BUNDLE_ID" "$APP/Contents/MacOS/conn-app"
codesign "${SIGN_ARGS[@]}" --identifier "$BUNDLE_ID" "$APP"
codesign --verify --deep --strict "$APP" || die "the staged bundle does not verify; $DEST is unchanged"

# Atomically puts the staged bundle at $DEST (`renameatx_np`: RENAME_SWAP when $DEST exists, else
# RENAME_EXCL), the way stage-panels.sh publishes panels. On failure $DEST is untouched. After an
# exchange the staging folder holds the previous bundle, which the EXIT trap removes.
"$BUN_BIN" -e '
  const { dlopen, FFIType } = require("bun:ffi");
  const fs = require("fs");
  const [from, to] = process.argv.slice(-2);
  const { symbols } = dlopen("libSystem.B.dylib", {
    renameatx_np: { args: [FFIType.i32, FFIType.cstring, FFIType.i32, FFIType.cstring, FFIType.u32], returns: FFIType.i32 },
  });
  let exists = true;
  try { fs.lstatSync(to); } catch { exists = false; }
  const c = (p) => Buffer.from(`${p}\0`);
  if (symbols.renameatx_np(-2, c(from), -2, c(to), exists ? 2 : 4) !== 0) { console.error(`renameatx_np failed for ${to}`); process.exit(1); }
' "$APP" "$DEST" < /dev/null || die "could not install $DEST; it is unchanged"
rm -rf "$STAGING"
trap - EXIT

echo "dev-daily: installed $DEST (${GIT_SHA:-unknown commit})" >&2
if [[ "$RUN" == "1" ]]; then
  # The binary's real path, never a link. `exec` makes this process the app: its exit is the
  # app's exit and its stderr reaches the caller's log.
  exec "$DEST/Contents/MacOS/conn-app"
fi
echo "$DEST"
