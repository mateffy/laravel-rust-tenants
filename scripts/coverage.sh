#!/usr/bin/env bash
# Runs every test on each database with coverage, then merges the results into one report.
#
#   scripts/coverage.sh --summary-only
#   TENANCY_TEST_DRIVERS="sqlite postgres" scripts/coverage.sh --html
#
# Arguments go to `cargo llvm-cov report`.
set -euo pipefail
cd "$(dirname "$0")/.."

# A full clean: instrumented binaries from earlier runs would be merged into the report.
cargo llvm-cov clean --workspace
for driver in ${TENANCY_TEST_DRIVERS:-sqlite postgres postgres-schemas mysql}; do
  echo "== $driver"
  TENANCY_TEST_DRIVER="$driver" cargo llvm-cov --no-report --workspace --all-features
done
cargo llvm-cov report "$@"
