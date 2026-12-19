#!/bin/sh
# Lance les contrôles, puis commite seulement s'ils passent.
# Usage : scripts/commit.sh "message"
set -eu
cargo fmt --all
if ! scripts/gate.sh > /tmp/ruche-gate.log 2>&1; then
  grep -E "^error|^warning|FAILED|panicked" -A6 /tmp/ruche-gate.log | head -40
  echo "gate: ÉCHEC, rien n'est commité"
  exit 1
fi
grep -E "^test result" /tmp/ruche-gate.log | grep -v " 0 passed; 0 failed; 0 ignored" || true
git add -A
git commit -q -m "$1

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>
Claude-Session: https://claude.ai/code/session_019VzKTLCaE26PmXgRknMWbs"
git push -q 2>&1 | tail -1
git log --oneline | head -1
