#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Run on a native Linux runner with the locally built BACKUP and VIEWER tags.
set -euo pipefail
shopt -s inherit_errexit
# Name the failing check: the log otherwise ends at the last command that printed.
set -E
trap 'echo "smoke.sh:$LINENO: check failed: $BASH_COMMAND" >&2' ERR
: "${BACKUP:?}" "${VIEWER:?}"
[[ $# == 0 || ( $# == 1 && $1 == --rollback ) ]]

volumes=()
viewer=
pulse=
project=
cleanup() {
    if [[ -n $viewer ]]; then
        docker logs "$viewer" || true
        docker rm -fv "$viewer" || true
    fi
    if [[ -n $pulse ]]; then docker rm -fv "$pulse" || true; fi
    if (( ${#volumes[@]} )); then docker volume rm "${volumes[@]}" >/dev/null; fi
    if [[ -n $project ]]; then rm -rf "$project"; fi
}
trap cleanup EXIT

new_volume() {
    data=$(docker volume create)
    volumes+=("$data")
}

# No published ports, credentials or host archive mounts. Only the HTTP client
# shares a viewer's loopback interface. Each app gets its normal image user.
run() {
    docker run --rm --network none --read-only --tmpfs /tmp -v "$data:/data" "$@"
}

expect_exit() {
    local expected=$1 rc=0
    shift
    "$@" || rc=$?
    if (( rc != expected )); then
        echo "Expected exit $expected, got $rc from $*" >&2
        return 1
    fi
}

# Print the first health state after starting, or the last one seen.
wait_health() {
    local state
    for _ in {1..45}; do
        state=$(docker inspect --format '{{.State.Health.Status}}' "$1")
        if [[ $state != starting ]]; then break; fi
        sleep 2
    done
    printf '%s\n' "$state"
}

# Use an independent SQLite reader, never the app's create-if-missing path.
reader() {
    local network=none
    if [[ -n $viewer ]]; then network="container:$viewer"; fi
    docker run --rm -i --read-only --user 1000:1000 -v "$data:/data" \
        --network "$network" python:3.15-slim python -I - "$@"
}

new_volume
docker image inspect "$BACKUP" | jq -e '.[0].Config |
    (.Entrypoint[0] | split("/")[-1]) == "start-archive" and .Cmd == ["archive-tg","schedule"]
    and .Healthcheck.Test == ["CMD","archive-tg","check-health"]'
docker image inspect "$VIEWER" | jq -e '.[0].Config |
    (.Entrypoint[0] | split("/")[-1]) == "start-viewer" and .Cmd == ["archive-tg","viewer"]
    and .Healthcheck.Test == ["CMD","/usr/local/bin/check-viewer"]
    and .StopSignal == "SIGINT" and (.ExposedPorts | keys) == ["8000/tcp"]'
[[ $(run --entrypoint id "$BACKUP" -u) == 1000 ]]
[[ $(run --entrypoint id "$VIEWER" -u) == 1000 ]]

# One build stage feeds both images, so both hold the same executable. Only the
# backup image has the demo generator and a session folder.
binary=$(run --entrypoint sha256sum "$BACKUP" /usr/local/bin/telegram-archive)
[[ $(run --entrypoint sha256sum "$VIEWER" /usr/local/bin/telegram-archive) == "$binary" ]]
# Command substitution inside [[ ]] hides a failed command, so read each
# version first: two identical error exits must not count as a match.
version=$(run "$BACKUP" --version)
[[ $version =~ ^Archive-TG\ [0-9] ]]
[[ $(run "$VIEWER" --version) == "$version" ]]
for image in "$BACKUP" "$VIEWER"; do
    for command in archive-tg telegram-archive; do
        reported=$(run "$image" "$command" --version)
        [[ $reported == "$version" ]]
        reported=$(run --entrypoint "$command" "$image" --version)
        [[ $reported == "$version" ]]
    done
done
# The 9.x program names link to each image's wrapper. Neither image has Python.
docker run --rm --network none --entrypoint sh "$VIEWER" -ec '
for name in generate-dummy-db telegram-archive-viewer; do
    if command -v "$name"; then exit 1; fi
done
for name in python python3 uvicorn alembic; do
    [ "$(readlink -f "$(command -v "$name")")" = /usr/local/bin/start-viewer ]
done
[ -z "$(find /usr/bin/ /usr/sbin/ /usr/local/bin/ -name "python*" ! -type l)" ]
[ ! -e /data/session ]'
docker run --rm --network none --entrypoint sh "$BACKUP" -ec '
command -v generate-dummy-db
for name in python python3 uvicorn alembic; do
    [ "$(readlink -f "$(command -v "$name")")" = /usr/local/bin/start-archive ]
done
[ -z "$(find /usr/bin/ /usr/sbin/ /usr/local/bin/ -name "python*" ! -type l)" ]
[ "$(stat -c %u:%a /data/session)" = 1000:755 ]'

# On a writable root, the image user can write /data and its home but nothing
# under /app. The /data probe shows the find predicate can match.
for image in "$BACKUP" "$VIEWER"; do
    docker run --rm -i --network none --entrypoint sh "$image" -es <<'SH'
touch "$HOME/probe" /data/backups/probe
[ -n "$(find /data/backups -maxdepth 0 -writable)" ]
[ -z "$(find /app -writable -print -quit)" ]
find /app -type d -exec sh -c 'for d; do ! mkdir "$d/probe" 2>/dev/null || exit 1; done' sh {} +
find /app -type f -exec sh -c 'for f; do ! (: >>"$f") 2>/dev/null || exit 1; done' sh {} +
SH
done

run "$BACKUP" --help
run "$BACKUP" backup --help
for module in telegram_archive src; do
    run "$BACKUP" python -m "$module" auth --help | grep -F 'archive-tg auth'
    run "$BACKUP" python3 -m "$module.setup_auth" --help | grep -F 'archive-tg auth'
    run "$BACKUP" python -m "$module" schedule --help | grep -F 'archive-tg schedule'
done
# Legacy commands print one notice on stderr and never repeat their arguments.
notice=$(run "$BACKUP" python -m telegram_archive --help 2>&1 >/dev/null)
[[ $notice == 'Running the legacy Python command as archive-tg.'* ]]
notice=$(expect_exit 2 run "$BACKUP" python -m scripts.detect_albums secret-value 2>&1)
[[ $notice == 'Unsupported Python command.'* && $notice != *secret-value* ]]
notice=$(expect_exit 2 run "$VIEWER" uvicorn src.web.main:app --ssl-keyfile=/secret/value 2>&1)
[[ $notice == *--ssl-keyfile* && $notice != */secret/value* ]]
# A TLS request must never start a plain HTTP listener. Bound the run so an
# accidental server start fails the check instead of hanging the job.
refuse_transport() {
    local option=$1 notice stdout
    shift
    stdout=$(mktemp)
    notice=$(expect_exit 2 timeout 20s docker run --rm --network none --read-only --tmpfs /tmp \
        -v "$data:/data" -e ALLOW_ANONYMOUS_VIEWER=true "$@" 2>&1 >"$stdout")
    [[ ! -s $stdout ]]
    rm -f "$stdout"
    [[ $notice == *"$option"* && $notice != */secret/value* && $notice != *'Viewer listening'* ]]
}
for option in UVICORN_SSL_KEYFILE UVICORN_SSL_CERTFILE UVICORN_UDS; do
    refuse_transport "$option" -e "$option=/secret/value" "$VIEWER" uvicorn src.web.main:app
done
refuse_transport UVICORN_SSL_CERTFILE -e UVICORN_SSL_KEYFILE=/secret/value -e UVICORN_SSL_CERTFILE=/secret/value \
    "$VIEWER" uvicorn src.web.main:app
refuse_transport --ssl-keyfile "$VIEWER" uvicorn src.web.main:app --ssl-keyfile /secret/value --ssl-certfile /secret/value
# Empty settings are unused. A second line in a value is never a variable.
refuse_transport UVICORN_UDS -e UVICORN_FD= -e $'UVICORN_UDS=/secret/value\nUVICORN_APP_DIR=/secret/value' \
    "$VIEWER" uvicorn src.web.main:app
for flag in --proxy-headers --no-proxy-headers --forwarded-allow-ips --workers --root-path; do
    notice=$(expect_exit 2 run "$VIEWER" uvicorn src.web.main:app "$flag" secret-value 2>&1)
    [[ $notice == *"$flag"* && $notice != *secret-value* && $notice != *$'\n'* ]]
    case $flag in
        --workers) [[ $notice == *VIEWER_PORT* ]] ;;
        --root-path) [[ $notice == *VIEWER_HOST* ]] ;;
        *) [[ $notice == *TRUST_PROXY_HEADERS* ]] ;;
    esac
done
notice=$(expect_exit 2 run -e UVICORN_WORKERS=secret-value "$VIEWER" uvicorn src.web.main:app 2>&1)
[[ $notice == *UVICORN_WORKERS* && $notice == *VIEWER_PORT* && $notice != *secret-value* ]]
expect_exit 2 run "$VIEWER" uvicorn other.web.main:app --host 0.0.0.0
expect_exit 2 run "$VIEWER" uvicorn telegram_archive.web.main:app --port
expect_exit 2 run "$VIEWER" uvicorn telegram_archive.web.main:app --host --port 8000
expect_exit 2 run "$VIEWER" uvicorn telegram_archive.web.main:app --port=
expect_exit 2 run "$VIEWER" python -m telegram_archive
expect_exit 2 run "$BACKUP" invalid-command
expect_exit 2 run "$BACKUP" --data-dir /data/ignored stats --invalid
# Each image runs only its own role. Refusals never repeat an argument.
notice=$(expect_exit 2 run "$BACKUP" viewer 2>&1)
[[ $notice == 'This image runs the backup.'* ]]
expect_exit 2 run "$BACKUP" telegram-archive viewer config check
notice=$(expect_exit 2 run "$BACKUP" --env-file absent viewer 2>&1)
[[ $notice == 'This image runs the backup.'* ]]
for command in schedule "telegram-archive schedule" "backup --help" "telegram-archive sh" \
        telegram-archive-viewer "telegram-archive uvicorn src.web.main:app" \
        "--env-file /data/absent.env backup" "archive-tg --env-file=/data/absent.env backup --help" \
        "--env-file /data/absent.env uvicorn src.web.main:app" "--env-file /data/absent.env sh"; do
    # shellcheck disable=SC2086 # Split each command into its arguments.
    notice=$(expect_exit 2 run "$VIEWER" $command 2>&1)
    [[ $notice == 'Unsupported viewer command.'* ]]
done
expect_exit 1 run "$BACKUP" auth --qr

# docker compose exec skips the entrypoint and calls the program by name.
# --entrypoint does the same. Each refusal exits 2 and never repeats an argument.
exec_alias() {
    local image=$1 name=$2
    shift 2
    run --entrypoint "$name" "$image" "$@"
}
# A missing file reaches the native parser. Only the alias notice may differ.
missing=$(expect_exit 1 exec_alias "$BACKUP" telegram-archive --env-file /data/absent.env backup 2>&1)
[[ $missing == *'Cannot read settings from '* && $missing == *'file does not exist'* ]]
for name in python python3; do
    for option in "--env-file /data/absent.env" "--env-file=/data/absent.env"; do
        read -r -a args <<<"$option"
        notice=$(expect_exit 1 exec_alias "$BACKUP" "$name" -m telegram_archive "${args[@]}" backup 2>&1)
        [[ $notice == 'Running the legacy Python command as archive-tg.'*$'\n'"$missing" ]]
    done
    notice=$(exec_alias "$BACKUP" "$name" -m src --data-dir /data/alias list-chats --help 2>&1 >/dev/null)
    [[ $notice == 'Running the legacy Python command as archive-tg.'* ]]
    exec_alias "$BACKUP" "$name" -m telegram_archive --help | grep -F 'archive-tg'
    exec_alias "$BACKUP" "$name" -m telegram_archive config --help | grep -F 'usage: archive-tg config'
    exec_alias "$BACKUP" "$name" -m telegram_archive --version | grep -F 'Archive-TG'
    exec_alias "$BACKUP" "$name" -m telegram_archive.export_backup stats --help | grep -F 'archive-tg stats'
    for command in "-m telegram_archive auth" "-m src --data-dir /data/alias auth --qr" \
            "-m telegram_archive --data=/data/alias auth" "-m telegram_archive.setup_auth" \
            "-m telegram_archive --env-file /secret/value auth" "-m telegram_archive --env-file=/secret/value auth" \
            "-m src.setup_auth"; do
        # shellcheck disable=SC2086 # Split each command into its arguments.
        notice=$(expect_exit 2 exec_alias "$BACKUP" "$name" $command 2>&1)
        [[ $notice == 'Sign-in does not run under this command name.'* && $notice != *secret* && $notice != *--env-file* ]]
    done
    for command in "" "-V" "-c secret-value" "-m" "-m telegram_archive secret-value" \
            "-m telegram_archive --env-file /secret/value secret-command" \
            "-m telegram_archive --env-file=/secret/value secret-command" \
            "-m telegram_archive -- backup" \
            "-m telegram_archive check-health" "-m telegram_archive.telegram_backup secret-value" \
            "-m telegram_archive.scheduler secret-value" "-m telegram_archive.listener secret-value" \
            "-m telegram_archive.config secret-value" "-m telegram_archive.export_backup backup" "scripts/auth_noninteractive.py send" \
            "scripts/cleanup_legacy_avatars.py --dry-run secret-value" \
            "/app/scripts/healthcheck_backup.py secret-value"; do
        # shellcheck disable=SC2086 # Split each command into its arguments.
        notice=$(expect_exit 2 exec_alias "$BACKUP" "$name" $command 2>&1)
        [[ $notice == 'Unsupported Python command.'* && $notice != *secret* && $notice != *--env-file* && $notice != *'python -m telegram_archive'* ]]
    done
    notice=$(expect_exit 2 exec_alias "$BACKUP" "$name" /app/scripts/healthcheck_viewer.py 2>&1)
    [[ $notice == 'This image runs the backup.'* ]]
    notice=$(expect_exit 2 exec_alias "$VIEWER" "$name" /app/scripts/healthcheck_backup.py 2>&1)
    [[ $notice == 'Unsupported viewer command.'* ]]
    for command in "" "-m telegram_archive stats" "-m src.setup_auth" "-c secret-value"; do
        # shellcheck disable=SC2086 # Split each command into its arguments.
        notice=$(expect_exit 2 exec_alias "$VIEWER" "$name" $command 2>&1)
        [[ $notice == 'Unsupported viewer command.'* && $notice != *secret* ]]
    done
    # Nothing listens here, so the mapped viewer probe reports unhealthy.
    notice=$(expect_exit 1 exec_alias "$VIEWER" "$name" /app/scripts/healthcheck_viewer.py 2>&1)
    [[ $notice == 'Running the legacy health check as check-viewer.'* ]]
done
for image in "$BACKUP" "$VIEWER"; do
    notice=$(expect_exit 2 exec_alias "$image" uvicorn other.web.main:app --port=secret-value 2>&1)
    [[ $notice != *secret-value* ]]
done
notice=$(expect_exit 2 exec_alias "$BACKUP" uvicorn telegram_archive.web.main:app 2>&1)
[[ $notice == 'This image runs the backup.'* ]]
notice=$(expect_exit 2 run "$BACKUP" uvicorn telegram_archive.web.main:app 2>&1)
[[ $notice == 'This image runs the backup.'* ]]
# No archive exists yet. Even the entrypoint must leave it that way.
for method in exec_alias run; do
    notice=$(expect_exit 1 "$method" "$BACKUP" alembic current 2>&1)
    [[ $notice == *'archive-tg migrate --status'* ]]
done
for command in "" upgrade "current extra" "upgrade head secret-value" "downgrade 043" "stamp head" \
        "-c /secret/value upgrade head" "upgrade heads"; do
    # shellcheck disable=SC2086 # Split each command into its arguments.
    notice=$(expect_exit 2 exec_alias "$BACKUP" alembic $command 2>&1)
    [[ $notice == 'Unsupported Alembic command.'* && $notice != *secret* ]]
done
for command in current "upgrade head"; do
    # shellcheck disable=SC2086 # Split each command into its arguments.
    {
        notice=$(expect_exit 2 exec_alias "$VIEWER" alembic $command 2>&1)
        [[ $notice == 'The viewer never changes the database schema.'* ]]
        notice=$(expect_exit 2 run "$VIEWER" alembic $command 2>&1)
        [[ $notice == 'The viewer never changes the database schema.'* ]]
    }
done

# Check all heartbeat commands against the same files without a working database.
probe=(-e DATABASE_URL=invalid://unused -e HEARTBEAT_FILE=/data/beat)
for state in missing directory future stale fresh; do
    case $state in
        missing) ;;
        directory) run --entrypoint mkdir "$BACKUP" /data/beat ;;
        future) run --entrypoint sh "$BACKUP" -ec 'rmdir /data/beat && touch -d tomorrow /data/beat' ;;
        stale) run --entrypoint touch "$BACKUP" -d '5 minutes ago' /data/beat ;;
        fresh) run --entrypoint touch "$BACKUP" /data/beat ;;
    esac
    rc=1
    if [[ $state == fresh ]]; then rc=0; fi
    expect_exit "$rc" run "${probe[@]}" --entrypoint check-heartbeat "$BACKUP"
    expect_exit "$rc" run "${probe[@]}" "$BACKUP" telegram-archive check-health
    # The 9.x health check, as a compose healthcheck or exec runs it.
    for script in /app/scripts/healthcheck_backup.py scripts/healthcheck_backup.py; do
        expect_exit "$rc" run "${probe[@]}" --entrypoint python3 "$BACKUP" "$script"
    done
    expect_exit "$rc" run "${probe[@]}" "$BACKUP" python /app/scripts/healthcheck_backup.py
done
run "${probe[@]}" "$BACKUP" --data-dir /data/probe check-health
run "${probe[@]}" "$BACKUP" --data-dir=/data/probe check-health
run -e HEARTBEAT_FILE=/data/beat "$BACKUP" --data-dir=/data/probe check-health
# An explicitly empty age must behave identically through both names.
rc=0
run "${probe[@]}" -e HEARTBEAT_MAX_AGE_SECONDS= "$BACKUP" check-health || rc=$?
(( rc == 0 || rc == 1 ))
expect_exit "$rc" run "${probe[@]}" -e HEARTBEAT_MAX_AGE_SECONDS= --entrypoint check-heartbeat "$BACKUP"
# Docker runs the image HEALTHCHECK itself: healthy with a live heartbeat,
# unhealthy without one. A 9.x compose healthcheck gives the same answers.
for test in image "python3 /app/scripts/healthcheck_backup.py"; do
    health=()
    if [[ $test != image ]]; then health=(--health-cmd "$test"); fi
    for beat in /data/beat /data/no-beat; do
        # One failed check after the start period is final here. Give the first
        # heartbeat time on a busy host.
        expected=healthy grace=30s
        if [[ $beat == /data/no-beat ]]; then expected=unhealthy grace=1s; fi
        pulse=$(docker run -d --network none --read-only --tmpfs /tmp -v "$data:/data" \
            -e DATABASE_URL=invalid://unused -e HEARTBEAT_FILE="$beat" --health-interval 1s \
            --health-start-period "$grace" --health-retries 1 "${health[@]}" --entrypoint sh "$BACKUP" \
            -ec 'while :; do touch /data/beat; sleep 1; done')
        [[ $(wait_health "$pulse") == "$expected" ]]
        docker rm -fv "$pulse" >/dev/null
        pulse=
    done
done
# Config commands check the role of their image. The viewer wrapper adds the
# role to argv. Synthetic Telegram settings only; values never reach the output.
hash=0123456789abcdef0123456789abcdef
telegram=(-e TELEGRAM_API_ID=12345 -e "TELEGRAM_API_HASH=$hash" -e TELEGRAM_PHONE=+15555550100)
viewer_env=(-e ALLOW_ANONYMOUS_VIEWER=true)
# Both exec aliases must pass root options through to the native command.
run --entrypoint sh "$BACKUP" -ec 'echo BATCH_SIZE=17 > /data/alias.env'
for name in python python3; do
    for options in "--env-file /data/alias.env" "--env-file=/data/alias.env" \
            "--env-file /data/alias.env --data-dir /data/alias" "--data-dir /data/alias --env-file /data/alias.env" \
            "--env-file=/data/alias.env --data-dir=/data/alias" "--data-dir=/data/alias --env-file=/data/alias.env"; do
        read -r -a args <<<"$options"
        exec_alias "$BACKUP" "$name" -m telegram_archive "${args[@]}" config --help | grep -F 'usage: archive-tg config'
        exec_alias "$BACKUP" "$name" -m telegram_archive "${args[@]}" backup --help | grep -F 'archive-tg backup'
        report=$(run "${telegram[@]}" --entrypoint "$name" "$BACKUP" -m telegram_archive "${args[@]}" config show)
        grep -Eq '^BATCH_SIZE[[:space:]]+17[[:space:]]+--env-file$' <<<"$report"
        if [[ $options == *--data-dir* ]]; then
            grep -Eq '^BACKUP_PATH[[:space:]]+/data/alias/backups[[:space:]]' <<<"$report"
        fi
    done
done
for prefix in "" archive-tg telegram-archive; do
    # shellcheck disable=SC2086 # An empty prefix adds no argument.
    {
        report=$(run "${telegram[@]}" "$BACKUP" $prefix config check 2>&1)
        [[ $report != *"reached the viewer"* && $report != *"$hash"* ]]
        report=$(expect_exit 1 run "$BACKUP" $prefix config check 2>&1)
        [[ $report == *TELEGRAM_API_ID* ]]
        run "${viewer_env[@]}" "$VIEWER" $prefix config check
        report=$(run "${viewer_env[@]}" "${telegram[@]}" "$VIEWER" $prefix config check 2>&1)
        [[ $report == *"TELEGRAM_API_HASH reached the viewer"* && $report != *"$hash"* ]]
        expect_exit 1 run "${viewer_env[@]}" "${telegram[@]}" "$VIEWER" $prefix config check --strict
        for image in "$BACKUP" "$VIEWER"; do
            expect_exit 2 run "$image" $prefix config check --invalid
            [[ $(run "$image" $prefix config docs) == *VIEWER_PORT* ]]
        done
    }
done
# The option for a settings file can stand before every viewer command.
run --entrypoint sh "$BACKUP" -ec 'printf "ALLOW_ANONYMOUS_VIEWER=true\nVIEWER_TIMEZONE=Asia/Tokyo\n" > /data/viewer.env'
for prefix in "" archive-tg; do
    for option in "--env-file /data/viewer.env" "--env-file=/data/viewer.env"; do
        for command in "viewer config" config; do
            # shellcheck disable=SC2086 # Split each command into its arguments.
            {
                run "$VIEWER" $prefix $option $command check
                report=$(run "$VIEWER" $prefix $option $command show)
                grep -Eq '^VIEWER_TIMEZONE[[:space:]]+Asia/Tokyo[[:space:]]+--env-file$' <<<"$report"
            }
        done
        # shellcheck disable=SC2086
        for command in "" viewer; do
            # Its database goes away with it: a check below wants none on the volume.
            started=$(docker run -d --network none -v "$data:/data" --tmpfs /data/backups:mode=1777 \
                "$VIEWER" $prefix $option $command)
            state=$(wait_health "$started")
            docker rm -fv "$started" >/dev/null
            [[ $state == healthy ]]
        done
    done
    for command in --help -h "--env-file /data/viewer.env --help" "viewer --help"; do
        # shellcheck disable=SC2086
        [[ $(run "$VIEWER" $prefix $command) == 'Usage: archive-tg viewer '* ]]
    done
    for option in --env-file "--env-file= viewer" "--env-file= --version" "--env-file /data/viewer.env --env-file /data/viewer.env viewer"; do
        # shellcheck disable=SC2086
        notice=$(expect_exit 2 run "$VIEWER" $prefix $option 2>&1)
        [[ $notice == 'Use --env-file PATH once before the command.' ]]
    done
    # shellcheck disable=SC2086
    [[ $(run "$VIEWER" $prefix --env-file /data/viewer.env --version) == 'Archive-TG '* ]]
done
# The module self-check reads the environment and reports only phone presence.
report=$(run "${telegram[@]}" "$BACKUP" python -m telegram_archive.config 2>&1)
[[ $report == *'Configuration test successful'* && $report == *'Phone configured: True'* ]]
[[ $report != *15555550100* && $report != *"$hash"* ]]
report=$(run "${telegram[@]}" --entrypoint python3 "$BACKUP" -m src.config 2>&1)
[[ $report == *'Phone configured: True'* ]]
# Neither probes nor config commands create a database.
files=$(run --entrypoint find "$BACKUP" /data -name '*.db*')
[[ -z $files ]]

run "$BACKUP" --data /data/short stats
run "$BACKUP" --data-dir /data/first --data-dir /data/last stats
run "$BACKUP" --data-dir=/data/equals stats
run -e DATABASE_PATH=/data/override.db "$BACKUP" --data-dir=/data/unused stats
for command in "--data-dir /data/status" "python3 -m src --data-dir /data/legacy"; do
    # shellcheck disable=SC2086 # Split each command into its arguments.
    expect_exit 1 run "$BACKUP" $command status --json |
        jq -es 'length == 1 and (.[0] | .healthy == false and .database.backend == "sqlite"
            and .problems[0] == "no backup has run yet")'
done
reader <<'PY'
from pathlib import Path
import sqlite3

root = Path("/data")
expected = {root / name / "backups/telegram_backup.db" for name in ("short", "last", "equals", "status", "legacy")}
expected.add(root / "override.db")
actual = set(root.rglob("*.db"))
assert actual == expected, actual
for path in expected:
    with sqlite3.connect(f"file:{path}?mode=ro", uri=True) as db:
        assert db.execute("SELECT version_num FROM alembic_version").fetchall() == [("044",)], path
PY

# A fresh volume has no session. Only the standalone listener reports this
# failure. The entrypoint migrates the database before the exec alias uses it.
new_volume
report=$(expect_exit 1 run "${telegram[@]}" "$BACKUP" python -m telegram_archive.listener 2>&1)
[[ $report == *'No configured listener started.'* ]]
report=$(expect_exit 1 run "${telegram[@]}" --entrypoint python3 "$BACKUP" -m src.listener 2>&1)
[[ $report == *'No configured listener started.'* ]]

# The host's zone file, mounted over the target of the link, and TZ as a path:
# the schedule and the dates of the log lines both follow the file.
zone=$(mktemp)
run --entrypoint cat "$BACKUP" /usr/share/zoneinfo/Asia/Kolkata >"$zone"
chmod 644 "$zone"
for option in "-v $zone:/etc/localtime:ro" "-e TZ=/usr/share/zoneinfo/Asia/Kolkata"; do
    start=$(TZ=IST-5:30 date '+%F %T')
    # shellcheck disable=SC2086
    report=$(expect_exit 1 run $option "${telegram[@]}" "$BACKUP" 2>&1)
    end=$(TZ=IST-5:30 date '+%F %T')
    line=$(grep -F "SCHEDULE uses the system's local time, now UTC+05:30." <<<"$report")
    [[ ! ${line:0:19} < $start && ! ${line:0:19} > $end ]]
done
rm "$zone"

# Generators randomize chat refs. Look them up in the expected database,
# independently of the viewer. Inventory comparisons pin them across copies.
archive() {
    reader "$@" <<'PY'
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import sys
from urllib.request import urlopen

mode = sys.argv[1]
root = Path("/data/backups")
db = sqlite3.connect(f"file:{root}/telegram_backup.db?mode=ro", uri=True)
def rows(sql, *args):
    return db.execute(sql, args).fetchall()

if mode == "legacy":
    assert rows("SELECT version_num FROM alembic_version") == [("043",)]
    assert not rows("SELECT name FROM pragma_table_info('sync_status') WHERE name LIKE 'full_sync_%'")
    sys.exit()

assert rows("PRAGMA quick_check") == [("ok",)]
assert not rows("PRAGMA foreign_key_check")
assert rows("SELECT version_num FROM alembic_version") == [("044",)]
assert rows("""SELECT a.id, a.label,
    (SELECT count(*) FROM chats WHERE account_id=a.id),
    (SELECT count(*) FROM messages WHERE account_id=a.id),
    (SELECT count(*) FROM media WHERE account_id=a.id)
    FROM accounts a ORDER BY a.id""") == [(1, "Personal", 11, 331, 49), (2, "Work", 5, 78, 0)]
assert rows("SELECT full_sync_cursor,full_sync_completed_at FROM sync_status") == [(None, None)] * 16
assert rows("SELECT count(*) FROM message_versions") == [(8,)]
assert rows("SELECT count(*) FROM media_versions") == [(1,)]
assert rows("SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'muddy'")[0][0] > 0
media = root / "media"
assert len([p for p in media.rglob("*") if p.suffix in (".mp4", ".ogg", ".webm") and p.stat().st_size]) == 9
photo, digest, ref, mid = rows("""SELECT m.file_path,m.content_hash,c.ref,m.message_id
    FROM media m JOIN chats c ON (c.account_id,c.id)=(m.account_id,m.chat_id)
    WHERE m.type='photo' AND m.downloaded=1 AND m.content_hash IS NOT NULL
    ORDER BY m.file_path LIMIT 1""")[0]
path = media / photo
blob = media / "_shared" / digest[:2] / path.name
target = os.path.relpath(blob, path.parent)
if mode == "prepare":
    blob.parent.mkdir(parents=True, exist_ok=True)
    path.rename(blob)
    path.symlink_to(target)
assert os.readlink(path) == target
assert hashlib.sha256(path.read_bytes()).hexdigest() == digest

trail = "Trail report from Saturday is up. The ridge loop was muddy but worth it."
work = "Version 2.5.1 improves import speed."
def message(account, text):
    (row,) = rows("""SELECT c.ref,m.id FROM messages m JOIN chats c
        ON (c.account_id,c.id)=(m.account_id,m.chat_id) WHERE m.account_id=? AND m.text=?""", account, text)
    return row

chat, msg = message(1, trail)
if mode == "ref":
    print(chat)
elif mode in ("prepare", "inventory"):
    # Include every row in the comparison, including cursors and both 044 columns.
    for table in ("accounts", "chats", "sync_status", "messages", "message_versions",
                  "media", "media_versions", "message_snapshots"):
        records = rows(f"SELECT * FROM {table} ORDER BY rowid")
        print(table, len(records), hashlib.sha256(repr(records).encode()).hexdigest())
    print(photo, target, digest)
else:
    def get(route):
        with urlopen("http://127.0.0.1:8000" + route, timeout=10) as response:
            return response.read()

    def api(route):
        return json.loads(get("/api/" + route))

    health = api("health")
    assert health["status"] == "ok" and health["database"] == "connected"
    accounts = api("accounts")["accounts"]
    matches = accounts == [{"id": 1, "label": "Personal"}, {"id": 2, "label": "Work"}]
    hits = api("search/messages?q=muddy")
    if mode == "wrong":
        assert (root / "wrong.db").is_file() and not matches and hits["total"] == 0
        assert not hits["results"]
        sys.exit()
    assert matches, accounts
    for account, text in [(1, trail), (2, work)]:
        key, ident = message(account, text)
        page = api(f"chats/{key}/messages?limit=500")
        assert any(m["id"] == ident and m["text"] == text for m in page), key
    assert hits["indexed"] and any(r["chat"]["ref"] == chat and r["id"] == msg and
                                   r["text"] == trail for r in hits["results"])
    key, ident, text = rows("""SELECT c.ref,v.message_id,v.text FROM message_versions v
        JOIN chats c ON (c.account_id,c.id)=(v.account_id,v.chat_id)
        WHERE v.text IS NOT NULL ORDER BY v.id LIMIT 1""")[0]
    assert any(v["text"] == text for v in api(f"chats/{key}/messages/{ident}/versions"))
    assert get(f"/media/{ref}/{mid}_photo") == path.read_bytes()
    # 9.x has the old name, so this also proves which image answered.
    title = b"<title>Telegram Archive</title>" if mode == "rollback" else b"<title>Archive-TG</title>"
    assert title in get("/")
    assert get("/sw.js") and json.loads(get("/static/manifest.json"))["name"]
    assert json.loads(get("/static/i18n/en.json"))
PY
}

compare_inventory() {
    local actual
    actual=$(archive inventory)
    diff -u <(printf '%s\n' "$1") <(printf '%s\n' "$actual")
}

# Optional arguments after the mode replace the image command.
check_viewer() {
    local image=$1 mode=$2
    local extra=() logs bind=0.0.0.0:8000
    shift 2
    case $mode in
        wrong) extra=(-e DATABASE_PATH=/data/backups/wrong.db) ;;
        loopback) bind=127.0.0.1:8000 ;;
        uvicorn-env)
            extra=(-e UVICORN_APP=telegram_archive.web.main:app -e UVICORN_HOST=0.0.0.0
                -e VIEWER_HOST=127.0.0.1 -e VIEWER_PORT=9001
                -e UVICORN_PORT=8000 -e HEALTHCHECK_URL=http://127.0.0.1:8000/api/health) ;;
        uvicorn-flags) extra=(-e UVICORN_HOST=127.0.0.1 -e UVICORN_PORT=9001) ;;
    esac
    viewer=$(docker run -d --network none --read-only --tmpfs /tmp -v "$data:/data" \
        -e ALLOW_ANONYMOUS_VIEWER=true --health-interval 2s --health-start-interval 2s \
        "${extra[@]}" "$image" "$@")
    [[ $(wait_health "$viewer") == healthy ]]
    logs=$(docker logs "$viewer" 2>&1)
    if [[ $image == "$VIEWER" ]]; then
        [[ $logs == *"Viewer listening on $bind"* ]]
    fi
    if [[ ${1:-} == uvicorn || ${1:-} == python ]]; then
        [[ $logs == *'Running the legacy Uvicorn command'* ]]
    else
        [[ $logs != *'Running the legacy'* ]]
    fi
    [[ $(docker exec "$viewer" id -u) == 1000 ]]
    # 9.x health checks and exec commands reach the viewer without its entrypoint.
    docker exec "$viewer" python3 /app/scripts/healthcheck_viewer.py
    docker exec "$viewer" python scripts/healthcheck_viewer.py
    docker exec "$viewer" ffmpeg -version >/dev/null
    archive "$mode"
    docker stop --time 10 "$viewer" >/dev/null
    docker rm -v "$viewer" >/dev/null
    viewer=
}

copy_archive() {
    new_volume
    run -v "$1:/source:ro" --entrypoint sh "$BACKUP" -ec 'cp -a /source/backups/. /data/backups/'
    compare_inventory "$2"
}

migrate_twice() {
    for pass in 1 2; do
        echo "Native migration pass $pass"
        run "$BACKUP" migrate
        compare_inventory "$1"
    done
    [[ $(exec_alias "$BACKUP" alembic current) == '044 (head)' ]]
    [[ $(run "$BACKUP" alembic current) == '044 (head)' ]]
    compare_inventory "$1"
    # alembic upgrade head is the 9.x spelling of migrate, through exec and Compose.
    [[ $(exec_alias "$BACKUP" alembic upgrade head) == 'Database schema is up to date.' ]]
    [[ $(run "$BACKUP" alembic upgrade head) == 'Database schema is up to date.' ]]
    compare_inventory "$1"
}

# What the backup sees when docker-compose.yml passes the login and a proxy
# from the shell, .env or telegram.env. No network, no archive.
project=$(mktemp -d)
cp docker-compose.yml "$project/"
cat > "$project/test.yml" <<YAML
services:
  telegram-backup:
    image: $BACKUP
    networks: !reset null
    network_mode: none
    volumes: !override
      - type: tmpfs
        target: /data
YAML
# login PLACE PROXY: synthetic settings that differ in every place.
login() {
    local n
    case $1 in shell) n=1 ;; dotenv) n=2 ;; telegram) n=3 ;; esac
    printf '%s\n' "TELEGRAM_API_ID=1$n" "TELEGRAM_API_HASH=canary-hash-$1" "TELEGRAM_PHONE=+1555555010$n" \
        "TELEGRAM_PROXY_TYPE=$2" "TELEGRAM_PROXY_ADDR=$1.invalid" "TELEGRAM_PROXY_PORT=108$n"
    if [[ $2 == socks5 ]]; then
        printf '%s\n' "TELEGRAM_PROXY_USERNAME=user-$1" "TELEGRAM_PROXY_PASSWORD=canary-password-$1" TELEGRAM_PROXY_RDNS=true
    else
        printf "TELEGRAM_PROXY_SECRET=%032d\n" "$n"
    fi
}
# compose_config [NAME=value ...]: the backup's own report, with these shell values
# and no other setting of this host.
compose_config() {
    local name keep=()
    for name in PATH HOME DOCKER_HOST DOCKER_CONFIG DOCKER_CONTEXT; do
        if [[ -n ${!name:-} ]]; then keep+=("$name=${!name}"); fi
    done
    (cd "$project" && env -i "${keep[@]}" "$@" docker compose -p "ta-smoke-$$" -f docker-compose.yml -f test.yml \
        run --rm --no-deps -T telegram-backup config show --json 2>stderr)
}
# expect_login PLACE PROXY SOURCE: every setting has the value and the source of that place.
expect_login() {
    local names='API_HASH API_ID PHONE PROXY_ADDR PROXY_PORT PROXY_TYPE'
    case $2 in
        socks5) names+=' PROXY_PASSWORD PROXY_RDNS PROXY_USERNAME' ;;
        mtproxy) names+=' PROXY_SECRET' ;;
        *) return 1 ;;
    esac
    login "$1" "$2" | jq -Rne --arg source "$3" --arg names "$names" --slurpfile report "$project/report" '
        [inputs | capture("^(?<name>[A-Z_]+)=(?<value>.*)$")] as $wanted
        | ($report[0].settings | map({key: .name, value: .}) | from_entries) as $seen
        | ($names / " " | map("TELEGRAM_" + .) | sort) as $names
        | ($wanted | map(.name) | sort) == $names
        and ([$report[0].settings[].name | select(startswith("TELEGRAM_"))] | sort) == $names
        and all($wanted[]; .name as $name | $seen[$name] as $row
            | $row.source == ($source | sub("NAME"; $name))
            and $row.redacted == ($name | test("HASH|PHONE|PASSWORD|SECRET"))
            and $row.value == (if $name | endswith("PHONE") then .value[:3] + "••••••" + .value[-3:]
                elif $row.redacted then null else .value end))
        ' >/dev/null
    if grep -Eq 'canary|0{31}[123]|1555555010' "$project/report" "$project/stderr"; then return 1; fi
}
for proxy in socks5 mtproxy; do
    mapfile -t shell < <(login shell "$proxy")
    second='environment (COMPOSE_NAME)'
    rm -f "$project/.env" "$project/telegram.env"
    # Only the shell.
    compose_config "${shell[@]}" > "$project/report"
    expect_login shell "$proxy" "$second"
    grep -Fq 'notice: Read from your shell, stack UI or .env through Compose: ' "$project/stderr"
    # An empty line in telegram.env is not a value.
    login telegram "$proxy" | sed 's/=.*/=/' > "$project/telegram.env"
    compose_config "${shell[@]}" > "$project/report"
    expect_login shell "$proxy" "$second"
    # Only telegram.env, then telegram.env against the shell.
    login telegram "$proxy" > "$project/telegram.env"
    compose_config > "$project/report"
    expect_login telegram "$proxy" environment
    compose_config "${shell[@]}" > "$project/report"
    expect_login telegram "$proxy" environment
    grep -Fq 'notice: The value in telegram.env or .env is used' "$project/stderr"
    # Only .env, where the same value arrives under both names.
    rm "$project/telegram.env"
    login dotenv "$proxy" > "$project/.env"
    compose_config > "$project/report"
    expect_login dotenv "$proxy" environment
    if grep -F 'through Compose' "$project/stderr"; then exit 1; fi
done
# CHAT_TYPES: the shell wins over .env, as with the 9.x file.
echo CHAT_TYPES=groups > "$project/.env"
compose_config "${shell[@]}" CHAT_TYPES=private > "$project/report"
jq -e '[.settings[] | select(.name == "CHAT_TYPES") | .value] == ["private"]' "$project/report"
# Nothing set anywhere.
rm "$project/.env"
code=0
compose_config > "$project/report" || code=$?
[[ $code == 1 ]]
jq -e '.valid == false and has("settings") == false and .errors ==
    ["TELEGRAM_API_ID, TELEGRAM_API_HASH, TELEGRAM_PHONE: missing required Telegram credentials"]' "$project/report"
if grep -F COMPOSE_ "$project/report" "$project/stderr"; then exit 1; fi

new_volume
run --entrypoint generate-dummy-db "$BACKUP" --data-dir /data
native=$data
native_before=$(archive prepare)
copy_archive "$native" "$native_before"
migrate_twice "$native_before"
chat=$(archive ref)
run "$BACKUP" export-chat --chat="$chat" -o - |
    jq -es --arg ref "$chat" 'length == 1 and .[0].chat.ref == $ref and
        any(.[0].messages[]; .text == "Trail report from Saturday is up. The ridge loop was muddy but worth it.")'
check_viewer "$VIEWER" normal
check_viewer "$VIEWER" normal telegram-archive viewer
# Check the 9.x defaults and the precedence of flags over environment settings.
check_viewer "$VIEWER" loopback uvicorn src.web.main:app
check_viewer "$VIEWER" uvicorn-env uvicorn
check_viewer "$VIEWER" normal uvicorn telegram_archive.web.main:app --host 0.0.0.0 --port 8000
check_viewer "$VIEWER" uvicorn-flags python -m uvicorn src.web.main:app --host=0.0.0.0 --port=8000
check_viewer "$VIEWER" wrong
compare_inventory "$native_before"

# Ctrl+C must end a one-shot command that runs as process 1. Another writer
# holds the archive, so the command is still busy when the signal arrives.
pulse=$(docker run -d --network none --user 1000:1000 -v "$data:/data" python:3.15-slim python -Iuc '
import sqlite3, time
db = sqlite3.connect("/data/backups/telegram_backup.db")
db.execute("BEGIN IMMEDIATE")
print("held")
time.sleep(600)')
for _ in {1..30}; do
    if [[ $(docker logs "$pulse" 2>&1) == held ]]; then break; fi
    sleep 1
done
viewer=$(docker run -d --network none --read-only --tmpfs /tmp -v "$data:/data" \
    -e DATABASE_TIMEOUT=600 "$BACKUP" stats)
# Repeat it: a signal that arrives while the entrypoint starts has no effect.
for _ in {1..30}; do
    if ! docker kill --signal INT "$viewer" >/dev/null 2>&1; then break; fi
    sleep 1
done
[[ $(docker inspect --format '{{.State.Status}} {{.State.ExitCode}}' "$viewer") == 'exited 130' ]]
docker rm -fv "$viewer" "$pulse" >/dev/null
viewer=
pulse=
compare_inventory "$native_before"

if [[ ${1:-} == --rollback ]]; then
    python_recovery() {
        copy_archive "$1" "$2"
        # The published 9.x viewer predates the startup guard. Verify logout
        # on the stopped copy before either Python application reopens it.
        run -i --entrypoint python "$VIEWER-rollback" - --revoke-all < scripts/prepare_viewer_rollback.py
        compare_inventory "$2"
        run "$BACKUP-rollback" python -m telegram_archive stats | grep -E '^Total messages: +409$'
        compare_inventory "$2"
        check_viewer "$VIEWER-rollback" rollback
        compare_inventory "$2"
    }

    new_volume
    run --entrypoint python "$BACKUP-rollback" /app/scripts/generate_dummy_db.py --data-dir /data
    source_volume=$data
    before=$(archive prepare)

    # Only the copy helper mounts the stopped Python source, always read-only.
    copy_archive "$source_volume" "$before"
    run --entrypoint alembic "$BACKUP-rollback" downgrade 043
    run "$BACKUP" backup --help
    expect_exit 2 run "$BACKUP" invalid-command
    expect_exit 1 run "$BACKUP" auth --qr
    run --entrypoint touch "$BACKUP" /data/beat
    run -e HEARTBEAT_FILE=/data/beat "$BACKUP" check-health
    archive legacy
    migrate_twice "$before"
    check_viewer "$VIEWER" normal
    compare_inventory "$before"

    echo "Read the native 043 to 044 upgrade on another Python copy"
    python_recovery "$data" "$before"
    echo "Restore the untouched Python recovery point"
    python_recovery "$source_volume" "$before"
    echo "Read a separate copy of native-generated data with Python"
    python_recovery "$native" "$native_before"
fi
