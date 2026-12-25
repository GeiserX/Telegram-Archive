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

Run `docker compose run --rm --no-deps telegram-backup config check` and repeat with `telegram-viewer` after [preparing the bind directories](../getting-started/docker.md#3-create-the-data-directory).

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

Complete this move on the 9.x release you ran before (9.14.2 or later) before upgrading to 10.0. Only the Python backup image ships the mover script. The image entrypoint migrates the empty PostgreSQL database to the newest revision first. The script then copies every table except `avatar_history` and checks the counts.

1. Stop both containers:

    ```bash
    docker compose stop telegram-backup telegram-viewer
    ```

2. Back up `data/`. See [Backing up the archive](../operations/backup-and-restore.md).
3. Check that `data/backups/telegram_backup.db-wal` is missing or empty. SQLite writes that file into the database when the last connection closes. If it holds data, a program still uses the archive or did not stop cleanly.
4. Turn on PostgreSQL as in [PostgreSQL with the stock compose file](#postgresql-with-the-stock-compose-file), but start only the database. It must be empty.

    ```bash
    docker compose up -d postgres
    ```

5. Find the compose network. By default it is named after the project directory, for example `telegram-archive_telegram-network`:

    ```bash
    docker network ls
    ```

6. Run the mover from the 9.16.2 image, also when you run an older 9.x. Older movers stop at a value that only SQLite accepts. Supply your network name and password. Mount the folder, not only the file, and keep it writable. SQLite creates two helper files beside the database, even to read it.

    ```bash
    docker run --rm -it \
      --network telegram-archive_telegram-network \
      -v ./data/backups:/data/backups \
      -e DATABASE_URL=postgresql://telegram:change-me@postgres:5432/telegram_backup \
      drumsergio/telegram-archive:9.16.2 \
      python scripts/migrate-sqlite-to-postgres.py --sqlite /data/backups/telegram_backup.db
    ```

7. Switch both containers to PostgreSQL. With the stock compose file that means `DB_TYPE=postgresql`, `POSTGRES_HOST=postgres` and `POSTGRES_PASSWORD` in `.env`, and `depends_on` uncommented. Then start them:

    ```bash
    docker compose up -d
    ```

    After the upgrade to 10.0, let the backup container start once before you create viewer accounts or share links. That start moves the id sequences that the mover left behind.

8. Check the counts and open sample chats and messages in the viewer. Verify [live updates](../viewer/live-updates.md) if you use the listener. Take another backup before [upgrading to 10.0](../operations/upgrading.md#moving-to-rust).

Mover options:

| Option | Default | Effect |
|---|---|---|
| `--sqlite PATH` | looked up | SQLite file to read. |
| `--postgres URL` | from the environment | PostgreSQL URL to write to. |
| `--batch-size N` | `1000` | Rows per batch. |
| `--dry-run` | off | Show what would be copied, write nothing. |
| `--verify-only` | off | Only compare row counts between the two databases. |

Without `--sqlite`, the mover takes the first existing file from `SQLITE_PATH`, `DATABASE_PATH`, `DATABASE_DIR/telegram_backup.db` and `DB_PATH`. Then it tries `/data/db/telegram_backup.db`, `/data/backups/telegram_backup.db` and `./telegram_backup.db`. Without `--postgres`, it uses `DATABASE_URL` when that contains `postgresql`, otherwise the `POSTGRES_*` variables, where `POSTGRES_HOST` is required.

It copies each table in primary-key order and merges rows, so a row that already exists in the target is overwritten. Afterwards it resets the `media_transcripts`, `media_versions`, `reaction_history` and `message_snapshots` id sequences and compares row counts table by table. It leaves the sequences of the other tables at the start. The first start of the 10.0 backup moves them, see [Duplicate key errors on PostgreSQL](#duplicate-key-errors-on-reactions).

!!! warning "Before you run the mover"
    - Point it only at an empty database.
    - Keep the backup container stopped for the whole copy. Rows written or deleted during the copy can be missed.
    - The mover does not copy avatar history. The avatar files stay on disk and the current avatar carries over, but the viewer no longer lists earlier profile photos.
    - There is no way back from PostgreSQL to SQLite. Keep the SQLite file.

To combine two archives, SQLite or PostgreSQL in any mix, use `archive-tg merge`. See [Merge two archives](../operations/maintenance.md#merge-two-archives).

## PostgreSQL backups

Back up a PostgreSQL archive with `pg_dump`, together with the media and session folders. [Backing up the archive](../operations/backup-and-restore.md) has the commands and the restore steps.

## Duplicate key errors on PostgreSQL { #duplicate-key-errors-on-reactions }

On PostgreSQL an id sequence can fall behind the rows in its table, for example after a move from SQLite or a manual import. Inserts then fail with `duplicate key value violates unique constraint`, for example `"reactions_pkey"`.

The backup checks the id sequences of all tables each time it migrates the database, so also at every start of the backup container. It moves a sequence that is behind and leaves the others alone. If rows with their own ids arrive while the backup runs, restart the backup. With a native install, run `archive-tg migrate`. The viewer never moves a sequence, so start the backup before the viewer.

The database user needs `SELECT` and `UPDATE` on the sequences and `UPDATE` on the tables. The user that created the tables has all of these. If a right is missing, or if another program uses a table for more than 10 seconds, the start continues. A warning then names the tables and the cause. A table with an id above 2,000,000,000 also gets a warning: its sequence ignores that id, because it ends at 2,147,483,647.

To fix `reactions` by hand, run this statement, which is also in `scripts/fix_reactions_sequence.sql`:

```bash
docker exec telegram-postgres psql -U telegram -d telegram_backup \
  -c "SELECT setval('reactions_id_seq', COALESCE((SELECT MAX(id) FROM reactions), 0) + 1, false);"
```
