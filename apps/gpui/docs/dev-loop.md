# Fast iteration

GPUI has no hot reload by default; these are the fast paths, quickest first.

1. **Theme colors, live:** `CONN_GPUI_THEME_FILE=/path/theme.json scripts/run-app.sh`, or set it
   in the environment of a running `dev-watch.sh`. Edit and save the JSON (Conn's custom theme
   format, e.g. a copy of `crates/conn-theme/themes/dark-mono.json`): the app re-derives every
   token, shell tint and divider within ~0.3 s, no rebuild. Use it to tune contrast.
2. **Code, rebuild + relaunch with state:** `scripts/dev-watch.sh`. On every save under `crates/` it rebuilds
   incrementally (a few seconds), relaunches the bundled app and restores the selected thread,
   theme and right panel tab through the automation hook. A failed build leaves the app running.
3. **Rust hot patching:** `scripts/dev-hot.sh` runs the app under `dx serve --hot-patch`
   (`gpui-pre`'s `hot-reload` feature, Dioxus `subsecond`, debug builds only). Edits to render
   bodies and handlers in `crates/conn-app` patch into the running app in a few seconds. Changes
   to types, struct layouts or other crates still need a rebuild.

## Daily driver

`scripts/dev-daily.sh` builds `conn-app` with the `dev-daily` Cargo profile and installs it as a
real, signed `/Applications/Conn.app`. Use it for everyday work, and `dev-hot.sh` only while you
hot-patch UI.

- `dev-hot.sh` starts the app through `target/dx/.../ConnApp.app`, a symlink to
  `/Applications/Conn.app`. macOS then logs `sandbox_extension_issue_file_to_process` failures and
  Chromium's signature check fails with -67030 (`errSecCSInfoPlistFailed`). `dev-daily.sh` installs
  a real folder and runs the binary from its real path. No migration step is needed:
  `/Applications/Conn.app` is already a real folder, and the link in `target/dx` only points at
  it. `dev-daily.sh` refuses a destination that is itself a symlink.
- At the `dev` profile's opt-level 0, `conn-app` has a `__eh_frame` of about 34 MiB. Apple's arm64
  unwinder addresses that section with 24 bits, so frames past 16 MiB cannot unwind and
  `catch_unwind` fails. `dev-daily` uses opt-level 1, which gave 13.6 MiB on 2026-12-03. The
  script prints the size and stops if it reaches 16 MiB.
- `dev-daily` turns debug assertions off, so a `debug_assert!` in `gpui-pre` cannot abort the
  daily app. `dev`, tests and CI keep them on.

```sh
scripts/dev-daily.sh          # build, stage, sign, install; prints the bundle path
scripts/dev-daily.sh --run    # the same, then runs the app in the foreground
CONN_APP_DEST=/tmp/ConnDailyTest.app scripts/dev-daily.sh   # try it without touching the installed app
```

The bundle holds `conn-app`, `conn-browser-panel` and `conn-database-helper`, so the browser and
Database panels work when the app starts from the Dock, and it declares the `conn-dev://` URL
scheme. Set `CONN_URL_SCHEMES="conn conn-dev"` to declare other schemes as well; the install then
makes the app their default handler, so `conn://` links no longer open an older app such as Conn
Legacy (`CONN_CLAIM_URL_SCHEMES=0` only declares them). The two helpers are members of the repo-root workspace only, so they build there with the
`dev-daily` profile in the root `Cargo.toml`. The script replaces what is at the destination only when its `Info.plist` states the
bundle id `com.nckrtl.conn.dev`. A relative `CARGO_TARGET_DIR` is read against `apps/gpui`.

The bundle is built, signed and verified beside the destination and exchanged with it in one
atomic rename, so a failed run leaves the installed app as it was. An app that is running keeps
its old binary but loses its old bundle folder; restart it. `scripts/test-dev-daily.sh` checks
the script in a scratch tree.

`dev-hot.sh` and `dev-daily.sh` both own `/Applications/Conn.app`, so run one at a time.
`dev-hot.sh` builds into the installed bundle through its link and replaces the daily build in
place. Run `dev-daily.sh` again afterwards to put the daily build back.

### Switching the supervisor

The launchd supervisor (`~/.cache/conn-gpui/dev-hot-supervise.sh`) starts `scripts/dev-hot.sh` in a
loop. To make the daily build the default, change the line that starts it:

```sh
scripts/dev-daily.sh --run </dev/null >> "$LOG" 2>&1 &
```

`--run` ends in `exec`, so the supervisor's child PID is the app. The rest of the loop works
unchanged: when the app exits the loop builds and starts it again, and touching
`.t3/dev-hot.rebuild` stops the app and rebuilds. The two checks for `dx` log lines no longer
match and can stay. To hot-patch for a while, stop the supervisor and run `scripts/dev-hot.sh`;
start the supervisor again when you are done.

## Panic log

Every panic appends an entry to `~/Library/Application Support/conn-gpui/crashes/panics.log`: UTC
time, build commit, PID, thread, location, payload and backtrace. The default stderr message
still prints. At 1 MiB the file moves to `panics.log.1`, replacing the previous one.
`CONN_GPUI_PANIC_LOG` names another file; with `CONN_GPUI_CONFIG_DIR` set the log is
`<dir>/crashes/panics.log`. The commit comes from `CONN_GIT_SHA` at build time, which
`dev-daily.sh` sets; other builds record the crate version.
