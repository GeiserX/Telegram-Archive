# Upgrading

Start with the newest section that applies to you. Save a recovery point before you change the images or the database.

## Upgrading to 10.0

### What changed { #changes-100 }

Archive-TG (formerly Telegram Archive) keeps your existing archive folders, database schema and Telegram API settings. The Docker image names did not change: change only the tags, and keep the same folders. To get 10.x, use the `10` tag. The [`latest` tag](#image-tags) is now 10.x too, so set `9` if you are not ready. We recommend one change to the mounts: give the viewer only the archive folder, because the 9.x Compose file also gave it your Telegram logins. [Step 3](#settings-100) shows how. The 9.x command aliases retire in v11.

On PyPI the package is still `telegram-archive`. It holds the native program, both command names and the `telegram_archive` import. The new package `archive-tg` only installs it. [Upgrade in place](#upgrading-a-pip-install) or use a fresh environment.

- The two images contain the same native program. `drumsergio/telegram-archive:10.0.1` starts `archive-tg schedule`. `drumsergio/telegram-archive-viewer:10.0.1` starts `archive-tg viewer`. Both run as UID 1000 on AMD64 and ARM64 Linux, with a read-only application directory and their own health checks.
- SQLite and PostgreSQL remain at revision 044 throughout 10.0.x. A 9.14.2 archive already has that revision. Upgrade older archives to 9.14.2 first. An unknown revision stops startup. For example, “The archive is at schema revision 999. This release supports revision 044. Use the release that wrote this archive, or restore a backup.” If the archive has multiple stamps, the error lists them. Never edit the stamps to force an upgrade.
- The backup imports existing Telegram logins on first start. Keep a verified 9.x snapshot for rollback. Owners can still approve a new sign-in by QR or phone.
- If you installed the viewer as a web app, Chrome may ask once to approve the new name, Archive-TG. On iOS, remove the old Home Screen icon and add the viewer again to see the new name.
- Viewer logins use a SHA-256 digest in the existing session table. Every viewer start needs write access to the database, and the viewer stops without it. Rolling back signs everyone out of the viewer when you keep the 10.0 database.
- The first 10.0 viewer start clears every stored push subscription, and so does any start after a stop that was not clean. Each browser subscribes again the next time it opens the viewer, so notifications stop on that device until then.
- API clients must accept [UTC timestamps, JSON booleans and string ids](../rust-rewrite/API-10.md). `avatar_photo_id` in `GET /api/chats` and `GET /api/chats/{chat_ref}` is now a string of digits. `edit_hide` stays `0`, `1` or `null` on message routes (for iOS 0.2.6 compatibility) and is a JSON boolean only in the `/ws/updates` `edit` frame. For Archive TG on iOS, install 0.2.6 or later first.
- The v10 viewer returns an opaque `ref` for every folder. Use `GET /api/chats?folder=<ref>` for folder tabs. Keep `folder_id` for older clients, and send `folder_account_id` only when a legacy numeric id needs disambiguation.
- On first start, the backup adds a `ref` column to `chat_folders`, as a 9.x migration would. On PostgreSQL, only the role that owns the table can do that. This is the role that ran the 9.x migrations. If the backup connects with another role, it stops and names the table. A new index on `media_transcripts` needs the owner role too. Start the backup once with the owner role: this covers both tables. If you cannot, run these commands first, in this order: `GRANT CREATE ON SCHEMA <schema> TO <backup role>`, `ALTER TABLE chat_folders OWNER TO <backup role>` and `ALTER TABLE media_transcripts OWNER TO <backup role>`. Run them as a PostgreSQL administrator, because the present owner may change the tables only when it is also a member of the backup role. Without the rights on `media_transcripts`, the backup still runs, but queries on the change feed are slower. 9.x ignores the new column, so rollback still works.
- For message windows, pair `before_date` with `before_id`, and `after_date` with `after_id`. v10 uses the same date-and-id ordering around a jump target, so imported messages whose ids and dates are out of order are not skipped.
- The [PyPI wheel](../getting-started/pip.md) installs the native commands. An in-place `pip install -U` keeps reading a `.env` in the current directory or next to the virtual environment; pass `--env-file PATH` to select another file. `__version__` and the asynchronous `run_backup()` wrapper remain. The old Python classes, injected Telethon clients and ASGI application require a 9.x environment.
- Settings still come from environment variables. Compose separates the shared settings from the backup credentials. The old setting names and stock commands print a notice through 10.x and retire in v11.
- On PostgreSQL without `INTERNAL_PUSH_SECRET`, the viewer refuses every `POST /internal/push`, also from the same machine. The backup does not use this route on PostgreSQL. If your own script calls it, set `INTERNAL_PUSH_SECRET` and send it as a bearer token.
- OpenID Connect single sign-on now checks the ID token signature. The provider's discovery document must include `jwks_uri` and `id_token_signing_alg_values_supported`, or, without a `jwks_uri`, the viewer accepts only `HS256` with an `OIDC_CLIENT_SECRET` of at least 32 bytes (32 ASCII characters). Providers that worked on 9.15.1 without meeting one of those rules are refused. The claims in the token have [stricter checks](../viewer/access.md#single-sign-on-with-openid-connect) too.
- Share links that have the same label get no push notifications until you rename one of them. An expired or revoked link counts too, until you delete or rename it. The same holds when a share link and an account, or two accounts, use one name. The browser gets the reason when it subscribes.
- In Shared media, a round video tile now opens in the media viewer like other videos so the counter matches the Photos & Videos tab total (in 9.15.1 it jumped to the message; **Show in chat** still goes to the message, and in the chat itself round videos still play in place).
- MTProxy works with standard secrets and the `dd` prefix; FakeTLS secrets do not work. SOCKS5 works with optional username and password credentials (including special characters), with no separate remote DNS setting.

A few results differ on unusual archives.

- A JSON export from Telegram Desktop larger than 1 MiB is checked in full before an import resumes. The 9.x resume marker cannot skip chats. Finish an interrupted import with the 9.x release that started it (9.14.2 or later) before you move.
- 10.0 flushes each media file to disk before it counts as saved, and 9.x did not. With the media and the database on one disk, or on NVMe, a backup is faster than in 9.x. With the media on a spinning disk and the database on an SSD, it is somewhat slower.
- An export stops when an attachment changes size while the ZIP file is written. Export from a stable copy.
- A merge of overlapping HTML exports reports the number of distinct messages it stored.
- When two account rows share one Telegram owner, search labels the sender with the oldest account.
- When Telegram sends only part of a user's details, v10 keeps the stored last name, username and phone; 9.15.1 cleared them. A name or username that the person really removed is still cleared.
- `export -c <id>` stops with `Chat not found.` and exit code 1 when the archive does not hold that chat. This includes `export -c 0`, which exported the whole archive in 9.15.1. Leave `-c` out to export every chat.

### Settings that changed in 10.0

- [Chat types](../configuration/choosing-chats.md#what-is-captured-by-default). The Compose file still turns a blank `CHAT_TYPES=` into `private,groups,channels`, and your shell still wins over `.env`. Put the setting in `.env`, not in `telegram.env`. Without Compose, a blank value selects no types, and `config check` and `config migrate` warn about it. Write `CHAT_TYPES=none` for no types. Add `,bots` to the default to include bots.
- [Chat selection by account](../configuration/choosing-chats.md#check-each-account). Run `config check` for validation errors and warnings. Review the `TG_ACCOUNT_<N>_*` overrides and their sources in `config show` before capture.
- [Corrected chat ids](../configuration/choosing-chats.md#chat-ids). 9.15.1 corrected an id with a wrong or missing prefix in each list on its own. 10.0 first checks your other lists, and keeps the id as written when another form of the same number is there. The table on that page gives the rule for each list.
- [Deleting data of excluded chats](../configuration/choosing-chats.md#changing-filters-later). With `EXCLUDE_DELETE_EXISTING=true` or `SKIP_MEDIA_DELETE_EXISTING=true`, only the exact id in the list deletes stored data. In 9.15.1 a corrected id also did. If you rely on deletion, enter the full id that the archive shows.
- [Excluded chats and the listener](../configuration/listener.md). The listener ignores an excluded chat even when the archive already holds it. 9.15.1 kept storing its live messages. Startup logs how many stored chats are excluded.
- [Deletion settings](../configuration/schedule.md#settings-that-can-delete-data). Check the settings directly. At `INFO`, `DEBUG` or `NOTSET`, startup lists enabled `*_DELETE_EXISTING` switches separately. Only `schedule` and `listener` show `DELETION_MODE`, and only with `ENABLE_LISTENER=true` and `LISTEN_DELETIONS=true`. To keep the 9.x defaults, use `DELETION_MODE=soft` and leave all three `*_DELETE_EXISTING` switches off.
- Listener statistics. In 10.0 the new-messages counter counts stored rows. A redelivered message adds 0 to the counter. In 9.15.1 it added 1.
- [Media retries](../configuration/media.md#within-a-run). 10.0 uses `MEDIA_REFRESH_MAX_ATTEMPTS` and `MEDIA_REFRESH_TIMEOUT_SECONDS` as 9.x does, while it archives messages, in the retry pass at the end of the run and when `VERIFY_MEDIA` downloads a file again. A timeout or a short file is retried at once within those attempts.
- [Database selection](../configuration/database.md#how-the-database-location-is-resolved). If `DATABASE_URL` is empty and `DB_TYPE` is unknown, the program refuses to start and names `DB_TYPE`. Set `DB_TYPE=sqlite` or `DB_TYPE=postgresql` explicitly. Run `config show` in both services to see which setting selected the database.
- [Viewer login](../viewer/access.md#the-viewer-starts-closed). Review non-default login settings and their sources with `viewer config show`. Password or proxy login disables anonymous access even when `ALLOW_ANONYMOUS_VIEWER=true`.
- [Backup health check](troubleshooting.md#backup-container). The first start migrates before the scheduler runs. The container stays healthy while SQLite makes progress or PostgreSQL builds a change-feed index concurrently. The stock compose file needs no change, and a 9.x health check that runs `python3 /app/scripts/healthcheck_backup.py` still runs `archive-tg check-health`. If your compose file replaces the backup health check with another test, switch it to `archive-tg check-health`. Otherwise it cannot see the migration, and `docker compose up --wait` or a tool that restarts unhealthy containers stops a long migration, which then starts again from the beginning.
- Viewer values that 10.0 refuses. The viewer stops at start and names the setting when `VIEWER_PORT` is not a number from 1 to 65535, or when `AUTH_SESSION_DAYS`, `MAX_WS_CONNECTIONS` or `MAX_WS_SUBSCRIPTIONS_PER_CONNECTION` is negative or not a whole number. It also stops when `ALLOW_ANONYMOUS_VIEWER`, `TRUST_PROXY_HEADERS` or `DB_ECHO` is `1`, `yes` or `on`, because 9.x read these as false. Write `true` or `false`. An empty `VIEWER_PORT` counts as not set.
- [Viewer health check](troubleshooting.md#viewer-container). The default URL now follows the viewer's `VIEWER_PORT`. Keep an explicit `HEALTHCHECK_URL` to check a fixed address, such as `http://127.0.0.1:8000/api/health`.
- [Notifications](../viewer/live-updates.md#notification-modes). `ENABLE_NOTIFICATIONS=true` still makes the viewer report notifications as enabled even with `PUSH_NOTIFICATIONS=off`. Remove the old switch and set `PUSH_NOTIFICATIONS` to `off`, `basic` or `full` to keep your preferred mode.
- The viewer's address. The 10.0 viewer listens on `VIEWER_HOST` and `VIEWER_PORT`. In 9.x only the backup used these two names, to reach the viewer. If your own Compose file gives the viewer the shared `.env`, set `VIEWER_HOST=0.0.0.0` and `VIEWER_PORT=8000` on the viewer service. Otherwise the viewer can be unreachable. A native viewer uses them too, so `VIEWER_HOST=0.0.0.0` in its `.env` opens it to your network.
- [Open and Show in folder](../viewer/using-the-viewer.md#open-and-show-in-folder). `MEDIA_OPEN_CMD` and `MEDIA_OPEN_PATH_CMD` with a placeholder no longer accept a pipe, a redirect to or from a placeholder, or a placeholder that a program reads as code, as in `sh -c` or `eval`. Call your own script instead.
- `MASS_OPERATION_BUFFER_DELAY` is ignored with a warning. Remove it.
- `PYTHON_DOTENV_DISABLED` on a native install now skips only the `.env` beside the virtual environment. 10.0 still reads the `.env` in the current directory. 9.x skipped both.
- A `.env` inside a container. A container no longer reads `/app/.env`. Pass the file with `env_file` in Compose or `--env-file` in `docker run`.
- [Secrets in diagnostics](troubleshooting.md#secrets-in-diagnostics). `config show` can expose credentials in webhook templates and shell commands. Remove them from any output you share. Also check URL settings for keys in the path or query before you share the output.

### Commands and containers that changed in 10.0 { #commands-100 }

- `list-chats` has a new first column, `Account`, and its last line counts account-chat pairs. `stats` and `status` have new names for some lines. A script should read `status --json`.
- `fill-gaps`, `reclassify-round-videos` and `backfill-details` with `-c` stop with `Chat not found.` and exit code 1 when the archive does not hold the chat.
- A login needs a terminal. The two-step login of `scripts/auth_noninteractive.py` is gone, and so is its `TELEGRAM_PHONE_CODE_HASH`. Run `auth` or `auth --qr` in a terminal, or sign in with the 9.x image before you upgrade.
- `docker compose exec` no longer signs in with `python -m telegram_archive auth` or `python -m telegram_archive.setup_auth`. Stop the backup and use `docker compose run --rm telegram-backup auth`.
- `/app/scripts/entrypoint.sh` is gone. Remove an `entrypoint` that names it.
- The viewer container can show `starting` for up to 10 minutes before Docker calls it unhealthy. In 9.x it was 30 seconds.
- When `EXCLUDE_DELETE_EXISTING=true` deletes an excluded chat, its avatar stays while another account has the chat or a stored message comes from that person. 9.x deleted the avatar.

### Unraid { #unraid-100 }

Unraid keeps the saved template of each installed container, so the new Community Applications templates (pinned to `:9`) only change new installs. An existing install keeps its own tag. `:latest` is now 10.x, so the next update of a container on `:latest` installs 10.x. Set one of these tags to choose the moment yourself.

- To stay on 9.x: open **Docker**, click the container, choose **Edit**, and set **Repository** to `drumsergio/telegram-archive:9` for the archiver and `drumsergio/telegram-archive-viewer:9` for every viewer.
- To move to 10.0: set both to `:10` the same way, after you follow the steps below.

### Check for blockers { #blockers-100 }

Stay on the 9.x release you ran before (9.14.2 or later) when one of the following applies.

- An account needs a new login and its owner is unavailable.
- The archive connects through a FakeTLS proxy.
- A script depends on a Python interpreter, a Python import or a custom Uvicorn invocation inside an image.
- A workflow you depend on fails or stays unchecked in the rehearsal.

### Upgrade in place { #moving-to-rust }

Start on [the 9.x release you ran before (9.14.2 or later)](#python-releases-before-100). Until you are ready, pin both images to `:9` before updating. For the stock installation, keep the same Compose project, `./data` and `.env`. Usually only the two image tags change. Step 3 lists the settings that can stop startup or change what is captured.

If you start your project with `--env-file`, `-f` or `-p`, first set `COMPOSE_ENV_FILES`, `COMPOSE_FILE` or `COMPOSE_PROJECT_NAME` in your shell, as in the [rollback steps](#rollback-100). Keep them set until the upgrade is complete, so every command below uses the same project.

- **Your own Compose file:** change only the two image tags, and keep your settings and folders. Take the login folder out of the viewer's mount, as [step 3](#settings-100) shows. A custom `command`, `entrypoint` or `VIEWER_HOST` can stop a container, so read the list in step 3 first.
- **A reverse proxy on the same machine as the viewer:** set `TRUST_PROXY_HEADERS=true` on the viewer, and make sure that the proxy overwrites `X-Forwarded-For`. Without the setting, all visitors share the proxy's address in the login limit and the audit log. The 9.x viewer trusted a proxy on `127.0.0.1` by default. 10.0 ignores `FORWARDED_ALLOW_IPS`, and a container that still starts with the `uvicorn` command stops when it is set. See [Exposing the viewer safely](../viewer/exposing.md#cookies-and-client-ips).

#### 1. Stop 9.x and verify a backup { #record-100 }

**Stop 9.x by hand.** 9.14.2 and older take no session lock, so 10.0 cannot detect them. 9.15.0 and later 9.x releases take `.tg-archive.lock` in the session folder while they run. 10.0 takes the same lock only while it imports a 9.x login, so the import stops while one of them runs. After the import, 10.0 cannot detect a 9.x that starts. Two 10.0 processes that start together on one session folder queue on `.tg-archive.import.lock` beside it: the second logs the wait once and waits until the first has imported, then uses that import. Never run 9.x on the original and 10.0 on a copy at the same time, because Telegram can invalidate the shared login.

On Unix, mode `0700` for each native store directory and `0600` for its files are recommended. Version 10.0 sets these modes on creation. It also checks existing SQLite WAL, shared-memory and journal files. One log line lists each path it tightened and the old and new modes. If the store belongs to another user or the mount ignores chmod, it continues and logs this warning once per store, with `{path}` replaced by the store path. `Session store {path} holds the Telegram login key. Use chmod 700 on the directory and chmod 600 on its files, or mount exFAT/NTFS-3g with dmask=0077,fmask=0177 or SMB/CIFS with dir_mode=0700,file_mode=0600.` On an SMB/CIFS share, add `nobrl` to the mount options too, unless you know that file locks work there. Without working locks 10.0 cannot open the store. The error then names the store, the cause and this mount option.

While it runs, 10.0 locks its own session store in the folder `SESSION_DIR/<name>/`, where the name is `SESSION_NAME` without a `.session` ending. If the file system cannot lock files, 10.0 prints a warning and runs without the lock. Then nothing stops a second client, so make sure only one runs.

**Run exactly one 10.0 installation per archive.** Never point a second 10.0 backup, such as a rehearsal copy, at the same database or session folder. A [second viewer](../viewer/access.md#a-second-viewer) on the same archive works, but a viewer start then clears the stored push subscriptions. Browsers subscribe again when the app is opened.

1. Record your image tags, mounts, permissions, restart policies, sync positions and sample search results. Record the 9.x archive's schema revision, status and counts. The `run --rm --no-deps` form works whether the 9.x backup is running, stopped or crash-looping:

    ```bash
    docker compose run --rm --no-deps telegram-backup alembic current
    docker compose run --rm --no-deps telegram-backup python -m telegram_archive status --json
    docker compose run --rm --no-deps telegram-backup python -m telegram_archive stats
    ```

2. Disable scheduled jobs and restarts. Stop every viewer, listener and writer. Leave PostgreSQL running for the dump.
3. [Take a backup](backup-and-restore.md#take-a-backup) in a private, empty location. Include `./data/backups`, the entire `./data/session` folder (`.session`, `.session.authenticated` and `.session.bak`), `.env`, `telegram.env` if present, secret files and `docker-compose.yml`. Include separate mounts. Copy SQLite with its sidecars or dump PostgreSQL. Keep applications stopped.
4. Verify the saved files, media links and database against your record. Test the restore in isolation. Keep this snapshot untouched.

#### 2. Choose where to run 10.0 { #copy-100 }

For an in-place upgrade, stay in the original directory and continue to step 3.

##### Optional rehearsal in a separate project { #rehearse-100 }

The [synthetic rehearsal](https://github.com/GeiserX/Archive-TG/blob/main/rust/docker/REHEARSAL.md) needs no Telegram account. To test your own archive, use a new, empty directory and a distinct Compose project name. After the backup and dump, run these commands in the old project. Stopped containers keep the fixed names that the new project needs. `down` frees them and keeps the named volumes. Never add `-v`.

```bash
docker compose down
mkdir ../telegram-archive-10
sudo install -d -m 700 -o 1000 -g 1000 ../telegram-archive-10/data
sudo cp -a data/backups ../telegram-archive-10/data/backups
sudo cp -a data/session ../telegram-archive-10/data/session
cd ../telegram-archive-10
```

If you set `COMPOSE_ENV_FILES`, `COMPOSE_FILE` or `COMPOSE_PROJECT_NAME`, they still select the original project. Change them now to the files and the name of the new project, before you run another `docker compose` command. Change them back when you return to the original directory.

Keep the original stopped for the entire rehearsal. Use the same Compose file you will use for the real upgrade. Make private copies of the settings and secrets here. Check `COMPOSE_PROJECT_NAME`, absolute mounts, custom database paths and `SESSION_DIR`. Copy any external files separately. Keep every path and volume independent of the original. For SQLite, check that the database and its sidecars are in the copy.

For bundled PostgreSQL, [enable the service and volume](../configuration/database.md#postgresql-with-the-stock-compose-file) without starting the applications. Clear any `DATABASE_URL` override. Set `DB_TYPE=postgresql`, `POSTGRES_DB=telegram_backup` and the database credentials in `.env`. Compose defaults to `postgres` for `POSTGRES_HOST`. Remove any override that points to the original server. The new project has its own `telegram-network` and empty `postgres_data` volume. Restore the verified dump there before migration. Adjust the role, database and dump path if needed. If the restore stops on a missing role, create it with `CREATE ROLE name NOLOGIN`. The failed restore has already created some tables, so recreate the empty rehearsal database before you run the restore again. You can also take the dump with `pg_dump --no-owner --no-privileges` and restore it into the empty database.

```bash
docker compose up -d --wait postgres
docker compose exec -T postgres psql -v ON_ERROR_STOP=1 -U telegram -d telegram_backup < /path/to/backup/telegram_backup.sql
# Only after a failed restore, in this rehearsal copy: recreate the empty database, then run the restore again.
# docker compose exec -T postgres psql -v ON_ERROR_STOP=1 -U telegram -d postgres -c 'DROP DATABASE telegram_backup' -c 'CREATE DATABASE telegram_backup'
docker compose exec -T postgres psql -U telegram -d telegram_backup -c "SELECT current_database(), current_schema(), current_setting('search_path');"
```

Stop if the restore fails or the inventory differs. Rehearse steps 3 through 6 here. Then run `docker compose down` here before returning to the original directory. To upgrade there, restart only the bundled database with `docker compose up -d --wait postgres` if needed and repeat steps 3 through 6. To resume the untouched 9.x installation instead, run `docker compose up -d` there.

#### 3. Change both image tags { #settings-100 }

Set `drumsergio/telegram-archive:10.0.1` and `drumsergio/telegram-archive-viewer:10.0.1`. Upgrade all viewers together. Check that UID 1000 can write the database directory and the private session folder. Keep session files out of viewer mounts. Review any custom viewer mounts before starting a container. On Unraid, change **Repository** in each container's **Edit** form, as [Unraid](#unraid-100) shows.

```bash
docker compose pull telegram-backup telegram-viewer
docker compose run --rm --no-deps telegram-backup config migrate
```

`config migrate` previews settings in a private terminal and leaves files unchanged. If you adopt the new Compose file, put `SESSION_NAME`, shared settings and viewer settings in `.env`. If you set a custom `SESSION_NAME` in `telegram.env`, move that line to `.env` before running `config migrate` or starting the backup. Otherwise Compose overrides it with `telegram_backup`, so the preview cannot recover the old name and the backup looks for the wrong login. Put Telegram credentials in `telegram.env`. The new file still takes `TELEGRAM_API_ID`, `TELEGRAM_API_HASH`, `TELEGRAM_PHONE` and the `TELEGRAM_PROXY_*` values from your shell or a stack UI, but now a value in `.env` or `telegram.env` wins, and the start names each setting that differs. Your shell cannot change `EXCLUDE_DELETE_EXISTING`, as in 9.x. It comes only from `.env` or `telegram.env`. Mount any `NAME_FILE` secrets read-only in the services that need them and unset the matching `NAME`.

| Old name | Use in 10.x |
| --- | --- |
| `INCLUDE_CHAT_IDS` | `GLOBAL_INCLUDE_CHAT_IDS` |
| `EXCLUDE_CHAT_IDS` | `GLOBAL_EXCLUDE_CHAT_IDS` |
| `INCLUDE_FOLDER_IDS` | `GLOBAL_INCLUDE_FOLDER_IDS` |
| `DATABASE_PATH` | `DB_PATH` with the complete SQLite filename |
| `DATABASE_DIR` | `DB_PATH` with `/telegram_backup.db` appended to the directory |

- Keep only one name per setting. A non-empty global filter wins over its old alias. For SQLite the old order is `DATABASE_PATH`, `DATABASE_DIR` and then `DB_PATH`. An explicit `DATABASE_URL` takes precedence over the other database settings. Check both services select the intended archive. The new Compose file does not pass `DATABASE_PATH` or `DATABASE_DIR` to the viewer. For bundled PostgreSQL, keep the Compose default `POSTGRES_HOST=postgres`.
- **If you added `DATABASE_PATH` or `DATABASE_DIR` to both services by hand,** as the 9.x Docker page said, set `DB_PATH` in `.env` to the old `DATABASE_PATH`, or to the old `DATABASE_DIR` with `/telegram_backup.db` appended, and remove the old setting. Do this before you take the new Compose file. If you forget, the backup keeps using your archive, but the viewer opens `/data/backups/telegram_backup.db` instead and shows an empty or old archive. A viewer that starts on the wrong file only logs a warning and goes on. In the same start it can change the viewer sessions and delete the push subscriptions in that file.

    Check the paths before you start any viewer. Run `config show --all` for both services, as in [step 4](#check-the-copy), and compare `DB_PATH`. Then run `config check` for both. If the default file does not exist, the viewer check shows `Viewer SQLite file not found. Check the backup database location and the archive mount.` Before the first `migrate` or backup, it can only say `The backup database location could not be verified.` After `migrate` in step 4, run it again. If it still cannot verify the location, rely on your comparison of the two `DB_PATH` values. If the two services use different files, it shows:

    ```text
    warning: Viewer and backup database locations or revisions differ. Check DATABASE_URL, DB_TYPE and the archive mount.
    ```

    Then set `DB_PATH` as above, remove the older name and repeat the check before you start the viewer.

- Review the [settings that changed in 10.0](#settings-that-changed-in-100).
- Replace an ambiguous `ALLOW_ANONYMOUS_VIEWER=1` with an explicit `false` to keep access restricted. Choose `true` only if you intend public read access.
- Leave `command` and `entrypoint` unset in the 10.0 Compose file. The standard 9.x Python and Uvicorn commands still translate with a notice. Replace custom scripts with native commands. The backup sends SQLite updates to `telegram-viewer:8000` by default. If you set a custom destination, keep `VIEWER_HOST` and `VIEWER_PORT` in the project’s `.env`. The backup always sends these updates, with the push secret, over plain `http://`. When the backup and the viewer run on different hosts, keep that path on a private network or inside an encrypted tunnel, such as a VPN. The viewer listens on `0.0.0.0:8000` inside its container. Publish only the address you intend to expose.
- Both services need the archive under `/data/backups`. Mount any separate database and media directories at the same paths in both containers. For example, if `BACKUP_PATH=/data` and the database lives under `/data/backups`, also mount `./data/media:/data/media` in the viewer. Give UID 1000 write access to the database directory, and keep `/tmp` writable. With PostgreSQL, the viewer can read a read-only media mount.
- To limit viewer access in an older Compose file, replace the viewer’s `./data:/data` mount with `./data/backups:/data/backups`. Then remove the old viewer container before you start the new one. Otherwise Compose carries the old `/data` mount over, and the new viewer still sees your Telegram logins. Your files stay in place. Never add `-v`.

    ```bash
    docker compose rm -sf telegram-viewer
    ```

    `docker compose down`, also without `-v`, works too. It also stops a bundled PostgreSQL, so start that again before step 4 with `docker compose up -d --wait postgres`. If you run more than one viewer, remove each of them. [Step 4](#check-the-copy) shows how to check the result.

- Both services run as UID 1000. Keep private account storage exclusive to the backup. Check account names before startup.

The `--for 9` check tells you whether your settings still work for a rollback.

```bash
docker compose run --rm --no-deps telegram-backup config check --for 9
docker compose run --rm --no-deps telegram-viewer config check
```

Fix every error, and run the same check again. Until you finish steps 4 to 6, do not run `docker compose up -d` without a service name, because it starts both services together. Review all warnings, including settings absent from 9.x. `config show --all` identifies the source of each setting. The viewer may have no database identity to compare until the backup has opened the archive. Run the viewer check again after migration and investigate any mismatch before starting it. With PostgreSQL, this check compares the settings with those of the last backup. It does not connect to the server, so it cannot check the password or the schema. When they match, it shows a notice. It reports a mismatch when the host, port, database or revision differs. The viewer compares the schema when it starts.

#### 4. Check the database { #check-the-copy }

1. Check both services before migration. Compare `DB_PATH`, `DATABASE_URL` or the PostgreSQL server and database with the intended archive. For PostgreSQL, also check the schema and search path with the `psql` query below. A wrong path can create an empty database that passes health checks.

    ```bash
    docker compose run --rm --no-deps telegram-backup config show --all
    docker compose run --rm --no-deps telegram-viewer config show --all
    docker compose exec -T postgres psql -U telegram -d telegram_backup -c "SELECT current_database(), current_schema(), current_setting('search_path');"
    ```

2. Run `docker compose run --rm telegram-backup migrate --status`. For a 9.14.2 or later 9.x archive it must print `044 (head)`. On SQLite and PostgreSQL, only the revision goes to stdout. Pending change-feed indexes are listed on stderr and do not change the exit code. A PostgreSQL index stays pending until the build is valid. With exclusive access, run `docker compose run --rm telegram-backup migrate` twice. After each pass, compare `docker compose run --rm telegram-backup status --json` and `docker compose run --rm telegram-backup stats` with your record. Stop on an unknown revision, a migration error or an unexpected difference. Never edit the schema stamp to proceed.
3. Run `docker compose run --rm telegram-backup check-media` without `--repair`. Investigate missing files and broken links.
4. Run `docker compose run --rm --no-deps telegram-viewer config check` again. Do not start the viewer if it says that the database locations differ. Then start only the viewer with `docker compose up -d telegram-viewer` and check that it cannot see the Telegram logins:

    ```bash
    docker compose exec telegram-viewer ls -d /data/session
    ```

    The answer must be `No such file or directory`. If it prints `/data/session`, stop the viewer and go back to the viewer mount in [step 3](#settings-100). Then check search, edit history, playback, restricted accounts, private chats, shared chats and denied downloads. Stop the viewer before you go on.

#### 5. Check each account { #authorize-100 }

Skip `auth` for existing logins. The first `backup` or `schedule` imports each `<SESSION_NAME>.session` from `SESSION_DIR` automatically. For a custom location, see [importing a login](../getting-started/telegram-login.md#rust-login).

Check `SESSION_NAME` before starting. An empty value, a trailing slash, or a final component of `.` or `..` stops startup. If 9.x ran with an empty `SESSION_NAME`, its login is in `SESSION_DIR/.session`. With 9.x stopped, rename each file that starts with `.session` so that it starts with `telegram_backup.session`. Keep the suffixes on `.session-wal`, `.session.authenticated` and `.session.bak`. Then leave `SESSION_NAME` unset.

An empty `TG_ACCOUNT_<N>_SESSION_NAME` counts as not set. Account 1 then uses `SESSION_NAME`, and the others use `telegram_backup_account<N>`. A trailing slash, `.` or `..`, the name of a lock file or the name of another account's login stops startup.

If the imported login belongs to a different phone number, 10.0 refuses to resume. It removes only the store it just created. Check the configured account before restarting. The next start tries the import again.

For an account without a usable login, configure only that account with an unused session name. Run `docker compose run --rm telegram-backup auth` privately. Choose `--qr` before starting if needed. After an interrupted login, keep completed stores and retry only the affected account with another unused name. Restore the full account list with the working names before capture.

#### 6. Start capture { #start-capture-100 }

Review the cleanup settings first. Both `backup` and `schedule` can reorganize shared media.

Run `docker compose run --rm telegram-backup backup` once. For an archive started before v4.0.5, use the following command instead. It restores files from older folders and downloads missing or damaged files again.

```bash
docker compose run --rm -e VERIFY_MEDIA=true telegram-backup backup
```

Do not leave `VERIFY_MEDIA` on in `.env`. It checks every file on every run.

Check that each Telegram identity maps to its existing archive account, even if labels or account positions changed. Stop on an unexpected account, lost grants, missing history or an unexplained change of sync position. Review unresolved items and download failures. Check the integrations you depend on, including login providers, live updates, transcription, notifications, webhooks and exports.

Then start the backup and wait for its startup migration to finish before you start the viewer. The first start after the upgrade can take several minutes on a large archive while it builds indexes (if they were not already built during the earlier explicit `migrate` step). SQLite prints `Building index <name> on <table>. This can take several minutes on large archives. Do not stop it.` for tables with at least 10,000 rows on an existing archive. PostgreSQL prints it before a concurrent build. Both print `Built index` after each build on an existing archive; a brand-new empty SQLite archive prints neither line. On SQLite, a stopped migration rolls back and the next start builds the indexes again. On PostgreSQL, the schema migration commits first and then builds `ix_media_transcripts_event_at` on `media_transcripts` concurrently. If that build is interrupted, it can leave an invalid index. The next `migrate` drops it and builds it again. The container is healthy while the migration works, so `--wait` can return before the migration ends. If the log check below finds neither line yet, follow the log with `docker compose logs -f telegram-backup` until both appear.

```bash
docker compose up -d --wait telegram-backup
docker compose logs telegram-backup | grep -E 'Database schema is up to date|Capture mode'
```

Starting both services together is not safe during the upgrade, whichever service reaches the database first. If the viewer reaches a SQLite database first, `docker compose up -d --wait` returns at once and the viewer looks healthy, but writes such as logins can hang up to `DATABASE_TIMEOUT` or fail until the migration ends. A `VIEWER_USERNAME` login made in that time may not be saved. It then works for about a minute, or until the database answers again if that takes longer. After that you sign in again. You do not need to restart the viewer. Other viewer accounts get an error (503) until the database answers. With PostgreSQL, a login with a password or a share link waits at most 5 seconds while the database cannot be reached. When PostgreSQL can be reached but is slow or busy, the login waits up to 30 seconds for it. With SQLite, a login still waits up to `DATABASE_TIMEOUT` while another program locks the database. If the backup takes the database first, when a viewer startup operation is still running after 15 seconds, the viewer logs `Viewer startup pending (15s elapsed, database operation in progress)` and updates the elapsed time every 15 seconds. Shorter operations can finish silently. Once the database reports contention (for SQLite, when `DATABASE_TIMEOUT` expires), the viewer logs `Waiting for the backup to finish the database migration…` with the elapsed time and the database error code. It retries automatically. The viewer's health check gives `docker compose up -d --wait` up to 10 minutes to wait for the first migration before failures count. Larger archives can take longer. Compose can then report the viewer unhealthy and exit with status 1. Both autoheal tools and Kubernetes liveness probes can also restart the viewer while it is still waiting. Start the backup first to avoid this. The viewer starts serving automatically once its checks finish.

Start the viewer only after both `Database schema is up to date.` and `Capture mode` appear in the log. With `LOG_LEVEL=WARNING` or higher, `Capture mode` does not appear, so wait only for `Database schema is up to date.`

```bash
docker compose up -d telegram-viewer
```

Confirm that the next scheduled backup succeeds for every account. The heartbeat only shows that the scheduler runs.

### Roll back to 9.x { #rollback-100 }

If you start your project with `--env-file`, `-f` or `-p`, set the matching variables before the first command, with the values of the project you roll back. Keep them set in the same shell until the rollback is complete. Without them, `docker compose` and the rollback script can stop, restore or change another project.

```sh
export COMPOSE_ENV_FILES=other.env        # for --env-file
export COMPOSE_FILE=docker-compose.yml    # for -f; separate several files with a colon
export COMPOSE_PROJECT_NAME=archive       # for -p
```

Disable restarts and stop all jobs and viewers. Run `docker compose down` in the 10.0 project without `-v`. Preserve any newer writes separately. Restore the 9.x Compose file you saved, with its 9.x image tags (9.14.2 or later), together with your settings, mounts and private Telethon files. Do not put 9.x tags in the 10.0 Compose file: 9.x cannot read the login that this file takes from your shell or stack UI. If you never replaced your Compose file, change only the two tags back. Restrict the viewer mount to `./data/backups:/data/backups` and any separate database and media paths. Set `SESSION_DIR: /tmp/session` in the viewer only and keep its `/tmp` tmpfs. Keep revoked credentials disabled. Choose one database path.

Check the Telegram login before you start 9.x:

- The 9.x Compose file does not read `telegram.env`. If you moved the login or other settings there, put them back in `.env`.
- This applies only if you took the new Compose file. In the 9.x file, a value in your shell or stack UI wins over `.env`. In the 10.0 file, `.env` wins. If the two differ, 9.x uses another login than 10.0 did, so remove the wrong one. If you changed only the image tags, keep your settings as they are.

- **Untouched snapshot.** [Restore the matching media and database](backup-and-restore.md#restore) with all writers stopped. For SQLite, remove the 10.0 `-wal` and `-shm` files before replacing the `.db` and its saved sidecars. For PostgreSQL, recreate the database with `pg_trgm` and restore with `psql -v ON_ERROR_STOP=1`. An untouched original after a separate rehearsal needs no restore. The snapshot includes viewer sessions valid when you took it. If access is unchanged, start the old project with `docker compose up -d`. If access has changed, keep the viewer stopped and follow the revocation procedure below. For bundled PostgreSQL, run `docker compose up -d --wait postgres` first.
- **Keep a revision 044 database written by 10.0.** Rolling back signs everyone out of the viewer. Never start a 9.x viewer directly on this database. For bundled PostgreSQL, start only the database with `docker compose up -d --wait postgres` first.

#### Revoke viewer logins

Pin the restored viewer image to the exact 9.x release you ran before, 9.14.2 or later, for example `9.16.2` or `v9.16.2`. The script refuses an older release and a tag that can move, such as `9`, `9.16` or `latest`. A digest after the tag is fine, for example `9.16.2@sha256:<digest>`. A digest without such a tag is refused. In the restored project directory, download both helpers into the same folder. Stop if either download fails.

```sh
mkdir -p ../ta-rollback
curl -fsSLo ../ta-rollback/rollback-viewer.sh https://raw.githubusercontent.com/GeiserX/Archive-TG/v10.0.1/scripts/rollback-viewer.sh
curl -fsSLo ../ta-rollback/prepare_viewer_rollback.py https://raw.githubusercontent.com/GeiserX/Archive-TG/v10.0.1/scripts/prepare_viewer_rollback.py
```

The script needs `python3` on the host to read the viewer image from the Compose configuration. If you renamed either Compose service, append `--viewer-service NAME` or `--backup-service NAME` to the command below. The defaults are `telegram-viewer` and `telegram-backup`.

```sh
sh ../ta-rollback/rollback-viewer.sh --revoke-all
```

The script first prints the Compose project and the database of the restored viewer. It never prints a user name or a password. If your `DATABASE_URL` has an unusual form, it says only that the database comes from `DATABASE_URL`. Compare both with the archive you are rolling back. The same path can exist in two projects, so check the project name too. In a terminal, type `yes` to go on. Any other answer changes nothing. Without a terminal, for example in a script or a scheduled job, `--revoke-all` asks nothing and goes on.

The script then revokes viewer logins, checks the session table is empty and starts only the selected viewer. Share links and messages stay intact. If the check fails, leave both applications stopped. Start any extra 9.x viewers (the 9.14.2 or later release you ran before) only after it succeeds.

For a native rollback, run `python ../ta-rollback/prepare_viewer_rollback.py --revoke-all` in the restored project folder, with the restored 9.x Python environment active, before you start the viewer. The helper reads the same `.env` file as the 9.x viewer. A setting that is already set in the shell wins over `.env`, as in 9.x. This command works in bash, cmd.exe and PowerShell. A native rollback needs only `prepare_viewer_rollback.py`. On Windows, download it with one of these blocks instead of the `sh` block above. In cmd.exe:

```bat
if not exist ..\ta-rollback mkdir ..\ta-rollback
curl.exe -fsSLo ..\ta-rollback\prepare_viewer_rollback.py https://raw.githubusercontent.com/GeiserX/Archive-TG/v10.0.1/scripts/prepare_viewer_rollback.py
```

In PowerShell:

```powershell
New-Item -ItemType Directory -Force ..\ta-rollback | Out-Null
curl.exe -fsSLo ..\ta-rollback\prepare_viewer_rollback.py https://raw.githubusercontent.com/GeiserX/Archive-TG/v10.0.1/scripts/prepare_viewer_rollback.py
```

Type `curl.exe`, not `curl`: in Windows PowerShell 5.1, `curl` is another name for `Invoke-WebRequest`. Windows 10 version 1803 and later include `curl.exe`.

Check account access, history, search, media and sync positions. If you used the script, resume capture with `docker compose up -d telegram-backup`. Confirm the next backup for each account.

To return to 10.0 later, stop 9.x first, as in [step 1](#record-100). Returning to 10.0 always clears every stored push subscription on the first viewer start, including subscriptions added by 9.x. Browsers subscribe again the next time they open the viewer.

## The routine upgrade

1. Read the [changelog](https://github.com/GeiserX/Archive-TG/blob/main/docs/CHANGELOG.md) for every release between yours and the new one. Check the table of [releases that need action](#releases-that-need-action) below.
2. Take a backup of the archive. See [Backing up the archive](backup-and-restore.md).
3. Move the pin of both images to the same new version. Edit both `image:` lines and keep your [mounts and settings](../getting-started/docker.md#rust-services).

    ```yaml
    services:
      telegram-backup:
        image: drumsergio/telegram-archive:10.0.1
      telegram-viewer:
        image: drumsergio/telegram-archive-viewer:10.0.1
    ```

4. Pull the images. Start the backup and wait for its startup migration to finish. Then start the viewer.

    ```bash
    docker compose pull
    docker compose up -d --wait telegram-backup
    docker compose logs telegram-backup | grep -E 'Database schema is up to date|Capture mode'
    ```

    Start the viewer only after both `Database schema is up to date.` and `Capture mode` appear in the log. With `LOG_LEVEL=WARNING` or higher, `Capture mode` does not appear, so wait only for `Database schema is up to date.` The container is healthy while a long migration works, so `--wait` can return before it ends. Until both lines appear, follow the log with `docker compose logs -f telegram-backup`.

    ```bash
    docker compose up -d telegram-viewer
    ```

5. Reload any viewer tab that was open during the upgrade.

`docker compose pull` on its own only pulls the tag you already pinned. Moving the pin is the upgrade.

The backup image migrates the database before its default `schedule` and before most other commands. The viewer never migrates.

Migrations only go forward. You cannot downgrade to an older release. To go back, restore the backup you took in step 2 and pin the old version again.

### Python releases before 10.0 { #python-releases-before-100 }

Within 9.x, use the Compose file from the intended Python release (for the last 9.x release, see the [9.16.2 README](https://github.com/GeiserX/Telegram-Archive/blob/v9.16.2/README.md), [9.16.2 Compose file](https://github.com/GeiserX/Telegram-Archive/blob/v9.16.2/docker-compose.yml) and [9.16.2 docs](https://github.com/GeiserX/Telegram-Archive/tree/v9.16.2/docs)) or edit both `image:` lines yourself. Before you replace the file, [check custom mounts](../getting-started/docker.md#shared-settings), including any database directory outside `/data/backups`.

Pin both images to your own 9.x tag (9.14.2 or later, `9.16.2` in this example):

```yaml
services:
  telegram-backup:
    image: drumsergio/telegram-archive:9.16.2
  telegram-viewer:
    image: drumsergio/telegram-archive-viewer:9.16.2
```

Pull and recreate both containers with `docker compose pull && docker compose up -d`. The Python backup container migrates the database each time it starts. The Python viewer never migrates, so it can return errors while the backup migrates. Check the schema revision after the start.

```bash
docker compose exec telegram-backup alembic current
```

## Image tags

| Tag | What it is |
|-----|------------|
| `10.0.1` | A release. The backup and viewer images publish release tags for `linux/amd64` and `linux/arm64`. |
| `10` | The latest stable 10.x release. 10.x is the current supported release line: every fix lands there. |
| `10.0` | The latest stable 10.0.x release. |
| `9` | The latest stable 9.x release. 9.x is the Python maintenance and rollback line for people who are moving from 9.x. It gets critical and security fixes only, and no new features. We have not set an end date and promise none. For a rollback, use the exact release you recorded. |
| `edge` | A test build from the main branch. |
| `latest` | The latest stable 10.x release. Use `9` to stay on 9.x. Candidates and manual rebuilds leave this tag unchanged. |
| `dev` | A manually published test image for `linux/amd64` only. |

## Upgrading a pip install

Use a clean virtual environment and keep the 9.x environment for rollback. Run `python -m pip install "telegram-archive==10.0.1"` and check `archive-tg --version`. A missing wheel for your platform should stop this installation. An unpinned install may select an older compatible release.

Follow [the backup and verification steps](#moving-to-rust) using the native commands. Pass `--env-file PATH` before the command if the settings live outside the working directory. Run `archive-tg migrate` before starting `archive-tg viewer`. See [Install from PyPI](../getting-started/pip.md).

The native wheel also installs the `telegram-archive` alias through 10.x. To upgrade 9.x in place, run `python -m pip install -U "telegram-archive<11"` and verify that `telegram-archive --version` reports 10.x.

The PyPI package `archive-tg` has no files of its own. It installs the same version of `telegram-archive`, also over an existing 9.x install. If you installed `archive-tg`, upgrade it by that name: `python -m pip install -U archive-tg` moves both packages.

## The module rename { #module-rename }

In 8.17.0 the code moved from the `src` package to `telegram_archive`.

- Both images keep a `src` alias. `python -m src ...` and `uvicorn src.web.main:app` keep working and run the same code. They print a one-line deprecation note on stderr.
- Images up to and including 8.16.1 only know `src`. On those, use `python -m src`.
- The PyPI package has no `src`. Use `telegram-archive` or `python -m telegram_archive`.
- The wallpaper mount path is now `/app/telegram_archive/web/static/<file>`. The old path, `/app/src/web/static/<file>`, still works.
- From a 9.x checkout of the repository, run Alembic with `alembic -c telegram_archive/alembic.ini`. 10.x has no Alembic files: use `archive-tg migrate`. Inside the backup container, `alembic current` and `alembic upgrade head` still work.

The stock `docker-compose.yml`, `init_auth.sh` and `init_auth.bat` use the new name.

## Releases that need action { #releases-that-need-action }

Every release needs the routine upgrade. A move from 9.x to any 10.0.x release has its own steps: follow [Upgrading to 10.0](#upgrading-to-100). This table lists the extra steps, newest release first.

| Release | What to do |
|---------|------------|
| 10.0.1 | From 10.0.0, follow the routine upgrade. No database migration is needed. From 9.x, follow [Upgrading to 10.0](#upgrading-to-100). |
| 10.0.0 | Back up 9.x before upgrading in place. Check each account and review the settings. Follow [Upgrading to 10.0](#upgrading-to-100). |
| 9.16.2 | Follow the routine upgrade. No database migration is needed. A chat that had stopped catches up on the next backup. |
| 9.16.1 | Follow the routine upgrade. No database migration is needed. |
| 9.16.0 | Follow the routine upgrade. No database migration is needed. The default event webhook body has one new number, `is_outgoing`. A receiver that rejects unknown fields needs to accept it, or set `EVENT_WEBHOOK_BODY_TEMPLATE`. |
| 9.15.1 | Follow the routine upgrade. No database migration is needed. |
| 9.15.0 | Follow the routine upgrade. No database migration is needed. A second process that uses the same session folder now stops at start, so a standalone listener can no longer run next to `schedule`. Stop the other process first. |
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
