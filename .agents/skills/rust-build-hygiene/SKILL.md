---
name: rust-build-hygiene
description: Keep Conn's Rust builds small, safe and fast on every build machine. Use before any `cargo` build, test, check or clippy run in nckrtl/conn, before starting parallel Rust agents or worktrees, when disk space runs low, when you clean build output, and when you change Cargo profiles, features or `.cargo/config.toml`.
---

# Rust build hygiene for Conn

Cargo compiles every dependency from source. Conn has three workspaces (the repo root, `apps/gpui` and `apps/server`), and many agents build them at once. Unmanaged parallel builds have filled build hosts more than once. These rules apply on every machine that builds Conn. They merge Laravel Rust's [Cargo disk-space guide](https://laravel.com/rust/docs/development#managing-cargo-build-artifacts-and-disk-space) with Conn's own rules. Where the two differ, the Conn rule wins.

Host-specific limits stay out of this repository. Each host's free-disk floor, Rust builder concurrency cap, shared target paths and disk guard live in that host's configuration and in Recall. Look them up before you build.

Every agent in `nckrtl/conn` follows this skill. When you find a new Conn build or disk-use pitfall, a config rule or a fix, update this file in a pull request.

## Before you build

1. Pick a target folder from the table below. Never point `CARGO_TARGET_DIR` at another checkout's private target.
2. Check free space on the volume that holds that target, as its own command: `df -h <target>`, or its nearest existing parent if the target does not exist yet. Do not assume the startup volume holds your checkouts. Under the host's free-disk floor, do not start a build. Work from source, or wait.
3. Count the Rust builders on the machine. Stay within the host's concurrency cap across all threads and agents. If a new pass would exceed it, start it source-first, or pause the lowest-priority builders first. A paused builder deletes its own target folder.

## Where build output goes

| Situation | Target folder | Notes |
| --- | --- | --- |
| Default in your own worktree | `<worktree>/target` (git-ignored) | Remove it when your branch merges or you go idle. |
| Quick iteration on a host with a shared target | The shared target the host's live-build owner maintains | Reuses compiled dependencies. Another checkout's newer crate can be linked instead of yours: `touch` your changed source files (existing files only, never raw `git diff --name-only` output) in the same command as `cargo`, and check that the test count includes your new tests. |
| Full checks that must be clean | A private folder, such as `<shared-target>/agent-<worktree>` | Set `CARGO_INCREMENTAL=0`. Incremental caches grew one private folder to 24 GiB; without them it stays near 6 GiB. Remove it when your branch merges or you go idle. |
| Verify worktrees | One shared verify target | Never one target per verify worktree. |

Use `CARGO_INCREMENTAL=0` for every one-shot `check`, `clippy` and `test` run. Incremental data only pays off when you rebuild the same crates many times.

When you seed a target by copying another one, keep its `CACHEDIR.TAG`. Disk guards and backup tools find Cargo targets by that file; a target without it is never trimmed and may be backed up.

Never clear, trim or delete another checkout's target, a shared target or a shared build cache. Only a shared target's owner maintains it.

### No shared `build-dir` yet

Cargo's `[build] build-dir` setting moves intermediate artifacts into one shared folder, so each worktree's `target/` holds only final binaries. Laravel Rust sets it in `.cargo/config.toml`.

**Do not add a shared `build-dir` to `.cargo/config.toml` yet.** Conn's own crates hash identically across worktrees, and Cargo checks freshness by mtime. A shared `build-dir` would let one worktree link another worktree's stale build of the same crate, which spreads the stale-crate bug that shared targets already show. Revisit this only when `-Zchecksum-freshness` reaches stable Cargo.

## Profiles and debuginfo

Cargo profiles and `.cargo/config.toml` change only in a dedicated PR after measurement, never ad hoc in a feature PR. Full debuginfo for every dependency once pushed the GPUI target past 140 GB. Current settings:

- All three workspaces build dependencies with `debug = "line-tables-only"`. Backtraces and debugger file:line still work.
- `apps/server`: `[profile.dev] debug = "line-tables-only"` for its own crates too.
- `apps/gpui` and the root: workspace crates keep full debuginfo.

Laravel Rust goes further: `[profile.dev] debug = "line-tables-only"` and `[profile.dev.package."*"] debug = false`. Before any GPUI profile change, read `apps/gpui/docs/dev-loop.md`:

- `dev-daily` builds the daily `/Applications/Conn.app`. It inherits `dev`, uses opt-level 1 and turns debug assertions off.
- Apple's arm64 unwinder addresses `__eh_frame` with 24 bits. At opt-level 0, `conn-app` has about 34 MiB of `__eh_frame`, so frames past 16 MiB cannot unwind and `catch_unwind` fails. `dev-daily` keeps it near 13.6 MiB, and `scripts/dev-daily.sh` stops at 16 MiB. Never lower `dev-daily`'s opt-level, and check that size after any profile change.
- `dev`, tests and CI keep debug assertions on.

To inspect local variables in `lldb`, raise `debug` for one crate locally while you debug. Do not commit it.

## Build discipline

- Do not run `--release` builds outside `tools/check.sh` and the release scripts. A release build compiles a second, optimized copy of the whole dependency graph. Use `dev` or `dev-daily` locally and let CI build release artifacts. Afterwards, run `cargo clean --release` only on a private target you own, never on a shared `CARGO_TARGET_DIR`.
- Enable only the crate features you use in discretionary local builds. Do not add `--all-features` or optional features you do not need: each pulls in more crates and another cache entry. Required checks are the exception: `apps/server/tools/check.sh` runs Clippy with `--all-features` on purpose, so run it as written.
- Each feature or flag combination (check, clippy, test, hot reload, automation, FFI) keeps its own artifacts. Run focused commands (`-p <crate>`, a test filter) while you iterate.

## Cleanup

- Clean release output you own as soon as it has served its purpose: right after publication succeeds (an install, upload or handoff of the binary), or right after the check that needed it (such as `apps/server/tools/check.sh`). In a private target you own, run `cargo clean --release` or delete that release folder. In a shared target, leave release output to its owner and the host's disk guard.
- When the task ends, remove the temporary release and review worktrees you created, with their private `target/` folders.
- Remove your own worktree and its `target/` when your branch merges or you go idle. A paused or finished agent leaves no build output behind.
- When you brief a worker that may build Rust, pass these rules in the brief: the host's concurrency cap, the disk check, the target choice and this cleanup, including release cleanup after publication.
- Prefer targeted cleanup of your own private target. Every `cargo clean` form acts on the whole `CARGO_TARGET_DIR`, including other builds' artifacts in a shared one, so never run it against a shared target. Preview with `cargo clean --dry-run`.
  - `cargo clean -p <pkg>` removes one package's artifacts.
  - `cargo clean --release` removes only the release profile.
  - `cargo clean --workspace` removes your workspace crates and keeps dependencies.
  - Deleting your own `debug/incremental` is safe.
- After `rustup update` or a toolchain pin change, old artifacts are dead weight. Clean your own target. Leave shared targets to their owner and the host's disk guard.
- Remove toolchains you no longer need: `rustup toolchain list`, then `rustup toolchain uninstall <name>`. Keep the versions pinned by `rust-toolchain.toml` files.
- Cargo also keeps downloads in `~/.cargo/registry` and `~/.cargo/git`. Inspect them when space is tight. They are shared by every project, so do not delete them while builds run.

## Disk guards

Some hosts run a disk guard: a scheduled job that trims Cargo targets. Its script, paths, schedule and thresholds belong to that host; look them up in Recall. It is a safety net, not a reason to skip cleanup. Do not start or run it yourself. A guard of this kind:

- finds Cargo targets by `CACHEDIR.TAG` and takes each profile's `.cargo-lock` without blocking;
- removes old incremental session folders, including from profiles a running build holds once they are old enough;
- trims the oldest artifacts when a target or the disk passes the host's limits, and trims other artifacts in busy profiles only in a disk emergency;
- may remove idle private targets and clean, pushed, unused delegate worktrees;
- spares the live dev target except in an emergency.

A trimmed artifact only makes Cargo rebuild it. If a trim breaks the live GPUI dev build, touch `apps/gpui/.t3/dev-hot.rebuild` in the live owner's checkout; its supervisor stops the app and rebuilds.

On a host without a guard, follow the same rules and clean up yourself.
