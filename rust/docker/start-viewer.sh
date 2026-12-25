#!/bin/sh
set -eu

# The viewer image runs the same binary as the backup, so this wrapper names
# the viewer role on every native command line:
#   (no command), viewer      -> archive-tg viewer
#   config <args>             -> archive-tg viewer config <args>
#   --help, -h                -> archive-tg viewer --help
#   --version                 -> archive-tg --version
# --env-file PATH or --env-file=PATH can stand before each of them.
# A leading archive-tg or telegram-archive is optional. Other programs in the image, such as
# sh or check-viewer, run unchanged. Anything else exits 2, so a backup command
# never runs here. Notices go to stderr and never repeat argument values.
#
# docker compose exec skips the entrypoint. The image links python, python3,
# uvicorn and alembic to this script, so 9.x exec and health check commands
# land here too and follow the same rules.
exec_alias=
case ${0##*/} in
    python|python3|uvicorn|alembic) exec_alias=1; set -- "${0##*/}" "$@" ;;
esac

fail() {
    if [ -n "$exec_alias" ]; then
        echo "$1 Use archive-tg viewer with VIEWER_HOST and VIEWER_PORT." >&2
    else
        echo "$1 Remove the command override and set VIEWER_HOST and VIEWER_PORT." >&2
    fi
    exit 2
}

unsupported() {
    echo "Unsupported viewer command. This image runs archive-tg viewer and archive-tg viewer config <command>. Run backup commands from the telegram-archive image." >&2
    exit 2
}

native=
case "${1:-}" in
    archive-tg|telegram-archive) shift; native=1 ;;
esac
# Take the option off first, so the command behind it meets the same rules. The
# native parser refuses a missing, empty or repeated PATH.
env_file=
case "${1:-}" in
    --env-file) [ $# -ge 2 ] || exec telegram-archive viewer "$@"; env_file="--env-file=$2"; shift 2 ;;
    --env-file=*) env_file=$1; shift ;;
esac
[ -z "$env_file" ] || native=1
case "${1:-}" in
    ""|viewer) [ $# -eq 0 ] || shift; exec telegram-archive viewer ${env_file:+"$env_file"} "$@" ;;
    config|--help|-h|--env-file|--env-file=*) exec telegram-archive viewer ${env_file:+"$env_file"} "$@" ;;
    --version) exec telegram-archive ${env_file:+"$env_file"} "$@" ;;
    uvicorn) [ -z "$native" ] || unsupported; shift ;;
    python|python3)
        [ -z "$native" ] || unsupported
        # The 9.x image ran its health check as a Python script from /app.
        if [ $# -eq 2 ]; then
            case $2 in
                /app/scripts/healthcheck_viewer.py|scripts/healthcheck_viewer.py|./scripts/healthcheck_viewer.py)
                    echo "Running the legacy health check as check-viewer. Replace it with check-viewer." >&2
                    exec check-viewer ;;
            esac
        fi
        if [ "${2:-}" != -m ] || [ "${3:-}" != uvicorn ]; then
            [ -z "$exec_alias" ] || unsupported
            fail "Unsupported Python command. This image has no Python."
        fi
        shift 3 ;;
    alembic)
        [ -z "$native" ] || unsupported
        echo "The viewer never changes the database schema. Run archive-tg migrate from the telegram-archive image." >&2
        exit 2 ;;
    *)
        if [ -z "$native" ] && command -v "$1" >/dev/null 2>&1; then exec "$@"; fi
        unsupported ;;
esac

# Only legacy commands reach here. The stock 9.x image passed --host
# 0.0.0.0 explicitly, but a bare Uvicorn override listened on loopback.
configured=${VIEWER_PORT:-8000}
VIEWER_HOST=${UVICORN_HOST:-127.0.0.1}
VIEWER_PORT=${UVICORN_PORT:-8000}

unsupported_option() {
    case $1 in
        --no-proxy-headers) hint="set TRUST_PROXY_HEADERS=false" ;;
        --proxy-headers|UVICORN_PROXY_HEADERS)
            hint="enable TRUST_PROXY_HEADERS only behind a proxy that overwrites forwarded headers" ;;
        --forwarded-allow-ips|UVICORN_FORWARDED_ALLOW_IPS|FORWARDED_ALLOW_IPS)
            hint="restrict access to trusted proxies before enabling TRUST_PROXY_HEADERS because the viewer has no proxy IP allowlist" ;;
        --root-path|UVICORN_ROOT_PATH)
            hint="serve the viewer at / on VIEWER_HOST and VIEWER_PORT because v10 has no path prefix setting" ;;
        --workers|UVICORN_WORKERS|WEB_CONCURRENCY)
            hint="run one viewer process per VIEWER_PORT because v10 has no worker count setting" ;;
        *)
            if [ -n "$exec_alias" ]; then
                hint="use telegram-archive viewer with VIEWER_HOST and VIEWER_PORT"
            else
                hint="remove the command override and set VIEWER_HOST and VIEWER_PORT"
            fi ;;
    esac
    printf 'To replace unsupported Uvicorn option %s, %s.\n' "$1" "$hint" >&2
    exit 2
}

# Read names directly from ENVIRON so a newline in a value cannot introduce
# another option. Pick the first name in C order regardless of iteration order.
option=$(LC_ALL=C awk 'BEGIN {
    for (key in ENVIRON) {
        if (key !~ /^UVICORN_/ || key ~ /^UVICORN_(APP|HOST|PORT)$/ || ENVIRON[key] == "")
            continue
        if (first == "" || key < first)
            first = key
    }
    if (first != "") print first
}')
[ -z "$option" ] || unsupported_option "$option"
[ -z "${FORWARDED_ALLOW_IPS:-}" ] || unsupported_option FORWARDED_ALLOW_IPS
[ -z "${WEB_CONCURRENCY:-}" ] || unsupported_option WEB_CONCURRENCY
app=
while [ $# -gt 0 ]; do
    case $1 in
        telegram_archive.web.main:app|src.web.main:app) [ -z "$app" ] || fail "Duplicate Uvicorn application."; app=1 ;;
        --host|--port)
            [ $# -ge 2 ] || fail "Missing Uvicorn $1 value."
            case $2 in ""|-*) fail "Missing Uvicorn $1 value." ;; esac
            if [ "$1" = --host ]; then VIEWER_HOST=$2; else VIEWER_PORT=$2; fi
            shift ;;
        --host=|--port=) fail "Empty Uvicorn option." ;;
        --host=*) VIEWER_HOST=${1#*=} ;;
        --port=*) VIEWER_PORT=${1#*=} ;;
        -*) unsupported_option "${1%%=*}" ;;
        *) fail "Unsupported Uvicorn argument." ;;
    esac
    shift
done
if [ -z "$app" ]; then
    case ${UVICORN_APP:-} in
        telegram_archive.web.main:app|src.web.main:app) ;;
        *) fail "Unsupported Uvicorn application." ;;
    esac
fi
export VIEWER_HOST VIEWER_PORT

echo "Running the legacy Uvicorn command as archive-tg viewer. Replace it with VIEWER_HOST and VIEWER_PORT." >&2
if [ "${VIEWER_PORT:-}" != "$configured" ] && [ -z "${HEALTHCHECK_URL:-}" ]; then
    echo "The health check probes VIEWER_PORT. Set it to the Uvicorn port." >&2
fi
exec telegram-archive viewer
