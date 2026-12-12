// Generated from telegram_archive.__main__.create_parser() and the
// telegram_archive.export_backup module with Python 3.14, COLUMNS=80,
// NO_COLOR=1. Each entry is the corresponding parser's format_help().
// Usage is the first paragraph, including argparse's continuation indents.
pub(super) fn text(export_only: bool, name: &str) -> &'static str {
    match (export_only, name) {
        (false, "telegram-archive") => {
            r#"usage: telegram-archive [-h] [--data-dir PATH] <command> ...

Telegram Archive - Automated Telegram Backup

positional arguments:
  <command>             Command to execute
    auth                Authenticate with Telegram (interactive)
    backup              Run backup once
    schedule            Run scheduled backups (default for Docker)
    export              Export messages to JSON
    export-chat         Export one chat as JSON or as HTML pages in a ZIP, the
                        same file the viewer's Export chat downloads
    stats               Show backup statistics
    status              Show whether the archive is healthy (exit code 1 if
                        not)
    check-media         Find media files that are missing or behind a broken
                        link, and repair them with --repair
    list-chats          List all backed up chats
    import              Import Telegram Desktop chat export
    fill-gaps           Detect and fill message gaps from failed backups
    backfill-topics     Re-sweep one chat so imported forum messages regain
                        their topic
    migrate             Create or upgrade the database schema (alembic upgrade
                        head)
    merge               Merge another archive's accounts into this archive
    reclassify-round-videos
                        Re-type archived round videos ('video notes') captured
                        before 8.5.0
    backfill-details    Fill from Telegram what older releases did not keep:
                        old locations, contacts, polls and edit flags

options:
  -h, --help            show this help message and exit
  --data-dir PATH       Base data directory (default: /data). Sets BACKUP_PATH
                        to PATH/backups

GETTING STARTED:

  1. First time setup (authenticate with Telegram):
     telegram-archive auth
     telegram-archive auth --qr      # When the code never arrives

  2. Installed with pip? Create the database schema, and again after upgrades
     (the Docker image does this itself on start):
     telegram-archive migrate

  3. Run backup:
     telegram-archive backup       # One-time manual backup
     telegram-archive schedule     # Continuous scheduled backups (recommended)

  4. View and export data:
     telegram-archive list-chats   # List all backed up chats
     telegram-archive stats        # Show backup statistics
     telegram-archive status       # Is the archive healthy? (exit code 1 if not)
     telegram-archive check-media  # Any media file missing? (--repair fixes them)
     telegram-archive export -o file.json  # Export to JSON
     telegram-archive export-chat --chat @name --format html --media photo,video  # One chat, as the viewer exports it

  5. Import Telegram Desktop exports:
     telegram-archive import -p /path/to/export              # JSON (full account export)
     telegram-archive import -p /path/to/export -c -1001234567890 --merge
     telegram-archive import -p /path/to/chat_folder -c 123  # HTML (per-chat export)

LOCAL DEVELOPMENT:

  Use --data-dir to specify an alternative data location (default: /data):
    telegram-archive --data-dir ./data list-chats
    telegram-archive --data-dir ~/telegram-data backup

  Or use the Python module directly:
    python -m telegram_archive --data-dir ./data list-chats

DOCKER USAGE:

  Authentication (first time only):
    docker run -it --rm --env-file .env \
      -v ./data:/data \
      drumsergio/telegram-archive:<version> \
      python -m telegram_archive auth

  Start scheduled backups:
    docker run -d --env-file .env \
      -v ./data:/data \
      drumsergio/telegram-archive:<version> \
      python -m telegram_archive schedule

For more information, visit: https://github.com/GeiserX/Telegram-Archive
"#
        }
        (false, "auth") => {
            r#"usage: telegram-archive auth [-h] [--qr]

Set up Telegram authentication. Creates a session file for future use.

options:
  -h, --help  show this help message and exit
  --qr        Log in by scanning a QR code from a Telegram app that is already
              logged in, instead of typing a code
"#
        }
        (false, "backup") => {
            r#"usage: telegram-archive backup [-h]

Execute a one-time backup of all configured chats.

options:
  -h, --help  show this help message and exit
"#
        }
        (false, "schedule") => {
            r#"usage: telegram-archive schedule [-h]

Start the backup scheduler. Runs backups according to SCHEDULE env variable.

options:
  -h, --help  show this help message and exit
"#
        }
        (false, "export") => {
            r#"usage: telegram-archive export [-h] -o OUTPUT [-c CHAT_ID] [-s START_DATE]
                               [-e END_DATE] [--changed-since TIMESTAMP]

Export backup data to JSON format with optional filtering.

options:
  -h, --help            show this help message and exit
  -o, --output OUTPUT   Output JSON file path
  -c, --chat-id CHAT_ID
                        Filter by specific chat ID
  -s, --start-date START_DATE
                        Start date (YYYY-MM-DD)
  -e, --end-date END_DATE
                        End date (YYYY-MM-DD)
  --changed-since TIMESTAMP
                        Only messages whose archive record changed at or after
                        this ISO 8601 time (UTC without an offset)
"#
        }
        (false, "export-chat") => {
            r#"usage: telegram-archive export-chat [-h] --chat CHAT [--account N]
                                    [--format {json,html}] [--media KINDS]
                                    [--max-file-mb N] [--no-players]
                                    [--from DATE] [--to DATE]
                                    [--changed-since TIMESTAMP] [-o PATH]
                                    [--force]

Export one chat to a file without the web viewer: JSON (the same bytes as the
viewer's JSON export) or HTML pages in a ZIP that open offline (the same pages
and files as the viewer's HTML export). Media files are read from the
archive's media folder (BACKUP_PATH/media). The file is written to the current
directory under the name the viewer's download has, and an existing file is
never replaced unless --force is given. Exit code 2 for a refused argument, 1
when the chat is not found or the export fails.

options:
  -h, --help            show this help message and exit
  --chat CHAT           The chat: its id (marked format, e.g. -1001234567890),
                        its viewer ref, or @username. Write --chat=REF for a
                        ref that starts with '-'
  --account N           The account that holds the chat, when more than one
                        does
  --format {json,html}  json (default) or html
  --media KINDS         HTML only: the media kinds to copy, comma separated
                        (photo,video,voice,video_note,gif,sticker,file); none
                        when absent
  --max-file-mb N       HTML only: leave out any file over N MB (1 to 3900,
                        default 50)
  --no-players          HTML only: show audio and video as file cards instead
                        of players in the page
  --from DATE           First day (ISO 8601), included
  --to DATE             Last day (ISO 8601); a bare date includes that whole
                        day
  --changed-since TIMESTAMP
                        Only messages whose archive record changed at or after
                        this ISO 8601 time (UTC without an offset)
  -o, --output PATH     Where to write the file (default: <chat
                        name>_export.json or .zip in the current directory);
                        '-' writes JSON to standard output
  --force               Replace the output file if it exists
"#
        }
        (false, "stats") => {
            r#"usage: telegram-archive stats [-h]

Display statistics about backed up chats, messages, and media.

options:
  -h, --help  show this help message and exit
"#
        }
        (false, "status") => {
            r#"usage: telegram-archive status [-h] [--json]

Report the last backup run, listener state, media pipeline counts and database
size, the same answer as the viewer's status panel, without the viewer. Exits
1 when no backup has run, the last backup did not finish, SCHEDULE has missed
a run, a listener is not running while ENABLE_LISTENER is on, or the database
cannot be read.

options:
  -h, --help  show this help message and exit
  --json      Print the status as JSON
"#
        }
        (false, "check-media") => {
            r#"usage: telegram-archive check-media [-h] [--repair] [-c CHAT_ID]

Check every downloaded media row of every account: is its file where the row
says? A missing file is looked for on disk (under its name in _shared, in the
chat's other id-form folder, or at another row with the same content hash).
With --repair a copy found on disk is put back, never replacing anything, and
a file with no copy is marked not downloaded so the next backup fetches it
from Telegram again, but only when its folder exists under the media folder. A
row marked not downloaded earlier whose file is back at its path is marked
downloaded again. A video or audio file in place whose download stopped early
(an MP4-family file with no index, at a size a stopped download leaves) is
marked not downloaded so the next backup downloads it again and replaces it. A
photo stored with no width and height gets the size its file header gives.
Without --repair nothing is changed. When the media folder is missing,
unreadable or empty, nothing is checked or changed. Exit code 1 when the media
folder is not visible, when the dry run finds something to fix, or when a
repair fails.

options:
  -h, --help            show this help message and exit
  --repair              Restore files from copies on disk and mark the rest to
                        download again
  -c, --chat-id CHAT_ID
                        Only this chat (default: every chat)
"#
        }
        (false, "list-chats") => {
            r#"usage: telegram-archive list-chats [-h]

Show a table of all chats in the backup database.

options:
  -h, --help  show this help message and exit
"#
        }
        (false, "import") => {
            r#"usage: telegram-archive import [-h] -p PATH [-c CHAT_ID] [--dry-run]
                               [--skip-media] [--merge]

Import a Telegram Desktop chat export into the database. Supports both JSON
format (result.json from Settings > Advanced > Export Telegram data) and HTML
format (messages.html from per-chat export). For HTML exports, --chat-id is
required.

options:
  -h, --help            show this help message and exit
  -p, --path PATH       Path to export folder (containing result.json or
                        messages.html)
  -c, --chat-id CHAT_ID
                        Chat ID (marked format, e.g. -1001234567890). Required
                        for HTML exports.
  --dry-run             Parse and validate without writing to DB or copying
                        media
  --skip-media          Import only messages/metadata, skip media files
  --merge               Allow importing into a chat that already has messages
"#
        }
        (false, "fill-gaps") => {
            r#"usage: telegram-archive fill-gaps [-h] [-c CHAT_ID] [-t THRESHOLD]

Scans backed-up chats for gaps in message ID sequences and recovers skipped
messages from Telegram. Gaps are caused by API errors, rate limits, or
interruptions during previous backup runs.

options:
  -h, --help            show this help message and exit
  -c, --chat-id CHAT_ID
                        Fill gaps only for this specific chat ID
  -t, --threshold THRESHOLD
                        Minimum gap size to investigate (overrides
                        GAP_THRESHOLD env var)
"#
        }
        (false, "backfill-topics") => {
            r#"usage: telegram-archive backfill-topics [-h] -c CHAT_ID

Telegram Desktop HTML exports carry no forum-topic metadata, so imported forum
messages land in the General topic. This resets the chat's sync cursor and
runs a text-only resweep (media downloads, deletion/edit sync and media
verification all disabled) scoped to that chat — the upsert refreshes
reply_to_top_id in place.

options:
  -h, --help            show this help message and exit
  -c, --chat-id CHAT_ID
                        Chat ID to backfill
"#
        }
        (false, "migrate") => {
            r#"usage: telegram-archive migrate [-h]

Apply every database migration the archive has not seen yet. Run it once
before the first backup and again after each upgrade when installed with pip.
The Docker image does this itself on start.

options:
  -h, --help  show this help message and exit
"#
        }
        (false, "merge") => {
            r#"usage: telegram-archive merge [-h] --source SOURCE [--source-media DIR]
                              [--account LABEL_OR_ID] [--add-missing-parents]
                              [--dry-run]

Copy every account of another archive (the source) into this one (the target)
under new account ids, with their chats, messages, media rows, versions,
reactions, topics, folders, sync cursors, avatar history and transcripts, then
copy their media files. The source is only read. Nothing already in the target
is changed or deleted. Viewer accounts, sessions, share tokens and push
subscriptions are not merged. Stop both installs first.

options:
  -h, --help            show this help message and exit
  --source SOURCE       The other archive: a SQLite file path or a database
                        URL
  --source-media DIR    The other archive's media folder (default: 'media'
                        beside a SQLite source file)
  --account LABEL_OR_ID
                        Merge only this source account, by label or account id
                        (default: every account)
  --add-missing-parents
                        Add an empty placeholder chat, message, folder or user
                        for each source row whose parent row the source lacks
                        (needed to merge such a SQLite source into PostgreSQL)
  --dry-run             Print the row counts and media size without writing
"#
        }
        (false, "reclassify-round-videos") => {
            r#"usage: telegram-archive reclassify-round-videos [-h] [-c CHAT_ID] [--dry-run]

Before 8.5.0 neither capture lane looked at the flag that marks a circular
video message, so round videos were archived as ordinary videos and the viewer
showed them as rectangles. Roundness is an MTProto attribute that is not in
the stored file, so this asks Telegram which messages are round (a server-side
filtered search, so a chat with none costs one request) and corrects those
rows in place. Nothing is downloaded, re-keyed or deleted. Run it with the
viewer idle: an open tab holds the old media URLs and will show 'Media not
found' for a re-typed video until it is reloaded.

options:
  -h, --help            show this help message and exit
  -c, --chat-id CHAT_ID
                        Only this chat (default: every chat with videos)
  --dry-run             Report what would change without writing
"#
        }
        (false, "backfill-details") => {
            r#"usage: telegram-archive backfill-details [-h] [-c CHAT_ID] [--apply]

Messages archived before locations, venues, live locations, contacts and polls
were kept have a media row and no payload, so the viewer cannot draw their
card. Messages archived before 9.0 lack Telegram's flag for an edit time moved
by a reaction, so they show a pencil. This asks Telegram for those messages
again, in batches of 100, each message once, and adds only the missing payload
or flag: text, dates, reactions and every other stored field stay as they are.
It also clears the leftover .bin path older releases left on these rows; files
on disk are not touched. Messages Telegram no longer serves are counted and
skipped. Run it again to resume; a second run fills nothing new. It is a dry
run unless given --apply.

options:
  -h, --help            show this help message and exit
  -c, --chat-id CHAT_ID
                        Only this chat (default: every chat)
  --apply               Write the changes (default: dry run)
"#
        }
        (true, "export_backup.py") => {
            r#"usage: python -m telegram_archive.export_backup [-h]
                                                {export,list-chats,stats} ...

Export Telegram backup data for recovery

positional arguments:
  {export,list-chats,stats}
                        Command to execute
    export              Export messages to JSON
    list-chats          List all backed up chats
    stats               Show backup statistics

options:
  -h, --help            show this help message and exit
"#
        }
        (true, "export") => {
            r#"usage: python -m telegram_archive.export_backup export [-h] -o OUTPUT
                                                       [-c CHAT_ID]
                                                       [-s START_DATE]
                                                       [-e END_DATE]
                                                       [--changed-since TIMESTAMP]

options:
  -h, --help            show this help message and exit
  -o, --output OUTPUT   Output JSON file path
  -c, --chat-id CHAT_ID
                        Filter by chat ID
  -s, --start-date START_DATE
                        Start date (YYYY-MM-DD)
  -e, --end-date END_DATE
                        End date (YYYY-MM-DD)
  --changed-since TIMESTAMP
                        Only messages whose archive record changed at or after
                        this ISO 8601 time (UTC without an offset)
"#
        }
        (true, "list-chats") => {
            r#"usage: python -m telegram_archive.export_backup list-chats [-h]

options:
  -h, --help  show this help message and exit
"#
        }
        (true, "stats") => {
            r#"usage: python -m telegram_archive.export_backup stats [-h]

options:
  -h, --help  show this help message and exit
"#
        }
        _ => unreachable!("missing help for {name}"),
    }
}
