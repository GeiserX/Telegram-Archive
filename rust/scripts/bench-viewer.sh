#!/usr/bin/env bash
# Benchmark the Python viewer against the Rust viewer on a synthetic archive.
#
# Reproduces a 210,000-message / 20-chat / 10,500-media archive, starts both
# viewers on the same fixture (one SQLite copy per viewer, shared read-only
# media), times five JSON endpoints (N=20 after 3 warmups) plus one JSON export,
# and prints p50/p95, response bytes, peak RSS, fixture size and any non-2xx.
#
# Usage:
#   bash rust/scripts/bench-viewer.sh
#   WORK=/path/to/fixture N=20 bash rust/scripts/bench-viewer.sh
#
# Environment:
#   WORK        fixture + run dir        (default: tmp/bench-viewer)
#   RESULTS     raw JSON output dir      (default: $WORK/results)
#   PYTHON      Python with the viewer   (default: tmp/ta-venv/bin/python, then python3)
#   RUST_BIN    Rust viewer binary       (default: rust/target/release/telegram-archive)
#   SRC_DB      migrated template DB     (default: tmp/align-data/backups/telegram_backup.db)
#   PY_PORT     Python viewer port       (default: 8991)
#   RS_PORT     Rust viewer port         (default: 8992)
#   N           measured samples         (default: 20)
#   WARMUP      unmeasured warmups       (default: 3)
#   SKIP_PYTHON set to 1 to force a Rust-only run
#
# A fixture is generated once and reused while it still has >= 200k messages.
# If the Python viewer (or its dependencies) is missing, only Rust is measured
# and the script still exits 0. The viewers are always killed by the EXIT trap.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

WORK="${WORK:-$ROOT/tmp/bench-viewer}"
RESULTS="${RESULTS:-$WORK/results}"
PY_PORT="${PY_PORT:-8991}"
RS_PORT="${RS_PORT:-8992}"
N="${N:-20}"
WARMUP="${WARMUP:-3}"
RUST_BIN="${RUST_BIN:-$ROOT/rust/target/release/telegram-archive}"
PYTHON="${PYTHON:-}"
SRC_DB="${SRC_DB:-$ROOT/tmp/align-data/backups/telegram_backup.db}"

BACKUP_DIR="$WORK/backups"
FIXTURE_DB="$BACKUP_DIR/telegram_backup.db"
MEDIA_DIR="$BACKUP_DIR/media"
META="$WORK/meta.json"
RUN="$WORK/run"

log() { printf '%s\n' "$*" >&2; }
die() { printf 'bench-viewer: %s\n' "$*" >&2; exit 1; }

# ---------- locate interpreters and the Rust binary ----------
command -v python3 >/dev/null 2>&1 || { log "bench-viewer: python3 is required for timings"; exit 0; }
TIME_PY="$(command -v python3)"

PY_VIEWER=""
for cand in "$PYTHON" "$ROOT/tmp/ta-venv/bin/python" python3; do
  [ -n "$cand" ] || continue
  if command -v "$cand" >/dev/null 2>&1 && \
     "$cand" -c 'import fastapi, uvicorn, telegram_archive' >/dev/null 2>&1; then
    PY_VIEWER="$cand"
    break
  fi
done
if [ "${SKIP_PYTHON:-0}" = "1" ]; then PY_VIEWER=""; fi

GEN_PY="$TIME_PY"
if [ -n "$PY_VIEWER" ]; then GEN_PY="$PY_VIEWER"; fi

[ -x "$RUST_BIN" ] || die "Rust viewer not found at $RUST_BIN (build with: cd rust && cargo build --release)"

mkdir -p "$WORK" "$RESULTS"

# ---------- generate or reuse the fixture ----------
needs_fixture=1
if [ -f "$FIXTURE_DB" ] && [ -f "$META" ]; then
  msg_count="$("$TIME_PY" - "$FIXTURE_DB" <<'PY'
import sqlite3, sys
try:
    con = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
    print(con.execute("select count(*) from messages").fetchone()[0])
except Exception:
    print(0)
PY
)"
  if [ "${msg_count:-0}" -ge 200000 ]; then needs_fixture=0; fi
fi

if [ "$needs_fixture" -eq 1 ]; then
  if [ ! -f "$SRC_DB" ] && [ -z "$PY_VIEWER" ]; then
    log "bench-viewer: no fixture, no template DB and no Python viewer; skipping (exit 0)"
    exit 0
  fi
  log "Generating 210k-message fixture under $WORK ..."
  "$GEN_PY" - "$WORK" "$SRC_DB" <<'PY'
import base64
import hashlib
import json
import os
import random
import shutil
import sqlite3
import subprocess
import sys
from datetime import datetime, timedelta, timezone

CHATS = 20
MESSAGES_PER_CHAT = 10_500
MEDIA_EVERY = 20
BASE_DATE = datetime(2021, 1, 1, tzinfo=timezone.utc)
MEDIA_TYPES = [
    ("photo", ".jpg", "image/jpeg", "photos"),
    ("video", ".mp4", "video/mp4", "videos"),
    ("voice", ".ogg", "audio/ogg", "voice"),
    ("document", ".pdf", "application/pdf", "documents"),
]
WORDS = (
    "archive telegram message quick brown fox jumps over lazy dog channel group "
    "private history backup media photo video voice document report project "
    "release notes meeting agenda update deploy server client cache query index "
    "search result page window export import sync schedule morning evening today "
    "tomorrow yesterday week month year time line event photo travel coffee"
).split()


def chat_ref(i):
    digest = hashlib.sha256(f"telegram-archive-bench-chat-{i}".encode()).digest()[:16]
    return base64.urlsafe_b64encode(digest).decode().rstrip("=")


def make_text(rng, chat_index, msg_id):
    body = " ".join(rng.choice(WORDS) for _ in range(rng.randint(8, 18)))
    text = f"room{chat_index} message {msg_id} {body}"
    if msg_id % 10 == 0:
        text += " benchmark token"
    if msg_id % 97 == 0:
        text += " https://example.org/archive/item?id=" + str(msg_id)
    if msg_id % 211 == 0:
        text += " extra context " * rng.randint(1, 3)
    return text[:900]


def placeholder(kind):
    if kind == "photo":
        return b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xd9"
    if kind == "video":
        return b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom" + b"\x00" * 64
    if kind == "voice":
        return b"OggS\x00\x02" + b"\x00" * 64
    return b"%PDF-1.4\n" + b"0" * 64 + b"\n%%EOF\n"


def open_schema(template, dst):
    if template and os.path.exists(template):
        src = sqlite3.connect(template)
        out = sqlite3.connect(dst)
        src.backup(out)
        out.close()
        src.close()
        return
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    env = dict(os.environ)
    env["BACKUP_PATH"] = os.path.dirname(dst)
    for key in ("DATABASE_URL", "DATABASE_PATH", "DATABASE_DIR", "DB_PATH"):
        env.pop(key, None)
    subprocess.run([sys.executable, "-m", "telegram_archive", "migrate"], env=env, check=True)


def main():
    work = os.path.abspath(sys.argv[1])
    template = sys.argv[2] if len(sys.argv) > 2 else ""
    backup_dir = os.path.join(work, "backups")
    media_dir = os.path.join(backup_dir, "media")
    db_path = os.path.join(backup_dir, "telegram_backup.db")
    os.makedirs(backup_dir, exist_ok=True)
    for _kind, ext, _mime, sub in MEDIA_TYPES:
        os.makedirs(os.path.join(media_dir, sub), exist_ok=True)
        path = os.path.join(media_dir, sub, f"bench-placeholder{ext}")
        if not os.path.exists(path):
            with open(path, "wb") as fh:
                fh.write(placeholder(_kind))
    open_schema(template, db_path)

    conn = sqlite3.connect(db_path)
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute("PRAGMA synchronous=OFF")
    conn.execute("PRAGMA temp_store=MEMORY")
    conn.execute("PRAGMA foreign_keys=OFF")
    for table in (
        "media_versions", "message_versions", "message_snapshots", "reaction_history",
        "reactions", "media_transcripts", "media", "messages", "sync_status", "chats",
        "users", "chat_folder_members", "chat_folders", "custom_emoji", "avatar_history",
    ):
        try:
            conn.execute(f"DELETE FROM {table}")
        except sqlite3.OperationalError:
            pass
    conn.execute("DELETE FROM accounts")
    conn.execute("INSERT INTO accounts (id, label, telegram_user_id) VALUES (1, 'bench', 900001)")

    rng = random.Random(20261208)
    refs = {}
    per_chat_counts = {}
    per_chat_media = {}
    media_rows = []
    now_iso = "2026-12-08 00:00:00.000000"

    for i in range(CHATS):
        kind = "private" if i < 7 else ("group" if i < 15 else "channel")
        if kind == "private":
            chat_id = 1_000_000 + i
            first_name, last_name, username = f"Bench User {i}", "Tester", f"benchuser{i}"
            title = None
        elif kind == "group":
            chat_id = -(2_000_000 + i)
            first_name = last_name = username = None
            title = f"Benchmark Group {i}"
        else:
            chat_id = -(1_002_000_000 + i)
            first_name = last_name = None
            username = f"benchchannel{i}"
            title = f"Benchmark Channel {i}"
        ref = chat_ref(i)
        refs[i] = ref
        conn.execute(
            """INSERT INTO chats
               (account_id, id, ref, type, title, username, first_name, last_name, phone,
                description, participants_count, is_forum, is_archived,
                last_synced_message_id, avatar_photo_id, account_deleted_at,
                created_at, updated_at)
               VALUES (1, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, 0, 0, ?, NULL, NULL, ?, ?)""",
            (chat_id, ref, kind, title, username, first_name, last_name,
             f"Benchmark {kind} {i}", None if kind == "private" else 100 + i,
             MESSAGES_PER_CHAT, now_iso, now_iso),
        )
        per_chat_counts[f"1:{chat_id}"] = MESSAGES_PER_CHAT
        date = BASE_DATE + timedelta(days=i * 37)
        sender_name = None if kind != "private" else first_name
        batch = []
        for msg_id in range(1, MESSAGES_PER_CHAT + 1):
            date += timedelta(seconds=96)
            batch.append((
                1, msg_id, chat_id, None, sender_name,
                date.strftime("%Y-%m-%d %H:%M:%S.%f"), make_text(rng, i, msg_id),
                None, None, None, None, None, None, None, now_iso, 0, 0, 0, None,
            ))
            if msg_id % MEDIA_EVERY == 0:
                kind_name, ext, mime, sub = MEDIA_TYPES[(msg_id // MEDIA_EVERY + i) % len(MEDIA_TYPES)]
                file_name = f"bench-{i}-{msg_id}{ext}"
                abs_path = os.path.join(media_dir, sub, file_name)
                shutil.copyfile(os.path.join(media_dir, sub, f"bench-placeholder{ext}"), abs_path)
                media_rows.append((
                    1, f"1_{chat_id}_{msg_id}_{kind_name}", msg_id, chat_id, kind_name,
                    abs_path, file_name, 128 + (msg_id % 512), mime,
                    640 if kind_name in ("photo", "video") else None,
                    480 if kind_name in ("photo", "video") else None,
                    12 if kind_name in ("video", "voice") else None,
                    hashlib.sha256(f"{chat_id}:{msg_id}:{kind_name}".encode()).hexdigest(),
                    1, 0, None, now_iso, now_iso, None,
                ))
        conn.executemany(
            """INSERT INTO messages
               (account_id, id, chat_id, sender_id, sender_name, date, text,
                reply_to_msg_id, reply_to_top_id, reply_to_text, forward_from_id,
                edit_date, edit_hide, raw_data, created_at, is_outgoing, is_pinned,
                is_deleted, deleted_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
            batch,
        )
        per_chat_media[f"1:{chat_id}"] = MESSAGES_PER_CHAT // MEDIA_EVERY

    conn.executemany(
        """INSERT INTO media
           (account_id, id, message_id, chat_id, type, file_path, file_name, file_size,
            mime_type, width, height, duration, content_hash, downloaded,
            download_attempts, skip_reason, download_date, created_at, telegram_file_id)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
        media_rows,
    )
    stats = {
        "chats": CHATS,
        "messages": CHATS * MESSAGES_PER_CHAT,
        "media_files": len(media_rows),
        "total_size_mb": round(len(media_rows) * 256 / (1024 * 1024), 2),
        "per_account_chat_message_counts": per_chat_counts,
        "per_account_chat_media_counts": per_chat_media,
        "per_account_chat_media_bytes": {k: v * 256 for k, v in per_chat_media.items()},
    }
    conn.execute("INSERT OR REPLACE INTO metadata (key, value) VALUES ('cached_stats', ?)", (json.dumps(stats),))
    conn.execute("INSERT OR REPLACE INTO metadata (key, value) VALUES ('stats_calculated_at', '2026-12-08T00:00:00')")
    conn.commit()
    conn.execute("PRAGMA optimize")
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    conn.commit()
    counts = {t: conn.execute(f"SELECT COUNT(*) FROM {t}").fetchone()[0] for t in ("chats", "messages", "media")}
    fts = conn.execute("SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'benchmark*'").fetchone()[0]
    conn.close()
    meta = {
        "counts": counts,
        "fts_benchmark_hits": fts,
        "search_query": "benchmark",
        "messages_chat": refs[7],
        "media_chat": refs[18],
    }
    with open(os.path.join(work, "meta.json"), "w", encoding="utf-8") as fh:
        json.dump(meta, fh, indent=2)
    print(f"fixture: {counts['messages']} messages, {counts['chats']} chats, "
          f"{counts['media']} media, fts benchmark={fts}", file=sys.stderr)


if __name__ == "__main__":
    main()
PY
fi

[ -f "$META" ] || die "fixture metadata missing at $META"
REF="$("$TIME_PY" -c 'import json,sys; print(json.load(open(sys.argv[1]))["messages_chat"])' "$META")"
[ -n "$REF" ] || die "fixture has no messages_chat ref"

if [ -n "$PY_VIEWER" ] && curl -fsS --max-time 2 "http://127.0.0.1:$PY_PORT/api/health" >/dev/null 2>&1; then
  die "port $PY_PORT is already serving; stop the old viewer"
fi
if curl -fsS --max-time 2 "http://127.0.0.1:$RS_PORT/api/health" >/dev/null 2>&1; then
  die "port $RS_PORT is already serving; stop the old viewer"
fi

# ---------- start both viewers on private DB copies ----------
rm -rf "$RUN"
mkdir -p "$RUN"
copy_db() { cp -f --reflink=auto "$FIXTURE_DB" "$1"; rm -f "$1-wal" "$1-shm"; }
copy_db "$RUN/py.db"
copy_db "$RUN/rs.db"

PY_PID=""
RS_PID=""
PY_AVAILABLE=0
cleanup() {
  for pid in "$PY_PID" "$RS_PID"; do
    [ -n "$pid" ] && kill "$pid" 2>/dev/null || true
  done
  wait "$PY_PID" "$RS_PID" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 130' INT TERM

wait_health() {
  local port="$1" pid="$2" name="$3" logfile="$4"
  for _ in $(seq 1 240); do
    kill -0 "$pid" 2>/dev/null || { tail -n 30 "$logfile" >&2 || true; return 1; }
    if curl -fsS --max-time 2 "http://127.0.0.1:$port/api/health" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.25
  done
  tail -n 30 "$logfile" >&2 || true
  return 1
}

PY_BASE=""
if [ -n "$PY_VIEWER" ]; then
  log "Starting Python viewer on :$PY_PORT ..."
  ( cd "$ROOT"; exec env -u DATABASE_URL \
      BACKUP_PATH="$BACKUP_DIR" DB_PATH="$RUN/py.db" \
      VIEWER_USERNAME=admin VIEWER_PASSWORD=testpass VIEWER_TIMEZONE=Europe/Madrid \
      "$PY_VIEWER" -m uvicorn telegram_archive.web.main:app \
      --host 127.0.0.1 --port "$PY_PORT" ) >"$RUN/python.log" 2>&1 &
  PY_PID=$!
  if wait_health "$PY_PORT" "$PY_PID" python "$RUN/python.log"; then
    PY_AVAILABLE=1
    PY_BASE="http://127.0.0.1:$PY_PORT"
  else
    log "Python viewer failed to start; continuing with Rust only"
    kill "$PY_PID" 2>/dev/null || true
    wait "$PY_PID" 2>/dev/null || true
    PY_PID=""
  fi
else
  log "Python viewer disabled or unavailable; Rust only"
fi

log "Starting Rust viewer on :$RS_PORT ..."
( cd "$ROOT"; exec env -u DATABASE_URL \
    BACKUP_PATH="$BACKUP_DIR" DB_PATH="$RUN/rs.db" \
    VIEWER_USERNAME=admin VIEWER_PASSWORD=testpass VIEWER_TIMEZONE=Europe/Madrid \
    TA_ASSETS_DIR="$ROOT/telegram_archive/web" \
    "$RUST_BIN" viewer --host 127.0.0.1 --port "$RS_PORT" ) >"$RUN/rust.log" 2>&1 &
RS_PID=$!
wait_health "$RS_PORT" "$RS_PID" rust "$RUN/rust.log" || die "Rust viewer did not become healthy (log: $RUN/rust.log)"
RS_BASE="http://127.0.0.1:$RS_PORT"

# ---------- measure ----------
log "Measuring N=$N (warmup=$WARMUP) ..."
"$TIME_PY" - "$PY_BASE" "$RS_BASE" "$REF" "$N" "$WARMUP" \
  "$PY_PID" "$RS_PID" "$FIXTURE_DB" "$MEDIA_DIR" "$RESULTS" <<'PY'
import http.client
import json
import math
import os
import statistics
import sys
import time
import urllib.parse

py_base, rs_base, ref, n, warmup, py_pid, rs_pid, db_path, media_dir, results_dir = sys.argv[1:]
n, warmup = int(n), int(warmup)
py_pid = int(py_pid) if py_pid else None
rs_pid = int(rs_pid) if rs_pid else None

ENDPOINTS = [
    ("chats?limit=50", "/api/chats?limit=50"),
    ("chat messages?limit=50", f"/api/chats/{ref}/messages?limit=50"),
    ("search?q=benchmark&limit=50", "/api/search/messages?q=benchmark&limit=50"),
    ("chat media?limit=50", f"/api/chats/{ref}/media?limit=50"),
    ("stats", "/api/stats"),
]
EXPORT_PATH = f"/api/chats/{ref}/export?format=json"


class Client:
    def __init__(self, base):
        parsed = urllib.parse.urlparse(base)
        self.host = parsed.hostname
        self.port = parsed.port
        self.cookie = None
        self.conn = None

    def _connect(self):
        if self.conn is None:
            self.conn = http.client.HTTPConnection(self.host, self.port, timeout=600)
        return self.conn

    def request(self, method, path, body=None, headers=None):
        headers = dict(headers or {})
        if self.cookie:
            headers["Cookie"] = self.cookie
        last = None
        for _ in range(2):
            started = time.perf_counter()
            try:
                conn = self._connect()
                conn.request(method, path, body=body, headers=headers)
                response = conn.getresponse()
                payload = response.read()
                elapsed = time.perf_counter() - started
                set_cookie = response.getheader("Set-Cookie")
                if set_cookie:
                    self.cookie = set_cookie.split(";", 1)[0]
                return response.status, payload, elapsed
            except Exception as error:  # one reconnect for keep-alive races
                last = error
                try:
                    if self.conn:
                        self.conn.close()
                except Exception:
                    pass
                self.conn = None
        raise last


def login(base):
    client = Client(base)
    body = json.dumps({"username": "admin", "password": "testpass"})
    status, payload, _ = client.request(
        "POST", "/api/login", body=body, headers={"Content-Type": "application/json"}
    )
    if status != 200:
        raise RuntimeError(f"login HTTP {status}: {payload[:200]!r}")
    if not client.cookie:
        raise RuntimeError("login returned no session cookie")
    return client


def pct(values, p):
    ordered = sorted(values)
    index = max(0, math.ceil(p / 100.0 * len(ordered)) - 1)
    return ordered[index]


def hwm_kb(pid):
    if not pid:
        return None
    try:
        with open(f"/proc/{pid}/status", encoding="utf-8") as fh:
            for line in fh:
                if line.startswith("VmHWM:"):
                    return int(line.split()[1])
    except OSError:
        pass
    return None


def tree_size(path):
    total = 0
    try:
        if os.path.isfile(path):
            return os.path.getsize(path)
        for root, _dirs, files in os.walk(path):
            for name in files:
                try:
                    total += os.path.getsize(os.path.join(root, name))
                except OSError:
                    pass
    except OSError:
        pass
    return total


def loadavg():
    try:
        with open("/proc/loadavg", encoding="utf-8") as fh:
            return fh.read().split()[:3]
    except OSError:
        return None


REPORT_LOAD_START = loadavg()


def fmt_ms(value):
    return f"{value:8.1f}" if value is not None else "     n/a"


def fmt_bytes(value):
    if value is None:
        return "n/a"
    for unit in ("B", "KB", "MB", "GB"):
        if value < 1024 or unit == "GB":
            return f"{value:.0f} {unit}" if unit == "B" else f"{value:.1f} {unit}"
        value /= 1024.0


report = {
    "config": {"n": n, "warmup": warmup, "chat_ref": ref, "loadavg_start": REPORT_LOAD_START},
    "fixture": {"db_bytes": tree_size(db_path), "media_bytes": tree_size(media_dir)},
    "viewers": {},
    "endpoints": {},
    "export": {},
}

clients = {}
for name, base in (("python", py_base), ("rust", rs_base)):
    if not base:
        report["viewers"][name] = {"available": False}
        continue
    try:
        clients[name] = login(base)
        report["viewers"][name] = {"available": True, "base": base}
    except Exception as error:
        print(f"warning: {name} login failed: {error}", file=sys.stderr)
        report["viewers"][name] = {"available": False, "error": str(error)}

# Warmups then interleaved samples, so drift in host load hits both viewers
# alike. The order flips every round to avoid a systematic first/second bias.
for label, path in ENDPOINTS:
    entry = {"path": path, "python": None, "rust": None}
    data = {}
    for name, client in clients.items():
        data[name] = {"samples_ms": [], "statuses": [], "bytes": [], "errors": 0}
        for _ in range(warmup):
            try:
                status, _payload, _elapsed = client.request("GET", path)
                if status >= 400:
                    data[name]["errors"] += 1
            except Exception as error:
                data[name]["errors"] += 1
                print(f"warning: {name} {path} warmup: {error}", file=sys.stderr)
    names = list(clients)
    for round_index in range(n):
        order = names if round_index % 2 == 0 else list(reversed(names))
        for name in order:
            client = clients[name]
            try:
                status, payload, elapsed = client.request("GET", path)
            except Exception as error:
                data[name]["errors"] += 1
                data[name]["statuses"].append(0)
                data[name]["bytes"].append(0)
                data[name]["samples_ms"].append(None)
                print(f"warning: {name} {path}: {error}", file=sys.stderr)
                continue
            if status >= 400:
                data[name]["errors"] += 1
            data[name]["samples_ms"].append(elapsed * 1000.0)
            data[name]["statuses"].append(status)
            data[name]["bytes"].append(len(payload))
    for name, item in data.items():
        valid = [value for value in item["samples_ms"] if value is not None]
        item["p50_ms"] = statistics.median(valid) if valid else None
        item["p95_ms"] = pct(valid, 95) if valid else None
        item["min_ms"] = min(valid) if valid else None
        item["max_ms"] = max(valid) if valid else None
        item["mean_ms"] = statistics.fmean(valid) if valid else None
        item["non_2xx"] = sum(1 for status in item["statuses"] if status >= 400 or status == 0)
        item["sample_bytes"] = sorted(set(item["bytes"])) if item["bytes"] else []
        # Surface the slowest samples when one stands far above the median.
        if valid and item["p50_ms"] and item["max_ms"] > 3 * item["p50_ms"]:
            item["outlier_sample_ms"] = item["max_ms"]
        entry[name] = item
    report["endpoints"][label] = entry

# Export: exactly one measured run per viewer (all endpoints above are warm).
for name in ("python", "rust"):
    client = clients.get(name)
    if client is None:
        report["export"][name] = None
        continue
    try:
        status, payload, elapsed = client.request("GET", EXPORT_PATH)
        report["export"][name] = {
            "path": EXPORT_PATH,
            "status": status,
            "ms": elapsed * 1000.0,
            "bytes": len(payload),
        }
    except Exception as error:
        report["export"][name] = {"path": EXPORT_PATH, "error": str(error)}

for name, pid in (("python", py_pid), ("rust", rs_pid)):
    if name in report["viewers"]:
        report["viewers"][name]["max_rss_kb"] = hwm_kb(pid)

# Fixture counts (read-only; the viewers own WAL files are irrelevant here).
try:
    import sqlite3

    con = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    report["fixture"].update({
        "messages": con.execute("select count(*) from messages").fetchone()[0],
        "chats": con.execute("select count(*) from chats").fetchone()[0],
        "media": con.execute("select count(*) from media").fetchone()[0],
        "fts_benchmark_hits": con.execute(
            "select count(*) from messages_fts where messages_fts match 'benchmark*'"
        ).fetchone()[0],
    })
    con.close()
except Exception as error:
    report["fixture"]["count_error"] = str(error)

report["config"]["loadavg_end"] = loadavg()

os.makedirs(results_dir, exist_ok=True)
with open(os.path.join(results_dir, "benchmark.json"), "w", encoding="utf-8") as fh:
    json.dump(report, fh, indent=2, allow_nan=False, default=str)

fx = report["fixture"]
print()
print(f"Fixture : {fx.get('messages', '?'):,} messages | {fx.get('chats', '?')} chats | "
      f"{fx.get('media', '?'):,} media rows | FTS 'benchmark' hits={fx.get('fts_benchmark_hits', '?')}")
print(f"Storage : DB {fmt_bytes(fx.get('db_bytes'))} | media {fmt_bytes(fx.get('media_bytes'))}")
print(f"Run     : N={n}, warmup={warmup} | Python :{py_base.rsplit(':', 1)[-1] if py_base else '-'} | "
      f"Rust :{rs_base.rsplit(':', 1)[-1]}")
load_start = report["config"].get("loadavg_start")
load_end = report["config"].get("loadavg_end")
print(f"Load    : {(' '.join(load_start) if load_start else '?')} -> "
      f"{(' '.join(load_end) if load_end else '?')} (1/5/15 min; measure on a quiet host)")
print()

header = f"{'endpoint':34} | {'py p50/p95 (ms)':19} | {'rust p50/p95 (ms)':19} | ratio rust/py"
print(header)
print("-" * len(header))
ratios = []
for label, entry in report["endpoints"].items():
    py = entry.get("python")
    rs = entry.get("rust")
    py_text = f"{fmt_ms(py['p50_ms'])}/{fmt_ms(py['p95_ms'])}" if py else "            n/a"
    rs_text = f"{fmt_ms(rs['p50_ms'])}/{fmt_ms(rs['p95_ms'])}" if rs else "            n/a"
    ratio = "n/a"
    if py and rs and py.get("p50_ms") and rs.get("p50_ms") is not None:
        value = rs["p50_ms"] / py["p50_ms"]
        ratio = f"{value:6.2f}x"
        ratios.append((label, value))
    print(f"{label:34} | {py_text:19} | {rs_text:19} | {ratio}")

exp_py = report["export"].get("python")
exp_rs = report["export"].get("rust")
py_text = (f"{exp_py['ms']:.1f} ms / {fmt_bytes(exp_py['bytes'])}"
           if exp_py and "ms" in exp_py else "n/a")
rs_text = (f"{exp_rs['ms']:.1f} ms / {fmt_bytes(exp_rs['bytes'])}"
           if exp_rs and "ms" in exp_rs else "n/a")
export_ratio = "n/a"
if exp_py and exp_rs and exp_py.get("ms") and exp_rs.get("ms") is not None:
    value = exp_rs["ms"] / exp_py["ms"]
    export_ratio = f"{value:6.2f}x"
    ratios.append(("export?format=json", value))
print(f"{'export?format=json (1 run)':34} | {py_text:19} | {rs_text:19} | {export_ratio}")
print()
print("ratio = rust p50 / python p50; <1.00x means Rust is faster (for export, rust ms / python ms).")
print("Windows/whitespace make the JSON export byte counts differ; both contain the same messages.")

for name in ("python", "rust"):
    viewer = report["viewers"].get(name, {})
    if not viewer.get("available"):
        print(f"Max RSS : {name:6} n/a")
        continue
    rss = viewer.get("max_rss_kb")
    rss_text = f"{rss / 1024:.1f} MB" if rss else "n/a"
    print(f"Max RSS : {name:6} {rss_text} (VmHWM, pid {py_pid if name == 'python' else rs_pid})")
    errs = sum((report["endpoints"][label][name] or {}).get("non_2xx", 0)
               for label in report["endpoints"] if report["endpoints"][label].get(name))
    exp = exp_py if name == "python" else exp_rs
    if exp and exp.get("status", 200) >= 400:
        errs += 1
    print(f"HTTP    : {name:6} non-2xx responses={errs}")

slow = [label for label, value in ratios if value > 1.0]
print(f"Slower in Rust: {', '.join(slow) if slow else 'none'}")
high_variance = []
for label, entry in report["endpoints"].items():
    for name in ("python", "rust"):
        item = entry.get(name)
        if item and item.get("p50_ms") and item.get("p95_ms") and item["p95_ms"] > 2 * item["p50_ms"]:
            high_variance.append(
                f"{name} {label} p95={item['p95_ms']:.1f}ms vs p50={item['p50_ms']:.1f}ms"
            )
if high_variance:
    print("High variance (p95 > 2x p50): " + "; ".join(high_variance))
outliers = []
for label, entry in report["endpoints"].items():
    for name in ("python", "rust"):
        data = entry.get(name)
        if data and "outlier_sample_ms" in data:
            outliers.append(f"{name} {label} max={data['outlier_sample_ms']:.1f}ms "
                            f"(p50={data['p50_ms']:.1f}ms)")
if outliers:
    print("Outliers (>3x p50): " + "; ".join(outliers))
print(f"Raw JSON: {os.path.join(results_dir, 'benchmark.json')}")
PY
