#!/usr/bin/env bash
# Read-only health check for a deployed Rust Telegram Archive.
#
# Run it on the Docker host (the Rust image has no python3/curl). It checks:
#   1. GET $HEALTHCHECK_URL and require status "ok"
#   2. the compose containers (or a telegram-archive process) when Docker exists
#   3. SQLite PRAGMA quick_check through a read-only connection
#   4. media row counts and the pending download_attempts distribution
#   5. *.part files, their count and how old the oldest one is
#
# Exit 0 when every required check passes, 1 otherwise. Warnings do not fail
# unless they are promoted by an environment variable below.
#
# Environment:
#   HEALTHCHECK_URL              default http://127.0.0.1:8000/api/health
#   BACKUP_PATH                  default /data/backups
#   DB_PATH / DATABASE_PATH / DATABASE_DIR
#                                SQLite path, in that precedence order
#   DATABASE_URL / DB_TYPE       a PostgreSQL URL or DB_TYPE=postgresql skips
#                                the SQLite-only checks (the HTTP health probe
#                                still verifies database connectivity)
#   MEDIA_PATH                   default $BACKUP_PATH/media
#   MEDIA_MAX_DOWNLOAD_ATTEMPTS  default 5, used for the exhausted count
#   STALE_PART_MINUTES           default 1440 (24 h)
#   FAIL_ON_STALE_PARTS          default 1; set 0 to report stale parts as WARN
#   CHECK_CONTAINERS             auto|1|0, default auto. "auto" checks the
#                                containers when they exist, otherwise falls
#                                back to a process check; "1" requires both.
#   BACKUP_CONTAINER             default telegram-backup
#   VIEWER_CONTAINER             default telegram-viewer
#   CURL_TIMEOUT                 default 5 seconds
set -uo pipefail

BACKUP_PATH="${BACKUP_PATH:-/data/backups}"
MEDIA_PATH="${MEDIA_PATH:-$BACKUP_PATH/media}"
HEALTHCHECK_URL="${HEALTHCHECK_URL:-http://127.0.0.1:8000/api/health}"
CURL_TIMEOUT="${CURL_TIMEOUT:-5}"
STALE_PART_MINUTES="${STALE_PART_MINUTES:-1440}"
MEDIA_MAX_DOWNLOAD_ATTEMPTS="${MEDIA_MAX_DOWNLOAD_ATTEMPTS:-5}"
FAIL_ON_STALE_PARTS="${FAIL_ON_STALE_PARTS:-1}"
CHECK_CONTAINERS="${CHECK_CONTAINERS:-auto}"
BACKUP_CONTAINER="${BACKUP_CONTAINER:-telegram-backup}"
VIEWER_CONTAINER="${VIEWER_CONTAINER:-telegram-viewer}"

DB_BACKEND="sqlite"
DB_FILE=""
FAILURES=0
WARNINGS=0

ok() {
  printf 'OK    %s\n' "$*"
}

warn() {
  WARNINGS=$((WARNINGS + 1))
  printf 'WARN  %s\n' "$*"
}

fail() {
  FAILURES=$((FAILURES + 1))
  printf 'FAIL  %s\n' "$*"
}

info() {
  printf 'INFO  %s\n' "$*"
}

detect_db() {
  local url="${DATABASE_URL:-}"
  local db_type="${DB_TYPE:-}"

  if [ -n "$url" ]; then
    case "$url" in
      postgres://* | postgresql://* | postgresql+asyncpg://*)
        DB_BACKEND="postgres"
        ;;
      sqlite:* | sqlite+aiosqlite:*)
        DB_BACKEND="sqlite"
        ;;
      *)
        # The Rust build treats anything that is not a SQLite URL as
        # PostgreSQL. Let the HTTP health probe decide whether it works.
        DB_BACKEND="postgres"
        ;;
    esac
  elif [ "$db_type" = "postgresql" ] || [ "$db_type" = "postgres" ]; then
    DB_BACKEND="postgres"
  fi

  if [ "$DB_BACKEND" = "sqlite" ]; then
    case "$url" in
      sqlite://* | sqlite+aiosqlite://*)
        # SQLAlchemy's sqlite URL is `sqlite+aiosqlite:///abs/path`; keep the
        # path after the scheme and drop any query string. A SQLite
        # DATABASE_URL wins over DB_PATH in the Rust connection code.
        DB_FILE="${url#*://}"
        DB_FILE="${DB_FILE%%\?*}"
        return 0
        ;;
    esac
    if [ -n "${DATABASE_PATH:-}" ]; then
      DB_FILE="$DATABASE_PATH"
    elif [ -n "${DATABASE_DIR:-}" ]; then
      DB_FILE="$DATABASE_DIR/telegram_backup.db"
    elif [ -n "${DB_PATH:-}" ]; then
      DB_FILE="$DB_PATH"
    else
      DB_FILE="$BACKUP_PATH/telegram_backup.db"
    fi
  fi
}

check_http() {
  local body status detail

  if ! command -v curl >/dev/null 2>&1; then
    fail "health endpoint: curl is not installed"
    return 0
  fi

  body="$(mktemp)" || {
    fail "health endpoint: could not create a temporary file"
    return 0
  }
  status="$(curl -sS --max-time "$CURL_TIMEOUT" -o "$body" -w '%{http_code}' \
    "$HEALTHCHECK_URL" 2>/dev/null || true)"

  if [ "$status" = "200" ] && grep -Eq '"status"[[:space:]]*:[[:space:]]*"ok"' "$body"; then
    ok "health endpoint: HTTP 200 status=ok ($HEALTHCHECK_URL)"
  else
    detail="$(head -c 200 "$body" 2>/dev/null | tr '\n' ' ' || true)"
    fail "health endpoint: HTTP ${status:-000}${detail:+ - $detail} ($HEALTHCHECK_URL)"
  fi
  rm -f "$body"
}

check_process() {
  if ! command -v pgrep >/dev/null 2>&1; then
    warn "process check: pgrep is not installed"
    return 0
  fi
  if pgrep -f 'telegram-archive (schedule|viewer)' >/dev/null 2>&1; then
    ok "process check: telegram-archive schedule/viewer is running"
  else
    fail "process check: no telegram-archive schedule/viewer process"
  fi
}

check_containers() {
  local mode="$CHECK_CONTAINERS"
  local require=0
  local found=0
  local name state

  case "$mode" in
    0)
      info "container check: disabled"
      return 0
      ;;
    1)
      require=1
      ;;
    auto)
      ;;
    *)
      fail "container check: CHECK_CONTAINERS must be auto, 1 or 0 (got '$mode')"
      return 0
      ;;
  esac

  if ! command -v docker >/dev/null 2>&1; then
    if [ "$require" -eq 1 ]; then
      fail "container check: docker CLI is not installed (CHECK_CONTAINERS=1)"
    else
      check_process
    fi
    return 0
  fi

  for name in "$BACKUP_CONTAINER" "$VIEWER_CONTAINER"; do
    state="$(docker inspect -f '{{.State.Status}}' "$name" 2>/dev/null || true)"
    if [ -n "$state" ]; then
      found=1
      if [ "$state" = "running" ]; then
        ok "container $name: running"
      elif [ "$require" -eq 1 ]; then
        fail "container $name: $state"
      else
        warn "container $name: $state"
      fi
    elif [ "$require" -eq 1 ]; then
      fail "container $name: not found"
    elif [ "$found" -eq 1 ]; then
      warn "container $name: not found"
    fi
  done

  if [ "$found" -eq 0 ] && [ "$require" -eq 0 ]; then
    info "container check: no '$BACKUP_CONTAINER'/'$VIEWER_CONTAINER' containers; using process check"
    check_process
  fi
}

check_db() {
  local report rc fail_lines
  local db_arg=""

  if [ "$DB_BACKEND" = "postgres" ]; then
    info "database: PostgreSQL (SQLite quick_check does not apply; /api/health checks connectivity)"
  else
    if [ ! -f "$DB_FILE" ]; then
      fail "database: SQLite file not found: $DB_FILE"
    else
      db_arg="$DB_FILE"
    fi
  fi

  if ! command -v python3 >/dev/null 2>&1; then
    fail "media: python3 is not installed; cannot scan .part files or query SQLite"
    return 0
  fi

  report="$(mktemp)" || {
    fail "database: could not create a temporary file"
    return 0
  }

  python3 - "$db_arg" "$MEDIA_PATH" "$STALE_PART_MINUTES" \
    "$MEDIA_MAX_DOWNLOAD_ATTEMPTS" "$FAIL_ON_STALE_PARTS" >"$report" 2>/dev/null <<'PY'
import os
import sqlite3
import sys
import time
from pathlib import Path


def emit(kind, message):
    print(f"{kind}\t{message}")


def main():
    db_path, media_path, stale_minutes, max_attempts, fail_stale = sys.argv[1:6]
    stale_minutes = int(stale_minutes)
    max_attempts = int(max_attempts)
    fail_stale = fail_stale == "1"

    if db_path:
        check_database(db_path, max_attempts)
    check_parts(media_path, stale_minutes, fail_stale)


def check_database(db_path, max_attempts):
    try:
        uri = Path(db_path).resolve().as_uri() + "?mode=ro"
        connection = sqlite3.connect(uri, uri=True, timeout=5)
        connection.execute("PRAGMA query_only=ON")
    except sqlite3.Error as error:
        emit("FAIL", f"sqlite open: {error}")
        return

    try:
        rows = [str(row[0]) for row in connection.execute("PRAGMA quick_check")]
        if rows == ["ok"]:
            emit("OK", f"sqlite quick_check: ok ({db_path})")
        else:
            emit("FAIL", "sqlite quick_check: " + "; ".join(rows[:10]))
    except sqlite3.Error as error:
        emit("FAIL", f"sqlite quick_check: {error}")

    try:
        total, downloaded = connection.execute(
            "SELECT COUNT(*), "
            "COALESCE(SUM(CASE WHEN downloaded = 1 THEN 1 ELSE 0 END), 0) "
            "FROM media"
        ).fetchone()
        if total:
            emit(
                "OK",
                f"media rows: {total} total, {downloaded} downloaded, "
                f"{total - downloaded} not downloaded",
            )
        else:
            emit("INFO", "media rows: none")
    except sqlite3.Error as error:
        emit("WARN", f"media table: {error}")
        connection.close()
        return

    # Mirror the pending/exhausted split in status.rs: metadata-only rows and
    # rows with a skip_reason never enter the download queue.
    metadata_only = (
        "contact",
        "geo",
        "poll",
        "venue",
        "dice",
        "invoice",
        "story",
        "giveaway",
        "giveaway_results",
        "geo_live",
        "game",
        "unsupported",
    )
    placeholders = ",".join("?" for _ in metadata_only)
    pending_where = (
        f"COALESCE(downloaded, 0) = 0 AND type NOT IN ({placeholders}) "
        "AND skip_reason IS NULL"
    )

    try:
        attempts = connection.execute(
            "SELECT COALESCE(download_attempts, 0) AS attempts, COUNT(*) "
            f"FROM media WHERE {pending_where} "
            "GROUP BY attempts ORDER BY attempts",
            metadata_only,
        ).fetchall()
        if attempts:
            distribution = ", ".join(
                f"{count} row(s) with {attempt} attempt(s)"
                for attempt, count in attempts
            )
            emit("INFO", "download_attempts (pending media): " + distribution)
            exhausted = sum(
                count for attempt, count in attempts if attempt >= max_attempts
            )
            if exhausted:
                emit(
                    "WARN",
                    f"{exhausted} media row(s) at/above "
                    f"MEDIA_MAX_DOWNLOAD_ATTEMPTS={max_attempts} (exhausted)",
                )
        else:
            emit("INFO", "download_attempts: no pending media rows")
    except sqlite3.Error as error:
        emit("WARN", f"download_attempts: {error}")

    connection.close()


def check_parts(media_path, stale_minutes, fail_stale):
    if not os.path.isdir(media_path):
        emit("WARN", f"media path not found: {media_path}")
        return

    now = time.time()
    total = 0
    stale = 0
    oldest_age = -1.0
    oldest_path = ""

    for root, _directories, files in os.walk(media_path):
        for name in files:
            if not name.endswith(".part"):
                continue
            path = os.path.join(root, name)
            try:
                age = now - os.stat(path).st_mtime
            except OSError:
                continue
            total += 1
            if age > stale_minutes * 60:
                stale += 1
            if age > oldest_age:
                oldest_age = age
                oldest_path = path

    if total == 0:
        emit("OK", f"media .part files: none under {media_path}")
        return

    age_hours = oldest_age / 3600 if oldest_age >= 0 else 0.0
    message = (
        f"media .part files: {total} total, {stale} older than "
        f"{stale_minutes} min (oldest {age_hours:.1f} h: {oldest_path})"
    )
    if stale and fail_stale:
        emit("FAIL", message)
    elif stale:
        emit("WARN", message)
    else:
        emit("INFO", message)


main()
PY
  rc=$?

  while IFS=$'\t' read -r kind message; do
    case "$kind" in
      OK) ok "$message" ;;
      WARN) warn "$message" ;;
      FAIL) fail "$message" ;;
      INFO) info "$message" ;;
      '') ;;
      *) info "$kind $message" ;;
    esac
  done <"$report"

  fail_lines="$(grep -c '^FAIL' "$report" 2>/dev/null || true)"
  if [ "$rc" -ne 0 ] && [ "${fail_lines:-0}" -eq 0 ]; then
    fail "database: SQLite check helper exited with status $rc"
  fi
  rm -f "$report"
}

detect_db

printf 'Telegram Archive healthcheck %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
printf '  endpoint: %s\n' "$HEALTHCHECK_URL"
printf '  database: %s\n' "${DB_FILE:-$DB_BACKEND}"
printf '  media:    %s\n' "$MEDIA_PATH"
echo

check_http
check_containers
check_db

echo
if [ "$FAILURES" -eq 0 ]; then
  printf 'OK: healthcheck passed (%d warning(s))\n' "$WARNINGS"
  exit 0
fi
printf 'FAIL: healthcheck failed (%d failure(s), %d warning(s))\n' "$FAILURES" "$WARNINGS"
exit 1
