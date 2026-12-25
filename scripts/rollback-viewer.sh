#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Run from the restored 9.x Compose directory with both applications stopped.
set -eu
usage() {
    echo 'Usage: rollback-viewer.sh --revoke-all [--viewer-service NAME] [--backup-service NAME]' >&2
    echo 'Signs everyone out and starts only the restored viewer.' >&2
    exit 2
}

viewer=telegram-viewer
backup=telegram-backup
confirmed=no
while [ "$#" -gt 0 ]; do
    case "$1" in
        --revoke-all)
            [ "$confirmed" = no ] || usage
            confirmed=yes ;;
        --viewer-service|--backup-service)
            case ${2-} in ''|-*|*[!a-zA-Z0-9_.-]*) usage ;; esac
            if [ "$1" = --viewer-service ]; then viewer=$2; else backup=$2; fi
            shift ;;
        *) usage ;;
    esac
    shift
done
[ "$confirmed" = yes ] || usage
[ "$viewer" != "$backup" ] || usage

helper=$(dirname "$0")/prepare_viewer_rollback.py
test -s "$helper" || { echo 'Missing rollback helper. Leave the viewer stopped.' >&2; exit 1; }
services=$(docker compose config --services)
require_service() {
    if ! printf '%s\n' "$services" | grep -Fxq -e "$1"; then
        echo "Compose service '$1' not found. Use $2 NAME to select the restored service." >&2
        exit 1
    fi
}
require_service "$viewer" --viewer-service
require_service "$backup" --backup-service
running=$(docker compose ps --status running --quiet "$backup" "$viewer")
if [ -n "$running" ]; then
    echo 'Stop both the backup and viewer before rollback.' >&2
    exit 1
fi
# Compose can include dependencies in the selected service's configuration.
# This runs on the host's python3: keep it to Python 3.6 (RHEL 8), as
# tests/repo/test_rollback_scripts_python_floor.py checks.
image=$(python3 -I - "$viewer" <<'PY'
import json
import os
import re
import subprocess
import sys

viewer = sys.argv[1]
project = json.loads(subprocess.check_output(["docker", "compose", "config", "--format", "json", viewer]))
service = project["services"][viewer]
# Name the database that is about to change. A DATABASE_URL can hold a password
# anywhere, so its parts are shown only when the whole URL has this plain form.
env = service.get("environment") or {}
url = env.get("DATABASE_URL") or ""
kind = "a PostgreSQL" if url.startswith("postgres") else "a SQLite" if url.startswith("sqlite") else "a"
login = r"[A-Za-z0-9_.~%-]+(?::[A-Za-z0-9_.~%-]*)?"
server = re.fullmatch(r"postgres(?:ql)?(?:\+asyncpg)?://" + login + r"@([A-Za-z0-9.-]+)(?::[0-9]+)?/([A-Za-z0-9_-]+)", url)
file = re.fullmatch(r"sqlite(?:\+aiosqlite)?:///(/?[A-Za-z0-9_./-]+)", url)
place = ": host %s, database %s" % server.groups() if server else ": " + file.group(1) if file else ""
# Without a DATABASE_URL: the same order as resolve_database_url in
# prepare_viewer_rollback.py.
names = "DB_TYPE POSTGRES_HOST POSTGRES_PORT POSTGRES_DB".split()
postgres = ", ".join(name + "=" + env[name] for name in names if env.get(name))
folder = "/data/backups" if env.get("BACKUP_PATH") is None else env["BACKUP_PATH"]
in_folder = os.path.join(env.get("DATABASE_DIR") or folder, "telegram_backup.db")
paths = [env.get("DATABASE_PATH"), env.get("DATABASE_DIR") and in_folder, env.get("DB_PATH"), in_folder]
is_postgres = (env.get("DB_TYPE") or "").lower() in ("postgresql", "postgres")
shown = postgres if is_postgres else "a SQLite database: " + next(filter(None, paths))
sys.stderr.write("Compose project: %s\n" % project.get("name", "unknown"))
sys.stderr.write("Database of the viewer: %s\n" % (kind + " database set by DATABASE_URL" + place if url else shown))
print(service["image"])
PY
)
# 9.14.2 is the oldest release this rollback supports. 9.15.0 and later
# also refuse the sessions of v10 at start. A floating tag such as 9 or 9.15
# can point to another release tomorrow.
pin_message='Pin the restored viewer to one exact 9.x release, 9.14.2 or later (such as 9.14.2 or v9.14.2, optionally followed by @sha256:<digest>) first.'
image=${image#docker.io/}
# A digest pin keeps its tag: NAME:TAG@sha256:<64 lowercase hex>.
case $image in
    *@*)
        digest=${image#*@}
        image=${image%%@*}
        case $digest in
            sha256:*[!0-9a-f]*|sha256:) echo "$pin_message" >&2; exit 1 ;;
            sha256:*) [ "${#digest}" -eq 71 ] || { echo "$pin_message" >&2; exit 1; } ;;
            *) echo "$pin_message" >&2; exit 1 ;;
        esac ;;
esac
supported_release() {
    case $1 in drumsergio/telegram-archive-viewer:*) ;; *) return 1 ;; esac
    release=${1#*:}
    release=${release#v}
    case $release in 9.*.*) ;; *) return 1 ;; esac
    release=${release#9.}
    minor=${release%%.*}
    patch=${release#*.}
    # Compare numbers, not text: 9.9.0 is older than 9.14.2.
    for number in "$minor" "$patch"; do
        case $number in ''|*[!0-9]*|0?*) return 1 ;; esac
    done
    # Look at the length first: a shell can only compare small numbers.
    [ "${#minor}" -gt 2 ] || [ "$minor" -gt 14 ] ||
        { [ "$minor" -eq 14 ] && { [ "${#patch}" -gt 1 ] || [ "$patch" -ge 2 ]; }; }
}
supported_release "$image" || { echo "$pin_message" >&2; exit 1; }
if [ -t 0 ]; then
    printf 'Is this the archive that you roll back? Type yes to sign everyone out: ' >&2
    IFS= read -r answer || answer=
    [ "$answer" = yes ] || { echo 'Nothing changed.' >&2; exit 1; }
fi

# Use the viewer's own mounts, database settings and Python dependencies.
# A failed transaction or read-back must leave the HTTP service stopped.
docker compose run --rm --no-deps -T --entrypoint python "$viewer" - --revoke-all < "$helper"
exec docker compose up -d --no-deps "$viewer"
