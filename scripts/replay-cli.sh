#!/usr/bin/env bash
# Replay the recorded CLI cases against the release binary.
#
# rust-anything looks for `<repo>/rust/app-cases`, while this repository keeps
# the recorded cases in `tests/app-cases`. Create a temporary replay workspace
# with the expected layout instead of reintroducing a `rust/` source tree.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/target/release/telegram-archive"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

mkdir -p "$WORK/rust"
ln -s "$ROOT/tests/app-cases" "$WORK/rust/app-cases"

rust-anything app replay "$WORK" --build "$BIN" "$@"
