#!/usr/bin/env bash
# Compare the Python CLI and the Rust CLI case by case.
#
# Every case runs both binaries with its own BACKUP_PATH, normalizes only log
# timestamps, absolute scratch paths and JSON export_date, then compares
# stdout, stderr, the exit code and (where asked) generated files byte for byte.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PY="$ROOT/tmp/ta-venv/bin/python"
RS="$ROOT/rust/target/release/telegram-archive"
BASE="$ROOT/tmp/align-data/backups"
WORK="$ROOT/tmp/agent-a"

if [ ! -x "$PY" ]; then
  echo "Python venv not found at $PY" >&2
  exit 1
fi
if [ ! -x "$RS" ]; then
  echo "Rust binary not found at $RS" >&2
  exit 1
fi

rm -rf "$WORK"
mkdir -p "$WORK/py" "$WORK/rs" "$WORK/diffs"

TOTAL=0
PASS=0
FAIL=0
FAIL_NAMES=()

# Only log timestamps, the scratch tree and JSON export_date are normalized.
# WORK is replaced before anything else because it lives under ROOT.
norm() {
  sed -E \
    -e "s#${WORK}/(py|rs)#<WORK>#g" \
    -e "s#${WORK}#<WORK>#g" \
    -e 's/^[0-9]{4}-[0-9]{2}-[0-9]{2}[ T][0-9:,.]+\s+- /[..] - /' \
    -e 's/"export_date"[[:space:]]*:[[:space:]]*"[^"]*"/"export_date": "[..]"/g'
}

# run_side <binary> <outdir> <cwd> <backup_path> <args...>
run_side() {
  local bin=$1 outdir=$2 cwd=$3 backup=$4
  shift 4
  mkdir -p "$outdir"
  local code=0
  local -a cmd
  if [ "$bin" = "$PY" ]; then
    cmd=("$PY" -m telegram_archive)
  else
    cmd=("$bin")
  fi
  ( cd "$cwd" && \
    env -u TELEGRAM_API_ID -u TELEGRAM_API_HASH -u TELEGRAM_PHONE \
      BACKUP_PATH="$backup" "${cmd[@]}" "$@" \
      >"$outdir/stdout.txt" 2>"$outdir/stderr.txt" ) || code=$?
  printf '%s\n' "$code" >"$outdir/code.txt"
}

# compare_case <name> [extra-relative-file...]
compare_case() {
  local name=$1
  shift
  local p="$WORK/py/$name" r="$WORK/rs/$name" d="$WORK/diffs/$name"
  local ok=1 f
  mkdir -p "$d"

  if ! diff -u <(norm <"$p/stdout.txt") <(norm <"$r/stdout.txt") \
      >"$d/stdout.diff" 2>&1; then
    ok=0
  fi
  if ! diff -u <(norm <"$p/stderr.txt") <(norm <"$r/stderr.txt") \
      >"$d/stderr.diff" 2>&1; then
    ok=0
  fi
  if ! diff -u "$p/code.txt" "$r/code.txt" \
      >"$d/code.diff" 2>&1; then
    ok=0
  fi
  for f in "$@"; do
    if ! diff -u <(norm <"$p/$f") <(norm <"$r/$f") \
        >"$d/${f//\//_}.diff" 2>&1; then
      ok=0
    fi
  done

  TOTAL=$((TOTAL + 1))
  if [ "$ok" -eq 1 ]; then
    PASS=$((PASS + 1))
    printf 'PASS %s\n' "$name"
  else
    FAIL=$((FAIL + 1))
    FAIL_NAMES+=("$name")
    printf 'FAIL %s\n' "$name"
  fi
}

# run_pair <name> <cwd> <backup>
run_pair() {
  local name=$1 cwd=$2 backup=$3
  shift 3
  run_side "$PY" "$WORK/py/$name" "$cwd" "$backup" "$@"
  run_side "$RS" "$WORK/rs/$name" "$cwd" "$backup" "$@"
  compare_case "$name"
}

# run_split_pair <name> <backup> <args...>
# Same relative command, but each side runs in its own output directory so
# files it writes (out.json, x.zip, ...) never collide. Compares nothing;
# call compare_case afterwards, optionally with generated files.
run_split_pair() {
  local name=$1 backup=$2
  shift 2
  run_side "$PY" "$WORK/py/$name" "$WORK/py/$name" "$backup" "$@"
  run_side "$RS" "$WORK/rs/$name" "$WORK/rs/$name" "$backup" "$@"
}

run_pair_split_cwd() {
  local name=$1
  shift
  run_split_pair "$name" "$@"
  compare_case "$name"
}

migrate_db() {
  local dir=$1
  mkdir -p "$dir"
  BACKUP_PATH="$dir" "$RS" migrate >/dev/null 2>&1
}

set_merge_accounts() {
  local srcdb=$1 tgtdb=$2 srcval=$3 tgtval=$4
  "$PY" - "$srcdb" "$tgtdb" "$srcval" "$tgtval" <<'PY'
import sqlite3
import sys

srcdb, tgtdb, srcval, tgtval = sys.argv[1:5]


def set_account(path, value):
    conn = sqlite3.connect(path)
    conn.execute("DELETE FROM accounts")
    telegram_id = None if value == "NULL" else int(value)
    conn.execute(
        "INSERT INTO accounts(id, label, telegram_user_id) VALUES(1, 'acct', ?)",
        (telegram_id,),
    )
    conn.commit()
    conn.close()


set_account(srcdb, srcval)
set_account(tgtdb, tgtval)
PY
}

dump_media() {
  local db=$1 out=$2
  "$PY" - "$db" >"$out" <<'PY'
import json
import sqlite3
import sys

conn = sqlite3.connect(sys.argv[1])
for row in conn.execute("SELECT * FROM media ORDER BY id"):
    print(json.dumps(row, default=str))
conn.close()
PY
}

# ---------------------------------------------------------------------------
# 1. Read-only fixture commands
# ---------------------------------------------------------------------------
run_pair stats "$WORK/py/stats" "$BASE" stats
run_pair list-chats "$WORK/py/list-chats" "$BASE" list-chats
run_pair status "$WORK/py/status" "$BASE" status
run_pair check-media "$WORK/py/check-media" "$BASE" check-media
run_pair check-media-chat "$WORK/py/check-media-chat" "$BASE" check-media -c 2002

# ---------------------------------------------------------------------------
# 2. Export date/time validation (an output is required, so pass one).
# ---------------------------------------------------------------------------
run_pair_split_cwd export-bad-start "$BASE" export -s notadate -o bad.json
run_pair_split_cwd export-bad-end "$BASE" export -e 2024-01-15T10:00:00 -o bad2.json
run_pair_split_cwd export-bad-changed "$BASE" export --changed-since notatime -o changed.json

# ---------------------------------------------------------------------------
# 3. Export window, JSON files compared ignoring export_date.
# ---------------------------------------------------------------------------
run_split_pair export-window "$BASE" \
  export -s 2026-03-01 -e 2026-03-01 -o out.json
compare_case export-window out.json

# ---------------------------------------------------------------------------
# 4. export-chat JSON, byte comparison ignoring export_date.
# ---------------------------------------------------------------------------
run_split_pair export-chat-json "$BASE" \
  export-chat --chat @alignnews --format json -o x.json
compare_case export-chat-json x.json

# ---------------------------------------------------------------------------
# 5. export-chat validation errors.
# ---------------------------------------------------------------------------
run_pair_split_cwd export-chat-bad-from "$BASE" \
  export-chat --chat @alignnews --format html --from not-a-date -o x.zip
run_pair_split_cwd export-chat-window-order "$BASE" \
  export-chat --chat @alignnews --format html --from 2026-03-02 --to 2026-03-01 -o x.zip
run_pair_split_cwd export-chat-media-json "$BASE" \
  export-chat --chat @alignnews --format json --media photo -o x.json
run_pair_split_cwd export-chat-media-bogus "$BASE" \
  export-chat --chat @alignnews --format html --media bogus -o x.zip
run_pair_split_cwd export-chat-max-zero "$BASE" \
  export-chat --chat @alignnews --format html --max-file-mb 0 -o x.zip
run_pair_split_cwd export-chat-max-large "$BASE" \
  export-chat --chat @alignnews --format html --max-file-mb 4000 -o x.zip

# ---------------------------------------------------------------------------
# 6. Import cases, each against its own throwaway migrated DB.
# ---------------------------------------------------------------------------
for side in py rs; do
  migrate_db "$WORK/$side/import-missing/backups"
  migrate_db "$WORK/$side/import-dry/backups"
  migrate_db "$WORK/$side/import-html/backups"
done

# The missing path is shared so the message itself is comparable.
run_pair import-missing "$ROOT" "$WORK/py/import-missing/backups" \
  import -p "$WORK/missing-export"

# Relative sample path: run from the repo root, but each side has its own DB.
run_side "$PY" "$WORK/py/import-dry" "$ROOT" "$WORK/py/import-dry/backups" \
  import -p tmp/sample-export --dry-run
run_side "$RS" "$WORK/rs/import-dry" "$ROOT" "$WORK/rs/import-dry/backups" \
  import -p tmp/sample-export --dry-run
compare_case import-dry

for side in py rs; do
  run_side "$([ "$side" = py ] && echo "$PY" || echo "$RS")" \
    "$WORK/$side/import-html" "$ROOT" "$WORK/$side/import-html/backups" \
    import -p "tmp/html-import-data/extracted/ChatExport_Alignment News" -c 3003
done
compare_case import-html

# ---------------------------------------------------------------------------
# 7. Merge guards and missing source.
# ---------------------------------------------------------------------------
# Missing source: only the target must exist.
for side in py rs; do
  migrate_db "$WORK/$side/merge-missing-source/target"
done
run_side "$PY" "$WORK/py/merge-missing-source" "$ROOT" \
  "$WORK/py/merge-missing-source/target" \
  merge --source "$WORK/missing-source.db"
run_side "$RS" "$WORK/rs/merge-missing-source" "$ROOT" \
  "$WORK/rs/merge-missing-source/target" \
  merge --source "$WORK/missing-source.db"
compare_case merge-missing-source

# Three guards, each with fresh source/target DBs on each side.
for name in merge-target-never merge-source-never merge-same-account; do
  for side in py rs; do
    migrate_db "$WORK/$side/$name/source"
    migrate_db "$WORK/$side/$name/target"
  done
done

set_merge_accounts \
  "$WORK/py/merge-target-never/source/telegram_backup.db" \
  "$WORK/py/merge-target-never/target/telegram_backup.db" 900002 NULL
set_merge_accounts \
  "$WORK/rs/merge-target-never/source/telegram_backup.db" \
  "$WORK/rs/merge-target-never/target/telegram_backup.db" 900002 NULL

set_merge_accounts \
  "$WORK/py/merge-source-never/source/telegram_backup.db" \
  "$WORK/py/merge-source-never/target/telegram_backup.db" NULL 900001
set_merge_accounts \
  "$WORK/rs/merge-source-never/source/telegram_backup.db" \
  "$WORK/rs/merge-source-never/target/telegram_backup.db" NULL 900001

set_merge_accounts \
  "$WORK/py/merge-same-account/source/telegram_backup.db" \
  "$WORK/py/merge-same-account/target/telegram_backup.db" 900001 900001
set_merge_accounts \
  "$WORK/rs/merge-same-account/source/telegram_backup.db" \
  "$WORK/rs/merge-same-account/target/telegram_backup.db" 900001 900001

for name in merge-target-never merge-source-never merge-same-account; do
  run_side "$PY" "$WORK/py/$name" "$ROOT" "$WORK/py/$name/target" \
    merge --source "$WORK/py/$name/source/telegram_backup.db"
  run_side "$RS" "$WORK/rs/$name" "$ROOT" "$WORK/rs/$name/target" \
    merge --source "$WORK/rs/$name/source/telegram_backup.db"
  compare_case "$name"
done

# ---------------------------------------------------------------------------
# 8. Commands that need Telegram credentials: must fail identically without.
# ---------------------------------------------------------------------------
run_pair reclassify-dry-run "$WORK/py/reclassify-dry-run" "$BASE" \
  reclassify-round-videos --dry-run
run_pair fill-gaps "$WORK/py/fill-gaps" "$BASE" fill-gaps
run_pair backfill-details "$WORK/py/backfill-details" "$BASE" backfill-details

# ---------------------------------------------------------------------------
# 9. check-media --repair on a copy with one media file removed.
# ---------------------------------------------------------------------------
for side in py rs; do
  root="$WORK/$side/check-media-repair"
  mkdir -p "$root"
  cp -a "$BASE" "$root/backups"
  rm -f "$root/backups/media/photos/align-photo.jpg"
  "$PY" - "$root/backups/telegram_backup.db" "$BASE/media" "$root/backups/media" <<'PY'
import sqlite3
import sys

db, old_root, new_root = sys.argv[1:4]
conn = sqlite3.connect(db)
for media_id, file_path in conn.execute("SELECT id, file_path FROM media").fetchall():
    if file_path and file_path.startswith(old_root + "/"):
        conn.execute(
            "UPDATE media SET file_path = ? WHERE id = ?",
            (new_root + "/" + file_path[len(old_root) + 1 :], media_id),
        )
conn.commit()
conn.close()
PY
done

run_side "$PY" "$WORK/py/check-media-repair" "$WORK/py/check-media-repair" \
  "$WORK/py/check-media-repair/backups" check-media --repair
run_side "$RS" "$WORK/rs/check-media-repair" "$WORK/rs/check-media-repair" \
  "$WORK/rs/check-media-repair/backups" check-media --repair

dump_media "$WORK/py/check-media-repair/backups/telegram_backup.db" \
  "$WORK/py/check-media-repair/media_rows.txt"
dump_media "$WORK/rs/check-media-repair/backups/telegram_backup.db" \
  "$WORK/rs/check-media-repair/media_rows.txt"
compare_case check-media-repair media_rows.txt

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------
echo
printf '%s/%s cases match\n' "$PASS" "$TOTAL"

if [ "$FAIL" -ne 0 ]; then
  echo "Mismatches:"
  for name in "${FAIL_NAMES[@]}"; do
    echo "===== $name"
    for f in "$WORK/diffs/$name"/*.diff; do
      [ -e "$f" ] || continue
      [ -s "$f" ] || continue
      printf -- '--- %s\n' "$(basename "$f")"
      cat "$f"
    done
  done
  exit 1
fi
