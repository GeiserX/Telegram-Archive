#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Test status on disposable databases and compare the viewer marker offline.
set -euo pipefail
cli=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
test -x "$cli"
socket=$(mktemp -d /tmp/ta-meta.XXXXXXXX)
unset PGHOSTADDR PGSERVICE PGSERVICEFILE PGOPTIONS PGPASSWORD PGSSLMODE
export PGHOST="$socket" PGUSER=fixture PGPORT=5432 PGDATABASE=postgres PGPASSFILE="$socket/unused"
cleanup() {
    if [[ -e "$socket/pg/postmaster.pid" ]]; then
        pg_ctl -D "$socket/pg" -m fast -w stop || return 1
    fi
    rm -r -- "$socket"
}
trap cleanup EXIT
initdb -D "$socket/pg" -U fixture -A trust --no-locale -E UTF8 >/dev/null
pg_ctl -D "$socket/pg" -l "$socket/log" -o "-h '' -k $socket" -w start
test -z "$(psql -XAtc 'show listen_addresses')"
createdb stamps
export PGDATABASE=stamps
mkdir "$socket/archive"
cd "$socket"
query(){
  env -i PATH=/bin:/usr/bin BACKUP_PATH="$socket/archive" TA_CONTAINER_MIGRATE=1 DATABASE_URL="postgresql://fixture@/${db:-stamps}?host=$socket" "$cli" "$@"
}
check(){
  result=$(query migrate --status)
  echo "Status $result"
  test "$result" = "$1"
}
check unstamped
test "$(psql -XAtc "SELECT count(*) FROM pg_tables WHERE schemaname='public'")" = 0
psql -X -v ON_ERROR_STOP=1 -c "CREATE TABLE alembic_version(version_num VARCHAR(32) PRIMARY KEY); INSERT INTO alembic_version VALUES ('043')"
check 043
test "$(psql -XAtc 'SELECT version_num FROM alembic_version')" = 043
psql -X -v ON_ERROR_STOP=1 -c "UPDATE alembic_version SET version_num='044'"
check "044 (head)"
test "$(psql -XAtc "SELECT count(*) FROM pg_tables WHERE schemaname='public'")" = 1
test -z "$(find archive -mindepth 1 -print -quit)"
pg_ctl -D "$socket/pg" -m fast -w stop
# One marker with a schema serves both checks, so the mismatch below proves
# the check read this marker and the warning is not a missing one.
printf '{"kind":"postgres","host":"%s","port":5432,"database":"stamps","schema":"public","revision":"044"}\n' "$socket" >archive/.telegram-archive-database.json
cp archive/.telegram-archive-database.json marker
# Offline, the viewer cannot read the PostgreSQL schema. A marker that agrees
# in everything else is one notice, never a warning or a mismatch.
matches='notice: The PostgreSQL host, port, database and schema revision match those the backup recorded. This check does not connect to PostgreSQL.'
query viewer config check >out 2>&1
test "$(grep -cFx "$matches" out)" = 1
if grep -E 'could not be verified|locations or revisions differ' out; then exit 1; fi
# Without the marker the warning stays, and nothing says that they match.
rm archive/.telegram-archive-database.json
query viewer config check >out 2>&1
grep -F 'could not be verified. Check the archive mount and start the backup first.' out
if grep -F "$matches" out; then exit 1; fi
cp marker archive/.telegram-archive-database.json
# Only the configured database name changes: the same marker now mismatches.
if db=other query viewer config check --strict >out 2>&1;then exit 1; fi
grep -F 'locations or revisions differ' out
cmp marker archive/.telegram-archive-database.json
echo "offline comparison passed with database stopped"
