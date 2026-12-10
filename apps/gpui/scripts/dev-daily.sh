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
#   starts the app through that link. macOS then fails `sandbox_extension_issue_file_to_process`.
#   This script installs a real folder and runs the binary from its real path.
# - The `dev` profile's opt-level 0 gives conn-app a `__eh_frame` over 16 MiB, past what Apple's
#   arm64 unwinder can address, so `catch_unwind` fails. `dev-daily` stays under it; the build
#   stops here if it ever does not.
#
# The bundle matches the one `dev-hot.sh` installs: name `Conn`, id `com.nckrtl.conn.dev`,
# `icon.icns`, the web panels in `Contents/Resources/panels`, signed with the Developer ID of
# team `9SVJ4SYB9B` without hardened runtime (CEF loads on demand). It also carries
# `conn-browser-panel` and `conn-database-helper` beside the app binary, so the app needs no
# checkout to find them, and declares the URL schemes in CONN_URL_SCHEMES (`conn-dev://` by
# default). CEF and its helper apps are not bundled: the app installs them under Application
# Support on first use.
#
# After the install the bundle is registered with LaunchServices again (`lsregister -f`), so macOS
# knows its schemes at once. With CONN_CLAIM_URL_SCHEMES=1 it also becomes the default handler of
# each scheme (`LSSetDefaultHandlerForURLScheme`), so `conn://` reaches this app and not an older
# one that declares the same scheme, such as Conn Legacy. Neither step stops the install when it
# fails; the script says so.
#
#   CONN_URL_SCHEMES="conn conn-dev" scripts/dev-daily.sh   # declare and claim both
#
# Everything is built, signed and verified in a staging folder beside the destination, then
# exchanged with it in one atomic rename. A failed run leaves the installed app as it was. Only
# the folder that was checked before the build is replaced: if the destination changed during
# the build, the install stops and what is there stays. Once the exchange has started, a run
# that stops before it has identified what it displaced keeps its staging folder
# (`.conn-dev-daily.*` beside the destination) and says so. A
# running app keeps running the old binary, but its old bundle folder is gone; restart it.
#
# Environment:
#   CONN_APP_DEST             bundle to install (default /Applications/Conn.app). Point it at a
#                             scratch path such as /tmp/ConnDailyTest.app to try the script. What
#                             is there is replaced only when its Info.plist states this bundle id.
#   CONN_DEV_SIGNING_IDENTITY signing identity; `-` signs ad hoc. Default: the team's Developer ID.
#   CONN_DEV_ENTITLEMENTS     entitlements file to sign with (default: none, as dev-hot.sh).
#   CONN_URL_SCHEMES          space-separated URL schemes the bundle declares (default
#                             `conn-dev`). Each is a lower-case scheme name; `http`, `https` and
#                             `file` are refused.
#   CONN_CLAIM_URL_SCHEMES    1 makes the installed bundle the default handler of every scheme in
#                             CONN_URL_SCHEMES, 0 only declares them. Default: 1 when
#                             CONN_URL_SCHEMES is set, else 0.
#   CONN_LSREGISTER           the lsregister binary (default: the system's). Tests point it at a
#                             stub, as they put a stub `swift` on PATH, so a scratch bundle never
#                             reaches LaunchServices.
#   CONN_BUNDLE_ID, CONN_APPLE_TEAM_ID, CONN_BUN, CONN_GPUI_EXTRA_FEATURES
#                             as in dev-hot.sh, bundle-app.sh and stage-panels.sh.
#   CARGO_TARGET_DIR          a relative path is read against apps/gpui, not the caller's folder.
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
[[ -n "$BUNDLE_ID" ]] || die "CONN_BUNDLE_ID is empty"

# The URL schemes the bundle declares, and whether the install makes it their default handler.
# Naming schemes says which app should own them, so it claims them unless told not to.
# `read` stops at the first line break, so a second line would go unread and unchecked.
case "${CONN_URL_SCHEMES-}" in
  *$'\n'* | *$'\r'*) die "CONN_URL_SCHEMES must be one line; separate the schemes with spaces" ;;
esac
read -r -a URL_SCHEMES <<< "${CONN_URL_SCHEMES-conn-dev}"
(( ${#URL_SCHEMES[@]} > 0 )) || die "CONN_URL_SCHEMES is empty; name at least one URL scheme"
SCHEME_PATTERN='^[a-z][a-z0-9.+-]*$'
for scheme in "${URL_SCHEMES[@]}"; do
  [[ "$scheme" =~ $SCHEME_PATTERN ]] \
    || die "CONN_URL_SCHEMES: '$scheme' is not a lower-case URL scheme name (letters, digits, '+', '.', '-')"
  case "$scheme" in
    http | https | file) die "CONN_URL_SCHEMES: '$scheme' belongs to the system; Conn never claims it" ;;
  esac
done
if [[ -n "${CONN_URL_SCHEMES+set}" ]]; then
  CLAIM_URL_SCHEMES="${CONN_CLAIM_URL_SCHEMES:-1}"
else
  CLAIM_URL_SCHEMES="${CONN_CLAIM_URL_SCHEMES:-0}"
fi
[[ "$CLAIM_URL_SCHEMES" == "0" || "$CLAIM_URL_SCHEMES" == "1" ]] \
  || die "CONN_CLAIM_URL_SCHEMES must be 0 or 1 (got '$CLAIM_URL_SCHEMES')"
LSREGISTER="${CONN_LSREGISTER:-/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister}"

# Says why what is at $DEST must not be replaced; prints nothing for a real folder whose
# Info.plist states exactly $BUNDLE_ID.
# - A link is not ours to replace, and an app started through one is what fails the sandbox
#   extension and Chromium's signature check. `/Applications/Conn.app` itself is a real folder;
#   `dev-hot.sh`'s link sits in `target/dx` and points at it.
# - Anything else that holds the name stays. Only the id of a plist that exists is read:
#   PlistBuddy prints "File Doesn't Exist, Will Create…" on stdout for a missing one.
replace_refusal() {
  local id=""
  if [[ -L "$DEST" ]]; then
    echo "is a symlink; remove the link so a real bundle can take its place"
    return
  elif [[ ! -e "$DEST" ]]; then
    echo "is gone"
    return
  elif [[ ! -d "$DEST" ]]; then
    echo "exists and is not a folder"
    return
  fi
  if [[ -f "$DEST/Contents/Info.plist" ]]; then
    id="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$DEST/Contents/Info.plist" 2>/dev/null || true)"
  fi
  if [[ -z "$id" ]]; then
    echo "has no bundle id, so it is not known to be $BUNDLE_ID; move it away or set CONN_APP_DEST"
  elif [[ "$id" != "$BUNDLE_ID" ]]; then
    echo "is $id, not $BUNDLE_ID; rename it or set CONN_APP_DEST"
  fi
}

# Device and inode: which folder a path names, whatever its contents.
folder_identity() {
  stat -f '%d:%i' "$1" 2>/dev/null || true
}

# What is at $DEST now decides how the install below may put the new bundle there. Empty means
# nothing is there, and the install must not replace anything. Otherwise it is the one folder,
# checked here, that the install may replace.
REPLACES=""
if [[ -e "$DEST" || -L "$DEST" ]]; then
  REFUSAL="$(replace_refusal)"
  [[ -z "$REFUSAL" ]] || die "$DEST $REFUSAL"
  REPLACES="$(folder_identity "$DEST")"
  [[ -n "$REPLACES" ]] || die "could not identify the folder at $DEST"
fi
DEST_PARENT="$(dirname "$DEST")"
[[ -d "$DEST_PARENT" && -w "$DEST_PARENT" ]] || die "cannot write to $DEST_PARENT"

# Cargo reads a relative CARGO_TARGET_DIR against the folder it runs in, and the builds below run
# in two folders. Anchor it at apps/gpui once, so every build and every lookup uses one folder
# wherever this script is called from.
if [[ -n "${CARGO_TARGET_DIR:-}" && "$CARGO_TARGET_DIR" != /* ]]; then
  export CARGO_TARGET_DIR="$ROOT/$CARGO_TARGET_DIR"
fi
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"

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
BIN="$TARGET_DIR/$PROFILE/conn-app"
[[ -x "$BIN" ]] || die "missing $BIN after building it"

EH_FRAME_BYTES="$(size -m "$BIN" | awk '$1 == "Section" && $2 == "__eh_frame:" { print $3; exit }')"
[[ "$EH_FRAME_BYTES" =~ ^[0-9]+$ ]] || die "could not read the __eh_frame size of $BIN"
if (( EH_FRAME_BYTES >= EH_FRAME_LIMIT )); then
  die "__eh_frame is $EH_FRAME_BYTES bytes, at or over the $EH_FRAME_LIMIT the arm64 unwinder can address; catch_unwind would fail"
fi
echo "dev-daily: conn-app $(stat -f %z "$BIN") bytes, __eh_frame $EH_FRAME_BYTES bytes (limit $EH_FRAME_LIMIT)" >&2

# The app's two out-of-process children: the declarative browser panel, and the helper the
# Database panel runs its queries in. The app looks for each beside its own binary, then in a
# checkout's `target`, which an app started from the Dock does not have. Both are members of the
# repo-root workspace only (from apps/gpui the helper's `runner` feature is off and Cargo takes
# no features for a package outside the workspace), so they build there, with that workspace's
# own `dev-daily` profile.
(cd "$REPO_ROOT" && cargo build --profile "$PROFILE" -p conn-browser-panel -p conn-database \
  --bin conn-browser-panel --bin conn-database-helper) \
  || die "failed to build conn-browser-panel and conn-database-helper ($PROFILE)"
HELPER_DIR="${CARGO_TARGET_DIR:-$REPO_ROOT/target}/$PROFILE"
BROWSER_PANEL_BIN="$HELPER_DIR/conn-browser-panel"
DATABASE_HELPER_BIN="$HELPER_DIR/conn-database-helper"
for helper in "$BROWSER_PANEL_BIN" "$DATABASE_HELPER_BIN"; do
  [[ -x "$helper" ]] || die "missing $helper after building it"
done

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
# Until the exchange below starts, the staging folder holds only what this script built, and any
# exit removes it. From then on it may hold a folder that was at $DEST, and it is removed only
# once that folder is proven to be one this script may delete.
STAGING_IS_OURS=1
cleanup() {
  if [[ "$STAGING_IS_OURS" == "1" ]]; then
    rm -rf "$STAGING"
  elif [[ -d "$STAGING" ]]; then
    echo "dev-daily: $STAGING is kept" >&2
  fi
}
trap cleanup EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
trap 'exit 129' HUP
APP="$STAGING/$(basename "$DEST")"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/conn-app"
cp "$BROWSER_PANEL_BIN" "$APP/Contents/MacOS/conn-browser-panel"
cp "$DATABASE_HELPER_BIN" "$APP/Contents/MacOS/conn-database-helper"
cp "$ROOT/icons/Conn.icns" "$APP/Contents/Resources/icon.icns"
"$ROOT/scripts/stage-panels.sh" --publish "$PANEL_CACHE" "$APP/Contents/Resources/panels"
# The keys and values of the bundle `dev-hot.sh` installs (dx's Info.plist after the codesign
# wrapper's edits), so macOS, Vault and the Dock see the same app, plus the URL schemes (by
# default `conn-dev://`, as `bundle-app.sh` declares it for this bundle id), so macOS hands those
# links to this app.
SCHEME_LINES=""
for scheme in "${URL_SCHEMES[@]}"; do
  SCHEME_LINES+="        <string>${scheme}</string>"$'\n'
done
SCHEME_LINES="${SCHEME_LINES%$'\n'}"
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
  <key>CFBundleURLTypes</key>
  <array>
    <dict>
      <key>CFBundleURLName</key><string>${BUNDLE_ID}</string>
      <key>CFBundleURLSchemes</key>
      <array>
${SCHEME_LINES}
      </array>
    </dict>
  </array>
</dict>
</plist>
PLIST
# Chromium checks its own signature against NSBundle's Info.plist re-serialized as XML. A
# hand-formatted file has other bytes, so that check fails with -67030 (errSecCSInfoPlistFailed).
# Seal the canonical form instead.
plutil -convert xml1 "$APP/Contents/Info.plist"
chmod -R u+rwX,go+rX,go-w "$APP"

# Inner binaries first, then the bundle, each with an explicit identifier and no hardened
# runtime, as `scripts/dx-codesign/codesign` and `bundle-app.sh` sign them.
SIGN_ARGS=(--force --sign "$IDENTITY" --timestamp=none)
if [[ -n "${CONN_DEV_ENTITLEMENTS:-}" && -f "${CONN_DEV_ENTITLEMENTS}" ]]; then
  SIGN_ARGS+=(--entitlements "$CONN_DEV_ENTITLEMENTS")
fi
codesign "${SIGN_ARGS[@]}" --identifier "${BUNDLE_ID}.browser-panel" "$APP/Contents/MacOS/conn-browser-panel"
codesign "${SIGN_ARGS[@]}" --identifier "${BUNDLE_ID}.database-helper" "$APP/Contents/MacOS/conn-database-helper"
codesign "${SIGN_ARGS[@]}" --identifier "$BUNDLE_ID" "$APP/Contents/MacOS/conn-app"
codesign "${SIGN_ARGS[@]}" --identifier "$BUNDLE_ID" "$APP"
codesign --verify --deep --strict "$APP" || die "the staged bundle does not verify; $DEST is unchanged"

# rename_bundle create|exchange <from> <to>: one atomic `renameatx_np`, the way stage-panels.sh
# publishes panels. `create` (RENAME_EXCL) fails when anything is at <to>; `exchange`
# (RENAME_SWAP) makes the two trade places. On failure both are untouched.
rename_bundle() {
  "$BUN_BIN" -e '
    const { dlopen, FFIType } = require("bun:ffi");
    const [mode, from, to] = process.argv.slice(-3);
    const { symbols } = dlopen("libSystem.B.dylib", {
      renameatx_np: { args: [FFIType.i32, FFIType.cstring, FFIType.i32, FFIType.cstring, FFIType.u32], returns: FFIType.i32 },
    });
    const c = (p) => Buffer.from(`${p}\0`);
    if (symbols.renameatx_np(-2, c(from), -2, c(to), mode === "exchange" ? 2 : 4) !== 0) { console.error(`renameatx_np failed for ${to}`); process.exit(1); }
  ' "$1" "$2" "$3" < /dev/null
}

# Whether the staging folder's bundle path holds exactly the folder <identity>, as a real folder.
# It only looks. Removing staging is a separate step, so a removal that fails is never taken for
# a folder that is not the expected one.
staging_holds() {
  [[ ! -L "$APP" && -d "$APP" && "$(folder_identity "$APP")" == "$1" ]]
}

# The build took minutes, and $DEST may have changed since it was checked. Only the folder
# checked then is ever replaced, and nothing is replaced when nothing was there.
if [[ -z "$REPLACES" ]]; then
  # Nothing can be displaced into staging here, so the EXIT cleanup stays on.
  rename_bundle create "$APP" "$DEST" \
    || die "could not install $DEST: something is there that was not before the build; it is unchanged"
  rm -rf "$STAGING"
else
  REFUSAL="$(replace_refusal)"
  [[ -z "$REFUSAL" ]] || die "$DEST changed during the build: it $REFUSAL; it is unchanged"
  [[ "$(folder_identity "$DEST")" == "$REPLACES" ]] \
    || die "$DEST was replaced by another folder during the build; it is unchanged"
  STAGED="$(folder_identity "$APP")"
  [[ -n "$STAGED" ]] || die "could not identify the staged bundle"
  # The exchange moves whatever is at $DEST into staging. No exit, interrupt included, removes
  # staging from here on; each branch below removes it only after it has identified its content.
  STAGING_IS_OURS=0
  if ! rename_bundle exchange "$APP" "$DEST"; then
    staging_holds "$STAGED" \
      || die "could not install $DEST, and $APP is no longer the staged bundle; $STAGING is kept"
    rm -rf "$STAGING" \
      || die "could not install $DEST; it is unchanged, but the staged bundle at $STAGING could not be removed"
    die "could not install $DEST; it is unchanged"
  fi
  # The staged path now holds what was at $DEST.
  if staging_holds "$REPLACES"; then
    # The folder checked before the build: the install is done, whatever becomes of this removal.
    rm -rf "$STAGING" \
      || die "installed $DEST, but could not remove the previous bundle at $STAGING"
  else
    # Anything else was put at $DEST in the instant before the exchange: it goes back, and
    # staging is removed only when the staged bundle came back in its place.
    rename_bundle exchange "$APP" "$DEST" \
      || die "$DEST was replaced by another folder during the install and could not be put back; it is kept at $APP"
    staging_holds "$STAGED" \
      || die "$DEST was replaced twice during the install; what the last exchange displaced is kept at $APP"
    rm -rf "$STAGING" \
      || die "$DEST was replaced by another folder during the install; it is unchanged, but the staged bundle at $STAGING could not be removed"
    die "$DEST was replaced by another folder during the install; it is unchanged"
  fi
fi
STAGING_IS_OURS=1
trap - EXIT

echo "dev-daily: installed $DEST (${GIT_SHA:-unknown commit})" >&2

# Tells LaunchServices about the installed bundle and, when asked, makes it the default handler
# of its URL schemes. The app is installed either way: a failure here only warns.
register_url_schemes() {
  if [[ ! -x "$LSREGISTER" ]]; then
    echo "dev-daily: warning: no lsregister at $LSREGISTER; macOS learns of $DEST later" >&2
  elif ! "$LSREGISTER" -f "$DEST"; then
    echo "dev-daily: warning: lsregister could not register $DEST" >&2
  fi
  [[ "$CLAIM_URL_SCHEMES" == "1" ]] || return 0
  # `swift` without the developer tools asks to install them; look for the tools first.
  if ! xcode-select -p > /dev/null 2>&1 || ! command -v swift > /dev/null 2>&1; then
    echo "dev-daily: warning: no Swift toolchain; ${URL_SCHEMES[*]} keep their current handler" >&2
    return 0
  fi
  local dir
  dir="$(mktemp -d)"
  cat > "$dir/claim.swift" <<'SWIFT'
import CoreServices
import Foundation

// claim.swift <bundle id> <scheme>...: makes the bundle the default handler of each scheme.
let arguments = Array(CommandLine.arguments.dropFirst())
guard let bundleID = arguments.first, arguments.count > 1 else { exit(2) }
var failed = false
for scheme in arguments.dropFirst() {
  let status = LSSetDefaultHandlerForURLScheme(scheme as CFString, bundleID as CFString)
  if status == noErr {
    FileHandle.standardError.write(Data("dev-daily: \(scheme):// links open \(bundleID)\n".utf8))
  } else {
    FileHandle.standardError.write(
      Data("dev-daily: warning: could not claim \(scheme):// for \(bundleID) (OSStatus \(status))\n".utf8))
    failed = true
  }
}
exit(failed ? 1 : 0)
SWIFT
  if ! swift "$dir/claim.swift" "$BUNDLE_ID" "${URL_SCHEMES[@]}" < /dev/null; then
    echo "dev-daily: warning: not every URL scheme was claimed; see above" >&2
  fi
  rm -rf "$dir"
}
register_url_schemes
if [[ "$RUN" == "1" ]]; then
  # The binary's real path, never a link. `exec` makes this process the app: its exit is the
  # app's exit and its stderr reaches the caller's log.
  exec "$DEST/Contents/MacOS/conn-app"
fi
echo "$DEST"
