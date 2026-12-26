# Run with Docker

The stock Compose project starts the scheduler and the viewer. If you already have an archive, follow [Upgrading to 10.0](../operations/upgrading.md#upgrading-to-100) before starting these services.

## Rust images

Both images contain the same executable under both `archive-tg` and `telegram-archive` through 10.x. The published tags work without a build. To build them locally from a clean release checkout, run the following at the repository root.

```bash
docker buildx build --load --target backup -t ta-backup:local .
docker buildx build --load --target viewer -t ta-viewer:local .
docker run --rm --network none ta-backup:local --help
```

### Rust services

| Service | Image | Default command |
| --- | --- | --- |
| `telegram-backup` | `drumsergio/telegram-archive:10.0.1` | `archive-tg schedule` |
| `telegram-viewer` | `drumsergio/telegram-archive-viewer:10.0.1` | `archive-tg viewer` |

The images run as UID 1000. The backup checks its heartbeat, and the viewer checks the response from `/api/health`. A healthy process can still be pointed at the wrong archive, so check the accounts and chat counts after setup.

## Before you start

Install Docker with Compose 2.24 or later. The stock file uses optional `env_file` entries. Use a directory dedicated to the new project and protect your local settings.

### Disk space

Nothing in the archive deletes data on its own, so the data directory only grows. Plan for:

- Media takes the most space: every photo, video, voice note, sticker and document from every chat you back up, up to `MAX_MEDIA_SIZE_MB`. The default limit is 100 MB. With the default `DEDUPLICATE_MEDIA=true`, a file shared by several chats of one account is stored once.
- The database grows with every message. The archive keeps the earlier text of every edited message. It also keeps the messages that are deleted in Telegram later. With `LISTEN_DELETIONS=true` and the real-time listener running, the default `DELETION_MODE=soft` marks them as deleted. `DELETION_MODE=hard` removes them instead.
- Thumbnails in `media/.thumbs` are a cache. You can delete them, and the viewer rebuilds them.
- An import copies the export's media into the archive, so it needs that much free space again.
- The upgrade from 7.x needs free space of three times the database file plus its `-wal` file.

To limit growth, use `MAX_MEDIA_SIZE_MB`, `DOWNLOAD_MEDIA_TYPES`, `DOWNLOAD_DOCUMENT_MIME_TYPES`, `SKIP_MEDIA_CHAT_IDS` and the chat filters. Read [Media downloads](../configuration/media.md) before the first large run, because some of these skip files for good.

To see how much space you use, pick one:

- In the viewer, signed in with the master login, open the main menu, then Statistics or Archive status.
- Run `docker compose exec telegram-backup archive-tg stats`.
- Run `du -sh data/backups/media` on the host.

## Set it up

### 1. Get the files

Download the Compose file and examples from the matching release into an empty directory.

```bash
umask 077
release=https://raw.githubusercontent.com/GeiserX/Archive-TG/v10.0.1
curl -fsSLO "$release/docker-compose.yml"
curl -fsSL "$release/.env.example" -o .env
curl -fsSL "$release/telegram.env.example" -o telegram.env
```

### 2. Write your settings

In `telegram.env`, fill in your [Telegram application settings](telegram-login.md#credentials). In `.env` set `VIEWER_USERNAME` and `VIEWER_PASSWORD`. Keep both files private. Compose supplies only the viewer’s settings to the viewer container. The optional PostgreSQL service uses the Compose default `POSTGRES_HOST=postgres`. Leave database settings unset to use SQLite.

### 3. Create the data directory

```bash
sudo install -d -m 700 -o 1000 -g 1000 data data/backups data/session
```

For a new Linux install, prepare these directories before Compose creates the containers. Both services run as UID 1000. Only backup needs access to `data/session`. For an existing installation, preserve ownership and check [shared settings](#shared-settings) before changing mounts. `chmod 755` does not fix a `Permission denied` here. On Podman, add `--userns=keep-id:uid=1000,gid=1000` to your run commands instead. On macOS with Colima, use `mkdir -p data/backups data/session` as your own user. Colima shares the folder as that user.

Check the configuration after both bind directories exist. The viewer refuses to create a missing `data/backups`.

```bash
docker compose config --quiet
docker compose run --rm --no-deps telegram-backup config check
docker compose run --rm --no-deps telegram-viewer config check
```

Resolve errors before continuing. The viewer check compares its database settings with those of the last backup, so it cannot confirm them before the first backup. With PostgreSQL it does not connect to the server, and it shows a notice when the settings match.

### 4. Log in to Telegram

Skip this step for an existing 9.x login. The first backup imports it automatically. For a new login, choose phone or QR before you start. Append `--qr` to scan a code.

```bash
docker compose run --rm telegram-backup auth
```

The login code arrives in your Telegram app. `auth` stops at the first failure. Keep the completed stores. Retry the failed account alone with an unused session name. [Log in to each remaining account separately](telegram-login.md#create-a-login) before restoring the full list with the working names. See [The code never arrives](telegram-login.md#the-code-never-arrives). If the account has two-step verification, the command then asks for that password. It does not show the password as you type it. The session is saved under `data/session`. Treat that file like a password: it gives full access to your account. Everything else about login is in [Log in to Telegram](telegram-login.md).

### 5. Start both containers

```bash
docker compose up -d
```

`telegram-backup` migrates the database, runs a full backup straight away and starts the [real-time listener](../configuration/listener.md), which saves new messages as they arrive. After that it runs a full pass on `SCHEDULE`, once a day at 03:00 by default. The scheduler reads the cron expression in the container's local time. That is UTC, because the image sets no `TZ`. `telegram-viewer` serves the web viewer. Watch the first backup with `docker compose logs -f telegram-backup`.

### 6. Open the viewer

Open [http://127.0.0.1:8000](http://127.0.0.1:8000) on the Docker host and sign in with `VIEWER_USERNAME` and `VIEWER_PASSWORD`.

![The viewer's sign-in card, with a username field, a password field and a Sign in button](../images/screenshots/login.png)

The compose file publishes the viewer on 127.0.0.1 only. From another machine, use an SSH tunnel and open the same address locally:

```bash
ssh -L 8000:127.0.0.1:8000 you@server
```

For access without a tunnel, put a reverse proxy in front. See [Exposing the viewer safely](../viewer/exposing.md).

After the first backup the viewer shows your chats:

![The viewer's chat list after a backup, with folder tabs, private chats, groups, a forum and a channel](../images/screenshots/chat-list-desktop.png)

### Next

- [Your first backup](first-backup.md): what the first run does and how to follow it.
- [Choosing chats](../configuration/choosing-chats.md): back up only the chats you want.
- [Real-time listener](../configuration/listener.md): capture new messages, edits and deletions as they happen.

## What the stock compose file does

### The telegram-backup service

The backup reads `.env` followed by `telegram.env` and mounts `./data` at `/data`. It migrates the selected archive before running the scheduler. It sends SQLite live updates to `telegram-viewer:8000` on the project network.

### The telegram-viewer service

The viewer receives an explicit list of settings from the Compose project environment and mounts only `./data/backups`. The viewer listens on port 8000 inside the container. Compose publishes that port on the host’s loopback interface. The container checks the viewer with `check-viewer`.

### Shared settings

The containers use `BACKUP_PATH=/data/backups`. Both must resolve the same database. When changing a setting, recreate the containers with `docker compose up -d`. A restart alone keeps the previous environment. Use [the environment reference](../reference/environment-variables.md) to check the default and role of each name.

The backup reads all of `.env` and `telegram.env`. The viewer gets only the names in its own `environment:` block. The viewer can also use these settings, but a value in `.env` alone does not reach it:

- `DATABASE_TIMEOUT` and `DB_ECHO`
- `ENABLE_NOTIFICATIONS`
- `HEALTHCHECK_URL`
- `MAX_WS_CONNECTIONS` and `MAX_WS_SUBSCRIPTIONS_PER_CONNECTION`
- `MEDIA_MAX_DOWNLOAD_ATTEMPTS`
- `STATS_CALCULATION_HOUR`
- `THUMBNAIL_CACHE_DIR`

To use one, add a line to the block:

```yaml
services:
  telegram-viewer:
    environment:
      STATS_CALCULATION_HOUR: ${STATS_CALCULATION_HOUR:-3}
```

### Optional services

The three commented-out services are:

- A PostgreSQL server. See [SQLite and PostgreSQL](../configuration/database.md).
- An akou server for voice transcription. See [Voice transcription](../configuration/transcription.md).
- A second viewer limited to a few chats with `DISPLAY_CHAT_IDS`. See [Logins, viewer accounts and share links](../viewer/access.md).

Enabling PostgreSQL also means uncommenting the `volumes: postgres_data:` block at the end of the file. Leave the `secrets:` lines in both services commented, unless you also uncomment the `secrets:` block at the end. Without that block, Compose refuses the file.

??? example "The stock docker-compose.yml"

    ```yaml
    --8<-- "docker-compose.yml"
    ```

## One-off commands

Use the running backup container to check a revision or inspect the latest backup. The revision check leaves the database unchanged.

```bash
docker compose exec telegram-backup archive-tg migrate --status
docker compose exec telegram-backup archive-tg status --json
```

Before running a one-off maintenance operation that writes to the archive, stop the scheduled backup. See the [command reference](../reference/cli.md).

## Running without Compose

Create private, role-specific environment files using the examples. Include the shared settings in both services, and keep backup credentials out of the viewer file. The following example assumes the data directory is owned by UID 1000 and the viewer file already contains a login.

```bash
docker network create telegram-archive
docker run --rm --env-file .env --env-file telegram.env -v "$PWD/data:/data" \
  drumsergio/telegram-archive:10.0.1 migrate
docker run -d --name telegram-viewer --network telegram-archive \
  --env-file viewer.env -v "$PWD/data/backups:/data/backups" -p 127.0.0.1:8000:8000 \
  drumsergio/telegram-archive-viewer:10.0.1
docker run -d --name telegram-backup --network telegram-archive \
  --env-file .env --env-file telegram.env -v "$PWD/data:/data" \
  -e VIEWER_HOST=telegram-viewer -e VIEWER_PORT=8000 drumsergio/telegram-archive:10.0.1
```

For a new installation, complete [Telegram login](telegram-login.md) before starting the scheduler. Docker’s `--env-file` passes quote marks through literally. Use plain values without inline comments.

## Removing the install

```bash
docker compose down
```

This removes the containers and the network and keeps `./data`. With the optional PostgreSQL service, `docker compose down -v` also removes the `postgres_data` volume.

The Telegram login stays valid until you end it. In Telegram, open **Settings > Devices** and terminate the backup's session.

To remove the archive data, configuration files and downloaded images as well:

```bash
sudo rm -rf data
rm -f .env telegram.env
docker image rm drumsergio/telegram-archive:10.0.1 drumsergio/telegram-archive-viewer:10.0.1
```

`sudo` is needed on Linux because `./data` is owned by UID 1000 (the Colima setup in step 3 does not need `sudo`). `.env` and `telegram.env` hold the viewer password and Telegram API settings, so remove them if you are retiring the host.

To move the archive to another machine instead, copy `./data/backups`, `./data/session`, `.env`, `telegram.env` if present, secret files, `docker-compose.yml` and any PostgreSQL dump as described in [Backing up the archive](../operations/backup-and-restore.md), and never run both machines at once.
