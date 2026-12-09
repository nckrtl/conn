# Working on Conn

Conn has three apps. The [desktop](apps/gpui/AGENTS.md) and [server](apps/server/AGENTS.md) have their own engineering instructions. Use the [iPhone guide](apps/ios/README.md) for SwiftUI, UniFFI and Xcode. Follow direct maintainer requests when they change a repository convention.

## Workspaces

- `crates/` is the shared Rust workspace. Desktop and iOS use it. A change to a wire type belongs in the server's `conn-contract` or `conn-ws` crate. Check both clients when changing protocol behavior. Preserve compatibility with installed clients and saved state.
- `apps/gpui/` is the macOS workspace. Its bundled web panels live in `panels/` and are built with their pinned Bun versions. The reusable template lives in `tools/panel-starter/`.
- `apps/ios/` contains the SwiftUI app and the scripts that build its Rust bindings. Regenerate its Xcode project when changing `project.yml` and commit both.
- `apps/server/` has a separate workspace and lockfile. Keep the server and its Linux releases independent of desktop dependencies.
- `tools/design-labs/` contains the desktop and iPhone design mocks and their shared fixtures. Run them with their own npm package. Check affected labs locally. They have no CI jobs.
- `docs/` is the Mintlify documentation site covering shared core, Desktop, iPhone, Server, and interactive sequence diagrams (`docs/flows/*.mmd`). After editing any `.mmd` diagram or placement, run `python3 docs/flows/build.py` and verify `cd docs && npx mint validate && npx mint broken-links`.
- Compare upstream providers on demand with the [provider audit](.agents/skills/audit-t3-providers/SKILL.md). Its checkout and dependencies are separate from regular development and CI.

## Build and verification

Run focused tests during development. For shared Rust changes, run `cargo fmt --all -- --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, and `cargo test --locked --workspace` at the root. Use the app's own commands for app changes. Verify desktop panel changes in the packaged app as well as in the panel. Keep evidence of user-visible changes with the review.

Since 2026-11-26, Conn's native Apple clients (`apps/gpui` and `apps/ios`) build, test and sign directly on Nick's Mac, not in `nick-vm`. Use a task checkout under `~/apps` and build from the command line into it. Create a simulator for this task, pass its UDID to each iOS build or test, and delete it afterwards. Leave other people's simulator sessions, Xcode, and apps alone.

Use a separate state directory and disposable projects for server tests. Never start a test server on an installed server's database, pairing credentials or provider accounts. Track the processes you start and stop only those processes. Keep user state and build products out of Git.

Use a separate worktree for concurrent work. Do not force-push main. Open a pull request only when asked. Explain the problem, the change and how you verified it. Keep plans, scratch files and review screenshots out of the source tree.

### Build and disk hygiene

Follow [rust-build-hygiene](.agents/skills/rust-build-hygiene/SKILL.md) before any `cargo` run, on every build machine. Each host's free-disk floor, Rust builder concurrency cap, shared targets and disk guard live in that host's configuration and in Recall, not here.

**Build output.** Check free disk before each cargo build and stop under the host's floor. Use `CARGO_INCREMENTAL=0` for one-shot check, clippy and test runs. Don't run `--release` builds outside `tools/check.sh` and release scripts, and afterwards run `cargo clean --release` only on a private target you own, never on a shared `CARGO_TARGET_DIR`. Remove your own target when your branch merges or you go idle. When you seed a target by copying, keep its `CACHEDIR.TAG`. In a shared target, touch changed sources before you build and check the test count.

Stay within the host's concurrency cap. Never clear another checkout's target or a shared build cache. Enable only the features you use. Change Cargo profiles and `.cargo/config.toml` only in a dedicated PR. When you find a new build or disk pitfall, update the skill in a PR.
