#!/usr/bin/env bash
# Start the Python and Rust viewers on the same archive, then compare their APIs.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PYTHON="${PYTHON:-$ROOT/tmp/ta-venv/bin/python}"
PY_PORT="${PY_PORT:-8901}"
RS_PORT="${RS_PORT:-8902}"
SRC_DB="${SRC_DB:-$ROOT/tmp/ta-data/backups/telegram_backup.db}"
WORK="$ROOT/tmp/parity"
mkdir -p "$WORK"
python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute("PRAGMA wal_checkpoint(TRUNCATE)"); c.close()' "$SRC_DB"
cp -f "$SRC_DB" "$WORK/telegram_backup.db"

export BACKUP_PATH="$WORK"
export VIEWER_USERNAME=admin
export VIEWER_PASSWORD=testpass
export VIEWER_TIMEZONE=Europe/Madrid

if [ ! -x "$PYTHON" ]; then
  echo "Python venv not found at $PYTHON; set PYTHON=..." >&2
  exit 1
fi

cleanup() {
  kill "$PY_PID" "$RS_PID" 2>/dev/null || true
}
trap cleanup EXIT

"$PYTHON" -m uvicorn telegram_archive.web.main:app --host 127.0.0.1 --port "$PY_PORT" >"$WORK/python.log" 2>&1 &
PY_PID=$!

cargo build --manifest-path "$ROOT/rust/Cargo.toml" --quiet --bin telegram-archive
"$ROOT/rust/target/debug/telegram-archive" viewer --host 127.0.0.1 --port "$RS_PORT" >"$WORK/rust.log" 2>&1 &
RS_PID=$!

for port in "$PY_PORT" "$RS_PORT"; do
  for _ in $(seq 1 60); do
    if curl -fsS "http://127.0.0.1:$port/api/health" >/dev/null 2>&1; then
      break
    fi
    sleep 0.5
  done
done

python3 "$ROOT/rust/scripts/parity.py" \
  --python-url "http://127.0.0.1:$PY_PORT" \
  --rust-url "http://127.0.0.1:$RS_PORT" "$@"
