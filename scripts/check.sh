#!/bin/sh
# Runs the checks Linux CI runs: formatting, Clippy and the tests.
# The toolchain comes from rust-toolchain.toml, as in CI.
set -eu
cd "$(git rev-parse --show-toplevel)"

echo "==> cargo fmt --check"
cargo fmt --check
echo "==> cargo clippy"
cargo clippy --locked --all-targets -- -D warnings
echo "==> cargo test"
cargo test --locked
