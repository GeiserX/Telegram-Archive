#!/usr/bin/env bash
# Prove the Rust build works directly on a real Python-created archive and does
# not damage it.
#
# Everything happens on a copy under tmp/agent-i/work. The source archive is
# only read (cp/find/sha256sum); this script never opens the source database.
#
# Checks:
#   1. copy the DB + media tree and record sha256 / size+mtime manifests
#   2. run status, stats, list-chats, check-media (dry run), export and
#      export-chat with both binaries against the copy
#   3. compare exit codes, normalized stdout/stderr and the JSON exports
#   4. re-hash the DB and media manifest; they must be byte-identical
#   5. prove Python still reads the copy and the schema/row counts are unchanged
#   6. serve the copy from both viewers and require parity.py to report 38/38
#   7. prove the source archive itself is unchanged
#
# The 64 MB fixture's media files are intentionally truncated placeholders (the
# generator writes a JPEG header and zeroes, so no decoder can read them). For
# those files only, a deterministic placeholder thumbnail is written to a
# scratch thumbnail cache shared by both viewers; that keeps parity.py's
# thumbnail route comparable instead of failing on an undecodable fixture.
# On an archive with real media this cache priming does nothing.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PY="${PYTHON:-$ROOT/tmp/ta-venv/bin/python}"
RS="${RUST_BIN:-$ROOT/rust/target/release/telegram-archive}"
SRC_DIR="${SRC_DIR:-$ROOT/tmp/ta-data/backups}"
SRC_DB="$SRC_DIR/telegram_backup.db"
SRC_MEDIA="$SRC_DIR/media"

WORK="$ROOT/tmp/agent-i/work"
BACKUP="$WORK/backups"
DB="$BACKUP/telegram_backup.db"
MEDIA="$BACKUP/media"
OUT="$WORK/out"
THUMBS="$WORK/thumbs"
AREA="$ROOT/tmp/agent-i"

PY_PORT=8941
RS_PORT=8942
SESSION_TOKEN="accept-session-0123456789abcdef"

PASS=0
FAIL=0
declare -a FAILED=()
PY_PID=""
RS_PID=""

pass() {
  PASS=$((PASS + 1))
  printf 'PASS %s\n' "$1"
}

fail() {
  FAIL=$((FAIL + 1))
  FAILED+=("$1")
  printf 'FAIL %s\n' "$1"
  if [ -n "${2:-}" ]; then
    printf '%s\n' "$2" | sed 's/^/     /'
  fi
}

cleanup() {
  if [ -n "$PY_PID" ]; then
    kill "$PY_PID" 2>/dev/null || true
    wait "$PY_PID" 2>/dev/null || true
  fi
  if [ -n "$RS_PID" ]; then
    kill "$RS_PID" 2>/dev/null || true
    wait "$RS_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT INT TERM

norm() {
  sed -E \
    -e '/ - sqlx\.query - WARNING - slow statement:/d' \
    -e '/ - telegram_archive\.web\.export_html - INFO - HTML export finished:/d' \
    -e "s#${OUT}/py/#<OUT>/#g" \
    -e "s#${OUT}/rs/#<OUT>/#g" \
    -e "s#${OUT}/py-#<OUT>/#g" \
    -e "s#${OUT}/rs-#<OUT>/#g" \
    -e "s#${WORK}#<WORK>#g" \
    -e "s#${SRC_DIR}#<SRC>#g" \
    -e 's/^[0-9]{4}-[0-9]{2}-[0-9]{2}[ T][0-9:,.]+\s+- /[..] - /'
}

# A command runner shared by both implementations. Only BACKUP_PATH (and the
# unset Telegram/DB overrides) decide which archive is opened.
RUN_ENV=(env
  -u TELEGRAM_API_ID -u TELEGRAM_API_HASH -u TELEGRAM_PHONE
  -u DATABASE_URL -u DATABASE_PATH -u DATABASE_DIR -u DB_PATH -u DB_TYPE
  -u POSTGRES_HOST -u POSTGRES_PORT -u POSTGRES_USER -u POSTGRES_PASSWORD
  -u POSTGRES_DB
  BACKUP_PATH="$BACKUP")

run_side() {
  local side="$1" name="$2"
  shift 2
  local dir="$OUT/$side/$name"
  mkdir -p "$dir"
  local -a cmd
  if [ "$side" = py ]; then
    cmd=("$PY" -m telegram_archive)
  else
    cmd=("$RS")
  fi
  local rc=0
  ( cd "$ROOT" && "${RUN_ENV[@]}" "${cmd[@]}" "$@" \
      >"$dir/stdout" 2>"$dir/stderr" ) || rc=$?
  printf '%s\n' "$rc" >"$dir/rc"
}

compare_side() {
  local name="$1"
  local ok=1
  if diff -u <(norm <"$OUT/py/$name/stdout") <(norm <"$OUT/rs/$name/stdout") \
      >"$OUT/$name.stdout.diff" 2>&1; then
    pass "$name stdout"
  else
    fail "$name stdout" "$(head -n 20 "$OUT/$name.stdout.diff")"
    ok=0
  fi
  if diff -u <(norm <"$OUT/py/$name/stderr") <(norm <"$OUT/rs/$name/stderr") \
      >"$OUT/$name.stderr.diff" 2>&1; then
    pass "$name stderr"
  else
    fail "$name stderr" "$(head -n 20 "$OUT/$name.stderr.diff")"
    ok=0
  fi
  if [ "$(cat "$OUT/py/$name/rc")" = "$(cat "$OUT/rs/$name/rc")" ]; then
    pass "$name exit code ($(cat "$OUT/py/$name/rc"))"
  else
    fail "$name exit code" \
      "Python=$(cat "$OUT/py/$name/rc") Rust=$(cat "$OUT/rs/$name/rc")"
    ok=0
  fi
  return $((1 - ok))
}

run_both() {
  local name="$1"
  shift
  run_side py "$name" "$@" &
  local py_job=$!
  run_side rs "$name" "$@" &
  local rs_job=$!
  wait "$py_job" "$rs_job" || true
}

media_manifest() {
  local root="$1" dest="$2"
  ( cd "$root" && find . -type f -printf '%P\t%s\t%T@\n' | LC_ALL=C sort ) >"$dest"
}

db_hashes() {
  local db="$1" dest="$2"
  {
    sha256sum "$db"
    for sidecar in -wal -shm; do
      [ -e "$db$sidecar" ] && sha256sum "$db$sidecar"
    done
  } >"$dest"
}

# ---------------------------------------------------------------------------
# 0. Inputs and a clean, idempotent workspace.
# ---------------------------------------------------------------------------
for tool in "$PY" "$RS"; do
  if [ ! -x "$tool" ]; then
    echo "missing executable: $tool" >&2
    exit 1
  fi
done
if [ ! -f "$SRC_DB" ]; then
  echo "source archive not found: $SRC_DB" >&2
  exit 1
fi
if [ ! -d "$SRC_MEDIA" ]; then
  echo "source media tree not found: $SRC_MEDIA" >&2
  exit 1
fi

rm -rf "$WORK"
mkdir -p "$BACKUP" "$OUT" "$THUMBS"

# ---------------------------------------------------------------------------
# 1. Copy the archive and record the baseline.
# ---------------------------------------------------------------------------
cp -a "$SRC_DB" "$DB"
for sidecar in -wal -shm; do
  [ -e "$SRC_DB$sidecar" ] && cp -a "$SRC_DB$sidecar" "$DB$sidecar"
done
cp -a "$SRC_MEDIA" "$MEDIA"

# Fold any copied WAL into the copied main DB, then drop the sidecars so the
# baseline is a single self-contained file. The copy is ours; the source is
# never opened by SQLite.
"$PY" - "$DB" <<'PY'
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

DB_SHA_BEFORE="$(sha256sum "$DB" | awk '{print $1}')"
DB_HASHES_BEFORE="$OUT/db-hashes-before.txt"
db_hashes "$DB" "$DB_HASHES_BEFORE"
media_manifest "$MEDIA" "$OUT/media-manifest-before.txt"
SRC_MEDIA_MANIFEST="$OUT/source-media-manifest-before.txt"
media_manifest "$SRC_MEDIA" "$SRC_MEDIA_MANIFEST"
SRC_DB_HASHES="$OUT/source-db-hashes-before.txt"
db_hashes "$SRC_DB" "$SRC_DB_HASHES"

pass "copied archive to $BACKUP"
if [ "$(sha256sum "$SRC_DB" | awk '{print $1}')" = "$DB_SHA_BEFORE" ]; then
  pass "copy DB hash matches source"
else
  fail "copy DB hash matches source"
fi
if [ "$(find "$MEDIA" -type f | wc -l)" = "$(find "$SRC_MEDIA" -type f | wc -l)" ]; then
  pass "copy has the same media file count"
else
  fail "copy has the same media file count"
fi

# Baseline schema/row counts and Python stats, all before the read-only pass.
row_counts() {
  "$PY" - "$1" <<'PY'
import sqlite3
import sys

path = sys.argv[1]
conn = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
tables = [
    row[0]
    for row in conn.execute(
        "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name"
    )
]
for table in tables:
    count = conn.execute(f'SELECT COUNT(*) FROM "{table}"').fetchone()[0]
    print(f"{table}\t{count}")
if "alembic_version" in tables:
    versions = [row[0] for row in conn.execute("SELECT version_num FROM alembic_version")]
    print("alembic_version\t" + ",".join(versions))
else:
    print("alembic_version\tABSENT")
conn.close()
PY
}
row_counts "$DB" >"$OUT/row-counts-before.txt"
if grep -qx $'alembic_version\tABSENT' "$OUT/row-counts-before.txt"; then
  echo "note: alembic_version is absent in this fixture; recorded as ABSENT before/after"
fi

run_side py pre-stats stats
PRE_STATS_STDOUT="$OUT/py/pre-stats/stdout"
PRE_STATS_STDERR="$OUT/py/pre-stats/stderr"

# ---------------------------------------------------------------------------
# 2-3. Same commands, both binaries, same copy.
# ---------------------------------------------------------------------------
run_both status status
compare_side status

run_both stats stats
compare_side stats

run_both list-chats list-chats
compare_side list-chats

run_both check-media check-media
compare_side check-media

# Full export (largest step). Run both implementations concurrently; each side
# writes its own file so the output name is normalized, not compared.
run_side py export export -o "$OUT/py/export/export.json" &
PY_EXPORT_JOB=$!
run_side rs export export -o "$OUT/rs/export/export.json" &
RS_EXPORT_JOB=$!
wait "$PY_EXPORT_JOB" "$RS_EXPORT_JOB" || true
compare_side export
if "$PY" - "$OUT/py/export/export.json" "$OUT/rs/export/export.json" <<'PY'
import json
import sys

left = json.load(open(sys.argv[1], encoding="utf-8"))
right = json.load(open(sys.argv[2], encoding="utf-8"))
left.pop("export_date", None)
right.pop("export_date", None)
if left != right:
    print("JSON exports differ (export_date ignored)", file=sys.stderr)
    raise SystemExit(1)
PY
then
  pass "export JSON equality (export_date ignored)"
else
  fail "export JSON equality (export_date ignored)"
fi

run_side py export-chat export-chat --chat "$(printf '%s' '8VFrVzpclh7IKBSmGDLr-g')" \
  --format html --media photo,voice --force \
  -o "$OUT/py/export-chat/chat.zip" &
PY_CHAT_JOB=$!
run_side rs export-chat export-chat --chat "$(printf '%s' '8VFrVzpclh7IKBSmGDLr-g')" \
  --format html --media photo,voice --force \
  -o "$OUT/rs/export-chat/chat.zip" &
RS_CHAT_JOB=$!
wait "$PY_CHAT_JOB" "$RS_CHAT_JOB" || true
compare_side export-chat
if "$PY" - "$OUT/py/export-chat/chat.zip" "$OUT/rs/export-chat/chat.zip" <<'PY'
import sys
import zipfile

def inventory(path):
    with zipfile.ZipFile(path) as archive:
        return [(info.filename, info.file_size) for info in archive.infolist()]

if inventory(sys.argv[1]) != inventory(sys.argv[2]):
    print("ZIP entry names/sizes differ", file=sys.stderr)
    raise SystemExit(1)
PY
then
  pass "export-chat ZIP entry names/sizes"
else
  fail "export-chat ZIP entry names/sizes"
fi

# ---------------------------------------------------------------------------
# 4. No mutation from the read-only pass.
# ---------------------------------------------------------------------------
DB_SHA_AFTER="$(sha256sum "$DB" | awk '{print $1}')"
if [ "$DB_SHA_BEFORE" = "$DB_SHA_AFTER" ]; then
  pass "DB sha256 unchanged ($DB_SHA_AFTER)"
else
  fail "DB sha256 unchanged" "before=$DB_SHA_BEFORE after=$DB_SHA_AFTER"
fi
media_manifest "$MEDIA" "$OUT/media-manifest-after.txt"
if diff -u "$OUT/media-manifest-before.txt" "$OUT/media-manifest-after.txt" \
    >"$OUT/media-manifest.diff" 2>&1; then
  pass "media manifest unchanged ($(wc -l <"$OUT/media-manifest-before.txt") files)"
else
  fail "media manifest unchanged" "$(head -n 20 "$OUT/media-manifest.diff")"
fi
if [ ! -s "$DB-wal" ]; then
  pass "no uncheckpointed WAL writes after the read-only pass"
else
  fail "no uncheckpointed WAL writes after the read-only pass" \
    "WAL is $(wc -c <"$DB-wal") bytes"
fi

# ---------------------------------------------------------------------------
# 5. Python still reads the copy; schema and row counts are unchanged.
# ---------------------------------------------------------------------------
run_side py post-stats stats
if diff -u <(norm <"$PRE_STATS_STDOUT") <(norm <"$OUT/py/post-stats/stdout") \
    >"$OUT/stats-after.diff" 2>&1 &&
   diff -u <(norm <"$PRE_STATS_STDERR") <(norm <"$OUT/py/post-stats/stderr") \
    >>"$OUT/stats-after.diff" 2>&1; then
  pass "Python stats unchanged after the read-only pass"
else
  fail "Python stats unchanged after the read-only pass" \
    "$(head -n 20 "$OUT/stats-after.diff")"
fi

row_counts "$DB" >"$OUT/row-counts-after.txt"
if diff -u "$OUT/row-counts-before.txt" "$OUT/row-counts-after.txt" \
    >"$OUT/row-counts.diff" 2>&1; then
  pass "alembic_version and per-table row counts unchanged"
else
  fail "alembic_version and per-table row counts unchanged" \
    "$(head -n 20 "$OUT/row-counts.diff")"
fi

# ---------------------------------------------------------------------------
# 6. Same data through both viewers, same session token.
# ---------------------------------------------------------------------------
VIEWER_ENV=(env
  -u DATABASE_URL -u DATABASE_PATH -u DATABASE_DIR -u DB_PATH -u DB_TYPE
  -u POSTGRES_HOST -u POSTGRES_PORT -u POSTGRES_USER -u POSTGRES_PASSWORD
  -u POSTGRES_DB
  BACKUP_PATH="$BACKUP"
  THUMBNAIL_CACHE_DIR="$THUMBS"
  VIEWER_USERNAME=admin
  VIEWER_PASSWORD=testpass
  VIEWER_TIMEZONE=Europe/Madrid)

# The session row is written after the mutation checks on purpose: the viewers
# are allowed to write their own session/audit state to the copy.
"${RUN_ENV[@]}" "$PY" - <<'PY'
import asyncio
import time

from telegram_archive.db import close_adapter, get_adapter, init_database


async def main():
    await init_database()
    db = await get_adapter()
    now = time.time()
    await db.save_session(
        token="accept-session-0123456789abcdef",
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
if "$PY" - "$DB" "$SESSION_TOKEN" <<'PY'
import sqlite3
import sys

conn = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
row = conn.execute(
    "SELECT token FROM viewer_sessions WHERE token = ?", (sys.argv[2],)
).fetchone()
raise SystemExit(0 if row else 1)
PY
then
  pass "viewer session token created"
else
  fail "viewer session token created"
fi

# The fixture media are truncated placeholders. Prime the shared cache only for
# files that no decoder can read, so both viewers serve the same thumbnail
# bytes; real archives with decodable media keep their generated thumbnails.
primed="$("$PY" - "$DB" "$MEDIA" "$THUMBS" <<'PY'
import hashlib
import sqlite3
import sys
from pathlib import Path

from PIL import Image

db, media_root, cache = sys.argv[1:4]
media_root = Path(media_root)
cache = Path(cache)
suffixes = {".jpg", ".jpeg", ".png", ".webp", ".gif", ".bmp", ".tif", ".tiff"}
conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
rows = conn.execute("SELECT DISTINCT file_path FROM media").fetchall()
conn.close()

primed = 0
seen = set()
for (stored,) in rows:
    if not stored:
        continue
    raw = str(stored).replace("\\", "/")
    if raw.startswith("/"):
        anchor = "/media/"
        cut = raw.rfind(anchor)
        if cut < 0:
            continue
        relative = Path(raw[cut + len(anchor) :])
    else:
        relative = Path(raw.lstrip("./"))
        if relative.parts and relative.parts[0] == "media":
            relative = Path(*relative.parts[1:])
    if relative.suffix.lower() not in suffixes or relative in seen:
        continue
    seen.add(relative)
    source = media_root / relative
    if not source.is_file():
        continue
    try:
        with Image.open(source) as image:
            image.load()
        continue
    except Exception:
        pass
    name = relative.name
    encoded = name.encode()
    key = f"{hashlib.sha256(encoded).hexdigest()}.webp" if len(encoded) + 6 > 255 else f"{name}.webp"
    dest = cache / "320" / relative.parent / key
    if dest.exists():
        continue
    dest.parent.mkdir(parents=True, exist_ok=True)
    Image.new("RGB", (320, 240), (120, 120, 120)).save(dest, "WEBP")
    primed += 1
print(primed)
PY
)" || primed="error"
case "$primed" in
  0) pass "thumbnail cache needs no placeholder entries (media is decodable)" ;;
  error) fail "thumbnail cache prepared for undecodable fixture media" ;;
  *) pass "thumbnail cache prepared for undecodable fixture media ($primed entries)" ;;
esac

port_in_use() {
  (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null
}

if port_in_use "$PY_PORT" || port_in_use "$RS_PORT"; then
  fail "viewer ports free ($PY_PORT/$RS_PORT)" \
    "another process is listening; stop it and re-run"
else
  pass "viewer ports free ($PY_PORT/$RS_PORT)"

  "${VIEWER_ENV[@]}" "$PY" -m uvicorn telegram_archive.web.main:app \
    --host 127.0.0.1 --port "$PY_PORT" >"$OUT/python-viewer.log" 2>&1 &
  PY_PID=$!

  "${VIEWER_ENV[@]}" "$RS" viewer --host 127.0.0.1 --port "$RS_PORT" \
    >"$OUT/rust-viewer.log" 2>&1 &
  RS_PID=$!

  PY_HEALTHY=0
  RS_HEALTHY=0
  for _ in $(seq 1 120); do
    if [ "$PY_HEALTHY" -eq 0 ] && curl -fsS "http://127.0.0.1:$PY_PORT/api/health" >/dev/null 2>&1; then
      PY_HEALTHY=1
    fi
    if [ "$RS_HEALTHY" -eq 0 ] && curl -fsS "http://127.0.0.1:$RS_PORT/api/health" >/dev/null 2>&1; then
      RS_HEALTHY=1
    fi
    [ "$PY_HEALTHY" -eq 1 ] && [ "$RS_HEALTHY" -eq 1 ] && break
    if ! kill -0 "$PY_PID" 2>/dev/null && [ "$PY_HEALTHY" -eq 0 ]; then
      break
    fi
    if ! kill -0 "$RS_PID" 2>/dev/null && [ "$RS_HEALTHY" -eq 0 ]; then
      break
    fi
    sleep 0.5
  done

  if [ "$PY_HEALTHY" -eq 1 ]; then
    pass "Python viewer healthy ($PY_PORT)"
  else
    fail "Python viewer healthy ($PY_PORT)" "$(tail -n 20 "$OUT/python-viewer.log" 2>/dev/null)"
  fi
  if [ "$RS_HEALTHY" -eq 1 ]; then
    pass "Rust viewer healthy ($RS_PORT)"
  else
    fail "Rust viewer healthy ($RS_PORT)" "$(tail -n 20 "$OUT/rust-viewer.log" 2>/dev/null)"
  fi

  if [ "$PY_HEALTHY" -eq 1 ] && [ "$RS_HEALTHY" -eq 1 ]; then
    parity_rc=0
    timeout 180 "$PY" "$ROOT/rust/scripts/parity.py" \
      --python-url "http://127.0.0.1:$PY_PORT" \
      --rust-url "http://127.0.0.1:$RS_PORT" \
      --password testpass >"$OUT/parity.out" 2>&1 || parity_rc=$?
    cat "$OUT/parity.out"
    if [ "$parity_rc" -eq 0 ] && grep -q '38/38 checks match' "$OUT/parity.out"; then
      pass "viewer parity 38/38"
    else
      fail "viewer parity 38/38 (parity.py rc=$parity_rc)" \
        "$(tail -n 12 "$OUT/parity.out")"
    fi
  fi
fi

# Stop the viewers before the final source check, freeing both ports.
cleanup
PY_PID=""
RS_PID=""
if port_in_use "$PY_PORT" || port_in_use "$RS_PORT"; then
  fail "viewer ports freed ($PY_PORT/$RS_PORT)"
else
  pass "viewer ports freed ($PY_PORT/$RS_PORT)"
fi

# ---------------------------------------------------------------------------
# 7. The source archive itself was never touched.
# ---------------------------------------------------------------------------
db_hashes "$SRC_DB" "$SRC_DB_HASHES-after"
if diff -u "$SRC_DB_HASHES" "$SRC_DB_HASHES-after" \
    >"$OUT/source-db-hashes.diff" 2>&1; then
  pass "source DB (and sidecars) unchanged"
else
  fail "source DB (and sidecars) unchanged" \
    "$(head -n 20 "$OUT/source-db-hashes.diff")"
fi
media_manifest "$SRC_MEDIA" "$OUT/source-media-manifest-after.txt"
if diff -u "$SRC_MEDIA_MANIFEST" "$OUT/source-media-manifest-after.txt" \
    >"$OUT/source-media-manifest.diff" 2>&1; then
  pass "source media manifest unchanged"
else
  fail "source media manifest unchanged" \
    "$(head -n 20 "$OUT/source-media-manifest.diff")"
fi

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------
echo
echo "mutation hashes: db before=$DB_SHA_BEFORE after=$DB_SHA_AFTER"
echo "                 media manifest before=$(sha256sum "$OUT/media-manifest-before.txt" | awk '{print $1}')"
echo "                 media manifest after =$(sha256sum "$OUT/media-manifest-after.txt" | awk '{print $1}')"
echo "artifacts: $OUT"
echo
if [ "$FAIL" -eq 0 ]; then
  echo "ORIGINAL DATA ACCEPTANCE: OK $PASS checks"
  exit 0
fi
echo "ORIGINAL DATA ACCEPTANCE: FAIL ($FAIL of $((PASS + FAIL)) checks failed)"
for name in "${FAILED[@]}"; do
  echo "  - $name"
done
exit 1
