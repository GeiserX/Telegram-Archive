#!/usr/bin/env bash
# Replay the recorded HTTP cases against the Rust viewer with rust-anything.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
WORK="$ROOT/tmp/http-replay"
rm -rf "$WORK"
mkdir -p "$WORK/rust"
cp -a "$ROOT/rust/app-cases-http" "$WORK/rust/app-cases"

rust-anything app replay "$WORK" \
  --build "$ROOT/rust/scripts/replay-viewer.sh"
