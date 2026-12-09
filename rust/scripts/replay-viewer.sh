#!/usr/bin/env bash
# Start the Rust viewer for rust-anything HTTP replay.
# The replay harness runs this from a fresh working directory and passes the
# port through PORT; BACKUP_PATH is the copied archive inside that directory.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
exec env \
  BACKUP_PATH="${BACKUP_PATH:-tmp/align-data/backups}" \
  VIEWER_USERNAME="${VIEWER_USERNAME:-admin}" \
  VIEWER_PASSWORD="${VIEWER_PASSWORD:-testpass}" \
  VIEWER_TIMEZONE="${VIEWER_TIMEZONE:-Europe/Madrid}" \
  TA_ASSETS_DIR="$ROOT/telegram_archive/web" \
  "$ROOT/rust/target/debug/telegram-archive" viewer \
  --host 127.0.0.1 --port "${PORT:-8000}"
