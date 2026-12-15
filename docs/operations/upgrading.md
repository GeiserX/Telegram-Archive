# Upgrading

Start with the newest section that applies to you. Save a recovery point before you change the images or the database.

## Upgrading to 10.0

### What changed { #changes-100 }

Archive-TG (formerly Telegram Archive) keeps your existing archive folders, database schema and Telegram API settings. Keep the same mounts when you change the image tags.

The 10.x images also ship to `drumsergio/telegram-archive` and `drumsergio/telegram-archive-viewer` with the same digests. You can change just the tags on an existing installation. Switch to the new Docker Hub repositories before v11, when the old image names and 9.x command aliases retire.

Both PyPI projects ship the same native program, both command names and the `telegram_archive` import throughout 10.x. [Upgrade under the installed name](#upgrading-a-pip-install) or use a fresh environment.

- The two images contain the same native program. `drumsergio/archive-tg:10.0.0` starts `archive-tg schedule`. `drumsergio/archive-tg-viewer:10.0.0` starts `archive-tg viewer`. Both run as UID 1000 on AMD64 and ARM64 Linux, with a read-only application directory and their own health checks.
- SQLite and PostgreSQL remain at revision 044 throughout 10.0.x. A 9.14.2 archive already has that revision. Older archives need an upgrade on a copy. An unknown newer revision stops startup.
- The backup supports existing account authorizations on first start. Keep the original 9.x installation intact for rollback. Owners can still approve a new sign-in by QR or phone.
- If you installed the viewer as a web app, Chrome may ask once to approve the new name, Archive-TG. On iOS, remove the old Home Screen icon and add the viewer again to see the new name.
- Viewer logins use a SHA-256 digest in the existing session table. The first viewer start needs database write access. Rolling back signs everyone out of the viewer.
- API clients must accept [UTC timestamps and JSON booleans](../rust-rewrite/API-10.md). In particular, `edit_hide` is now `true`, `false` or `null`. Update clients that expect an integer before updating the server. For Archive TG on iOS, install 0.2.6 or later first.
- The [PyPI wheel](../getting-started/pip.md) installs the native commands. `__version__` and the asynchronous `run_backup()` wrapper remain. The old Python classes, injected Telethon clients and ASGI application require a 9.x environment.
- Settings still come from environment variables. Compose separates the shared settings from the backup credentials. The old setting names and stock commands print a notice through 10.x and retire in v11.

- MTProxy works with standard secrets and the `dd` prefix. FakeTLS secrets and SOCKS5 credentials that need URL escaping do not work. SOCKS5 has no separate remote DNS setting.

A few results differ on unusual archives.

- A JSON export from Telegram Desktop larger than 1 MiB is checked in full before an import resumes. The 9.x resume marker cannot skip chats. Finish an interrupted import with 9.14.2 before you move.
- An export stops when an attachment changes size while the ZIP file is written. Export from a stable copy.
- A merge of overlapping HTML exports reports the number of distinct messages it stored.
- When two account rows share one Telegram owner, search labels the sender with the oldest account.

### Check for blockers { #blockers-100 }

Stay on 9.14.2 when one of the following applies.

- An account needs a new login and its owner is unavailable.
- The archive connects through a FakeTLS proxy, or through SOCKS5 with credentials that need URL escaping.
- A script depends on a Python interpreter, a Python import or a custom Uvicorn invocation inside an image.
- A workflow you depend on fails or stays unchecked in the rehearsal.
- The session folder is on a file system that does not support file locks, such as some network shares. 10.0 takes a lock on `.tg-archive.lock` in the session folder before it uses a session, and it refuses to start when the file system cannot lock. Move the session folder to a local disk first.

### Rehearse first { #rehearse-100 }

The [synthetic upgrade and rollback rehearsal](https://github.com/GeiserX/Archive-TG/blob/main/rust/docker/REHEARSAL.md) is a test recipe. It uses generated data and no Telegram account. Run it on the host that will run 10.0 to see the steps work there. It tells you nothing about your own archive. Rehearse your proxy settings in it too.

The rehearsal starts from 9.14.2. Move an older install to 9.14.2 with [the routine upgrade](#python-releases-before-100) first. Allow time and disk space for a writable copy **and** a separate recovery point.

### Move a 9.x archive { #moving-to-rust }

Work on a copy. Leave the original installation stopped and recoverable until 10.0 has completed a backup for every account.

#### 1. Stop and record { #record-100 }

1. Record the exact 9.x images or package, startup commands, settings, permissions, mounts and restart policies. Keep this record private.
2. Disable restarts. Stop both services, standalone listeners, scheduled jobs, imports, merges and every other writer. Check that no process still uses the database, the media or the session files. A migration lock does not enforce this.
3. Record the schema revision, the chat, message and media counts per account, chat references and sync positions. Record samples of history, access rules and search results as well.

#### 2. Copy the database and media { #copy-100 }

Copy the archive into new paths. The original becomes the recovery point. Never start 10.0 on it.

=== "SQLite"

    The stock 9.x Compose file keeps the archive in `data/backups` and the session files in `data/session`. Copy only the archive directory. It holds the database with its `-wal` and `-shm` files, `media/` with `_shared` and its relative links, hidden markers such as `.sharded`, and `.push-secret`.

    ```bash
    sudo install -d -m 700 -o 1000 -g 1000 ../telegram-archive-10/data
    sudo cp -a data/backups ../telegram-archive-10/data/backups
    ```

    `cp -a` keeps symlinks as symlinks and keeps ownership. If `DATABASE_PATH`, `DATABASE_DIR` or `DB_PATH` puts the database in another directory, copy that directory too, with its sidecar files. If a custom `SESSION_DIR` sits inside the archive directory, leave it out of the copy.

=== "PostgreSQL"

    Keep the database server running and dump the stopped archive. Restore the dump into a separate, empty database on the same server version. The archive needs the `pg_trgm` extension. Create it in the new database first, or restore as a role that may create it.

    ```bash
    docker exec telegram-postgres pg_dump -U telegram telegram_backup > telegram_backup.sql
    docker exec telegram-postgres createdb -U telegram telegram_backup_10
    docker exec -i telegram-postgres psql -v ON_ERROR_STOP=1 -U telegram -d telegram_backup_10 < telegram_backup.sql
    sudo install -d -m 700 -o 1000 -g 1000 ../telegram-archive-10/data
    sudo cp -a data/backups ../telegram-archive-10/data/backups
    ```

    Use your own names if you changed `POSTGRES_USER` or `POSTGRES_DB`. On the new database, check `current_database()`, `current_schema()` and `search_path`. Keep the connection settings of the original database out of the 10.0 settings.

Check that links resolve inside the copy and compare sample file hashes. A message export alone cannot restore an archive. [Backing up the archive](backup-and-restore.md) has more on what to copy.

#### 3. Change images, settings and mounts { #settings-100 }

Use the 10.0.0 Compose file in the new project directory. Keep a separate project name, a separate data directory and a separate PostgreSQL database. Pin both image names to `10.0.0`. A project name alone cannot isolate absolute bind mounts or an explicitly named volume.

Generate a preview from the old settings in a private terminal. With a native install, use `telegram-archive --env-file PATH config migrate`. With Compose, place the old settings in the new project’s `.env`. If you set a custom `SESSION_NAME` in `telegram.env`, move that line to `.env` before running `config migrate` or starting the backup. Otherwise Compose overrides it with `telegram_backup`, so the preview cannot recover the old name and the backup looks for the wrong login.

Run the preview before starting any service.

```bash
docker compose run --rm --no-deps telegram-backup config migrate
```

The command prints a proposal and leaves files untouched. Check the output before editing anything. Keep a copy of the old settings outside the project. Store database and viewer settings in `.env`. Keep Telegram, per-account and backup-only credentials in `telegram.env`. Only the backup reads that file. Fill in commented placeholders privately. For file-backed secrets or ID lists, supply `NAME_FILE` instead of `NAME` and mount the file read-only in each service that needs it. Supplying both non-empty values stops startup.

| Old name | Use in 10.x |
| --- | --- |
| `INCLUDE_CHAT_IDS` | `GLOBAL_INCLUDE_CHAT_IDS` |
| `EXCLUDE_CHAT_IDS` | `GLOBAL_EXCLUDE_CHAT_IDS` |
| `INCLUDE_FOLDER_IDS` | `GLOBAL_INCLUDE_FOLDER_IDS` |
| `DATABASE_PATH` | `DB_PATH` with the complete SQLite filename |
| `DATABASE_DIR` | `DB_PATH` with `/telegram_backup.db` appended to the directory |

- Keep only one name per setting. A non-empty global filter wins over its old alias. For SQLite the old order is `DATABASE_PATH`, `DATABASE_DIR` and then `DB_PATH`. An explicit `DATABASE_URL` takes precedence over the other database settings. Check both services select the copy. If you use the bundled PostgreSQL service, set `POSTGRES_HOST=postgres`.
- An empty `CHAT_TYPES=` still selects no chats. Remove that line to use the default types. Replace an ambiguous `ALLOW_ANONYMOUS_VIEWER=1` with an explicit `false` to keep access restricted. Choose `true` only if you intend public read access.
- Leave `command` and `entrypoint` unset for stock services. The standard 9.x Python and Uvicorn commands still translate with a notice. Replace custom scripts with native commands. The backup sends SQLite updates to `telegram-viewer:8000` by default. If you set a custom destination, keep `VIEWER_HOST` and `VIEWER_PORT` in the project’s `.env`. The viewer listens on `0.0.0.0:8000` inside its container. Publish only the address you intend to expose.
- Both services need the copied archive under `/data/backups`. Mount any separate database and media directories at the same paths in both containers. For example, if `BACKUP_PATH=/data` and the database lives under `/data/backups`, also mount `./data/media:/data/media` in the viewer. Give UID 1000 write access to the database directory, and keep `/tmp` writable. With PostgreSQL, the viewer can read a read-only media mount.
- Even if you keep an older Compose file, replace the viewer’s `./data:/data` mount with `./data/backups:/data/backups`. Both services run as UID 1000. Keep private account storage exclusive to the backup. Check account names before startup. Keep the original stopped for the entire rehearsal.

```bash
docker compose run --rm --no-deps telegram-backup config check --for 9
docker compose run --rm --no-deps telegram-viewer config check
```

Fix every error. Review all warnings, including settings absent from 9.x. `config show --all` identifies the source of each setting. The viewer may have no database identity to compare until the backup has opened the archive. Run the viewer check again after migration and investigate any mismatch before starting it.

#### 4. Check the copy { #check-the-copy }

1. Before you start either image, confirm where each one finds its database. A wrong path creates a new empty database, and that database passes the health checks too. For PostgreSQL check the actual database, schema and search path.
2. With exclusive access, run `docker compose run --rm telegram-backup migrate` twice. Compare the recorded inventory after each pass. Stop on an unknown revision, a migration error or an unexpected difference. Never edit the schema stamp to proceed.
3. Run `docker compose run --rm telegram-backup check-media` without `--repair`. Investigate missing files and broken links.
4. Start only the viewer with `docker compose up -d telegram-viewer`. Check search, edit history, playback, restricted accounts, private chats, shared chats and denied downloads. Stop the viewer before you go on.

#### 5. Check each account { #authorize-100 }

Stop 9.x before the first 10.0 start. If the Telethon file is still being written, 10.0 stops the import. Leave the original installation stopped throughout the rehearsal.

Check `SESSION_NAME` before starting. An empty value, a trailing slash, or a final component of `.` or `..` stops startup. If you used an empty name on 9.x, follow the [rename instructions](https://github.com/GeiserX/Archive-TG/blob/06b497b/changelog.d/rust%252Ftelethon-session-import.md) before returning to the default.

If the imported login belongs to a different phone number, 10.0 refuses to resume. It removes only the store it just created. Check the configured account before restarting. The next start tries the import again.

Confirm every configured account belongs to the expected owner. If an account needs a new login, have its owner run `docker compose run --rm telegram-backup auth` in a private terminal. Add `--qr` for QR sign-in. Never send codes, passwords or QR images to a log or support channel. Stop if an account is missing or unexpected.

#### 6. Start capture { #start-capture-100 }

Review the cleanup settings first. Both `backup` and `schedule` can reorganize shared media. Run one backup.

```bash
docker compose run --rm telegram-backup backup
```

Check that each Telegram identity maps to its existing archive account, even if labels or account positions changed. Stop on an unexpected account, lost grants, missing history or an unexplained change of sync position. Review unresolved items and download failures. Check the integrations you depend on, including login providers, live updates, transcription, notifications, webhooks and exports.

Then start the backup and wait for its startup migration to finish before you start the viewer.

```bash
docker compose up -d telegram-backup
docker compose logs --tail 50 telegram-backup
docker compose up -d telegram-viewer
```

Confirm that the next scheduled backup succeeds for every account. The heartbeat only shows that the scheduler runs.

### Roll back to 9.x { #rollback-100 }

1. Disable the 10.0 restarts. Stop capture, maintenance jobs and the viewer. Set the changed copy aside. Writes made since the snapshot need separate reconciliation.
2. Return to the stopped 9.x installation, or restore the recovery point into clean paths. Restore the recorded images, startup commands, settings, permissions and mounts. Mount the Telethon session files on the backup only. In the restored 9.14.2 Compose file, replace the viewer’s `./data:/data` mount with `./data/backups:/data/backups`. Keep SQLite writable and preserve any separate media and database mounts. Set `SESSION_DIR: /tmp/session` in the viewer service only and keep its `/tmp` tmpfs. Check that no viewer mount includes the backup’s session directory before starting either service. Never put the 10.0 database, sidecar files, media or session stores over the recovery point.
3. Before starting either service, update the restored environment with the current credentials, including `VIEWER_PASSWORD`, and any other settings you want to keep. Use the 9.x names and formats. Leave revoked credentials disabled. `config check --for 9` reports differences without editing files.
4. From the restored Compose directory, run the rollback script from your 10.0 checkout. The script needs `python3` on the host to read the viewer image from the Compose configuration. Keep all other viewer instances and backup jobs stopped. For PostgreSQL, keep the database server running.

    ```sh
    # For custom Compose names, append --viewer-service NAME or --backup-service NAME, or both.
    sh /path/to/v10/scripts/rollback-viewer.sh --revoke-all
    ```

    The script uses the restored viewer’s database settings to revoke all viewer logins. It starts the 9.14.2 viewer only after confirming the change committed and the session table is empty. It leaves share links and archived messages intact. If the check fails, keep both services stopped and correct the reported problem. Do not start an old viewer directly on a database that 10.0 has used.

    For a native rollback, activate the 9.14.2 Python environment and supply the restored viewer’s environment variables. Run `python - --revoke-all < /path/to/v10/scripts/prepare_viewer_rollback.py` from the 9.14.2 checkout. Only start the old viewer after the command succeeds.

5. Everyone must sign in to the viewer again. Check the schema revision, counts, chat references, sync positions, history, access rules, search and media against your record. Resume the 9.x scheduler only after those checks pass. Confirm its next run for each account. Reconcile any newer writes separately before discarding the working copy.

## The routine upgrade

1. Read the [changelog](https://github.com/GeiserX/Archive-TG/blob/main/docs/CHANGELOG.md) for every release between yours and the new one. Check the table of [releases that need action](#releases-that-need-action) below.
2. Take a backup of the archive. See [Backing up the archive](backup-and-restore.md).
3. Move the pin of both images to the same new version. Edit both `image:` lines and keep your [mounts and settings](../getting-started/docker.md#rust-services).

    ```yaml
    services:
      telegram-backup:
        image: drumsergio/archive-tg:10.0.0
      telegram-viewer:
        image: drumsergio/archive-tg-viewer:10.0.0
    ```

4. Pull the images. Start the backup and wait for its startup migration to finish. Then start the viewer.

    ```bash
    docker compose pull
    docker compose up -d telegram-backup
    docker compose logs --tail 50 telegram-backup
    docker compose up -d telegram-viewer
    ```

5. Reload any viewer tab that was open during the upgrade.

`docker compose pull` on its own only pulls the tag you already pinned. Moving the pin is the upgrade.

The backup image migrates the database before its default `schedule` and before most other commands. The viewer never migrates.

Migrations only go forward. You cannot downgrade to an older release. To go back, restore the backup you took in step 2 and pin the old version again.

### Python releases before 10.0 { #python-releases-before-100 }

Within 9.x, use the Compose file from the intended Python release or edit both `image:` lines yourself. Before you replace the file, [check custom mounts](../getting-started/docker.md#shared-settings), including any database directory outside `/data/backups`.

```yaml
services:
  telegram-backup:
    image: drumsergio/telegram-archive:9.14.2
  telegram-viewer:
    image: drumsergio/telegram-archive-viewer:9.14.2
```

Pull and recreate both containers with `docker compose pull && docker compose up -d`. The Python backup container migrates the database each time it starts. The Python viewer never migrates, so it returns errors for a few seconds while the backup migrates. [SQLite and PostgreSQL](../configuration/database.md) covers the exceptions for the login command. Check the schema revision after the start.

```bash
docker compose exec telegram-backup alembic current
```

## Image tags

| Tag | What it is |
|-----|------------|
| `10.0.0` | A release. The backup and viewer images publish release tags for `linux/amd64` and `linux/arm64`. |
| `9` | The Python maintenance line. Use a recorded exact release for rollback. |
| `edge` | A test build from the main branch. |
| `latest` | The most recent stable release. Candidates and manual rebuilds leave this tag unchanged. |

| `dev` | A manually published test image for `linux/amd64` only. |

## Upgrading a pip install

Use a clean virtual environment and keep the 9.x environment for rollback. Run `python -m pip install "archive-tg==10.0.0"` and check `archive-tg --version`. A missing wheel for your platform should stop this installation. An unpinned install may select an older compatible release.

Follow [the copy and verification steps](#moving-to-rust) using the native commands. Pass `--env-file PATH` before the command if the settings live outside the working directory. Run `archive-tg migrate` on the copy before starting `archive-tg viewer`. The native wheel also installs the `telegram-archive` alias through 10.x. To upgrade 9.x in place, run `python -m pip install -U "telegram-archive<11"` and verify that `telegram-archive --version` reports 10.x.

To switch to `archive-tg`, uninstall `telegram-archive` first. If both packages are installed, run `python -m pip uninstall telegram-archive archive-tg`, then reinstall just `archive-tg`. Removing either package deletes files they share. See [Install from PyPI](../getting-started/pip.md).

## The module rename { #module-rename }

In 8.17.0 the code moved from the `src` package to `telegram_archive`.

- Both images keep a `src` alias. `python -m src ...` and `uvicorn src.web.main:app` keep working and run the same code. They print a one-line deprecation note on stderr.
- Images up to and including 8.16.1 only know `src`. On those, use `python -m src`.
- The PyPI package has no `src`. Use `telegram-archive` or `python -m telegram_archive`.
- The wallpaper mount path is now `/app/telegram_archive/web/static/<file>`. The old path, `/app/src/web/static/<file>`, still works.
- From a checkout of the repository, run Alembic with `alembic -c telegram_archive/alembic.ini`. Inside the backup container a bare `alembic` still works.

The stock `docker-compose.yml`, `init_auth.sh` and `init_auth.bat` use the new name.

## Releases that need action { #releases-that-need-action }

Every release needs the routine upgrade, except 10.0.0, which has its own steps. This table lists the extra steps, newest release first.

| Release | What to do |
|---------|------------|
| 10.0.0 | Moving from 9.x takes a copy of the archive, a check of every account and a review of the settings. Follow [Upgrading to 10.0](#upgrading-to-100). |
| 9.14.2 | Follow the routine upgrade. No database migration is needed. |
| 9.14.1 | Follow the routine upgrade. No database migration is needed. |
| 9.14.0 | Follow the routine upgrade. No database migration is needed. Video thumbnails use one 320 px cache; the viewer makes 320 px copies of existing 400 px stills on demand and keeps the old files, and the old `/media/thumb/200` and `/400` URLs keep working. |
| 9.13.0 | Follow the routine upgrade. No database migration is needed. |
| 9.12.0 | Nothing to change. No migration; the release changes the viewer only. An installed app reads the manifest's new `id` and `scope` after one reload. |
| 9.11.0 | Nothing to change. No migration; the release changes the viewer only. |
| 9.10.0 | Nothing to change. Migration 044 runs on the first start and adds two empty columns to `sync_status`, `full_sync_cursor` and `full_sync_completed_at`; it is quick. The new `SYNC_DELETIONS_EDITS_OLDER_PER_RUN` defaults to `0`, which changes nothing. To re-check older messages a slice per run, see [Re-checking older messages over several runs](../configuration/schedule.md#sync-rotation). |
| 9.9.0 | Nothing to change. Migration 043 runs on the first start and adds an empty `account_deleted_at` column to `chats` and `users`; it is quick. The viewer API adds `account_deleted_at` to chats and `sender_account_deleted_at` to messages, both `null` for a live account, so existing API clients keep working. See [Deleted accounts](../reference/api.md#deleted-accounts). |
| 9.8.0 | Nothing to change. No migration. The logo, the favicon and the installed-app icons are new; a browser that installed the viewer as an app keeps the old icon until it reads the manifest again. |
| 9.7.0 | Nothing to change. No migration. A JSON chat export that sends `media`, `max_file_mb` or `players` now gets a 400; drop those parameters, or add `format=html`.
| 9.6.0 | Nothing to change. No migration. `SYNC_DELETIONS_EDITS_DAYS` is new and defaults to `0`, a full pass as before. |
| 9.5.1 | Nothing to change. No migration. |
| 9.5.0 | Nothing to change. Migration 042 runs on the first start and adds six timestamp indexes (two of them on `messages`), so on a large archive that start takes longer than usual; let it finish. |
| 9.4.2 | Nothing. |
| 9.4.1 | Nothing, unless you sign in through OpenID Connect: register the viewer's root URL as a post-logout redirect URI at the provider, and note that changing `VIEWER_USERNAME` or removing an `OIDC_ADMIN_USERS` entry now ends that name's master sessions. |
| 9.4.0 | Nothing. OpenID Connect sign-in is off until you set the `OIDC_*` variables, and the QR login is a new `auth --qr` flag. |
| 9.3.7 | Nothing. Only a container that was started with no command changes: it now runs the archiver. |
| 9.3.6 | Nothing. |
| 9.3.5 | Nothing. |
| 9.3.4 | Nothing. |
| 9.3.3 | Nothing. Migration 041 runs on start and adds the `media_transcripts` columns a `:dev` image from 2026-09-26 created without; a table that has them is left alone. |
| 9.3.2 | Nothing. |
| 9.3.1 | Nothing. |
| 9.3.0 | Nothing required. With `TRANSCRIPTION_URL` set, `schedule` now sends waiting files to the transcription server every 15 minutes, not only after a full pass. See [Transcription drains every 15 minutes](#drain-timer-93). Photos, videos and GIFs in the viewer change size. To give older photos their real shape before they load, run `telegram-archive check-media` and then, if it reports `Photos without size`, `check-media --repair`; the repair also makes every other `check-media` repair. See [Picture sizes](#picture-sizes-93). Migration 040 runs on start and adds a table for custom emoji; their files arrive with the next backup run. A script that reads a custom emoji entity's `document_id` from the viewer's API now gets a string. See [Custom emoji](#custom-emoji-93) and [API clients](#api-clients-93). |
| 9.2.1 | Nothing. |
| 9.2.0 | An install that sets neither `ENABLE_LISTENER` nor `SCHEDULE` now runs the real-time listener and one full pass a day. Set `ENABLE_LISTENER=false` to keep the old behaviour. A `.env` or compose file copied from an older release keeps its values. See [Upgrading to 9.2.0](#upgrading-to-920). Run `telegram-archive check-media` once. A dry run now exits 1 when it finds a video or audio file whose download stopped early, and `--repair` marks such files to download again. See the [Files cut short](#cut-short-92) section. Migration 039 runs on start and files old video stickers and animated stickers as stickers. If you set `DOWNLOAD_MEDIA_TYPES`, `sticker` now covers video stickers. See the [Stickers](#stickers-92) section. |
| 9.1.0 | Nothing. To use an MTProxy, set `TELEGRAM_PROXY_TYPE=mtproxy` and `TELEGRAM_PROXY_SECRET`. See [Proxy](../reference/environment-variables.md#proxy). |
| 9.0.0 | Scripts that read a chat export must change, and so must readers of `raw_data.poll`, `raw_data.webpage` and `raw_data.entities`, `/ws/updates` clients, and scripts that press the transcript button many times as a viewer login. The first start runs migrations 034 to 038; on a large archive it takes longer. After it, run `telegram-archive check-media` once, and `telegram-archive backfill-details --apply` once with the backup stopped. See [Upgrading to 9.0](#upgrading-to-90). |
| 8.18.0 | Nothing. A browser that never picked a theme opens in Match system instead of Slate, unless `VIEWER_DEFAULT_THEME` pins a theme. A saved choice keeps working. See [Themes and wallpaper](../viewer/themes.md). |
| 8.17.0 | Migration 033 runs on start. The module is now `telegram_archive`, and `python -m src` keeps working. See [Upgrading to 8.17.0](#upgrading-to-8170). |
| 8.16.1 | Nothing. |
| 8.16.0 | Migration 032 runs on start. Voice transcription is on but stays idle until `TRANSCRIPTION_URL` is set. Set `TRANSCRIPTION_ENABLED=false` to hide its banner. See [Voice transcription](../configuration/transcription.md). |
| 8.15.1 | Nothing. |
| 8.15.0 | `DELETION_MODE` now defaults to `soft`, and excluded chats are kept unless `EXCLUDE_DELETE_EXISTING=true`. If you relied on deletion, set `DELETION_MODE=hard` or `EXCLUDE_DELETE_EXISTING=true` before you upgrade. Migration 031 runs on start. Upgrade both images together. |
| 8.14.0 | `SKIP_MEDIA_DELETE_EXISTING` now defaults to `false`. Set it to `true` to keep deleting the media of skipped chats. Migrations 029 and 030 run on start. |
| 8.13.0 | A restricted viewer account sees zero statistics until the next daily calculation or a refresh by the master login. If you set `DOWNLOAD_MEDIA_TYPES` and want `video_note` to match, and the archive was captured before 8.5.0, run `reclassify-round-videos` once, with the backup stopped and the viewer idle. See [Import and maintenance tasks](maintenance.md). |
| 8.12.1, 8.12.0, 8.11.3, 8.11.2, 8.11.1, 8.11.0 | Nothing. |
| 8.10.1 | Reload any viewer tab left open across the upgrade. |
| 8.10.0 | `DOWNLOAD_YOUTUBE_VIDEOS` defaults to `false`, so the video file behind a YouTube link is no longer downloaded. Set it to `true` to keep the old behaviour. See [Media downloads](../configuration/media.md#youtube-preview-videos). |
| 8.9.1 | If the viewer mounts the archive read-only, set `THUMBNAIL_CACHE_DIR` to a writable volume. Without it the thumbnail cache is lost each time the container is recreated. See [Thumbnails](../configuration/media.md#thumbnails). |
| 8.5.0 | Round video messages captured before this release stay typed as ordinary videos. Run `reclassify-round-videos` once to correct them, with the backup stopped and the viewer idle. See [Import and maintenance tasks](maintenance.md). |
| 8.3.0 | Migration 028 runs on start and indexes every existing message for full-text search. |
| Other releases from 8.0.1 to 8.9.2 | Nothing. Their migrations run on start. |

## Upgrading to 9.3.0 { #upgrading-to-930 }

### Transcription drains every 15 minutes { #drain-timer-93 }

With `TRANSCRIPTION_URL` set, the `schedule` command now runs a transcription drain every 15 minutes, besides the one after each full pass. A pressed file, a backlog of `TRANSCRIPTION_TYPES` and akou results for files the listener sent no longer wait for the daily pass.

- A backlog now drains at up to `TRANSCRIPTION_BACKFILL_PER_RUN` files per account every 15 minutes. With the default of 50 that is up to 4800 files a day per account, where the daily pass sent 50. There are 96 drains a day where there was one. On a paid provider (the OpenAI endpoint, Deepgram, AssemblyAI, ElevenLabs) a backlog can cost up to 96 times as much per day. On a paid or shared server, set `TRANSCRIPTION_DRAIN_INTERVAL_MINUTES` to `0` or to a larger interval, or lower `TRANSCRIPTION_BACKFILL_PER_RUN`.
- Drains send at most one synchronous request at a time, or keep at most `TRANSCRIPTION_BACKFILL_PER_RUN` akou jobs open per account. Files the listener sends itself come on top of that.
- A timeout or a server error on the OpenAI endpoint counts toward a file's three attempts. After a timer drain that ended on the server's side, the timer waits twice as long before the next one, up to a day, so an outage does not use up the attempts of many files. See [Retries](../configuration/transcription.md#retries).
- A drain with nothing to do reads the database only. It makes no request to the server and logs nothing at info level.
- While the server cannot be reached and files wait, each drain logs one warning, up to 4 an hour at the default interval.
- Only the drain after a full pass sends a missing file back to download. A timer drain stores `file_missing`, which does not count toward the three.
- Set [`TRANSCRIPTION_DRAIN_INTERVAL_MINUTES`](../reference/environment-variables.md#transcription_drain_interval_minutes) to `0` to keep only the drain after each full pass. See [When files are sent](../configuration/transcription.md#when-files-are-sent).

The one-shot `backup` command and the standalone listener do not change.

### Picture sizes { #picture-sizes-93 }

Photos, videos and GIFs in the viewer take the size Telegram Desktop gives them, so most of them get larger and some bubbles get wider. No setting controls it and nothing in the archive changes. The size comes from the width and height the backup stored with each file. Releases before 7.32.0 stored no size for photos from the full pass. Those photos show a 4:3 box until the file loads, and then take their real shape, which moves the chat once. To store their size from each file's header, run `telegram-archive check-media` first. The dry run changes nothing and prints `Photos without size` with their count, next to the other problems it found. Then run `telegram-archive check-media --repair`. Its photo size step changes only photo rows with no size and never writes a file. The same run also makes every other repair `check-media` does: it puts files back from copies on disk, marks missing files and files cut short to download again, and marks files that are back at their path downloaded. Read the dry run's counts before you repair. It needs no Telegram session, so the backup can keep running. See [check-media](../reference/cli.md#check-media).

A photo imported from a Telegram Desktop HTML export before 9.3.0 was stored with the size of the export's thumbnail, not the photo's. The shape is right, but the viewer now draws the photo at that smaller size. `check-media` does not change it, because a repair never replaces a stored size. Photos imported from a JSON export, and photos the backup downloaded, are not affected.

### Chats several accounts hold { #accounts-93 }

Only an archive that holds more than one Telegram account looks different, and only for a login that can see more than one of them. A private chat between two of your archived accounts is drawn from each row's own account: its messages on the right, the other account's on the left, with no account name on the messages. Before, both rows showed every message on the right with an account name. In a group or channel several of your accounts hold, the account name beside the time is now in bold, in the colour of that account's tag. Nothing needs doing: no setting, no migration and no stored data changes.

### Custom emoji { #custom-emoji-93 }

The first start runs migration 040. It adds the `custom_emoji` table and, for every custom emoji already stored as a reaction, a record marked as not fetched yet, dated when the archive first saw that emoji. It reads the reactions and their history once and changes no other table.

The next backup run then fetches the files of those emoji into `media/_emoji`, up to 500 per account, with one request per 100 emoji and a second between requests. A large archive with more custom emoji than that gets the rest over the next runs. Each `telegram-archive backfill-details --apply` run also fetches up to 500 more, so it can be repeated to get them sooner. The fetch does not follow `DOWNLOAD_MEDIA`: like profile photos, custom emoji are always fetched. See [Custom emoji](../configuration/media.md#custom-emoji).

Custom emoji in message text are noted as messages are stored from this release on. For messages archived before, run `telegram-archive backfill-details --apply` once with the backup stopped: it finds the custom emoji in old texts and their earlier versions without asking Telegram for the messages, and fetches their files.

With the listener on, a custom emoji first seen live is fetched within about five minutes, without waiting for the daily run.

Logins whose downloads are off see custom emoji, as they see profile photos.

### API clients { #api-clients-93 }

In the viewer's API and live frames, a custom emoji entity's `document_id` is now a string of digits, because a JSON number rounds it in a browser. A script or a bridge that reads `raw_data.entities` or message versions and compares `document_id` as a number must read it as a string. The chat exports keep the number. See [Custom emoji](../reference/api.md#custom-emoji).

## Upgrading to 9.2.0 { #upgrading-to-920 }

The real-time listener is on by default, and the full pass runs once a day. The listener saves new messages, their media, edits, chat actions and reactions as they happen. `LISTEN_NEW_MESSAGES_MEDIA` and `LISTEN_REACTIONS` now default to `true` as well. `LISTEN_DELETIONS` stays `false`, so the archive still keeps deleted messages untouched.

`SCHEDULE` now defaults to `0 3 * * *` when the listener is on, and stays `0 */6 * * *` when it is off. The time is the container's local time, UTC unless you set `TZ`.

Who sees a change:

- An install that sets nothing: a pip install, a `docker run` without these variables, or a compose file without these keys. It starts a listener per account at the next start, downloads new media at once, and runs one full pass a day at 03:00 instead of every 6 hours.
- An install that copied `.env.example` or `docker-compose.yml` from an older release. Those files set `ENABLE_LISTENER=false` and `SCHEDULE=0 */6 * * *` explicitly, so nothing changes. To move to the new setup, set `ENABLE_LISTENER=true` and remove the `SCHEDULE` line, or take the new `.env.example` and compose file.
- An install that keeps an hourly or other frequent `SCHEDULE` with the listener on. It still works. Frequent full passes are deprecated with the listener on, and startup logs a note. With the listener off they stay a normal choice.

To keep the old behaviour, set:

```bash
ENABLE_LISTENER=false
```

`SCHEDULE` then falls back to every 6 hours on its own.

On SQLite, the listener sends live updates to the viewer over HTTP. A backup that runs without a viewer, such as a pip install that never starts `viewer`, now logs one warning when the first update cannot be delivered, and stays quiet after that until one gets through.

`telegram-archive status` now exits 1 when `ENABLE_LISTENER` is on and an account has no running listener. A setup that runs the one-shot `backup` command from a host cron runs no listener, so set `ENABLE_LISTENER=false` there.

A running listener now stamps a heartbeat in the database every 30 seconds, and the viewer counts a listener as running only while that stamp is fresh. Upgrade both images together: a 9.2.0 viewer beside an older backup reads every listener as not running, because the older backup writes no heartbeat.

The listener settings lines (`ENABLE_LISTENER enabled`, the `LISTEN_*` values, the `EVENT_WEBHOOK` lines) now appear only in the log of the backup service that runs `schedule`. The viewer and the one-shot commands no longer print them.

### Files cut short { #cut-short-92 }

`check-media` now finds video and audio files that were cut short. A release from late 2025 stored some downloads that stopped early as complete files, and nothing in the archive knew. A dry run counts them as `Cut short` and exits 1, so a script or a health check that runs `check-media` reports them until they are repaired. Run `check-media --repair` once to mark them to download again. The next backup run downloads each one and replaces the short file only when its bytes are the start of the new download. Otherwise it keeps the short file and stores the new download beside it. See [A file cut short](../configuration/media.md#a-file-cut-short).

The backup and the real-time listener now refuse a download shorter than the size Telegram declares for the file. The backup tries it again and then records it not downloaded, so the pending downloads retry it. Before, the short file was stored as complete.

### Map pictures { #maps-92 }

New backups make one request to Telegram per location, venue and live location, once (a live location the backup reads again at a new position makes one more), and keep the map picture Telegram renders for it, a few tens of kilobytes, in the chat's media folder. `DOWNLOAD_MEDIA=false` and `SKIP_MEDIA_CHAT_IDS` turn it off as they do for every file. For locations archived before, run `telegram-archive backfill-details --apply` with the backup stopped. It fetches up to 500 pictures per run, one request each with a second between them, and says how many it deferred; run it again until none are deferred. See [Fill old locations, contacts, polls and edit flags](maintenance.md#fill-old-locations-contacts-polls-and-edit-flags).

### Stickers { #stickers-92 }

Before 9.2.0 the backup archived every video sticker as a `video`, and some older rows hold animated stickers as a `document`. The first start runs migration 039. It changes only the type of those rows to `sticker`: no file, no file name and no id changes, and nothing is deleted. A row is changed only when its file carries the name Telegram gives a sticker: a `video` ending in `_sticker.webm` within Telegram's limits for a video sticker (512 px on each side and 3 seconds at most), or a `document` ending in `_AnimatedSticker.tgs`. The earlier media of edited messages get the same fix, so the edit history calls them Sticker too. It reads the media table and the earlier-media table once each.

What changes for those rows:

- They play in the chat as stickers, and leave **Photos & Videos** and **Files** in the shared media gallery.
- Replies, the pinned bar and the chat list call them Sticker, not Video or File.
- Both chat exports give them the type `sticker`.
- Transcription no longer picks them up. A video sticker has no sound.
- `DOWNLOAD_MEDIA_TYPES` governs them as `sticker`. With a list that names `video` but not `sticker`, new video stickers are no longer downloaded. Files already on disk stay.

A file that had stickers drawn on it was archived as a `sticker` before 9.2.0. New ones are archived as the video, GIF or file they are. The migration leaves the old rows as they are: the row does not say whether the file was a video or a GIF. The chat shows them as the text "Sticker", a link that downloads the file when your login may download. A backup that reads such a message again corrects its type.

## Upgrading to 9.0 { #upgrading-to-90 }

### Migrations { #migrations-90 }

The first start runs migrations 034 to 038. 034, 035 and 036 add nullable columns (`messages.edit_hide`; `source`, `entities` and `rich_message` on `message_versions`; `media.telegram_file_id`) and one table, `media_versions`, and copy no data. 037 adds `reaction_history` and copies one baseline row per emoji from `reactions`: the last count each emoji had, and for an emoji taken back a second row with count 0. It changes no existing row. It reads `reactions` twice, so on a large archive the first start takes longer. Before 9.0, a count that dropped without reaching zero and an earlier removal of an emoji that came back were overwritten, so a message's history starts at its baseline. 038 adds `message_snapshots` and copies no data.

### One-time steps { #one-time-90 }

- Run `telegram-archive check-media`, then `telegram-archive check-media --repair` if it reports anything. See [Media files behind broken links](#media-check-90).
- With the backup stopped, run `telegram-archive backfill-details --apply`. A message archived before 9.0 keeps a pencil from a reaction-only edit until a backup reads it again, and an old location, contact or poll shows `Details not archived`. The command fills both from Telegram, at one request per 100 of those messages. See [Fill old locations, contacts, polls and edit flags](maintenance.md#fill-old-locations-contacts-polls-and-edit-flags).

### Chat exports { #exports-90 }

Both chat exports, the viewer's **Export chat** and `telegram-archive export`, change shape. A script that reads them must change:

- **`message_versions` is gone.** Read the `versions` list on each message instead. An entry no longer carries `chat_id` and `message_id`: it belongs to the message it sits under. In the command's file that message has `chat_id` and `account_id`.
- **The window applies to the message, not to the version.** The flat list picked versions by their own date. `versions` holds every version of each exported message, whatever its date. A version of a message sent outside the window is no longer in the file.
- **Each version is complete.** It has `text` and `date`, as the flat list had, and, new in 9.0, `captured_at`, `source`, `entities`, `rich_message` and `media`.
- **Messages and versions list media.** Each message has `media` and each version has `media`, as lists of `media_id`, `type`, `file_name`, `file_size`, `mime_type`, `width`, `height` and `duration`. A version that holds only earlier media has `text` null and `media_only` true. A script that rejects unknown keys must accept these.
- **`total_message_versions` counts what is under the messages.** In the command's `statistics` it is the number of entries in every message's `versions`, media-only entries included.

Every transcript in a file now names a media listed in the same file. The fields are in [Export](../reference/api.md#export) and [export](../reference/cli.md#export).

### Scripts and API clients { #clients-90 }

- **Poll and preview payloads.** `raw_data.poll` and `raw_data.webpage` keep the first capture. Read the newest poll results or preview from `snapshots` in `/api/chats/{ref}/messages` or in either export. See [Poll and link preview snapshots](../reference/api.md#poll-and-link-preview-snapshots).
- **Empty formatting.** Messages archived from now on store `entities: []` in `raw_data` when they have no formatting, and an edit that removes all formatting leaves that list. `[]` means the message has no formatting. Messages archived before stay as they are, and a missing key on one of them still means the formatting was not recorded.
- **Live frames.** An `edit` frame carries `edit_hide`, and `media` when the edit replaced the photo or file. The nested `media` of a `new_message` frame has the messages route's shape: the `{message_id}_{type}` key as `id`, a `url`, and no URL or path for a login whose downloads are off. See [Live updates over WebSocket](../reference/api.md#live-updates-over-websocket).
- **Transcript presses.** For every login but the master, the transcript POST routes answer 429 with `Retry-After` past `TRANSCRIPTION_ASK_RATE_LIMIT` presses in 10 minutes (30 by default), or while `TRANSCRIPTION_ASK_MAX_OPEN` pressed files (50) wait for the backup. `0` turns either limit off. See [Transcripts](../reference/api.md#transcripts).

### Operators { #operators-90 }

- `MASS_OPERATION_THRESHOLD` counts deletions only. Edits are no longer limited. See [Mass-operation protection](../configuration/listener.md#mass-operation-protection).
- The listener's stop statistics count an edit of a message it had not stored as **Stored as new messages**, no longer as **Skipped**.
- `DELETION_MODE=hard` and deleting a chat also remove a message's snapshots, reaction history and earlier media. `SKIP_MEDIA_DELETE_EXISTING` also removes the earlier media an edit replaced.
- The first transcription drains may send files that failed before only because their file was missing or the server failed. See [Retries](../configuration/transcription.md#retries).

### Media files behind broken links { #media-check-90 }

Run [`telegram-archive check-media`](../reference/cli.md#check-media) once after upgrading, and `telegram-archive check-media --repair` if it reports a broken link or a missing file. With the media folder missing, unreadable or empty, `VERIFY_MEDIA` skips its run with a warning instead of fetching every file again, and `check-media` exits 1 without checking. Archives that stored channel media before 4.0.5 can hold rows that say downloaded with no file behind them, and only `check-media`, `VERIFY_MEDIA` and the transcription drain look for them. A backup run without `VERIFY_MEDIA` now warns when it reads such a row, with a count only. See [A missing shared file](../configuration/media.md#a-missing-shared-file).

## Upgrading to 8.17.0 { #upgrading-to-8170 }

The package is renamed `telegram_archive`. See [the module rename](#module-rename). Releases are also published on PyPI, and voice transcription supports more providers. Migration 033 runs on start. Nothing is needed beyond the routine upgrade.

## Upgrading from 7.x

The jump from 7.x to 8.x has one irreversible step: migration 022. It rewrites the nine tables that hold captured data and records the account that captured each row. The tables hold chats, messages, media, reactions, earlier message versions, sync state, forum topics, folders and folder membership. After that one archive can hold several Telegram accounts. Media files do not move. Only the database changes.

Use 8.0.1 or later for this jump, never 8.0.0. 8.0.0 fails on some older archives that still hold messages from deleted chats. 8.0.1 fixes this. Going straight to the current release runs the same migrations, then every later one. One of them builds the full-text search index over your existing messages.

On PostgreSQL these migrations also create the `pg_trgm` extension. Give the database user permission to run `CREATE EXTENSION`, or have an administrator create the extension first.

1. Stop both containers. On SQLite, migration 022 refuses to run while another process holds the database file open, and that includes the viewer.

    ```bash
    docker compose stop telegram-backup telegram-viewer
    ```

2. Back up the database. This is the only way back. [Backing up the archive](backup-and-restore.md) has the commands for SQLite and PostgreSQL.

3. On SQLite, check that free space on the same filesystem is at least three times the size of the database file plus its `-wal` file, if one exists. Migration 022 checks this before it writes anything.

4. Move both image pins to the new release, as in [the routine upgrade](#the-routine-upgrade).

5. Start the backup first and wait for its migrations to finish. Then start the viewer.

    ```bash
    docker compose up -d telegram-backup
    docker compose logs -f telegram-backup
    ```

    When the log shows that the migrations are done, start the viewer:

    ```bash
    docker compose up -d telegram-viewer
    ```

If there is not enough free space, or another process holds the file, migration 022 stops with a message that ends in `Nothing has been changed.` Fix the cause and start the backup container again.

During migration 022:

- On SQLite the database peaks at a little under 2.4 times its old size.
- PostgreSQL barely grows.
- Everything you already have becomes account 1. A single-account install keeps running with no new settings.

From 8.0 on, the viewer addresses each chat by its [chat ref](../viewer/using-the-viewer.md#links-to-a-message) instead of the Telegram chat id. Old bookmarks to chats stop working. Open the chat from the sidebar to get its new address. Share links keep working: the link carries only the token, and migration 022 converts each token's chat grant to the new form. Scripts that create viewer accounts or share tokens through the admin API must send `allowed_chat_refs` instead of `allowed_chat_ids`. The API rejects the old field with HTTP 400.

## Older upgrades

Jumps from older major versions, such as v3 to v4 or v4 to v5, are described at the end of the [changelog](https://github.com/GeiserX/Archive-TG/blob/main/docs/CHANGELOG.md#upgrading-to-v500-from-v4x).
