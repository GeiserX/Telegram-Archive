#!/usr/bin/env bash
# PostgreSQL end-to-end parity: separate Python-migrated and Rust-migrated
# databases, schema comparison, account merge, then the same HTTP parity and
# search matrix as the SQLite script.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PYTHON="${PYTHON:-$ROOT/tmp/ta-venv/bin/python}"
PG_CONTAINER="${PG_CONTAINER:-ta-align-pg}"
PG_PORT="${PG_PORT:-55432}"
PG_USER="${PG_USER:-telegram}"
PG_PASSWORD="${PG_PASSWORD:-test}"
PY_DB="${PY_DB:-agentb_py}"
RS_DB="${RS_DB:-agentb_rs}"
PY_URL="postgresql://${PG_USER}:${PG_PASSWORD}@127.0.0.1:${PG_PORT}/${PY_DB}"
RS_URL="postgresql://${PG_USER}:${PG_PASSWORD}@127.0.0.1:${PG_PORT}/${RS_DB}"
# The Rust binary accepts postgres:// and postgresql://; keep postgres:// for it.
RS_RUST_URL="postgres://${PG_USER}:${PG_PASSWORD}@127.0.0.1:${PG_PORT}/${RS_DB}"
PY_PORT="${PY_PORT:-8931}"
RS_PORT="${RS_PORT:-8932}"
WORK="$ROOT/tmp/agent-b/pg-work"
PG_BACKUP="${PG_BACKUP:-$ROOT/tmp/agent-b/pg}"
SRC_DB="${SRC_DB:-$ROOT/tmp/align-data/backups/telegram_backup.db}"
SESSION_TOKEN="align-pg-session-0123456789abcdef"
CHAT_REF="KH3eIwKrs3tHSMlfdM7lSQ"

mkdir -p "$WORK" "$PG_BACKUP"

PSQL=(docker exec -i "$PG_CONTAINER" psql -U "$PG_USER")
psql_db() { "${PSQL[@]}" -d "$1" -t -A -c "$2"; }

validate() {
  local db="$1" name="$2"
  psql_db "$db" "select table_name,column_name,data_type,is_nullable,coalesce(column_default,'') from information_schema.columns where table_schema='public' order by 1,2" > "$WORK/$name.cols"
  psql_db "$db" "select tablename,indexname,indexdef from pg_indexes where schemaname='public' order by 1,2" > "$WORK/$name.idx"
  psql_db "$db" "select conrelid::regclass::text,conname,contype,pg_get_constraintdef(oid) from pg_constraint where connamespace='public'::regnamespace order by 1,2" > "$WORK/$name.con"
  psql_db "$db" "select * from accounts order by id" > "$WORK/$name.acc"
}

PY_PID=""
RS_PID=""
STATUS=0

cleanup() {
  [ -n "$PY_PID" ] && kill "$PY_PID" 2>/dev/null || true
  [ -n "$RS_PID" ] && kill "$RS_PID" 2>/dev/null || true
  wait "$PY_PID" "$RS_PID" 2>/dev/null || true
}
on_exit() {
  local rc=$?
  cleanup
  if [ "$rc" -eq 0 ] && [ "$STATUS" -eq 0 ]; then
    echo "POSTGRES PARITY: OK"
  else
    echo "POSTGRES PARITY: FAIL"
  fi
  if [ "$rc" -ne 0 ]; then
    exit "$rc"
  fi
  exit "$STATUS"
}
trap on_exit EXIT

show_logs() {
  echo "--- python viewer log ($WORK/python.log) ---" >&2
  tail -n 40 "$WORK/python.log" 2>/dev/null || true
  echo "--- rust viewer log ($WORK/rust.log) ---" >&2
  tail -n 40 "$WORK/rust.log" 2>/dev/null || true
}

wait_health() {
  local port="$1" pid="$2" name="$3"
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
if ! docker inspect "$PG_CONTAINER" >/dev/null 2>&1; then
  echo "FAIL: container $PG_CONTAINER is not available" >&2
  exit 1
fi
if curl -fsS "http://127.0.0.1:$PY_PORT/api/health" >/dev/null 2>&1 ||
   curl -fsS "http://127.0.0.1:$RS_PORT/api/health" >/dev/null 2>&1; then
  echo "FAIL: port $PY_PORT or $RS_PORT is already serving; stop the old viewer" >&2
  exit 1
fi

echo "== recreating databases $PY_DB and $RS_DB"
"${PSQL[@]}" -d postgres -c "select pg_terminate_backend(pid) from pg_stat_activity where datname in ('$PY_DB','$RS_DB')" >/dev/null 2>&1 || true
"${PSQL[@]}" -d postgres -c "drop database if exists $PY_DB" >/dev/null 2>&1 || true
"${PSQL[@]}" -d postgres -c "drop database if exists $RS_DB" >/dev/null 2>&1 || true
"${PSQL[@]}" -d postgres -c "create database $PY_DB" >/dev/null
"${PSQL[@]}" -d postgres -c "create database $RS_DB" >/dev/null

echo "== migrating $PY_DB with the Python migrate command"
if ! DATABASE_URL="$PY_URL" BACKUP_PATH="$WORK/py-migrate" \
  "$PYTHON" -m telegram_archive migrate >"$WORK/py-migrate.log" 2>&1; then
  echo "FAIL: Python migrate failed" >&2
  tail -n 40 "$WORK/py-migrate.log" >&2
  exit 1
fi
tail -n 1 "$WORK/py-migrate.log"

echo "== migrating $RS_DB with the Rust migrate command"
if ! DATABASE_URL="$RS_URL" BACKUP_PATH="$WORK/rs-migrate" \
  "$ROOT/rust/target/release/telegram-archive" migrate >"$WORK/rs-migrate.log" 2>&1; then
  echo "FAIL: Rust migrate failed" >&2
  tail -n 40 "$WORK/rs-migrate.log" >&2
  exit 1
fi
tail -n 1 "$WORK/rs-migrate.log"

echo "== comparing schema and seeded accounts row"
validate "$PY_DB" "py"
validate "$RS_DB" "rs"

DIFF_LINES=0
compare() {
  local name="$1"
  if diff -u "$WORK/py.$name" "$WORK/rs.$name" > "$WORK/$name.diff"; then
    echo "ok   $name (0 diff lines)"
  else
    local lines
    lines=$(grep -cE '^[+-][^+-]' "$WORK/$name.diff" || true)
    DIFF_LINES=$((DIFF_LINES + lines))
    echo "DIFF $name ($lines diff lines)"
    sed -n '1,80p' "$WORK/$name.diff"
  fi
}
compare cols
compare idx
compare con
compare acc
echo "schema/accounts diff lines: $DIFF_LINES"
if [ "$DIFF_LINES" -ne 0 ]; then
  echo "FAIL: Python and Rust migrations produced different schemas" >&2
  STATUS=1
else
  echo "seeded accounts row: $(cat "$WORK/rs.acc")"
fi

echo "== setting target account on the Rust-created database"
psql_db "$RS_DB" "update accounts set telegram_user_id=900002, label='target' where id=1" >/dev/null

echo "== merging the SQLite fixture into $RS_DB with the Python merge command"
rm -rf "$PG_BACKUP"
mkdir -p "$PG_BACKUP"
DATABASE_URL="$RS_URL" BACKUP_PATH="$PG_BACKUP" \
  "$PYTHON" -m telegram_archive merge --source "$SRC_DB" 2>&1 | tee "$WORK/merge.log"

echo "== inserting viewer session $SESSION_TOKEN"
DATABASE_URL="postgresql+asyncpg://${PG_USER}:${PG_PASSWORD}@127.0.0.1:${PG_PORT}/${RS_DB}" \
  "$PYTHON" - <<'PY'
import asyncio
import time

from telegram_archive.db import close_adapter, get_adapter, init_database


async def main():
    await init_database()
    db = await get_adapter()
    now = time.time()
    await db.save_session(
        token="align-pg-session-0123456789abcdef",
        username="admin",
        role="master",
        allowed_chat_ids=None,
        created_at=now,
        last_accessed=now,
        no_download=0,
    )
    await close_adapter()


asyncio.run(main())
PY
psql_db "$RS_DB" "select token from viewer_sessions" | grep -qx "$SESSION_TOKEN"
echo "session row present"

echo "== starting viewers on 127.0.0.1:$PY_PORT and 127.0.0.1:$RS_PORT"
BACKUP_PATH="$PG_BACKUP" \
  VIEWER_USERNAME=admin VIEWER_PASSWORD=testpass VIEWER_TIMEZONE=Europe/Madrid \
  DATABASE_URL="$RS_URL" \
  "$PYTHON" -m uvicorn telegram_archive.web.main:app \
  --host 127.0.0.1 --port "$PY_PORT" >"$WORK/python.log" 2>&1 &
PY_PID=$!

BACKUP_PATH="$PG_BACKUP" \
  VIEWER_USERNAME=admin VIEWER_PASSWORD=testpass VIEWER_TIMEZONE=Europe/Madrid \
  DATABASE_URL="$RS_RUST_URL" \
  "$ROOT/rust/target/release/telegram-archive" viewer \
  --host 127.0.0.1 --port "$RS_PORT" >"$WORK/rust.log" 2>&1 &
RS_PID=$!

wait_health "$PY_PORT" "$PY_PID" "python viewer"
wait_health "$RS_PORT" "$RS_PID" "rust viewer"

echo "== parity.py"
parity_rc=0
parity_out=$("$PYTHON" "$ROOT/rust/scripts/parity.py" \
  --python-url "http://127.0.0.1:$PY_PORT" \
  --rust-url "http://127.0.0.1:$RS_PORT" \
  --password testpass 2>&1) || parity_rc=$?
printf '%s\n' "$parity_out"
if [ "$parity_rc" -ne 0 ] || ! grep -q '38/38 checks match' <<<"$parity_out"; then
  echo "FAIL: parity.py did not report 38/38" >&2
  STATUS=1
fi

echo "== search matrix and changes-cursor cross-check"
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
  STATUS=1
fi

exit "$STATUS"
