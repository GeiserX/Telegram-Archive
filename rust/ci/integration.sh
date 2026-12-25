#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Run the database and media tests on an empty, private socket-only cluster.
set -euo pipefail
cd "$(dirname "$0")/.."
socket=$(mktemp -d /tmp/archive-ci.XXXXXXXX)
unset PGHOSTADDR PGSERVICE PGSERVICEFILE PGOPTIONS PGPASSWORD PGSSLMODE
export PGHOST="$socket" PGUSER=fixture PGPORT=5432 PGDATABASE=postgres PGPASSFILE="$socket/unused"
cleanup() {
    if [[ -e "$socket/pg/postmaster.pid" ]]; then
        pg_ctl -D "$socket/pg" -m fast -w stop || return 1
    fi
    rm -r -- "$socket"
}
trap cleanup EXIT
initdb -D "$socket/pg" -U fixture -A trust --no-locale -E UTF8
pg_ctl -D "$socket/pg" -l "$socket/log" -o "-h '' -k $socket" -w start
createuser --superuser viewer_test
createdb --owner=viewer_test access_test
createdb messages_test
createdb messages_errors_test
createdb chats_test
createdb search_test
createdb stats_test
createdb index_test
export TA_VIEWER_INDEX_TEST_POSTGRES="postgresql+asyncpg:///index_test?host=$socket&user=fixture"
export TA_VIEWER_STATS_TEST_POSTGRES="postgresql+asyncpg:///stats_test?host=$socket&user=fixture"
createdb exports_test
createdb merge_first
createdb merge_second
for suite in skip_media exclude_chat; do
    for kind in private group channel; do
        createdb "${suite}_${kind}"
    done
done
createdb skip_include_group
createdb skip_include_channel
touch "$socket/delete-fixture"
export TA_DELETE_TEST_SOCKET="$socket"
createdb media_test
touch "$socket/media-fixture"
export TA_MEDIA_TEST_SOCKET="$socket"
createdb jobs_test
export TA_JOBS_TEST_SOCKET="$socket"
createdb events_test
export TA_EVENTS_TEST_SOCKET="$socket"
createdb viewer_start_test
createdb sender_details_test
export TA_VIEWER_START_TEST_SOCKET="$socket"
createdb admin_test
export TA_ADMIN_TEST_SOCKET="$socket"
createdb listener_restart
createdb listener_charges
createdb listener_concurrent
createdb gap_exclusions
export TA_LISTENER_TEST_SOCKET="$socket"
touch "$socket/merge-fixture"
export TA_MERGE_TEST_SOCKET="$socket"
export TA_MESSAGES_TEST_SOCKET="$socket" TA_ACCESS_TEST_SOCKET="$socket"
export TA_VIEWER_CHATS_TEST_POSTGRES="postgresql+asyncpg:///chats_test?host=$socket&user=fixture"
export TA_VIEWER_SEARCH_TEST_POSTGRES="postgresql+asyncpg:///search_test?host=$socket&user=fixture"
export TA_CLI_EXPORT_TEST_POSTGRES="postgresql://fixture@localhost/exports_test?host=$socket"
createdb index_conflict
createdb identity_test
createdb gaps_test
export TA_CLI_IDENTITY_TEST_SOCKET="$socket"
touch "$socket/import-store-fixture"
export TA_IMPORT_TEST_SOCKET="$socket"
createdb display_test
export TA_DB_TEST_SOCKET="$socket"
# ta-db/tests/parity.py provisions its own Python database fixtures.
cargo test --locked --workspace --exclude ta-db -- --ignored --test-threads=1
# These tests of ta-db need no such fixtures, and parity.py does not run them.
cargo test --locked -p ta-db --lib --test echo -- --ignored --test-threads=1
