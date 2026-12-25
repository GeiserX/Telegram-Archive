# Backing up the archive

## No built-in backup command

Archive-TG has no backup command for the archive itself. The `export` command writes messages to a JSON file. It leaves out media files, the Telegram session and everything the viewer stores, so it is not a backup. A real backup is a copy of the data directory, plus a database dump when you run PostgreSQL.

## Rust storage

The [10.0 Compose file](../getting-started/docker.md#rust-services) stores the archive in `./data/backups` and private account stores in `./data/session`. Save both folders, including any 9.x login files. See [Upgrading](upgrading.md#moving-to-rust) before changing versions.

## Where everything lives

The 10.0 `docker-compose.yml` mounts `./data` at `/data` for backup and shares only `./data/backups` with the viewer. Include any [separate SQLite directory](../getting-started/docker.md#shared-settings) and its sidecars in the snapshot and restore both services’ access to it. The example includes the 9.x files that 10.0 can import.

```text
data/
├── session/                                  # Telegram logins, one set per account
│   ├── telegram_backup/session.sqlite        # 10.0 store, keep its whole directory
│   ├── telegram_backup/session.sqlite.authenticated # copy of that store after each successful start
│   ├── telegram_backup.session               # account 1, or the single account
│   ├── telegram_backup_account2.session      # accounts 2 and up: telegram_backup_account<N>
│   ├── telegram_backup.session.authenticated # copy written after each successful login
│   ├── telegram_backup.session.bak           # copy written before each connect
│   └── telegram_backup.phone_code_hash       # transient, from the non-interactive login script
└── backups/
    ├── telegram_backup.db                    # SQLite database
    ├── telegram_backup.db-wal                # recent commits not yet folded into the .db
    ├── telegram_backup.db-shm                # WAL index
    ├── .push-secret                          # secret shared by the backup and the viewer on SQLite
    └── media/
        ├── <chat_id>/                        # one folder per chat: files, or relative symlinks into _shared/
        ├── _shared/
        │   ├── .sharded                      # marks the hash-bucket layout as done
        │   ├── .repaired-175-v2              # marks the one-time file-extension repair as done
        │   └── <two hex characters>/         # deduplicated files, bucketed by content hash
        ├── avatars/
        │   ├── users/<user id>_<photo id>.jpg
        │   └── chats/<marked chat id>_<photo id>.jpg
        └── .thumbs/200/<chat_id>/            # thumbnail cache
```

Two kinds of names are temporary. A download in progress is a file that ends in `.part` or a folder such as `.download-….part/` or `.history-….part/`. While media verification replaces a file, the backup container renames the old copy with a `.verify-bak` suffix. If the new download fails, it puts the old copy back. Neither needs to be in a backup.

With PostgreSQL there is no `.db`, `-wal`, `-shm` or `.push-secret` file. The bundled server stores the database in its project’s `postgres_data` volume.

The database holds more than messages. Viewer accounts, login sessions, share tokens, the audit log, the Web Push VAPID keys and settings are all stored there. Restoring the database restores all of them.

## What to copy

| Item | Why |
|------|-----|
| `./data/session/` | Without it you have to log in to Telegram again. Treat it like a password. |
| The database | On SQLite, `telegram_backup.db` with its `-wal` and `-shm` files. On PostgreSQL, a `pg_dump`. |
| `data/backups/.push-secret` | Keeps real-time updates between the two containers working on SQLite. The containers create a new one if it is missing. |
| `data/backups/media/` | Every downloaded file, including `_shared/`. Keep its `.sharded` and `.repaired-175-v2` marker files. |
| `.env`, `telegram.env` if present, `docker-compose.yml` and secret files | Your credentials, filters and database settings. |

You can leave out `media/.thumbs/`. The viewer rebuilds thumbnails on demand.

Deduplication is on by default. With it, media folders hold relative symlinks into `_shared/`. Use a tool that copies symlinks as symlinks: `rsync -a`, `cp -a` or `tar`. A tool that follows symlinks stores every shared file once per chat, and a tool that skips them leaves the chat folders empty.

!!! warning "The copy is as sensitive as your Telegram account"
    The session files give full access to the Telegram account. The database dump carries viewer password hashes and the VAPID private key. Keep backups on storage only you can read, and encrypt them when they leave the machine.

## Take a backup

Use a new private directory for each snapshot. Replace `/path/to/backup` and the example database names as needed. Stop scheduled jobs, extra viewers and other writers first. Keep PostgreSQL running until the dump finishes.

```bash
umask 077
mkdir -m 700 /path/to/backup
docker compose stop telegram-backup telegram-viewer
```

For PostgreSQL only, save a dump. Stop if the command fails.

```bash
docker compose exec -T postgres pg_dump -U telegram telegram_backup > /path/to/backup/telegram_backup.sql
```

For both backends, copy the data and settings. Include custom mounts and any secret files outside `secrets/` separately.

```bash
sudo rsync -a ./data/ /path/to/backup/data/
cp -a .env docker-compose.yml /path/to/backup/
if [ -f telegram.env ]; then cp -a telegram.env /path/to/backup/; fi
if [ -d secrets ]; then sudo cp -a secrets /path/to/backup/; fi
```

Check ownership, file counts and media links. For SQLite, check a disposable copy of the saved database and any sidecars. Expect `ok` and compare the revision and message count with the original.

```bash
sudo mkdir -m 700 /path/to/backup/check
sudo rsync -a --include='telegram_backup.db*' --exclude='*' /path/to/backup/data/backups/ /path/to/backup/check/
sudo sqlite3 -readonly /path/to/backup/check/telegram_backup.db 'PRAGMA quick_check; SELECT version_num FROM alembic_version; SELECT count(*) FROM messages;'
```

For PostgreSQL, [restore the dump into an isolated project](upgrading.md#rehearse-100) and compare the same revision and count there.

```bash
docker compose exec -T postgres psql -v ON_ERROR_STOP=1 -U telegram -d telegram_backup -c 'SELECT version_num FROM alembic_version; SELECT count(*) FROM messages;'
```

Return to the original directory. For a routine backup, resume with `docker compose up -d` if you removed the containers, or `docker compose start telegram-backup telegram-viewer` if you only stopped them. For an upgrade, leave both stopped.

## Restore

Restore the database and the media from the same backup. A database newer than its media points at files that are not there. Media newer than the database holds files no row points at.

1. Stop both containers:

    ```bash
    docker compose stop telegram-backup telegram-viewer
    ```

2. Restore `.env`, `telegram.env` if present, secret files and `docker-compose.yml`. Set the current data aside and restore `./data/backups` and `./data/session` into clean paths. Include any separate mounts.

3. If the target already has `telegram_backup.db-wal` or `telegram_backup.db-shm` files that are not from the backup, delete them. SQLite applies a leftover WAL file to the restored database on the next open.

4. Give the files to the user the containers run as, uid 1000:

    ```bash
    sudo chown -R 1000:1000 data
    ```

5. For bundled PostgreSQL, verify the target and save any newer data first. These commands **drop the current database**. Use your own role and database names. Stop at the first error.

    ```bash
    docker compose up -d --wait postgres
    docker compose exec -T postgres dropdb --if-exists -U telegram telegram_backup
    docker compose exec -T postgres createdb -U telegram telegram_backup
    docker compose exec -T postgres psql -v ON_ERROR_STOP=1 -U telegram -d telegram_backup -c 'CREATE EXTENSION IF NOT EXISTS pg_trgm'
    docker compose exec -T postgres psql -v ON_ERROR_STOP=1 -U telegram -d telegram_backup < /path/to/backup/telegram_backup.sql
    ```

6. For a [rollback](upgrading.md#rollback-100), return to the rollback instructions before starting any application. For a routine 10.0 restore, migrate first.

    ```bash
    docker compose run --rm telegram-backup migrate
    docker compose up -d
    ```

When the backup container starts, it migrates a restored copy from an older release to the current one. With a pip install, run `archive-tg migrate` before you start anything else. See [Upgrading](upgrading.md) for how migrations run.

To move a SQLite archive to PostgreSQL, see [SQLite and PostgreSQL](../configuration/database.md). To combine two archives into one, see [Merge two archives](maintenance.md#merge-two-archives).

## Before an upgrade

Take a backup before every upgrade. Keep the backup until you have verified every account. See [Upgrading](upgrading.md).

## The session file

Stop the old install before you start a restored copy on another machine. See [One client per session](../getting-started/telegram-login.md#one-client-per-session).

If a copy of the session file leaks, end that session in Telegram under **Settings > Devices**, then log in again as described in [Log in to Telegram](../getting-started/telegram-login.md). See [Session files](../getting-started/telegram-login.md#session-files) for what the file grants.

## Putting messages back into Telegram

A backup of the archive is not the same as restoring a chat inside Telegram. The 9.x Python backup image carries a separate script, `scripts/restore_chat.py`, that re-sends archived messages into a chat. It sends them as the Telegram account of the session, writes the original sender and time into each message's text, and uploads media again as new files. It cannot recreate the original senders or timestamps. Stop the backup service while it runs. See [One client per session](../getting-started/telegram-login.md#one-client-per-session). Its flags, including `--dry-run`, are listed under [repository scripts](../reference/cli.md#repository-scripts).
