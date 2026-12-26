# SQLite and PostgreSQL

Pick a database, point both containers at it, and move an existing SQLite archive to PostgreSQL. This page also covers migrations and search.

## Which database

The archive uses SQLite by default. The database is one file, `/data/backups/telegram_backup.db`, which can have `-wal` and `-shm` files beside it. PostgreSQL is optional. Both backends support [live updates](../viewer/live-updates.md) and full-text search. They differ only in how updates reach the viewer. On SQLite the backup sends them to the viewer over HTTP. On PostgreSQL it uses the database's `LISTEN/NOTIFY`.

| | SQLite | PostgreSQL |
|---|---|---|
| Setup | Nothing to do | One more container, or an external server |
| Where the data lives | A file under `./data` | The PostgreSQL server |
| Backup | Copy the file with both containers stopped | `pg_dump` |
| Viewer's `/data/backups` mount | Must be read-write | May be `:ro` |

!!! warning "Both containers need the same database settings"
    The stock Compose file passes `DATABASE_URL`, `DB_TYPE`, `DB_PATH` and the `POSTGRES_*` variables to both services. `DATABASE_PATH` and `DATABASE_DIR` in `.env` reach only the backup, so the viewer opens another database. Use `DB_PATH` with the full file name. Check older files for missing viewer settings. If SQLite lives outside `/data/backups`, [mount its directory](../getting-started/docker.md#shared-settings) in the viewer too. A healthy viewer can be reading an empty database.

## How the database location is resolved

Run `archive-tg config show` for the backup and `archive-tg viewer config show` for the viewer. Each reports which setting selected the database. If `DATABASE_URL` is empty, an unknown `DB_TYPE` is rejected with an error. Check both services before starting them.

The backup, viewer and `migrate` use the same order. The first rule that matches wins.

1. `DATABASE_URL`, if set.
2. Otherwise, if `DB_TYPE` is `postgresql` or `postgres`, PostgreSQL. Upper and lower case both work. The URL is built from the five `POSTGRES_*` variables below.
3. Otherwise SQLite, at the first of these that is set: `DATABASE_PATH`, then `DATABASE_DIR/telegram_backup.db`, then `DB_PATH`, then `BACKUP_PATH/telegram_backup.db`. The path is made absolute.

| Variable | Default | Meaning |
|---|---|---|
| `DATABASE_URL` | empty | Full URL. Beats every other database setting. |
| `DB_TYPE` | `sqlite` | `sqlite`, `postgresql` or `postgres`. Used only when `DATABASE_URL` is empty. |
| `DB_PATH` | `$BACKUP_PATH/telegram_backup.db` | SQLite file. Both services default to `/data/backups/telegram_backup.db`. |
| `DATABASE_PATH` | unset | Older full-path variable for SQLite. |
| `DATABASE_DIR` | unset | Older directory variable for SQLite. |
| `POSTGRES_HOST` | `postgres` in Compose, `localhost` outside Compose | Host of the PostgreSQL server. |
| `POSTGRES_PORT` | `5432` | Server port. |
| `POSTGRES_USER` | `telegram` | Database user. |
| `POSTGRES_PASSWORD` | empty | Database password. |
| `POSTGRES_DB` | `telegram_backup` | Database name. |

The full list with scope per container is in [Environment variables](../reference/environment-variables.md).

The app percent-encodes `POSTGRES_USER` and `POSTGRES_PASSWORD` when it builds the URL. In a `DATABASE_URL` you write yourself, percent-encode special characters in the password yourself.

`DATABASE_URL` accepts these schemes:

- `sqlite:///` and `sqlite+aiosqlite:///`
- `postgresql://`, `postgresql+asyncpg://`, `postgres+asyncpg://` and `postgres://`

An absolute SQLite path needs four slashes. Three slashes make the path relative to `/app`, which is not the data volume and is read-only under the stock compose file.

```bash
DATABASE_URL=sqlite:////data/backups/telegram_backup.db
DATABASE_URL=postgresql://telegram:change-me@postgres:5432/telegram_backup
```

Run `docker compose run --rm --no-deps telegram-backup config check` and repeat with `telegram-viewer` after [preparing the bind directories](../getting-started/docker.md#3-create-the-data-directory). With PostgreSQL, the viewer check compares the settings with those of the last backup. It does not connect to the server.

## SQLite settings

- `DATABASE_TIMEOUT` sets how long a connection waits for a lock. The default is 60 seconds. It has no effect on PostgreSQL.
- Give the viewer write access to `/data/backups` and any separate SQLite directory. It writes viewer sessions, the shared `.push-secret` and the thumbnail cache.
- Keep the database and its `-wal` and `-shm` files together when you [back up the archive](../operations/backup-and-restore.md).

## PostgreSQL with the stock compose file

The shipped `docker-compose.yml` carries a PostgreSQL service in comments. To turn it on:

1. Uncomment the `postgres` service. It runs `postgres:18-alpine` as the container `telegram-postgres`. Its data lives in the named volume `postgres_data` at `/var/lib/postgresql`. A `pg_isready` healthcheck reports when it is ready.
2. Uncomment the top-level `volumes:` block with `postgres_data:` at the end of the file.
3. Uncomment `depends_on` in both `telegram-backup` and `telegram-viewer`, so each waits for the database to be healthy:

    ```yaml
        depends_on:
          postgres:
            condition: service_healthy
    ```

4. Set these values in `.env`. Replace the example password and remove any `DATABASE_URL` override.

    ```bash
    DB_TYPE=postgresql
    POSTGRES_HOST=postgres
    POSTGRES_DB=telegram_backup
    POSTGRES_PASSWORD=change-me
    ```

5. Start PostgreSQL. Compose creates a separate `postgres_data` volume and `telegram-network` for each project by default.

    ```bash
    docker compose up -d --wait postgres
    ```

6. For a new installation, run `docker compose up -d`. The backup migrates the database on startup. For a [rehearsal](../operations/upgrading.md#rehearse-100), restore the dump before starting either application.

### An external PostgreSQL server

Set `DATABASE_URL` or `DB_TYPE=postgresql` and the `POSTGRES_*` settings in both services. The server must be reachable from both containers. Give the database user permission to create `pg_trgm` or have an administrator install it first.

For read-only media, create `./data/backups/media` for UID 1000 and keep the thumbnail cache writable. Keep login files private to the backup.

## Migrations

10.0 and 9.14.2 use revision `044`. [Back up the archive](../operations/backup-and-restore.md) before upgrading. Stop the viewer and all writers. Confirm the database path or server and check the revision before applying changes.

```bash
docker compose run --rm telegram-backup migrate --status
docker compose run --rm telegram-backup migrate
docker compose run --rm telegram-backup migrate --status
```

`--status` only reads the revision. For a new database, start with `migrate`. The backup image also migrates before `schedule` and most other commands. The viewer never migrates. With a native install, run `archive-tg migrate` with the same settings before startup.

If the revision is unknown or migration fails, keep both applications stopped. Never edit the revision to bypass a failure. See [Upgrading](../operations/upgrading.md#rollback-100) for rollback.

## Search

Both backends index message text for word search.

- On SQLite, an FTS5 full-text table that ignores accents, so `cafe` also finds `café`.
- On PostgreSQL, a stored `tsvector` column with a GIN index.

Voice transcripts get the same kind of index. The upgrade that adds the index also indexes every existing message, so it takes longer on a large archive.

If the SQLite build has no FTS5, the migration skips the index. Message search then falls back to plain substring matching, and transcript search stops working.

![Global search with message hits in the sidebar and the chat opened at the clicked hit](../images/screenshots/search-results.png)

## Move an existing SQLite archive to PostgreSQL

You can move an archive that already runs 10.0, and an archive on 9.14.2 or later. Only the 9.x backup image has the mover script, so one step runs the `9.16.2` image for the copy. That step reads your SQLite file and never contacts Telegram. The rest of your installation keeps its version.

!!! warning "Read this before the first step"
    - **Earlier profile photos do not move.** The mover skips the table `avatar_history`. The photo files stay on disk and the current photo carries over, but the viewer no longer lists the earlier ones.
    - **Chat folders get a new `ref`.** The folders, their names and their chats move. Only the id that the API uses for a folder changes. A script that stored a folder's `ref` gets an empty list, so read `GET /api/folders` again. The folder tabs in the viewer work after a reload.
    - PostgreSQL refuses some values that SQLite accepts. The mover replaces NUL characters in a text and shortens a text that is too long for its column. It compares only the number of rows, so a successful check does not prove that every text is unchanged. The SQLite file keeps the original text.
    - Everything else moves: messages, edits, reactions, media records, transcripts, viewer accounts, login sessions, share links and settings. A share link names chats, not folders, so it opens the same chats as before.
    - Point the mover only at an empty PostgreSQL database.
    - Keep the backup and the viewer stopped for the whole copy. Rows written or deleted during the copy can be missed.
    - The mover does not change the messages in the SQLite file. Keep the file: it is [the way back](#back-to-sqlite).

1. Stop both containers:

    ```bash
    docker compose stop telegram-backup telegram-viewer
    ```

2. Find your SQLite file. The steps below use the default, `./data/backups/telegram_backup.db` on the host. Your file is somewhere else if `.env` or the Compose file sets `DATABASE_URL`, `DATABASE_URL_FILE`, `DATABASE_PATH`, `DATABASE_DIR`, `DB_PATH` or `BACKUP_PATH`. On 10.0, this command lists the settings that you changed:

    ```bash
    docker compose run --rm --no-deps telegram-backup config show
    ```

    It shows `DATABASE_URL` only as `<set>`, also when the value comes from `DATABASE_URL_FILE`. That setting wins over the others, so read its path in `.env`, in the Compose file or in the file that `DATABASE_URL_FILE` names.

    If the file is somewhere else, use its folder and its name in steps 3 and 6. With the wrong path, the mover copies an old or empty file and still reports success.

3. Back up `data/`. See [Backing up the archive](../operations/backup-and-restore.md). Copy `telegram_backup.db`, `telegram_backup.db-wal` and `telegram_backup.db-shm` together, while both containers are stopped.

    On 10.0, a `-wal` file that still holds data after a clean stop is normal. It holds your newest changes. Never delete it, and keep the three files in one folder. The mover reads all of them.

4. Turn on PostgreSQL as in [PostgreSQL with the stock compose file](#postgresql-with-the-stock-compose-file), steps 1 to 4: uncomment the service, the volume and `depends_on`, and set `DB_TYPE=postgresql`, `POSTGRES_HOST`, `POSTGRES_DB` and `POSTGRES_PASSWORD` in `.env`. Remove `DATABASE_URL` and `DATABASE_URL_FILE` if they are set, because they win over `DB_TYPE`. Then start only the database. It must be empty.

    ```bash
    docker compose up -d --wait postgres
    ```

5. Find the compose network. By default it is named after the project directory, for example `telegram-archive_telegram-network`:

    ```bash
    docker network ls
    ```

6. Run the mover from the `9.16.2` image, also when you run an older 9.x. Older movers stop at a value that only SQLite accepts. Supply your network name. In `DATABASE_URL`, use your own PostgreSQL user, password, host, port and database name, the same as in step 4. Mount the folder, not only the file, and keep it writable. SQLite can need to create a helper file beside the database, even to read it.

    ```bash
    docker run --rm -it \
      --network telegram-archive_telegram-network \
      -v ./data/backups:/data/backups \
      -e DATABASE_URL=postgresql://telegram:change-me@postgres:5432/telegram_backup \
      drumsergio/telegram-archive:9.16.2 \
      python scripts/migrate-sqlite-to-postgres.py --sqlite /data/backups/telegram_backup.db
    ```

    The image first creates the tables in PostgreSQL at the newest revision. The script then copies every table except `avatar_history` and compares the row counts. Go on only when it ends with `All tables match! Migration verified successfully.`

7. Only if you stay on 9.x: move the id sequences that the mover left behind. A 9.x start does not do this, and new rows, such as a new share link, can then fail with a duplicate key. Run this while both containers are still stopped, with your own user and database name:

    ```bash
    docker compose exec -T postgres psql -U telegram -d telegram_backup -v ON_ERROR_STOP=1 <<'SQL'
    DO $$
    DECLARE t text;
    BEGIN
      FOR t IN SELECT table_name FROM information_schema.columns
        WHERE table_schema = current_schema() AND column_name = 'id'
          AND column_default LIKE 'nextval(%'
      LOOP
        EXECUTE format('SELECT setval(pg_get_serial_sequence(%L, ''id''),
          COALESCE(max(id), 0) + 1, false) FROM %I WHERE id < 2000000000', t, t);
      END LOOP;
    END $$;
    SQL
    ```

    It ends with `DO`. With an external server, run the same statement with `psql` there. On 10.0, skip this step: the next one does it.

8. Start the backup first. On 10.0, this start creates the new folder ids and moves the id sequences that the mover left behind.

    ```bash
    docker compose up -d --force-recreate --wait telegram-backup
    docker compose logs telegram-backup | grep -E 'Database schema is up to date|Capture mode|id counters'
    ```

9. If a line says `Could not check the id counters of …`, new rows can fail with a duplicate key. Solve the cause that the line names, then run both commands of step 8 again. `--force-recreate` gives the backup a new, empty log, so an old warning does not show up again. See [Duplicate key errors on PostgreSQL](#duplicate-key-errors-on-reactions).

    When the other two lines appear and there is no such warning, start the viewer. With `LOG_LEVEL=WARNING` or higher, wait only for `Database schema is up to date.` On 9.x the log has other lines, so check instead that `docker compose exec telegram-backup alembic current` prints `044 (head)`.

    ```bash
    docker compose up -d telegram-viewer
    ```

10. Check the result. Compare the counts with your old archive and open sample chats, a search and a media file in the viewer. Verify [live updates](../viewer/live-updates.md) if you use the listener. On 10.0 also run:

    ```bash
    docker compose run --rm --no-deps telegram-backup config check
    docker compose run --rm --no-deps telegram-backup status
    ```

    On 9.x, take another backup before you [upgrade to 10.0](../operations/upgrading.md#moving-to-rust).

Search differs in one point: PostgreSQL does not ignore accents. See [Search](#search).

### Go back to SQLite { #back-to-sqlite }

Your SQLite file stays complete up to the moment of the move. To go back, stop both containers, set `DB_TYPE=sqlite` in `.env` and remove any `DATABASE_URL` and `DATABASE_URL_FILE`. If one of them named your SQLite file before the move, put it back instead. Comment out `depends_on` and the `postgres` service again. Then start the backup.

Before you start the viewer, make sure that only you can reach it. For example, stop your reverse proxy or your tunnel, or publish the viewer's port only on `127.0.0.1`. Viewer accounts, share links and sessions are again as they were at the move. A share link that you revoked later, or an account that you deleted later, works again. Start the viewer, revoke or delete those again, and use "End every session" in the admin settings. Then open the access again.

Do not remove the `postgres_data` volume until you are sure that you do not need it.

Messages, viewer accounts and other changes saved after the move stay in PostgreSQL. No tool copies them back. The next backup fetches those messages from Telegram again if they still exist there.

### Mover options

| Option | Default | Effect |
|---|---|---|
| `--sqlite PATH` | looked up | SQLite file to read. |
| `--postgres URL` | from the environment | PostgreSQL URL to write to. |
| `--batch-size N` | `1000` | Rows per batch. |
| `--dry-run` | off | Show what would be copied, write nothing. |
| `--verify-only` | off | Only compare row counts between the two databases. |

Without `--sqlite`, the mover takes the first existing file from `SQLITE_PATH`, `DATABASE_PATH`, `DATABASE_DIR/telegram_backup.db` and `DB_PATH`. Then it tries `/data/db/telegram_backup.db`, `/data/backups/telegram_backup.db` and `./telegram_backup.db`. Without `--postgres`, it uses `DATABASE_URL` when that contains `postgresql`, otherwise the `POSTGRES_*` variables, where `POSTGRES_HOST` is required.

It copies each table in primary-key order and merges rows, so a row that already exists in the target is overwritten. Afterwards it resets the `media_transcripts`, `media_versions`, `reaction_history` and `message_snapshots` id sequences and compares row counts table by table. It leaves the sequences of the other tables at the start. The first start of the 10.0 backup moves them, and on 9.x you move them in step 7. See [Duplicate key errors on PostgreSQL](#duplicate-key-errors-on-reactions).

To combine two archives, SQLite or PostgreSQL in any mix, use `archive-tg merge`. See [Merge two archives](../operations/maintenance.md#merge-two-archives).

## PostgreSQL backups

Back up a PostgreSQL archive with `pg_dump`, together with the media and session folders. [Backing up the archive](../operations/backup-and-restore.md) has the commands and the restore steps.

## Duplicate key errors on PostgreSQL { #duplicate-key-errors-on-reactions }

On PostgreSQL an id sequence can fall behind the rows in its table, for example after a move from SQLite or a manual import. Inserts then fail with `duplicate key value violates unique constraint`, for example `"reactions_pkey"`.

The backup checks the id sequences of all tables each time it migrates the database, so also at every start of the backup container. It moves a sequence that is behind and leaves the others alone. If rows with their own ids arrive while the backup runs, restart the backup. With a native install, run `archive-tg migrate`. The viewer never moves a sequence, so start the backup before the viewer.

The database user needs `SELECT` and `UPDATE` on the sequences and `UPDATE` on the tables. The user that created the tables has all of these. If a right is missing, or if another program uses a table for more than 10 seconds, the start continues. A warning then names the tables and the cause. A table with an id above 2,000,000,000 also gets a warning: its sequence ignores that id, because it ends at 2,147,483,647.

To fix `reactions` by hand, run this statement, which is also in [`fix_reactions_sequence.sql`](https://github.com/GeiserX/Archive-TG/blob/v9.16.2/scripts/fix_reactions_sequence.sql) of 9.x:

```bash
docker exec telegram-postgres psql -U telegram -d telegram_backup \
  -c "SELECT setval('reactions_id_seq', COALESCE((SELECT MAX(id) FROM reactions), 0) + 1, false);"
```
