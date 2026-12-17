#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Run from the restored 9.x Compose directory with both applications stopped.
set -eu
if [ "$#" -ne 1 ] || [ "$1" != --revoke-all ]; then
    echo 'Usage: rollback-viewer.sh --revoke-all (signs everyone out and starts only the restored viewer)' >&2
    exit 2
fi

helper=$(dirname "$0")/prepare_viewer_rollback.py
test -s "$helper" || { echo 'Missing rollback helper. Leave the viewer stopped.' >&2; exit 1; }
running=$(docker compose ps --status running --quiet telegram-backup telegram-viewer)
if [ -n "$running" ]; then
    echo 'Stop both the backup and viewer before rollback.' >&2
    exit 1
fi
image=$(docker compose config --images telegram-viewer)
case "$image" in
    drumsergio/telegram-archive-viewer:9.14.2|docker.io/drumsergio/telegram-archive-viewer:9.14.2) ;;
    *) echo 'Pin the restored viewer to 9.14.2 first.' >&2; exit 1 ;;
esac

# Use the viewer's own mounts, database settings and Python dependencies.
# A failed transaction or read-back must leave the HTTP service stopped.
docker compose run --rm --no-deps -T --entrypoint python telegram-viewer - --revoke-all < "$helper"
exec docker compose up -d --no-deps telegram-viewer
