#!/usr/bin/env bash
# Replay the recorded HTTP cases against the Rust viewer with rust-anything.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="$ROOT/tmp/http-replay"
rm -rf "$WORK"
mkdir -p "$WORK/rust"
cp -a "$ROOT/tests/http-cases" "$WORK/rust/app-cases"

# The replay harness may run the server from a scratch working directory, so
# hand it an absolute archive path instead of a relative one.
export BACKUP_PATH="${BACKUP_PATH:-$ROOT/tmp/align-data/backups}"

rust-anything app replay "$WORK" \
  --build "$ROOT/scripts/replay-viewer.sh"
