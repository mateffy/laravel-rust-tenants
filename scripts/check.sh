#!/usr/bin/env bash
# Runs every static check that CI runs. Tests run separately: `cargo test`, or
# `scripts/coverage.sh` for all databases.
#
# Tools: rustfmt and clippy (rust-toolchain.toml), plus
#   cargo install --locked cargo-deny cargo-machete taplo-cli typos-cli
set -euo pipefail
cd "$(dirname "$0")/.."

step() { printf '\n== %s\n' "$1"; }

step "rustfmt"
cargo fmt --check
step "clippy"
cargo clippy --all-targets --all-features -- -D warnings
step "each database feature on its own"
for feature in postgres mysql sqlite; do
  cargo check --quiet --no-default-features --features "$feature"
done
step "docs"
RUSTDOCFLAGS="-D warnings" cargo doc --quiet --no-deps --all-features
step "taplo (TOML format)"
taplo fmt --check
step "typos (spelling)"
typos
step "cargo-machete (unused dependencies)"
cargo machete
step "cargo-deny (advisories, licenses, sources)"
cargo deny check

printf '\nAll checks passed.\n'
