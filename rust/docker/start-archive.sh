#!/bin/sh
set -eu

# Accept the 9.x Compose command and both init_auth launchers. Notices go to
# stderr and never repeat arguments, so JSON on stdout stays intact.
#
# docker compose exec skips the entrypoint. The image links python, python3,
# uvicorn and alembic to this script, so 9.x exec and health check commands
# land here too. Under those names it runs backup, maintenance and health
# commands only. It never runs sign-in and never migrates on its own.
exec_alias=
case ${0##*/} in
    python|python3|uvicorn|alembic) exec_alias=1; set -- "${0##*/}" "$@" ;;
esac

refuse() {
    echo "$1" >&2
    exit 2
}

viewer_refusal="This image runs the backup. Run the viewer and its config commands from the archive-tg-viewer image."

unsupported_python() {
    refuse "Unsupported Python command. This image has no Python. Use archive-tg <command>."
}

no_sign_in() {
    refuse "Sign-in does not run under this command name. Follow the sign-in steps in the upgrade guide."
}

# Print the command word after the global --data-dir option, in any spelling
# the 9.x parser accepted.
command_word() {
    while [ $# -gt 0 ]; do
        case $1 in
            --d|--da|--dat|--data|--data-|--data-d|--data-di|--data-dir)
                [ $# -ge 2 ] || return 0
                shift 2 ;;
            --d=*|--da=*|--dat=*|--data=*|--data-=*|--data-d=*|--data-di=*|--data-dir=*) shift ;;
            *) printf '%s\n' "$1"; return 0 ;;
        esac
    done
}

# The 9.x image ran its health check as a Python script from /app.
python_script() {
    if [ $# -eq 2 ]; then
        case $2 in
            /app/scripts/healthcheck_backup.py|scripts/healthcheck_backup.py|./scripts/healthcheck_backup.py)
                echo "Running the legacy health check as archive-tg check-health. Replace it with archive-tg check-health." >&2
                exec telegram-archive check-health ;;
            /app/scripts/healthcheck_viewer.py|scripts/healthcheck_viewer.py|./scripts/healthcheck_viewer.py)
                refuse "$viewer_refusal" ;;
        esac
    fi
    unsupported_python
}

archive=telegram-archive
case "${1:-}" in
    python|python3)
        if [ "${2:-}" != -m ] || [ $# -lt 3 ]; then python_script "$@"; fi
        module=$3
        shift 3
        case $module in
            telegram_archive|src)
                word=$(command_word "$@")
                if [ "$word" = config ] && [ "${1:-}" != config ]; then
                    refuse "config does not take --data-dir. Use archive-tg config <command>."
                fi
                # Exec runs stock 9.x commands only. Anything else exits 2 here,
                # so a mistyped command never reaches the scheduler.
                if [ -n "$exec_alias" ]; then
                    case $word in
                        auth) no_sign_in ;;
                        ""|-h|--help|--version|config|backup|schedule|export|export-chat|stats|status|check-media|list-chats|import|fill-gaps|backfill-topics|migrate|merge|reclassify-round-videos|backfill-details) ;;
                        *) unsupported_python ;;
                    esac
                fi ;;
            telegram_archive.setup_auth|src.setup_auth)
                if [ -n "$exec_alias" ]; then no_sign_in; fi
                set -- auth "$@" ;;
            # These 9.x modules ran their main function and ignored arguments.
            telegram_archive.telegram_backup|src.telegram_backup)
                [ $# -eq 0 ] || unsupported_python
                set -- backup ;;
            telegram_archive.scheduler|src.scheduler)
                [ $# -eq 0 ] || unsupported_python
                set -- schedule ;;
            telegram_archive.listener|src.listener|telegram_archive.config|src.config)
                [ $# -eq 0 ] || unsupported_python
                # The CLI selects these modules by argv[0]. Keep the argument
                # list nonempty so startup loads settings instead of taking
                # the no-argument help path. Neither module parses arguments.
                archive=/usr/local/libexec/telegram_archive.${module#*.}
                set -- -- ;;
            telegram_archive.export_backup|src.export_backup)
                case $(command_word "$@") in
                    ""|-h|--help|export|list-chats|stats) ;;
                    *) unsupported_python ;;
                esac ;;
            *) unsupported_python ;;
        esac
        if [ "$archive" = telegram-archive ]; then
            echo "Running the legacy Python command as archive-tg. Replace it with archive-tg <command>." >&2
        else
            echo "Running the legacy Python command as archive-tg." >&2
        fi ;;
    uvicorn) refuse "$viewer_refusal" ;;
    # alembic upgrade head and telegram-archive migrate both apply every pending
    # migration. The status command does not perform startup migration.
    alembic)
        if [ $# -eq 3 ] && [ "$2" = upgrade ] && [ "$3" = head ]; then
            echo "Running the legacy Alembic command as archive-tg migrate. Replace it with archive-tg migrate." >&2
            set -- migrate
        elif [ $# -eq 2 ] && [ "$2" = current ]; then
            echo "Use archive-tg migrate --status instead of alembic current." >&2
            # Alembic prints no revision when the archive has no stamp.
            revision=$("$archive" migrate --status)
            if [ "$revision" = unstamped ]; then
                printf '%s\n' "$revision" >&2
            else
                printf '%s\n' "$revision"
            fi
            exit 0
        else
            refuse "Unsupported Alembic command. Use archive-tg migrate to upgrade the database schema."
        fi ;;
    archive-tg|telegram-archive) shift ;;
esac

# The viewer faces the internet, so it never runs next to the Telegram sessions.
# Its config commands run in the viewer container, which holds its settings.
if [ "${1:-}" = viewer ]; then
    refuse "$viewer_refusal"
fi

# Let the native parser select the archive and handle help before migration.
# Config commands never migrate, connect or create anything. An exec command
# runs beside the started container, which has already migrated.
if [ -z "$exec_alias" ]; then export TA_CONTAINER_MIGRATE=1; fi
exec "$archive" "$@"
