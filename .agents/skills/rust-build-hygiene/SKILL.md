---
name: rust-build-hygiene
description: Keep Conn's Rust builds small, safe and fast on Nick's Mac, Beast and every other build machine. Use before any `cargo` build, test, check or clippy run in nckrtl/conn, before starting parallel Rust agents or worktrees, when disk space runs low, when you clean build output, and when you change Cargo profiles, features or `.cargo/config.toml`.
---

# Rust build hygiene for Conn

Cargo compiles every dependency from source. Conn has three workspaces (the repo root, `apps/gpui` and `apps/server`), and many agents build them at once. Unmanaged builds have filled Nick's Mac more than once: the shared GPUI target once reached 133 GB, and about 18 parallel builders took the Mac from 90 GB to 29 GB free in an hour. These rules apply on every machine that builds Conn. They merge Laravel Rust's [Cargo disk-space guide](https://laravel.com/rust/docs/development#managing-cargo-build-artifacts-and-disk-space) with Conn's own rules. Where the two differ, the Conn rule wins.

Every agent in `nckrtl/conn` follows this skill. When you find a new Conn build or disk-use pitfall, a config rule or a fix, update this file in a pull request.

## Before you build

1. Pick a target folder from the table below. Never point `CARGO_TARGET_DIR` at another checkout's private target.
2. Check free space on the volume that holds that target, as its own command: `df -h <target>`, or its nearest existing parent if the target does not exist yet. Do not assume the startup volume: on `mini`, `~/apps` lives on `/Volumes/Data`. Under 40 GB free, do not start a build. Work from source, or wait.
3. Count the Rust builders on the machine. Keep at most about **6** at once across all threads and agents. If a new pass would exceed the cap, start it source-first, or pause the lowest-priority builders first. A paused builder deletes its own target folder.

## Where build output goes

| Situation | Target folder | Notes |
| --- | --- | --- |
| Default in your own worktree | `<worktree>/target` (git-ignored) | Delete it when you finish. |
| Quick iteration on Nick's Mac | The live owner's shared `~/apps/conn-gpui-dev/apps/gpui/target` | Reuses compiled dependencies. Another checkout's newer crate can be linked instead of yours: `touch` your changed source files (existing files only, never raw `git diff --name-only` output) in the same command as `cargo`, and check that the test count includes your new tests. |
| Full checks that must be clean | A private folder, for example `~/apps/conn-gpui-dev/target/agent-<worktree>` | Set `CARGO_INCREMENTAL=0`. Incremental caches grew one private folder to 24 GiB; without them it stays near 6 GiB. Delete the folder when done. |
| Verify worktrees | One shared verify target | Never one target per verify worktree. |

Never clear, trim or delete another checkout's target, the shared `conn-gpui-dev` target or a shared build cache. Only the live-build owner maintains `~/apps/conn-gpui-dev`.

### Shared `build-dir`

Cargo's `[build] build-dir` setting moves intermediate artifacts (compiled dependencies, incremental data) into one shared folder, so each worktree's `target/` holds only final binaries. Laravel Rust sets `build-dir = "{cargo-cache-home}/build/<name>"` in `.cargo/config.toml` for this reason. Conn does not set it yet. Cargo config and profile changes are made centrally in one dedicated PR after measurement, not ad hoc in a feature PR. If Conn adopts a shared `build-dir`, plain `cargo clean` deletes that shared cache for every checkout: use `cargo clean --workspace` instead.

## Profiles and debuginfo

Full debuginfo for every dependency once pushed the GPUI target past 140 GB. Current settings:

- All three workspaces build dependencies with `debug = "line-tables-only"`. Backtraces and debugger file:line still work.
- `apps/server`: `[profile.dev] debug = "line-tables-only"` for its own crates too.
- `apps/gpui` and the root: workspace crates keep full debuginfo.

Laravel Rust goes further: `[profile.dev] debug = "line-tables-only"` and `[profile.dev.package."*"] debug = false`. Treat those as candidates for the central change above, not as edits to make in a feature PR. Before any GPUI profile change, read `apps/gpui/docs/dev-loop.md`:

- `dev-daily` builds Nick's `/Applications/Conn.app`. It inherits `dev`, uses opt-level 1 and turns debug assertions off.
- Apple's arm64 unwinder addresses `__eh_frame` with 24 bits. At opt-level 0, `conn-app` has about 34 MiB of `__eh_frame`, so frames past 16 MiB cannot unwind and `catch_unwind` fails. `dev-daily` keeps it near 13.6 MiB, and `scripts/dev-daily.sh` stops at 16 MiB. Never lower `dev-daily`'s opt-level, and check that size after any profile change.
- `dev`, tests and CI keep debug assertions on.

To inspect local variables in `lldb`, raise `debug` for one crate locally while you debug. Do not commit it.

## Build discipline

- Do not run local `--release` builds unless the task needs a release binary. A release build compiles a second, optimized copy of the whole dependency graph. Use `dev` or `dev-daily` locally and let CI build release artifacts. `apps/server/tools/check.sh` includes a release build by design; run it when its proof is needed.
- Enable only the crate features you use in discretionary local builds. Do not add `--all-features` or optional features you do not need: each pulls in more crates and another cache entry. Required checks are the exception: `apps/server/tools/check.sh` runs Clippy with `--all-features` on purpose, so run it as written.
- Each feature or flag combination (check, clippy, test, hot reload, automation, FFI) keeps its own artifacts. Run focused commands (`-p <crate>`, a test filter) while you iterate.

## Cleanup

- Clean release output you own as soon as it has served its purpose: right after publication succeeds (an install, upload or handoff of the binary), or right after the check that needed it (such as `apps/server/tools/check.sh`). Run `cargo clean --release` in your target, or delete that release folder.
- When the task ends, remove the temporary release and review worktrees you created, with their private `target/` folders.
- Delete your own worktree and its `target/` when the branch merges or the work goes idle. A paused or finished agent leaves no build output behind.
- When you brief a worker that may build Rust, pass these rules in the brief: the builder cap, the disk check, the target choice and this cleanup, including release cleanup after publication.
- Prefer targeted cleanup of your own target. Preview with `cargo clean --dry-run`.
  - `cargo clean -p <pkg>` removes one package's artifacts.
  - `cargo clean --release` removes only the release profile.
  - `cargo clean --workspace` removes your workspace crates and keeps dependencies.
  - Deleting your own `debug/incremental` is safe.
- After `rustup update` or a toolchain pin change, old artifacts are dead weight. Clean your own target. Leave shared targets to their owner and the disk guard.
- Remove toolchains you no longer need: `rustup toolchain list`, then `rustup toolchain uninstall <name>`. Keep the versions pinned by `rust-toolchain.toml` files.
- Cargo also keeps downloads in `~/.cargo/registry` and `~/.cargo/git`. Inspect them when space is tight. They are shared by every project, so do not delete them while builds run.

## The disk guard on Nick's Mac

The launchd job `com.nckrtl.cargo-disk-guard` runs `~/.cache/conn-gpui/disk-guard.py` every 5 minutes. It logs to `~/.cache/conn-gpui/disk-guard.log`. It is the safety net, not a reason to skip cleanup. It:

- finds Cargo target folders (marked by `CACHEDIR.TAG`) under `~/apps`, `~/.conn/headless/userdata/worktrees` and `~/.t3/headless/worktrees`;
- works under each profile's `.cargo-lock` with a non-blocking lock;
- removes incremental session folders older than 30 minutes from idle profiles, and older than 90 minutes from profiles a build holds, at any free space;
- caps each target folder at 40 GB, oldest artifacts first;
- trims all targets, oldest first, while free space is under 100 GB, until 150 GB is free;
- removes idle private folders under `~/apps/conn-gpui-dev/target/` (all locks free, unchanged for 20 minutes) when free space is under 60 GB, and keeps `debug`, `release` and `tmp`;
- removes delegate worktrees under `~/.conn/headless/userdata/worktrees/conn` that are clean, pushed, unused by any process and untouched for 6 hours;
- trims other artifacts in busy profiles only when free space falls under 40 GB, and then only those untouched for 90 minutes.

The guard protects the live dev target `~/apps/conn-gpui-dev/apps/gpui/target`: it trims it only under 40 GB free, apart from stale `dx` hot-patch archives. A trimmed artifact only makes Cargo rebuild it. If a trim breaks the live build, `touch ~/apps/conn-gpui-dev/apps/gpui/.t3/dev-hot.rebuild`; the supervisor stops the app and rebuilds. Do not start or run the guard yourself.

Beast and other build machines have no guard. Follow the same caps and clean up yourself.
