# Run on Unraid

!!! warning "Existing installations"
    The templates install the `:9` images. An older install can still have `latest` in **Repository**. `latest` is now 10.x, so its next update installs 10.x. To stay on 9.x until you are ready, replace it with `drumsergio/telegram-archive:9` and `drumsergio/telegram-archive-viewer:9`. Switch both to `:10` only when you are ready to [upgrade](#upgrade-and-rollback). Skip the new login below if you have a working 9.x session.

Unraid installs both images from **Community Applications**: `Archive-TG` is the archiver, `Archive-TG Viewer` is the web interface. They are separate containers that share one folder on disk.

The templates live in [GeiserX/docker-templates](https://github.com/GeiserX/docker-templates); [the archiver's](https://github.com/GeiserX/docker-templates/blob/main/drumsergio/telegram-archive.xml) and [the viewer's](https://github.com/GeiserX/docker-templates/blob/main/drumsergio/telegram-archive-viewer.xml) are the exact XML that Community Applications shows you.

## 1. Prepare the folders

The image runs as UID 1000. Docker creates a missing bind-mount path as `root`, and the container then cannot write to it, so make the folders first and give them to 1000:

```bash
mkdir -p /mnt/user/appdata/telegram-archive/session /mnt/user/appdata/telegram-archive/backups
chown -R 1000:1000 /mnt/user/appdata/telegram-archive
```

Run that from the Unraid terminal, the one in the top-right of the web interface.

## 2. Install the archiver

In **Apps**, search for `Archive-TG` and install it. Fill in:

| Field | Value |
|-------|-------|
| API ID | The numeric API id from [my.telegram.org](https://my.telegram.org/apps). |
| API Hash | The API hash of that same application. |
| Phone Number | The account's number with its country code, for example `+15550100000`. |
| Session Data | `/mnt/user/appdata/telegram-archive/session` |
| Backups | `/mnt/user/appdata/telegram-archive/backups` |

[Log in to Telegram](telegram-login.md) explains where the first two come from. Everything else on the template has a working default; [Environment variables](../reference/environment-variables.md) is the full list, and anything on it can be added as an extra variable in the Unraid form.

## 3. Log in once

Telegram sends a login code to your phone, and the archiver has to type it back. The Unraid container has no terminal attached, so do this one step by hand, from the Unraid terminal, with the same paths and credentials you just filled in:

```bash
docker run -it --rm \
  -v /mnt/user/appdata/telegram-archive/session:/data/session \
  -v /mnt/user/appdata/telegram-archive/backups:/data/backups \
  -e TELEGRAM_API_ID=12345678 \
  -e TELEGRAM_API_HASH=0123456789abcdef0123456789abcdef \
  -e TELEGRAM_PHONE=+15550100000 \
  drumsergio/telegram-archive:9 \
  python -m telegram_archive auth
```

Use the same version for login and capture. The example uses the 9.x templates. For a new 10.0 install, use `drumsergio/telegram-archive:10 auth` on the last two lines in place of the 9.x image and Python command. Choose `auth --qr` before starting if you prefer a QR code.

Enter the code and any two-step verification password. Keep the same session folder in the template. After an interrupted 10.0 login, keep existing stores and retry only the affected account with an unused `SESSION_NAME` in both the command and template. See [Telegram login](telegram-login.md#rust-login).

## 4. Start it

Start the container from the Docker tab. Its log should show the migrations running, then the first pass fetching your chats. [Your first backup](first-backup.md) describes what that pass does and how long it takes.

## 5. Install the viewer

Install `Archive-TG Viewer` and point **Backups** at the same `/mnt/user/appdata/telegram-archive/backups` folder. The database file sits there, and SQLite writes a journal beside it, so the viewer needs that mount read-write even though it never changes a message. Open it on the port you chose. Set **Username** and **Password**. Without credentials or another login provider, the viewer returns HTTP 503 unless you explicitly enable `ALLOW_ANONYMOUS_VIEWER`.

## Upgrade and rollback

1. On the 9.x release you ran before (9.14.2 or later), disable automatic starts and stop both containers. Save the templates, settings and [a verified backup](../operations/backup-and-restore.md) of the session and backups folders and any external database.
2. Keep the paths and account names. Set both repositories to `:10`. Start the archiver first. It imports the login automatically. Check the migration and accounts before starting the viewer.
3. To roll back, stop both containers and restore the saved 9.x templates (the 9.14.2 or later release you ran before) and Telegram login files. If you restore the untouched database and matching media, start the archiver and then the viewer. If you keep a database written by 10.0, revoke all viewer logins first.

### Revoke viewer logins without Compose

Keep the archiver and every viewer stopped. Run the following commands in the Unraid terminal for the default SQLite layout. For another layout, match the viewer template’s database mounts, network and settings. Pass custom database variables in a private file with `--env-file PATH` before the image name. For PostgreSQL, keep the database server running.

```sh
curl -fsSLo prepare_viewer_rollback.py https://raw.githubusercontent.com/GeiserX/Archive-TG/v10.0.1/scripts/prepare_viewer_rollback.py
docker run --rm -i --entrypoint python \
  -v /mnt/user/appdata/telegram-archive/backups:/data/backups \
  drumsergio/telegram-archive-viewer:9.16.2 - --revoke-all < prepare_viewer_rollback.py
```

Replace `9.16.2` with your own 9.x tag (9.14.2 or later) if different. If either command fails, leave both containers stopped. After a successful check, start the 9.x viewer, verify access and resume the archiver. Everyone must sign in to the viewer again.

## When something goes wrong

**The container prints the "GETTING STARTED" help and stops.** It was started with no command. Images up to 9.3.6 printed the CLI help in that case, and a template without a command left a container that exited on every start. Later images run the scheduler by default. On an older image, set **Post Arguments** to `python -m telegram_archive schedule` in the container's template.

**`Session not authorized`, over and over.** Step 3 has not been done, or it wrote the session somewhere else. The paths in the `docker run` command above must be exactly the paths in the template.

**`Cannot create the folder …: permission denied`.** The container runs as UID 1000 and cannot write there. Run the `chown` from step 1 again, and check that the template's paths match the folders you chowned. If the owner is already right, check the permissions of the folders that already exist on that path. UID 1000 needs search permission (`x`) on each of them, and write permission (`w`) on the last one.

**The viewer shows no chats.** It is reading a different database. Both containers must map the same host folder at `/data/backups`.
