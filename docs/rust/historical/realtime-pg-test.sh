#!/usr/bin/env bash
# End-to-end realtime proof:
#  1. Two Rust viewers on the SAME PostgreSQL database, both LISTENing on
#     telegram_updates, each with an authenticated websocket subscribed to one
#     chat. A single pg_notify() must reach both sockets with the same frame.
#  2. A SQLite viewer, where /internal/push (secret-authenticated) must still
#     broadcast to a subscribed websocket.
#
# Requires the ta-align-pg container used by the other parity scripts.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN="${BIN:-$ROOT/rust/target/debug/telegram-archive}"
PG_CONTAINER="${PG_CONTAINER:-ta-align-pg}"
PG_PORT="${PG_PORT:-55432}"
PG_USER="${PG_USER:-telegram}"
PG_PASSWORD="${PG_PASSWORD:-test}"
PG_DB="${PG_DB:-realtime_$$}"
PORT_A="${PORT_A:-8961}"
PORT_B="${PORT_B:-8962}"
PORT_SQLITE="${PORT_SQLITE:-8963}"
WORK="${WORK:-$ROOT/tmp/realtime-l}"
CHAT_ID="${CHAT_ID:-424242}"
CHAT_REF="${CHAT_REF:-rt-realtime-ref}"
PUSH_SECRET="${PUSH_SECRET:-realtime-test-secret}"

if [ ! -x "$BIN" ]; then
  echo "viewer binary not found at $BIN (set BIN=...)" >&2
  exit 1
fi
if ! docker inspect "$PG_CONTAINER" >/dev/null 2>&1; then
  echo "PostgreSQL container $PG_CONTAINER is not available" >&2
  exit 1
fi

rm -rf "$WORK"
mkdir -p "$WORK/pg-backup" "$WORK/sqlite-backup" "$WORK/sqlite"
PIDS=()
cleanup() {
  for pid in "${PIDS[@]:-}"; do
    kill "$pid" 2>/dev/null || true
  done
  wait 2>/dev/null || true
  docker exec -i "$PG_CONTAINER" psql -U "$PG_USER" -d postgres \
    -c "select pg_terminate_backend(pid) from pg_stat_activity where datname = '$PG_DB'" \
    -c "drop database if exists $PG_DB" >/dev/null 2>&1 || true
}
trap cleanup EXIT

PSQL=(docker exec -i "$PG_CONTAINER" psql -U "$PG_USER")
psql_db() { "${PSQL[@]}" -d "$PG_DB" -t -A -c "$1"; }

echo "== recreating database $PG_DB"
"${PSQL[@]}" -d postgres -c "drop database if exists $PG_DB" >/dev/null
"${PSQL[@]}" -d postgres -c "create database $PG_DB" >/dev/null

PG_URL="postgres://${PG_USER}:${PG_PASSWORD}@127.0.0.1:${PG_PORT}/${PG_DB}"

wait_health() {
  local port="$1" name="$2"
  for _ in $(seq 1 120); do
    if curl -fsS "http://127.0.0.1:$port/api/health" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.25
  done
  echo "FAIL: $name did not become healthy on port $port" >&2
  tail -n 40 "$WORK/$name.log" >&2 || true
  return 1
}

start_viewer() {
  local name="$1" port="$2" url="$3" backup="$4" secret="${5:-}"
  env \
    DATABASE_URL="$url" \
    BACKUP_PATH="$backup" \
    VIEWER_USERNAME=admin \
    VIEWER_PASSWORD=testpass \
    VIEWER_HOST=127.0.0.1 \
    VIEWER_PORT="$port" \
    INTERNAL_PUSH_SECRET="$secret" \
    "$BIN" viewer --host 127.0.0.1 --port "$port" \
    >"$WORK/$name.log" 2>&1 &
  PIDS+=("$!")
  wait_health "$port" "$name"
}

echo "== starting two PostgreSQL viewers on $PG_URL (ports $PORT_A/$PORT_B)"
start_viewer pg-a "$PORT_A" "$PG_URL" "$WORK/pg-backup"
start_viewer pg-b "$PORT_B" "$PG_URL" "$WORK/pg-backup"

echo "== seeding account and chat"
psql_db "INSERT INTO accounts (id, label) VALUES (1, 'default') ON CONFLICT (id) DO NOTHING" >/dev/null
psql_db "INSERT INTO chats (account_id, id, ref, type, title, last_synced_message_id, created_at, updated_at)
         VALUES (1, $CHAT_ID, '$CHAT_REF', 'group', 'Realtime proof', 0, now(), now())
         ON CONFLICT (account_id, id) DO UPDATE SET ref = EXCLUDED.ref" >/dev/null

echo "== starting SQLite viewer on port $PORT_SQLITE"
start_viewer sqlite "$PORT_SQLITE" "sqlite://$WORK/sqlite/archive.db" "$WORK/sqlite-backup" "$PUSH_SECRET"
python3 - "$WORK/sqlite/archive.db" "$CHAT_ID" "$CHAT_REF" <<'PY'
import sqlite3, sys
path, chat_id, chat_ref = sys.argv[1], int(sys.argv[2]), sys.argv[3]
conn = sqlite3.connect(path)
conn.execute(
    "INSERT OR REPLACE INTO chats (account_id, id, ref, type, title, last_synced_message_id, is_forum, is_archived, created_at, updated_at)"
    " VALUES (1, ?, ?, 'group', 'Realtime proof', 0, 0, 0, datetime('now'), datetime('now'))",
    (chat_id, chat_ref),
)
conn.commit()
PY

echo "== opening authenticated websockets and firing one pg_notify"
"${ROOT}/tmp/ta-venv/bin/python" - "$PG_CONTAINER" "$PG_USER" "$PG_DB" \
  "$PORT_A" "$PORT_B" "$PORT_SQLITE" "$CHAT_REF" "$CHAT_ID" "$PUSH_SECRET" <<'PY'
import asyncio
import json
import subprocess
import sys
import urllib.request
import urllib.error

import websockets

PG_CONTAINER, PG_USER, PG_DB = sys.argv[1:4]
PORT_A, PORT_B, PORT_SQLITE = map(int, sys.argv[4:7])
CHAT_REF = sys.argv[7]
CHAT_ID = int(sys.argv[8])
PUSH_SECRET = sys.argv[9]


def login(port):
    body = json.dumps({"username": "admin", "password": "testpass"}).encode()
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}/api/login",
        data=body,
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        cookie = response.headers.get("Set-Cookie", "")
    assert cookie, f"no session cookie from port {port}"
    return cookie.split(";", 1)[0]


async def subscribe(port):
    cookie = login(port)
    ws = await websockets.connect(
        f"ws://127.0.0.1:{port}/ws/updates",
        additional_headers={"Cookie": cookie},
    )
    await ws.send(json.dumps({"action": "subscribe", "chat_ref": CHAT_REF}))
    ack = json.loads(await asyncio.wait_for(ws.recv(), timeout=10))
    assert ack.get("type") == "subscribed", ack
    return ws


PAYLOAD = json.dumps({
    "type": "new_message",
    "chat_id": CHAT_ID,
    "account_id": 1,
    "data": {"message": {"id": 9001, "chat_id": CHAT_ID, "text": "live hello", "date": "2026-01-02T03:04:05"}},
})


def pg_notify(payload):
    statement = f"SELECT pg_notify('telegram_updates', $rt${payload}$rt$)"
    subprocess.run(
        ["docker", "exec", "-i", PG_CONTAINER, "psql", "-U", PG_USER, "-d", PG_DB, "-c", statement],
        check=True,
        stdout=subprocess.DEVNULL,
    )


def http_push(port, payload):
    request = urllib.request.Request(
        f"http://127.0.0.1:{port}/internal/push",
        data=payload.encode(),
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {PUSH_SECRET}",
        },
        method="POST",
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        assert response.status == 200, response.status


async def main():
    ws_a = await subscribe(PORT_A)
    ws_b = await subscribe(PORT_B)
    try:
        # Both listeners must already be connected before the NOTIFY.
        await asyncio.sleep(1.0)
        pg_notify(PAYLOAD)
        frame_a = json.loads(await asyncio.wait_for(ws_a.recv(), timeout=10))
        frame_b = json.loads(await asyncio.wait_for(ws_b.recv(), timeout=10))
        for name, frame in (("8961", frame_a), ("8962", frame_b)):
            assert frame.get("type") == "new_message", (name, frame)
            assert frame.get("chat_ref") == CHAT_REF, (name, frame)
            assert frame["message"]["text"] == "live hello", (name, frame)
        assert frame_a == frame_b, (frame_a, frame_b)
        print("PG LISTEN -> TWO VIEWERS: OK")
        print("  viewer 8961 frame:", json.dumps(frame_a, sort_keys=True))
        print("  viewer 8962 frame:", json.dumps(frame_b, sort_keys=True))
    finally:
        await ws_a.close()
        await ws_b.close()

    ws_sqlite = await subscribe(PORT_SQLITE)
    try:
        http_push(PORT_SQLITE, PAYLOAD)
        frame = json.loads(await asyncio.wait_for(ws_sqlite.recv(), timeout=10))
        assert frame.get("type") == "new_message", frame
        assert frame.get("chat_ref") == CHAT_REF, frame
        assert frame["message"]["text"] == "live hello", frame
        print("SQLITE /internal/push -> WEBSOCKET: OK")
        print("  viewer 8963 frame:", json.dumps(frame, sort_keys=True))
    finally:
        await ws_sqlite.close()


asyncio.run(main())
PY

echo "REALTIME: OK"
