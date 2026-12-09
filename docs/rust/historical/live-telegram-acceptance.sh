#!/usr/bin/env bash
# Live Telegram acceptance harness.
#
# Mode A (offline): import an existing Telethon `.session` into the Rust
# grammers JSON session and prove it is faithful, read-only and idempotent.
#
# Mode B (live, or --dry-run offline): run the Rust backup beside the Python
# backup on two copies of the same starting archive, then compare row counts,
# messages, media, sync counters and prove each viewer can open the other
# side's database.
#
# Everything is written under ./tmp (never /tmp) and the source archive is only
# read with cp/find/sha256sum. The script never builds anything: it uses the
# release binary at rust/target/release/telegram-archive.
#
# Usage:
#   TELETHON_SESSION=/path/to/telegram_backup.session \
#     bash rust/scripts/live-telegram-acceptance.sh session-import
#
#   TELEGRAM_API_ID=... TELEGRAM_API_HASH=... TELEGRAM_PHONE=... \
#   CONFIRM_LIVE=yes bash rust/scripts/live-telegram-acceptance.sh backup
#
#   bash rust/scripts/live-telegram-acceptance.sh backup --dry-run
#
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
RS="${RUST_BIN:-$ROOT/rust/target/release/telegram-archive}"
PY="${PYTHON:-$ROOT/tmp/ta-venv/bin/python}"
WORK_ROOT="$ROOT/tmp/live-acceptance"
SAMPLE_EXPORT="${SAMPLE_EXPORT:-$ROOT/tmp/sample-export}"
BACKUP_TIMEOUT_SECONDS="${BACKUP_TIMEOUT_SECONDS:-1200}"

PASS=0
FAIL=0
declare -a FAILED=()
VIEWER_PIDS=()

pass() {
  PASS=$((PASS + 1))
  printf 'PASS  %s\n' "$1"
}

fail() {
  FAIL=$((FAIL + 1))
  FAILED+=("$1")
  printf 'FAIL  %s\n' "$1"
  if [ -n "${2:-}" ]; then
    printf '%s\n' "$2" | sed 's/^/      /'
  fi
}

warn() {
  printf 'WARN  %s\n' "$1"
}

die() {
  printf 'ERROR: %s\n' "$*" >&2
  exit 2
}

cleanup() {
  local pid
  for pid in "${VIEWER_PIDS[@]:-}"; do
    [ -n "$pid" ] || continue
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  VIEWER_PIDS=()
}
trap cleanup EXIT INT TERM

require_tools() {
  local tool
  for tool in "$1" "$2" sha256sum timeout find curl; do
    command -v "$tool" >/dev/null 2>&1 || die "missing required executable: $tool"
  done
}

require_executable() {
  [ -x "$1" ] || die "not executable: $1 (build it first; this script does not build)"
}

require_file() {
  [ -f "$1" ] || die "missing file: $1"
}

require_dir() {
  [ -d "$1" ] || die "missing directory: $1"
}

# ---------------------------------------------------------------------------
# Shared Python helper: database snapshots and the compatibility diff.
# Written under the run workspace so it is inspectable and never installed.
# ---------------------------------------------------------------------------
write_db_helper() {
  local dest="$1"
  cat >"$dest" <<'PY'
#!/usr/bin/env python3
"""Snapshot an archive DB and diff two snapshots.

Snapshot fields are the acceptance contract:
  * per-table row counts
  * chat metadata plus max(message id) and the newest 20 messages per chat
  * every media row's identity and the required type/file_name/downloaded
  * sync_status counters
  * metadata key/values

Diff policy:
  * timestamps (created_at, updated_at, last_sync_date, *_time, *_at) are
    reported as normalized, never as data differences
  * chats.ref values are random by construction and are reported as normalized
  * Python's metadata.import_progress resume marker is implementation
    bookkeeping and is only ignored with --allow-import-progress (dry run)
  * everything else is a difference, including row counts, message text,
    sender, date, media type/file_name/downloaded and sync counters.
"""
import argparse
import json
import sqlite3
import sys
from collections import Counter


def connect(path):
    return sqlite3.connect(f"file:{path}?mode=ro", uri=True)


def table_names(conn):
    return [
        row[0]
        for row in conn.execute(
            "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name"
        )
    ]


def snapshot(path):
    conn = connect(path)
    snap = {
        "tables": {},
        "chats": {},
        "messages": {},
        "media": {},
        "sync_status": {},
        "metadata": {},
    }

    for table in table_names(conn):
        snap["tables"][table] = conn.execute(
            f'SELECT COUNT(*) FROM "{table}"'
        ).fetchone()[0]

    for row in conn.execute(
        "SELECT account_id,id,ref,type,title,username,first_name,last_name,"
        "participants_count,is_forum,is_archived,last_synced_message_id,"
        "description,created_at,updated_at FROM chats ORDER BY account_id,id"
    ):
        (
            aid,
            cid,
            ref,
            ctype,
            title,
            username,
            first_name,
            last_name,
            participants,
            is_forum,
            is_archived,
            last_synced,
            description,
            created_at,
            updated_at,
        ) = row
        snap["chats"][f"{aid}:{cid}"] = {
            "ref": ref,
            "type": ctype,
            "title": title,
            "username": username,
            "first_name": first_name,
            "last_name": last_name,
            "participants_count": participants,
            "is_forum": is_forum,
            "is_archived": is_archived,
            "last_synced_message_id": last_synced,
            "description": description,
            "created_at": created_at,
            "updated_at": updated_at,
        }

    for aid, cid in conn.execute(
        "SELECT account_id,id FROM chats ORDER BY account_id,id"
    ).fetchall():
        key = f"{aid}:{cid}"
        count, max_id = conn.execute(
            "SELECT COUNT(*),MAX(id) FROM messages WHERE account_id=? AND chat_id=?",
            (aid, cid),
        ).fetchone()
        rows = conn.execute(
            "SELECT id,sender_id,sender_name,date,text,is_outgoing,is_pinned,"
            "reply_to_msg_id FROM messages WHERE account_id=? AND chat_id=? "
            "ORDER BY id DESC LIMIT 20",
            (aid, cid),
        ).fetchall()
        snap["messages"][key] = {
            "count": count,
            "max_id": max_id,
            "rows": [
                dict(
                    zip(
                        (
                            "id",
                            "sender_id",
                            "sender_name",
                            "date",
                            "text",
                            "is_outgoing",
                            "is_pinned",
                            "reply_to_msg_id",
                        ),
                        row,
                    )
                )
                for row in rows
            ],
        }

    for row in conn.execute(
        "SELECT account_id,id,message_id,chat_id,type,file_name,file_size,"
        "mime_type,downloaded FROM media ORDER BY account_id,id"
    ):
        (
            aid,
            mid,
            message_id,
            chat_id,
            mtype,
            file_name,
            file_size,
            mime_type,
            downloaded,
        ) = row
        snap["media"][f"{aid}:{mid}"] = {
            "message_id": message_id,
            "chat_id": chat_id,
            "type": mtype,
            "file_name": file_name,
            "file_size": file_size,
            "mime_type": mime_type,
            "downloaded": downloaded,
        }

    for row in conn.execute(
        "SELECT account_id,chat_id,last_message_id,last_sync_date,message_count,"
        "full_sync_cursor,full_sync_completed_at FROM sync_status "
        "ORDER BY account_id,chat_id"
    ):
        aid, cid, last_id, last_date, count, cursor, completed = row
        snap["sync_status"][f"{aid}:{cid}"] = {
            "last_message_id": last_id,
            "message_count": count,
            "full_sync_cursor": cursor,
            "last_sync_date": last_date,
            "full_sync_completed_at": completed,
        }

    for key, value in conn.execute("SELECT key,value FROM metadata ORDER BY key"):
        snap["metadata"][key] = value

    conn.close()
    return snap


CHAT_TIMESTAMPS = {"created_at", "updated_at"}
SYNC_TIMESTAMPS = {"last_sync_date", "full_sync_completed_at"}
MESSAGE_FIELDS = (
    "text",
    "sender_id",
    "sender_name",
    "date",
    "is_outgoing",
    "is_pinned",
    "reply_to_msg_id",
)
MEDIA_FIELDS = (
    "message_id",
    "chat_id",
    "type",
    "file_name",
    "file_size",
    "mime_type",
    "downloaded",
)
SYNC_COUNTERS = ("last_message_id", "message_count", "full_sync_cursor")
REQUIRED_MEDIA_FIELDS = ("type", "file_name", "downloaded")


def is_timestamp_key(key):
    return key in {"stats_calculated_at", "last_backup_time"} or key.endswith(
        ("_at", "_time")
    )


def diff(left, right, left_label, right_label, allow_import_progress):
    diffs = []
    norm = Counter()
    norm_detail = {}

    def add(message):
        diffs.append(message)

    def normalized(category, detail):
        norm[category] += 1
        norm_detail.setdefault(category, detail)

    # Per-table row counts. `metadata` is a settings/bookkeeping table whose
    # keys are compared below, so its count is reported but not counted twice.
    table_diffs = 0
    for table in sorted(set(left["tables"]) | set(right["tables"])):
        if table == "metadata":
            continue
        a = left["tables"].get(table)
        b = right["tables"].get(table)
        if a != b:
            table_diffs += 1
            add(f"table {table} row count: {left_label}={a} {right_label}={b}")
    if left["tables"].get("metadata") != right["tables"].get("metadata"):
        normalized(
            "metadata-row-count",
            f"metadata rows {left_label}={left['tables'].get('metadata')} "
            f"{right_label}={right['tables'].get('metadata')}",
        )

    # Chats.
    for key in sorted(set(left["chats"]) | set(right["chats"])):
        a = left["chats"].get(key)
        b = right["chats"].get(key)
        if a is None or b is None:
            add(f"chat {key}: present only in {left_label if b is None else right_label}")
            continue
        if a.get("ref") != b.get("ref"):
            ref_a = a.get("ref")
            ref_b = b.get("ref")
            if not ref_a or not ref_b:
                add(
                    f"chat {key} ref: {left_label}={ref_a!r} "
                    f"{right_label}={ref_b!r}"
                )
            else:
                normalized("random-ref", f"chat {key} ref")
        for field, value in a.items():
            if field == "ref" or field in CHAT_TIMESTAMPS:
                if field in CHAT_TIMESTAMPS and value != b.get(field):
                    normalized("timestamps", f"chat {key} {field}")
                continue
            if value != b.get(field):
                add(
                    f"chat {key} {field}: {left_label}={value!r} "
                    f"{right_label}={b.get(field)!r}"
                )

    # Messages: per-chat count/max id plus newest 20 overlapping rows.
    for key in sorted(set(left["messages"]) | set(right["messages"])):
        a = left["messages"].get(key)
        b = right["messages"].get(key)
        if a is None or b is None:
            add(f"messages {key}: present only in {left_label if b is None else right_label}")
            continue
        if a["count"] != b["count"]:
            add(
                f"messages {key} count: {left_label}={a['count']} "
                f"{right_label}={b['count']}"
            )
        if a["max_id"] != b["max_id"]:
            add(
                f"messages {key} max(message id): {left_label}={a['max_id']} "
                f"{right_label}={b['max_id']}"
            )
        rows_a = {row["id"]: row for row in a["rows"]}
        rows_b = {row["id"]: row for row in b["rows"]}
        for mid in sorted(set(rows_a) & set(rows_b)):
            for field in MESSAGE_FIELDS:
                if rows_a[mid].get(field) != rows_b[mid].get(field):
                    add(
                        f"message {key}/{mid} {field}: "
                        f"{left_label}={rows_a[mid].get(field)!r} "
                        f"{right_label}={rows_b[mid].get(field)!r}"
                    )

    # Media.
    for key in sorted(set(left["media"]) | set(right["media"])):
        a = left["media"].get(key)
        b = right["media"].get(key)
        if a is None or b is None:
            add(f"media {key}: present only in {left_label if b is None else right_label}")
            continue
        for field in MEDIA_FIELDS:
            if a.get(field) != b.get(field):
                add(
                    f"media {key} {field}: {left_label}={a.get(field)!r} "
                    f"{right_label}={b.get(field)!r}"
                )

    # sync_status counters.
    for key in sorted(set(left["sync_status"]) | set(right["sync_status"])):
        a = left["sync_status"].get(key)
        b = right["sync_status"].get(key)
        if a is None or b is None:
            add(f"sync_status {key}: present only in {left_label if b is None else right_label}")
            continue
        for field in SYNC_COUNTERS:
            if a.get(field) != b.get(field):
                add(
                    f"sync_status {key} {field}: {left_label}={a.get(field)!r} "
                    f"{right_label}={b.get(field)!r}"
                )
        for field in SYNC_TIMESTAMPS:
            if a.get(field) != b.get(field):
                normalized("timestamps", f"sync_status {key} {field}")

    # Metadata key/value pairs.
    keys = set(left["metadata"]) | set(right["metadata"])
    for key in sorted(keys):
        a = left["metadata"].get(key)
        b = right["metadata"].get(key)
        if a == b:
            continue
        if key == "import_progress" and allow_import_progress:
            normalized(
                "python-import-bookkeeping",
                "metadata.import_progress (Python import resume marker)",
            )
            continue
        if is_timestamp_key(key):
            normalized("timestamps", f"metadata.{key}")
            continue
        add(f"metadata {key}: {left_label}={a!r} {right_label}={b!r}")

    return diffs, norm, norm_detail, table_diffs


def main():
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)

    snap = sub.add_parser("snapshot")
    snap.add_argument("database")
    snap.add_argument("output")

    df = sub.add_parser("diff")
    df.add_argument("left")
    df.add_argument("right")
    df.add_argument("--left-label", default="rust")
    df.add_argument("--right-label", default="python")
    df.add_argument("--allow-import-progress", action="store_true")

    ref = sub.add_parser("ref")
    ref.add_argument("database")

    args = parser.parse_args()

    if args.command == "snapshot":
        data = snapshot(args.database)
        with open(args.output, "w", encoding="utf-8") as handle:
            json.dump(data, handle, ensure_ascii=False, sort_keys=True)
        counts = data["tables"]
        print(
            f"snapshot {args.database}: {sum(counts.values())} rows across "
            f"{len(counts)} tables, {len(data['messages'])} chats, "
            f"{len(data['media'])} media"
        )
        return 0

    if args.command == "ref":
        conn = connect(args.database)
        row = conn.execute(
            "SELECT ref FROM chats ORDER BY "
            "(SELECT COUNT(*) FROM messages m WHERE m.account_id=chats.account_id "
            "AND m.chat_id=chats.id) DESC, id LIMIT 1"
        ).fetchone()
        conn.close()
        if not row or not row[0]:
            print("no chat with a ref", file=sys.stderr)
            return 1
        print(row[0])
        return 0

    with open(args.left, encoding="utf-8") as handle:
        left = json.load(handle)
    with open(args.right, encoding="utf-8") as handle:
        right = json.load(handle)

    diffs, norm, norm_detail, table_diffs = diff(
        left, right, args.left_label, args.right_label, args.allow_import_progress
    )

    print(f"TABLE ROW COUNTS: {table_diffs} difference(s)")
    print(
        f"DATA DIFFERENCES: {len(diffs)} "
        f"(showing all; snapshots keep the full record)"
    )
    for message in diffs:
        print(f"  DIFF {message}")

    print("NORMALIZED (allowed, not data differences):")
    print(
        "  policy: timestamps created_at/updated_at/last_sync_date/"
        "full_sync_completed_at/*_time/*_at are not compared"
    )
    print("  policy: chats.ref values are random and are not compared")
    if args.allow_import_progress:
        print(
            "  policy: metadata.import_progress is Python's internal import "
            "resume marker (dry-run only; not backup data)"
        )
    if not norm:
        print("  observed: none")
    else:
        for category in sorted(norm):
            detail = norm_detail.get(category, "")
            suffix = f" (e.g. {detail})" if detail else ""
            print(f"  observed {category}: {norm[category]} occurrence(s){suffix}")

    return 1 if diffs else 0


if __name__ == "__main__":
    raise SystemExit(main())
PY
  chmod +x "$dest"
}

# ---------------------------------------------------------------------------
# Viewer probe: health, login, one chat API call and the SPA shell.
# ---------------------------------------------------------------------------
write_viewer_helper() {
  local dest="$1"
  cat >"$dest" <<'PY'
#!/usr/bin/env python3
import http.cookiejar
import json
import sys
import urllib.error
import urllib.parse
import urllib.request

base, ref, label = sys.argv[1:4]
jar = http.cookiejar.CookieJar()
opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar))
failures = []


def request(path, data=None, headers=None):
    req = urllib.request.Request(base + path, data=data, headers=headers or {})
    try:
        with opener.open(req, timeout=20) as response:
            return response.status, response.headers, response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.headers, error.read()
    except Exception as error:  # connection refused, timeout, ...
        return 0, {}, str(error).encode()


def check(name, ok, detail=""):
    print(("PASS  " if ok else "FAIL  ") + f"{label} {name}" + (f" ({detail})" if detail else ""))
    if not ok:
        failures.append(name)


status, headers, body = request("/api/health")
try:
    health = json.loads(body)
except Exception:
    health = {}
check(
    "viewer /api/health",
    status == 200 and health.get("status") == "ok" and health.get("database") == "connected",
    f"status={status} body={body[:120]!r}",
)

status, headers, body = request(
    "/api/login",
    data=json.dumps({"username": "admin", "password": "testpass"}).encode(),
    headers={"Content-Type": "application/json"},
)
try:
    login = json.loads(body)
except Exception:
    login = {}
check(
    "viewer login",
    status == 200 and bool(login.get("success")),
    f"status={status} body={body[:120]!r}",
)

quoted = urllib.parse.quote(ref, safe="")
status, headers, body = request(f"/api/chats/{quoted}")
try:
    chat = json.loads(body)
except Exception:
    chat = {}
check(
    "viewer chat page API",
    status == 200 and isinstance(chat, dict) and bool(chat),
    f"status={status} ref={ref} body={body[:120]!r}",
)

status, headers, body = request("/")
content_type = headers.get("Content-Type", "") if headers else ""
check(
    "viewer chat page shell",
    status == 200 and "text/html" in content_type.lower() and b"<html" in body.lower(),
    f"status={status} content-type={content_type!r}",
)

raise SystemExit(1 if failures else 0)
PY
  chmod +x "$dest"
}

# ---------------------------------------------------------------------------
# Mode A: Telethon session import.
# ---------------------------------------------------------------------------
run_session_import() {
  local work="$WORK_ROOT/session-import"
  local telethon="${TELETHON_SESSION:-}"

  if [ -z "$telethon" ]; then
    die "TELETHON_SESSION is not set. Point it at an existing Telethon .session file, e.g.
  TELETHON_SESSION=/data/session/telegram_backup.session $0 session-import"
  fi
  require_file "$telethon"

  require_tools "$RS" "$PY"
  require_executable "$RS"
  require_executable "$PY"

  echo "== Mode A: Telethon session import =="
  echo "source session: $telethon"
  echo "workspace:      $work"
  echo

  rm -rf "$work"
  mkdir -p "$work/backups"

  local original="$telethon"
  local copied="$work/telegram_backup.session"
  local json="$work/telegram_backup.json"
  local original_sha copied_sha json_sha_before json_sha_after

  cp -f "$original" "$copied"

  echo "[1/7] Validate the Telethon session"
  "$PY" - "$copied" <<'PY'
import sqlite3
import sys

path = sys.argv[1]
with open(path, "rb") as handle:
    if handle.read(16) != b"SQLite format 3\0":
        raise SystemExit("not a SQLite database (a Telethon .session must be SQLite)")
conn = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
try:
    rows = conn.execute(
        "SELECT dc_id, server_address, port, auth_key FROM sessions ORDER BY dc_id"
    ).fetchall()
except sqlite3.Error as error:
    raise SystemExit(f"cannot read the sessions table: {error}")
conn.close()
if not rows:
    raise SystemExit("the Telethon session has no rows in its sessions table")
for dc_id, address, port, key in rows:
    if not address or not port:
        raise SystemExit(f"DC {dc_id} has no server address or port")
    if not key or len(key) != 256:
        raise SystemExit(
            f"DC {dc_id} has a {0 if key is None else len(key)}-byte auth_key "
            "(expected 256)"
        )
print(f"      {len(rows)} usable data-center key(s), home DC {rows[0][0]}")
PY
  pass "Telethon session is readable (read-only validation)"

  original_sha="$(sha256sum "$original" | awk '{print $1}')"
  copied_sha="$(sha256sum "$copied" | awk '{print $1}')"
  if [ "$original_sha" = "$copied_sha" ]; then
    pass "session copied byte-for-byte"
  else
    fail "session copied byte-for-byte"
  fi

  # The Rust importer only needs valid shape, not live credentials. Dummy
  # credentials force the connection step to fail after the JSON session has
  # already been written, keeping Mode A offline.
  run_auth() {
    local log="$1"
    local rc=0
    if (
      cd "$ROOT"
      env -u TELEGRAM_API_ID -u TELEGRAM_API_HASH -u TELEGRAM_PHONE \
        BACKUP_PATH="$work/backups" \
        SESSION_DIR="$work" \
        SESSION_NAME=telegram_backup \
        TELEGRAM_API_ID=1 \
        TELEGRAM_API_HASH=offline-acceptance \
        TELEGRAM_PHONE=+10000000000 \
        LOG_LEVEL=INFO \
        timeout --foreground --kill-after=10 60 "$RS" auth
    ) >"$log" 2>&1 < /dev/null; then
      rc=0
    else
      rc=$?
    fi
    printf '%s\n' "$rc"
  }

  echo
  echo "[2/7] Run the Rust auth/connection path (offline; connection failure is expected)"
  local auth_rc
  auth_rc="$(run_auth "$work/auth-first.log")"
  if grep -q "Imported .*Telegram data-center key" "$work/auth-first.log"; then
    pass "auth imported the Telethon key into the JSON session (rc=$auth_rc)"
  else
    fail "auth imported the Telethon key into the JSON session (rc=$auth_rc)" \
      "$(tail -n 25 "$work/auth-first.log")"
  fi
  if grep -q "source left untouched" "$work/auth-first.log"; then
    pass "log states the Telethon source was left untouched"
  else
    fail "log states the Telethon source was left untouched"
  fi

  echo
  echo "[3/7] Assert the JSON session exists and round-trips home DC + auth keys"
  if [ -f "$json" ]; then
    pass "grammers JSON session exists ($json)"
  else
    fail "grammers JSON session exists ($json)" \
      "$(tail -n 25 "$work/auth-first.log")"
  fi

  if [ -f "$json" ] && "$PY" - "$copied" "$json" <<'PY'
import ipaddress
import json
import sqlite3
import sys

source, converted = sys.argv[1:3]
conn = sqlite3.connect(f"file:{source}?mode=ro", uri=True)
rows = conn.execute(
    "SELECT dc_id, server_address, port, auth_key FROM sessions ORDER BY dc_id"
).fetchall()
conn.close()

with open(converted, encoding="utf-8") as handle:
    data = json.load(handle)

home = min(row[0] for row in rows)
if data.get("home_dc") != home:
    raise SystemExit(f"home_dc is {data.get('home_dc')!r}, expected {home}")
options = data.get("dc_options")
if not isinstance(options, dict):
    raise SystemExit("dc_options is missing or not an object")
for dc_id, address, port, key in rows:
    option = options.get(str(dc_id))
    if not option:
        raise SystemExit(f"dc_options has no entry for DC {dc_id}")
    encoded = option.get("auth_key")
    if not encoded:
        raise SystemExit(f"DC {dc_id} has no auth_key in the JSON session")
    if bytes.fromhex(encoded) != key:
        raise SystemExit(f"DC {dc_id} auth_key does not round-trip")
    try:
        address_obj = ipaddress.ip_address(address)
    except ValueError:
        raise SystemExit(f"DC {dc_id} has an unparseable address {address!r}")
    if isinstance(address_obj, ipaddress.IPv4Address):
        endpoint = option.get("ipv4") or ""
        expected_prefix = f"{address}:"
    else:
        endpoint = option.get("ipv6") or ""
        expected_prefix = f"[{address}]:"
    if not endpoint.startswith(expected_prefix):
        raise SystemExit(
            f"DC {dc_id} endpoint is {endpoint!r}, expected it to start with "
            f"{expected_prefix!r}"
        )
    if not endpoint.endswith(f":{port}"):
        raise SystemExit(f"DC {dc_id} endpoint is {endpoint!r}, expected port {port}")
print(
    f"      home_dc={home}, {len(rows)} auth key(s) round-trip, "
    f"address/port preserved"
)
PY
  then
    pass "home DC, auth key(s) and endpoint(s) round-trip into JSON"
  else
    fail "home DC, auth key(s) and endpoint(s) round-trip into JSON"
  fi

  echo
  echo "[4/7] Confirm the Telethon file was not modified"
  local original_after copied_after
  original_after="$(sha256sum "$original" | awk '{print $1}')"
  copied_after="$(sha256sum "$copied" | awk '{print $1}')"
  if [ "$original_sha" = "$original_after" ]; then
    pass "original Telethon file bytes unchanged ($original_sha)"
  else
    fail "original Telethon file bytes unchanged" \
      "before=$original_sha after=$original_after"
  fi
  if [ "$copied_sha" = "$copied_after" ]; then
    pass "working Telethon copy bytes unchanged ($copied_sha)"
  else
    fail "working Telethon copy bytes unchanged" \
      "before=$copied_sha after=$copied_after"
  fi

  echo
  echo "[5/7] Run auth a second time; it must be a no-op"
  json_sha_before="$(sha256sum "$json" | awk '{print $1}')"
  local second_rc
  second_rc="$(run_auth "$work/auth-second.log")"
  json_sha_after="$(sha256sum "$json" | awk '{print $1}')"
  if [ ! -s "$work/auth-second.log" ]; then
    fail "second run produced a log"
  else
    pass "second run completed (rc=$second_rc)"
  fi
  if [ "$json_sha_before" = "$json_sha_after" ]; then
    pass "second run left the JSON session byte-identical ($json_sha_after)"
  else
    fail "second run left the JSON session byte-identical" \
      "before=$json_sha_before after=$json_sha_after"
  fi
  if grep -q "Imported .*Telegram data-center key" "$work/auth-second.log"; then
    fail "second run did not re-import the Telethon keys" \
      "$(grep 'Imported .*Telegram data-center key' "$work/auth-second.log")"
  else
    pass "second run did not re-import the Telethon keys"
  fi

  echo
  echo "[6/7] Re-check the Telethon copy after both runs"
  copied_after="$(sha256sum "$copied" | awk '{print $1}')"
  if [ "$copied_sha" = "$copied_after" ]; then
    pass "Telethon copy bytes unchanged after both runs"
  else
    fail "Telethon copy bytes unchanged after both runs" \
      "before=$copied_sha after=$copied_after"
  fi

  echo
  echo "[7/7] Artifacts"
  echo "  Telethon session (copy): $copied"
  echo "  grammers JSON session:   $json"
  echo "  logs:                    $work/auth-first.log, $work/auth-second.log"
  pass "artifacts left for inspection"

  echo
  if [ "$FAIL" -eq 0 ]; then
    echo "SESSION IMPORT ACCEPTANCE: OK $PASS checks"
    return 0
  fi
  echo "SESSION IMPORT ACCEPTANCE: FAIL ($FAIL of $((PASS + FAIL)) checks failed)"
  local name
  for name in "${FAILED[@]}"; do
    echo "  - $name"
  done
  return 1
}

# ---------------------------------------------------------------------------
# Mode B: live backup parity (or --dry-run with the import fixture).
# ---------------------------------------------------------------------------
run_backup_mode() {
  local dry_run="$1"
  local work="$WORK_ROOT/backup"
  local start="$work/start"
  local rust="$work/rust"
  local python="$work/python"
  local logs="$work/logs"
  local snaps="$work/snapshots"

  require_tools "$RS" "$PY"
  require_executable "$RS"
  require_executable "$PY"

  local source_data sample_export
  if [ "$dry_run" -eq 1 ]; then
    source_data="${LIVE_ACCEPTANCE_SOURCE:-$ROOT/tmp/ta-data}"
    sample_export="${SAMPLE_EXPORT:-$ROOT/tmp/sample-export}"
    require_dir "$sample_export"
    require_file "$sample_export/result.json"
  else
    source_data="${LIVE_ACCEPTANCE_SOURCE:-/data}"
    [ -n "${TELEGRAM_API_ID:-}" ] || die "TELEGRAM_API_ID is required for a live backup"
    [ -n "${TELEGRAM_API_HASH:-}" ] || die "TELEGRAM_API_HASH is required for a live backup"
    [ -n "${TELEGRAM_PHONE:-}" ] || die "TELEGRAM_PHONE is required for a live backup"
    [ "${CONFIRM_LIVE:-}" = "yes" ] || die "set CONFIRM_LIVE=yes to run a live Telegram backup"
  fi
  if ! source_data="$(cd "$source_data" 2>/dev/null && pwd)"; then
    die "source data directory not found: ${LIVE_ACCEPTANCE_SOURCE:-${source_data:-/data}}"
  fi
  require_dir "$source_data"
  require_file "$source_data/backups/telegram_backup.db"
  require_dir "$source_data/backups/media"
  require_dir "$source_data/session"

  case "$source_data/" in
    "$WORK_ROOT"/*) die "source must not be inside $WORK_ROOT" ;;
  esac
  case "$WORK_ROOT/" in
    "$source_data"/*) die "workspace must not be inside the source archive" ;;
  esac

  echo "== Mode B: backup acceptance ($([ "$dry_run" -eq 1 ] && echo 'dry run via import' || echo 'live Telegram')) =="
  echo "source data:  $source_data"
  echo "workspace:    $work"
  echo "Rust binary:  $RS"
  echo "Python:       $PY"
  echo "timeout/side: ${BACKUP_TIMEOUT_SECONDS}s"
  echo

  rm -rf "$work"
  mkdir -p "$start" "$logs" "$snaps"

  echo "[1/8] Copy the starting archive twice (DB + media + session); never touch the source"
  local src_db="$source_data/backups/telegram_backup.db"
  local src_media="$source_data/backups/media"
  local src_session="$source_data/session"

  # Record the source before copying. Only cp/find/sha256sum read it.
  {
    sha256sum "$src_db"
    [ -e "$src_db-wal" ] && sha256sum "$src_db-wal"
    [ -e "$src_db-shm" ] && sha256sum "$src_db-shm"
  } >"$logs/source-db-hashes-before.txt"
  ( cd "$src_media" && find . -type f -printf '%P\t%s\n' | LC_ALL=C sort ) \
    >"$logs/source-media-manifest-before.txt"
  if find "$src_session" -type f -print -quit | grep -q .; then
    ( cd "$src_session" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum ) \
      >"$logs/source-session-hashes-before.txt"
  else
    : >"$logs/source-session-hashes-before.txt"
  fi

  cp -a "$source_data/backups" "$start/backups"
  cp -a "$source_data/session" "$start/session"

  # Match the production session name. The default is the Python build's
  # `telegram_backup.session`; a single copied `.session` file is detected
  # automatically, and SESSION_NAME can override it.
  local session_name="${SESSION_NAME:-}"
  if [ -z "$session_name" ]; then
    local -a session_files=()
    mapfile -t session_files < <(
      find "$start/session" -maxdepth 1 -type f -name '*.session' -printf '%f\n' | LC_ALL=C sort
    )
    if [ "${#session_files[@]}" -eq 1 ]; then
      session_name="${session_files[0]%.session}"
    elif [ "${#session_files[@]}" -gt 1 ]; then
      die "multiple .session files in the source session dir; set SESSION_NAME to choose one"
    else
      session_name="telegram_backup"
    fi
  fi
  echo "session name: $session_name"

  # Fold WAL into the copied DB so both sides start from one self-contained file.
  "$PY" - "$start/backups/telegram_backup.db" <<'PY'
import os
import sqlite3
import sys

path = sys.argv[1]
conn = sqlite3.connect(path)
conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
conn.close()
for suffix in ("-wal", "-shm"):
    try:
        os.remove(path + suffix)
    except FileNotFoundError:
        pass
PY

  local start_db="$start/backups/telegram_backup.db"
  local start_sha
  start_sha="$(sha256sum "$start_db" | awk '{print $1}')"
  ( cd "$start/backups/media" && find . -type f -printf '%P\t%s\n' | LC_ALL=C sort ) \
    >"$logs/start-media-manifest.txt"
  if find "$start/session" -type f -print -quit | grep -q .; then
    ( cd "$start/session" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum ) \
      >"$logs/start-session-hashes.txt"
  else
    : >"$logs/start-session-hashes.txt"
  fi

  cp -a "$start" "$rust"
  cp -a "$start" "$python"

  local rust_sha python_sha
  rust_sha="$(sha256sum "$rust/backups/telegram_backup.db" | awk '{print $1}')"
  python_sha="$(sha256sum "$python/backups/telegram_backup.db" | awk '{print $1}')"
  if [ "$start_sha" = "$rust_sha" ] && [ "$start_sha" = "$python_sha" ]; then
    pass "two identical starting copies (DB sha256 $start_sha)"
  else
    fail "two identical starting copies" \
      "start=$start_sha rust=$rust_sha python=$python_sha"
  fi
  if [ "$(find "$rust/backups/media" -type f | wc -l)" = "$(find "$python/backups/media" -type f | wc -l)" ]; then
    pass "starting copies have the same media file count ($(find "$rust/backups/media" -type f | wc -l) files)"
  else
    fail "starting copies have the same media file count"
  fi

  write_db_helper "$work/acceptance_db.py"
  write_viewer_helper "$work/check_viewer.py"

  # -----------------------------------------------------------------------
  # [2/8] Run each side.
  # -----------------------------------------------------------------------
  run_side() {
    local side="$1"
    local dir="$2"
    local log="$logs/$side-backup.log"
    local rc=0
    local -a cmd
    local -a envs

    if [ "$side" = "rust" ]; then
      cmd=("$RS")
    else
      cmd=("$PY" -m telegram_archive)
    fi
    if [ "$dry_run" -eq 1 ]; then
      cmd+=(import -p "$sample_export")
    else
      cmd+=(backup)
    fi

    envs=(
      env
      -u DATABASE_URL -u DATABASE_PATH -u DATABASE_DIR -u DB_PATH -u DB_TYPE
      -u POSTGRES_HOST -u POSTGRES_PORT -u POSTGRES_USER -u POSTGRES_PASSWORD
      -u POSTGRES_DB
      BACKUP_PATH="$dir/backups"
      SESSION_DIR="$dir/session"
      SESSION_NAME="$session_name"
      LOG_LEVEL=INFO
    )
    if [ "$dry_run" -eq 0 ]; then
      envs+=(
        TELEGRAM_API_ID="$TELEGRAM_API_ID"
        TELEGRAM_API_HASH="$TELEGRAM_API_HASH"
        TELEGRAM_PHONE="$TELEGRAM_PHONE"
      )
    fi

    if (
      cd "$ROOT"
      "${envs[@]}" timeout --foreground --kill-after=30 "$BACKUP_TIMEOUT_SECONDS" "${cmd[@]}"
    ) >"$log" 2>&1 < /dev/null; then
      rc=0
    else
      rc=$?
    fi
    printf '%s\n' "$rc"
  }

  echo
  echo "[2/8] Run the Rust side"
  local rust_rc
  rust_rc="$(run_side rust "$rust")"
  if [ "$rust_rc" -eq 0 ]; then
    pass "Rust side completed (rc=0)"
  else
    fail "Rust side completed (rc=$rust_rc)" "$(tail -n 30 "$logs/rust-backup.log")"
  fi

  echo
  echo "[3/8] Run the Python side on the second copy"
  local python_rc
  python_rc="$(run_side python "$python")"
  if [ "$python_rc" -eq 0 ]; then
    pass "Python side completed (rc=0)"
  else
    fail "Python side completed (rc=$python_rc)" "$(tail -n 30 "$logs/python-backup.log")"
  fi

  # Make the result DB self-contained before snapshotting. These writes are on
  # our copies, never the source.
  local side
  for side in rust python; do
    if [ -f "$work/$side/backups/telegram_backup.db" ]; then
      "$PY" - "$work/$side/backups/telegram_backup.db" <<'PY'
import os
import sqlite3
import sys

path = sys.argv[1]
conn = sqlite3.connect(path)
conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
conn.close()
for suffix in ("-wal", "-shm"):
    try:
        os.remove(path + suffix)
    except FileNotFoundError:
        pass
PY
    fi
  done

  # -----------------------------------------------------------------------
  # [4/8] Snapshot both DBs with Python's sqlite3 (no sqlite3 CLI needed).
  # -----------------------------------------------------------------------
  echo
  echo "[4/8] Snapshot per-table row counts, newest 20 messages/chat, media, sync_status"
  local rust_db="$rust/backups/telegram_backup.db"
  local python_db="$python/backups/telegram_backup.db"
  if [ -f "$rust_db" ] && [ -f "$python_db" ]; then
    pass "both sides produced a database"
  else
    fail "both sides produced a database" "rust=$rust_db python=$python_db"
  fi

  if [ -f "$rust_db" ]; then
    "$PY" "$work/acceptance_db.py" snapshot "$rust_db" "$snaps/rust.json" \
      >"$logs/snapshot-rust.log" 2>&1 || fail "Rust snapshot" "$(cat "$logs/snapshot-rust.log")"
  fi
  if [ -f "$python_db" ]; then
    "$PY" "$work/acceptance_db.py" snapshot "$python_db" "$snaps/python.json" \
      >"$logs/snapshot-python.log" 2>&1 || fail "Python snapshot" "$(cat "$logs/snapshot-python.log")"
  fi
  if [ -f "$snaps/rust.json" ] && [ -f "$snaps/python.json" ]; then
    pass "snapshots written ($snaps/rust.json, $snaps/python.json)"
  else
    fail "snapshots written"
  fi

  # -----------------------------------------------------------------------
  # [5/8] Diff.
  # -----------------------------------------------------------------------
  echo
  echo "[5/8] Diff row counts, max(message id)/chat, newest-20 messages, media and sync counters"
  local diff_rc=0
  local diff_args=(
    "$work/acceptance_db.py" diff
    "$snaps/rust.json" "$snaps/python.json"
    --left-label rust --right-label python
  )
  if [ "$dry_run" -eq 1 ]; then
    diff_args+=(--allow-import-progress)
  fi
  if "$PY" "${diff_args[@]}" >"$logs/diff.log" 2>&1; then
    diff_rc=0
  else
    diff_rc=$?
  fi
  if [ "$diff_rc" -eq 0 ]; then
    pass "no data differences after allowed normalization"
  else
    fail "data diff reported differences" "$(head -n 80 "$logs/diff.log")"
  fi
  echo "      diff detail: $logs/diff.log"
  sed 's/^/      /' "$logs/diff.log" | head -n 160

  # -----------------------------------------------------------------------
  # [6/8] Python opens the Rust-written copy (CLI).
  # -----------------------------------------------------------------------
  echo
  echo "[6/8] Python must open the Rust-written copy: stats + list-chats"
  local cli_rc=0
  if (
    cd "$ROOT"
    env -u DATABASE_URL -u DATABASE_PATH -u DATABASE_DIR -u DB_PATH -u DB_TYPE \
      BACKUP_PATH="$rust/backups" LOG_LEVEL=INFO \
      "$PY" -m telegram_archive stats
  ) >"$logs/python-on-rust-stats.log" 2>&1; then
    cli_rc=0
  else
    cli_rc=$?
  fi
  if [ "$cli_rc" -eq 0 ] && [ -s "$logs/python-on-rust-stats.log" ]; then
    pass "python -m telegram_archive stats opened the Rust copy (rc=0)"
  else
    fail "python -m telegram_archive stats opened the Rust copy (rc=$cli_rc)" \
      "$(tail -n 30 "$logs/python-on-rust-stats.log")"
  fi

  cli_rc=0
  if (
    cd "$ROOT"
    env -u DATABASE_URL -u DATABASE_PATH -u DATABASE_DIR -u DB_PATH -u DB_TYPE \
      BACKUP_PATH="$rust/backups" LOG_LEVEL=INFO \
      "$PY" -m telegram_archive list-chats
  ) >"$logs/python-on-rust-list-chats.log" 2>&1; then
    cli_rc=0
  else
    cli_rc=$?
  fi
  if [ "$cli_rc" -eq 0 ] && [ -s "$logs/python-on-rust-list-chats.log" ]; then
    pass "python -m telegram_archive list-chats opened the Rust copy (rc=0)"
  else
    fail "python -m telegram_archive list-chats opened the Rust copy (rc=$cli_rc)" \
      "$(tail -n 30 "$logs/python-on-rust-list-chats.log")"
  fi

  # -----------------------------------------------------------------------
  # [7/8] Viewers, cross-opening each other's DB.
  # -----------------------------------------------------------------------
  echo
  echo "[7/8] Viewers: Python on the Rust copy, Rust on the Python copy"

  free_port() {
    "$PY" - <<'PY'
import socket

sock = socket.socket()
sock.bind(("127.0.0.1", 0))
print(sock.getsockname()[1])
sock.close()
PY
  }

  local py_port rs_port
  py_port="$(free_port)"
  rs_port="$(free_port)"
  while [ "$rs_port" = "$py_port" ]; do
    rs_port="$(free_port)"
  done

  local rust_ref python_ref
  rust_ref="$("$PY" "$work/acceptance_db.py" ref "$rust_db" 2>/dev/null)" || rust_ref=""
  python_ref="$("$PY" "$work/acceptance_db.py" ref "$python_db" 2>/dev/null)" || python_ref=""
  if [ -n "$rust_ref" ] && [ -n "$python_ref" ]; then
    pass "selected a chat for each viewer (rust=$rust_ref python=$python_ref)"
  else
    fail "selected a chat for each viewer"
  fi

  wait_health() {
    local port="$1"
    local pid="$2"
    local attempt
    for attempt in $(seq 1 120); do
      if curl -fsS "http://127.0.0.1:$port/api/health" >/dev/null 2>&1; then
        return 0
      fi
      if ! kill -0 "$pid" 2>/dev/null; then
        return 1
      fi
      sleep 0.5
    done
    return 1
  }

  local viewer_env_common=(
    VIEWER_USERNAME=admin
    VIEWER_PASSWORD=testpass
    VIEWER_TIMEZONE=UTC
    LOG_LEVEL=INFO
  )

  local py_pid="" rs_pid="" py_ok=0 rs_ok=0
  if [ -n "$rust_ref" ]; then
    (
      cd "$ROOT"
      exec env -u DATABASE_URL -u DATABASE_PATH -u DATABASE_DIR -u DB_PATH -u DB_TYPE \
        "${viewer_env_common[@]}" \
        BACKUP_PATH="$rust/backups" \
        THUMBNAIL_CACHE_DIR="$work/thumbs-python" \
        "$PY" -m uvicorn telegram_archive.web.main:app \
          --host 127.0.0.1 --port "$py_port"
    ) >"$logs/python-viewer-on-rust.log" 2>&1 &
    py_pid=$!
    VIEWER_PIDS+=("$py_pid")
    if wait_health "$py_port" "$py_pid"; then
      py_ok=1
    fi
  fi

  if [ -n "$python_ref" ]; then
    (
      cd "$ROOT"
      exec env -u DATABASE_URL -u DATABASE_PATH -u DATABASE_DIR -u DB_PATH -u DB_TYPE \
        "${viewer_env_common[@]}" \
        BACKUP_PATH="$python/backups" \
        THUMBNAIL_CACHE_DIR="$work/thumbs-rust" \
        "$RS" viewer --host 127.0.0.1 --port "$rs_port"
    ) >"$logs/rust-viewer-on-python.log" 2>&1 &
    rs_pid=$!
    VIEWER_PIDS+=("$rs_pid")
    if wait_health "$rs_port" "$rs_pid"; then
      rs_ok=1
    fi
  fi

  if [ "$py_ok" -eq 1 ]; then
    pass "Python viewer started on the Rust copy (port $py_port)"
    if "$PY" "$work/check_viewer.py" \
        "http://127.0.0.1:$py_port" "$rust_ref" "python-on-rust" \
        >"$logs/python-viewer-checks.log" 2>&1; then
      pass "Python viewer health + login + one chat page on the Rust copy"
    else
      fail "Python viewer health + login + one chat page on the Rust copy" \
        "$(cat "$logs/python-viewer-checks.log")"
    fi
    sed 's/^/      /' "$logs/python-viewer-checks.log"
  else
    fail "Python viewer started on the Rust copy (port $py_port)" \
      "$(tail -n 30 "$logs/python-viewer-on-rust.log" 2>/dev/null)"
  fi

  if [ "$rs_ok" -eq 1 ]; then
    pass "Rust viewer started on the Python copy (port $rs_port)"
    if "$PY" "$work/check_viewer.py" \
        "http://127.0.0.1:$rs_port" "$python_ref" "rust-on-python" \
        >"$logs/rust-viewer-checks.log" 2>&1; then
      pass "Rust viewer health + login + one chat page on the Python copy"
    else
      fail "Rust viewer health + login + one chat page on the Python copy" \
        "$(cat "$logs/rust-viewer-checks.log")"
    fi
    sed 's/^/      /' "$logs/rust-viewer-checks.log"
  else
    fail "Rust viewer started on the Python copy (port $rs_port)" \
      "$(tail -n 30 "$logs/rust-viewer-on-python.log" 2>/dev/null)"
  fi

  cleanup

  # -----------------------------------------------------------------------
  # [8/8] Source untouched + artifacts.
  # -----------------------------------------------------------------------
  echo
  echo "[8/8] Confirm the source archive was not written and keep artifacts"
  {
    sha256sum "$src_db"
    [ -e "$src_db-wal" ] && sha256sum "$src_db-wal"
    [ -e "$src_db-shm" ] && sha256sum "$src_db-shm"
  } >"$logs/source-db-hashes-after.txt"
  ( cd "$src_media" && find . -type f -printf '%P\t%s\n' | LC_ALL=C sort ) \
    >"$logs/source-media-manifest-after.txt"
  if find "$src_session" -type f -print -quit | grep -q .; then
    ( cd "$src_session" && find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum ) \
      >"$logs/source-session-hashes-after.txt"
  else
    : >"$logs/source-session-hashes-after.txt"
  fi

  if diff -q "$logs/source-media-manifest-before.txt" "$logs/source-media-manifest-after.txt" >/dev/null 2>&1; then
    pass "source media manifest unchanged (harness wrote nothing)"
  else
    if [ "$dry_run" -eq 1 ]; then
      fail "source media manifest unchanged (harness wrote nothing)" \
        "$(diff -u "$logs/source-media-manifest-before.txt" "$logs/source-media-manifest-after.txt" | head -n 20)"
    else
      warn "source media manifest changed; another process may be writing the live archive"
    fi
  fi
  if diff -q "$logs/source-db-hashes-before.txt" "$logs/source-db-hashes-after.txt" >/dev/null 2>&1; then
    pass "source DB hashes unchanged (harness wrote nothing)"
  else
    if [ "$dry_run" -eq 1 ]; then
      fail "source DB hashes unchanged (harness wrote nothing)" \
        "$(diff -u "$logs/source-db-hashes-before.txt" "$logs/source-db-hashes-after.txt" | head -n 20)"
    else
      warn "source DB hashes changed; another process may be writing the live archive"
    fi
  fi

  echo
  echo "artifacts:"
  echo "  Rust copy:    $rust"
  echo "  Python copy:  $python"
  echo "  Rust log:     $logs/rust-backup.log"
  echo "  Python log:   $logs/python-backup.log"
  echo "  snapshots:    $snaps/rust.json, $snaps/python.json"
  echo "  diff:         $logs/diff.log"
  echo "  viewer logs:  $logs/python-viewer-on-rust.log, $logs/rust-viewer-on-python.log"
  pass "artifacts left for inspection"

  echo
  if [ "$FAIL" -eq 0 ]; then
    echo "LIVE TELEGRAM ACCEPTANCE: OK $PASS checks"
    return 0
  fi
  echo "LIVE TELEGRAM ACCEPTANCE: FAIL ($FAIL of $((PASS + FAIL)) checks failed)"
  local name
  for name in "${FAILED[@]}"; do
    echo "  - $name"
  done
  return 1
}

# ---------------------------------------------------------------------------
# Entry point.
# ---------------------------------------------------------------------------
usage() {
  cat <<EOF
Usage: $0 <command> [options]

Commands:
  session-import   Import \$TELETHON_SESSION into the Rust JSON session and
                   prove the home DC, auth key and source bytes round-trip.
                   Runs offline; no Telegram credentials needed.
  backup           Run Rust and Python backups on two copies of the same
                   archive and compare data and viewers.
                   Live mode needs TELEGRAM_API_ID, TELEGRAM_API_HASH,
                   TELEGRAM_PHONE and CONFIRM_LIVE=yes.
                   --dry-run uses 'import -p tmp/sample-export' on both sides.

Environment:
  TELETHON_SESSION        Telethon .session path for session-import
  LIVE_ACCEPTANCE_SOURCE  starting data dir (default: /data, dry: tmp/ta-data)
  BACKUP_TIMEOUT_SECONDS  per-side timeout (default: 1200)
  PYTHON                  Python with sqlite3/uvicorn (default: tmp/ta-venv/bin/python)
  RUST_BIN                Rust binary (default: rust/target/release/telegram-archive)

Everything is written under $WORK_ROOT.
EOF
}

main() {
  local command="${1:-}"
  local dry_run=0
  shift || true
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --dry-run) dry_run=1 ;;
      -h|--help) usage; exit 0 ;;
      *) die "unknown option: $1 (try --help)" ;;
    esac
    shift
  done

  case "$command" in
    session-import)
      [ "$dry_run" -eq 0 ] || die "--dry-run is only valid for mode 'backup'"
      run_session_import
      ;;
    backup)
      run_backup_mode "$dry_run"
      ;;
    ""|-h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown command: $command (try --help)"
      ;;
  esac
}

main "$@"
