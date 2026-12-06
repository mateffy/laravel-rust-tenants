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
cargo fmt --all --check
step "clippy"
cargo clippy --workspace --all-targets --all-features -- -D warnings
step "each database feature on its own"
for package in laravel-tenants laravel-tenants-domains; do
  for feature in postgres mysql sqlite; do
    cargo check --quiet --package "$package" --no-default-features --features "$feature"
  done
done
step "docs"
RUSTDOCFLAGS="-D warnings" cargo doc --quiet --no-deps --workspace --all-features
step "taplo (TOML format)"
taplo fmt --check
step "typos (spelling)"
typos
step "cargo-machete (unused dependencies)"
cargo machete
step "cargo-deny (advisories, licenses, sources)"
cargo deny check

printf '\nAll checks passed.\n'
