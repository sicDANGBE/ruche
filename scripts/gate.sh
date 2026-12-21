#!/bin/sh
# Contrôles de qualité lancés avant chaque commit.
set -eu
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check 2>&1 | tail -1
cargo test --workspace 2>&1 | grep -E "^test result|FAILED|panicked" | grep -v " 0 passed; 0 failed; 0 ignored" || true
cargo test --workspace --quiet >/dev/null 2>&1
echo "gate: OK"
