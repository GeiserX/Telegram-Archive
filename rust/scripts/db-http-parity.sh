#!/usr/bin/env bash
# SQLite end-to-end parity: same archive, Python viewer vs Rust viewer.
#
# Copies the alignment fixture (DB + media) into tmp/agent-b/sqlite, runs both
# viewers against the copy, compares the JSON API (parity.py, 38 checks), then
# compares a search matrix and cross-checks the changes-feed cursor both ways.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PYTHON="${PYTHON:-$ROOT/tmp/ta-venv/bin/python}"
PY_PORT="${PY_PORT:-8921}"
RS_PORT="${RS_PORT:-8922}"
WORK="$ROOT/tmp/agent-b/sqlite"
SRC_DB="${SRC_DB:-$ROOT/tmp/align-data/backups/telegram_backup.db}"
SRC_MEDIA="${SRC_MEDIA:-$ROOT/tmp/align-data/backups/media}"
SESSION_TOKEN="align-session-token-0123456789abcdef"
CHAT_REF="KH3eIwKrs3tHSMlfdM7lSQ"

mkdir -p "$WORK"
rm -f "$WORK/telegram_backup.db" "$WORK/telegram_backup.db-wal" "$WORK/telegram_backup.db-shm"
rm -rf "$WORK/media"

# Copy through SQLite's backup API so a live WAL is consistent.
python3 - "$SRC_DB" "$WORK/telegram_backup.db" <<'PY'
import sqlite3, sys
src = sqlite3.connect(sys.argv[1])
dst = sqlite3.connect(sys.argv[2])
src.backup(dst)
dst.close()
src.close()
PY
cp -rf "$SRC_MEDIA" "$WORK/media"

PY_PID=""
RS_PID=""
cleanup() {
  [ -n "$PY_PID" ] && kill "$PY_PID" 2>/dev/null || true
  [ -n "$RS_PID" ] && kill "$RS_PID" 2>/dev/null || true
  wait "$PY_PID" "$RS_PID" 2>/dev/null || true
}
trap cleanup EXIT

show_logs() {
  echo "--- python viewer log ($WORK/python.log) ---" >&2
  tail -n 40 "$WORK/python.log" 2>/dev/null || true
  echo "--- rust viewer log ($WORK/rust.log) ---" >&2
  tail -n 40 "$WORK/rust.log" 2>/dev/null || true
}

wait_health() {
  local port="$1" log="$2" pid="$3" name="$4"
  for _ in $(seq 1 120); do
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "FAIL: $name exited before becoming healthy" >&2
      show_logs
      return 1
    fi
    if curl -fsS "http://127.0.0.1:$port/api/health" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.5
  done
  echo "FAIL: $name did not become healthy on port $port" >&2
  show_logs
  return 1
}

if [ ! -x "$PYTHON" ]; then
  echo "Python venv not found at $PYTHON; set PYTHON=..." >&2
  exit 1
fi

if curl -fsS "http://127.0.0.1:$PY_PORT/api/health" >/dev/null 2>&1 ||
   curl -fsS "http://127.0.0.1:$RS_PORT/api/health" >/dev/null 2>&1; then
  echo "FAIL: port $PY_PORT or $RS_PORT is already serving; stop the old viewer" >&2
  exit 1
fi

env -u DATABASE_URL BACKUP_PATH="$WORK" \
  VIEWER_USERNAME=admin VIEWER_PASSWORD=testpass VIEWER_TIMEZONE=Europe/Madrid \
  "$PYTHON" -m uvicorn telegram_archive.web.main:app \
  --host 127.0.0.1 --port "$PY_PORT" >"$WORK/python.log" 2>&1 &
PY_PID=$!

env -u DATABASE_URL BACKUP_PATH="$WORK" \
  VIEWER_USERNAME=admin VIEWER_PASSWORD=testpass VIEWER_TIMEZONE=Europe/Madrid \
  "$ROOT/rust/target/release/telegram-archive" viewer \
  --host 127.0.0.1 --port "$RS_PORT" >"$WORK/rust.log" 2>&1 &
RS_PID=$!

wait_health "$PY_PORT" "$WORK/python.log" "$PY_PID" "python viewer"
wait_health "$RS_PORT" "$WORK/rust.log" "$RS_PID" "rust viewer"

status=0
parity_rc=0
parity_out=$("$PYTHON" "$ROOT/rust/scripts/parity.py" \
  --python-url "http://127.0.0.1:$PY_PORT" \
  --rust-url "http://127.0.0.1:$RS_PORT" \
  --password testpass 2>&1) || parity_rc=$?
printf '%s\n' "$parity_out"
if [ "$parity_rc" -ne 0 ] || ! grep -q '38/38 checks match' <<<"$parity_out"; then
  echo "FAIL: parity.py did not report 38/38" >&2
  status=1
fi

matrix_rc=0
python3 - "http://127.0.0.1:$PY_PORT" "http://127.0.0.1:$RS_PORT" \
  "viewer_auth=$SESSION_TOKEN" "$CHAT_REF" <<'PY' || matrix_rc=$?
import json
import sys
import urllib.error
import urllib.parse
import urllib.request

py_url, rs_url, cookie, chat_ref = sys.argv[1:5]
queries = [
    "hello", "hel", "hell", "ello", "align", "post", "pos", "post two",
    "two", "covid-19", "example.org", "example", "org", "a b", "!!!",
]
chat_queries = ["post", "pos", "two", "example.org"]
failures = 0


def get(base, path):
    req = urllib.request.Request(base + path, headers={"Cookie": cookie})
    try:
        with urllib.request.urlopen(req, timeout=20) as response:
            return response.status, json.loads(response.read())
    except urllib.error.HTTPError as error:
        try:
            return error.code, json.loads(error.read() or b"{}")
        except Exception:
            return error.code, None
    except Exception as error:  # noqa: BLE001 - report, never abort the matrix
        return 0, {"error": str(error)}


def search_ids(body, key):
    if not isinstance(body, dict):
        return body
    if key == "results":
        return [
            (item.get("chat", {}).get("ref"), item.get("id"))
            for item in body.get("results", [])
        ]
    return [item.get("id") for item in body.get("messages", [])]


for query in queries:
    path = "/api/search/messages?q=" + urllib.parse.quote(query) + "&limit=50"
    py_status, py_body = get(py_url, path)
    rs_status, rs_body = get(rs_url, path)
    py_ids = search_ids(py_body, "results")
    rs_ids = search_ids(rs_body, "results")
    if py_status != 200 or rs_status != 200 or py_ids != rs_ids:
        failures += 1
        print(f"DIFF search {query!r}: python={py_status} {py_ids!r} rust={rs_status} {rs_ids!r}")
    else:
        print(f"ok   search {query!r} ({len(py_ids)} ids)")

for query in chat_queries:
    path = (
        f"/api/chats/{chat_ref}/messages?search="
        + urllib.parse.quote(query)
        + "&limit=50"
    )
    py_status, py_body = get(py_url, path)
    rs_status, rs_body = get(rs_url, path)
    py_ids = search_ids(py_body, "messages")
    rs_ids = search_ids(rs_body, "messages")
    if py_status != 200 or rs_status != 200 or py_ids != rs_ids:
        failures += 1
        print(f"DIFF chat {chat_ref} search {query!r}: python={py_status} {py_ids!r} rust={rs_status} {rs_ids!r}")
    else:
        print(f"ok   chat {chat_ref} search {query!r} ({len(py_ids)} ids)")

# The cursor is opaque and encrypted per service; each side must accept the
# other's next_cursor and still return at least one change.
py_status, py_body = get(py_url, "/api/changes?limit=1")
rs_status, rs_body = get(rs_url, "/api/changes?limit=1")
if py_status != 200 or rs_status != 200:
    failures += 1
    print(f"DIFF changes feed: python={py_status} rust={rs_status}")
else:
    py_cursor = py_body.get("next_cursor")
    rs_cursor = rs_body.get("next_cursor")
    if not py_body.get("changes") or not rs_body.get("changes"):
        failures += 1
        print("DIFF changes feed: a side returned no changes")
    if not py_cursor or not rs_cursor:
        failures += 1
        print("DIFF changes feed: a side returned no next_cursor")
    if py_cursor and rs_cursor:
        for label, base, cursor in (
            ("python cursor -> rust", rs_url, py_cursor),
            ("rust cursor -> python", py_url, rs_cursor),
        ):
            status, body = get(
                base,
                "/api/changes?limit=1&cursor=" + urllib.parse.quote(cursor),
            )
            changes = body.get("changes", []) if isinstance(body, dict) else []
            if status != 200 or not changes:
                failures += 1
                print(f"DIFF changes cursor {label}: status={status} changes={len(changes)}")
            else:
                print(f"ok   changes cursor {label} ({len(changes)} change)")

print(f"search/cursor mismatches: {failures}")
sys.exit(1 if failures else 0)
PY

if [ "$matrix_rc" -ne 0 ]; then
  echo "FAIL: search matrix or changes-cursor cross-check failed" >&2
  status=1
fi

if [ "$status" -eq 0 ]; then
  echo "SQLITE PARITY: OK"
else
  show_logs
  echo "SQLITE PARITY: FAIL"
fi
exit "$status"
