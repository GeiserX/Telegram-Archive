#!/usr/bin/env bash
# Interactive cutover checklist from the Python app to the Rust binary.
# Every step says what to do, waits for Enter, and checks the result where it can.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="$ROOT/rust/target/release/telegram-archive"
SESSION_NAME="${SESSION_NAME:-telegram_backup}"
SESSION_DIR="${SESSION_DIR:-/data/session}"
SESSION_FILE="$SESSION_DIR/$SESSION_NAME.session"
JSON_SESSION="$SESSION_DIR/$SESSION_NAME.json"

step() {
  echo
  echo "== $1"
  echo "   $2"
  read -r -p "   Press Enter when done (Ctrl-C to stop) " _
}

check() {
  echo "   check: $1"
  shift
  if "$@"; then
    echo "   ok"
  else
    echo "   FAILED: $*" >&2
    return 1
  fi
}

step "1. Stop the Python containers" \
  "docker compose stop telegram-backup telegram-viewer"
if command -v docker >/dev/null 2>&1; then
  docker compose ps 2>/dev/null || true
fi

step "2. Copy the archive and database" \
  "Keep a restorable copy of /data before the Rust app writes to it: cp -a /data /data.python-backup"
check "archive copy exists" test -d /data.python-backup

step "3. Build the Rust binary" \
  "cargo build --release --manifest-path rust/Cargo.toml"
check "binary exists" test -x "$BIN"

step "4. Create or verify the schema" \
  "BACKUP_PATH=/data/backups $BIN migrate"
BACKUP_PATH="${BACKUP_PATH:-/data/backups}" "$BIN" migrate

step "5. Verify the archive" \
  "BACKUP_PATH=/data/backups $BIN status ; BACKUP_PATH=/data/backups $BIN list-chats"
BACKUP_PATH="${BACKUP_PATH:-/data/backups}" "$BIN" status || true

step "6. Start the Rust viewer on a side port" \
  "BACKUP_PATH=/data/backups VIEWER_USERNAME=admin VIEWER_PASSWORD=... $BIN viewer --port 8001"
echo "   Start it in another terminal, sign in, open a few chats, then come back."
read -r -p "   Press Enter once the viewer looks right " _
check "health endpoint" curl -fsS http://127.0.0.1:8001/api/health

step "7. Reuse the Telethon login (no new login)" \
  "Leave $SESSION_FILE in place; the Rust client imports it read-only on first use"
echo "   It reads the Telethon SQLite session and writes the grammers session to"
echo "   $JSON_SESSION. The .session file is never modified, moved or deleted, so"
echo "   it remains the rollback path. No \`auth\` is needed unless that import fails."
if [ -f "$SESSION_FILE" ]; then
  SESSION_SHA_BEFORE="$(sha256sum "$SESSION_FILE" | cut -d' ' -f1)"
else
  echo "   No Telethon session at $SESSION_FILE; check SESSION_NAME/SESSION_DIR."
fi

step "8. Run one Rust backup" \
  "BACKUP_PATH=/data/backups $BIN backup"
BACKUP_PATH="${BACKUP_PATH:-/data/backups}" "$BIN" backup
if [ -f "$SESSION_FILE" ]; then
  check "Telethon session untouched" \
    test "$SESSION_SHA_BEFORE" = "$(sha256sum "$SESSION_FILE" | cut -d' ' -f1)"
fi
check "grammers JSON session created" test -f "$JSON_SESSION"
echo "   If $JSON_SESSION is missing, the backup log above explains the import failure."
echo "   Only then run: BACKUP_PATH=/data/backups $BIN auth  (that is a fresh login)."
echo "   Compare chat counts and the newest messages with the Python viewer."

step "9. Switch production" \
  "Point docker-compose at Dockerfile.rust and start telegram-backup/telegram-viewer."
echo "   The Python image and the /data.python-backup copy are the way back."

echo
echo "Cutover checklist complete. Record what differed in rust/HANDOFF.md."
