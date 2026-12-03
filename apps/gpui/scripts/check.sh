#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "==> cargo fmt --all -- --check"
cargo fmt --all -- --check

echo "==> cargo clippy --workspace --all-targets -- -D warnings"
cargo clippy --workspace --all-targets -- -D warnings

echo "==> cargo test --workspace"
cargo test --workspace

# Drives the annotation overlay in headless Chrome; the tests skip themselves when Chrome is missing.
echo "==> annotation overlay browser tests"
if command -v node >/dev/null 2>&1; then
  node --test crates/conn-app/src/panels/browser_annotation_overlay.test.mjs
else
  echo "skipped: node is not installed"
fi

# The shared GPUI-free core (conn-client, conn-state, conn-theme, conn-orbit, conn-ffi) is its own
# workspace at the repo root.
cd "$ROOT/../.."
echo "==> shared crates: cargo fmt --all -- --check"
cargo fmt --all -- --check
echo "==> shared crates: cargo clippy --workspace --all-targets -- -D warnings"
cargo clippy --workspace --all-targets -- -D warnings
echo "==> shared crates: cargo test --workspace"
cargo test --workspace

echo "==> all checks passed"
