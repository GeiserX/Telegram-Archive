# Install from PyPI

The `telegram-archive` package installs the native program, viewer assets and the `telegram_archive` Python package. Both `archive-tg` and `telegram-archive` run the same program through 10.x. For an existing installation, start with [Upgrading to 10.0](../operations/upgrading.md#upgrading-to-100).

To upgrade 9.x in place, use `python -m pip install -U "telegram-archive<11"`. See [Upgrading a pip install](../operations/upgrading.md#upgrading-a-pip-install).

## Availability

Use Python 3.10 or newer. The release targets Linux and macOS on x86-64 and ARM64, and Windows on x86-64. Pin the version so pip reports an unsupported platform instead of choosing an older package.

## System tools

Put `ffmpeg` and `ffprobe` on your `PATH`. The backup and the viewer use them for two things:

- Video thumbnails, in the viewer and during the backup.
- [Voice transcription](../configuration/transcription.md), to check for an audio stream and to extract the audio track of videos and documents.

Without them, no command fails. Videos get no thumbnail, and transcription sends the whole stored file instead of its audio track.

`DOWNLOAD_DOCUMENT_MIME_TYPES` also matches documents by file extension. 10.0 has its own list of file types for this and does not read `/etc/mime.types`. For a type missing from that list, it matches only documents that declare that type, and the backup logs a warning. See [Media downloads](../configuration/media.md).

## Install

```bash
python3 -m venv .venv
. .venv/bin/activate
python -m pip install "telegram-archive==10.0.0"
archive-tg --version
```

On Windows use `.venv\Scripts\Activate.ps1` in PowerShell. The version must be `10.0.0`.

The PyPI package `archive-tg` has no files of its own. It installs the same version of `telegram-archive`, which holds the program and both commands. `pip install archive-tg` works, but `pipx` and `uv tool install` need a package with its own commands, so give them `telegram-archive`.

## Configuration

The native program reads environment variables and a local `.env` (or, when absent and `PYTHON_DOTENV_DISABLED` is not set, a `.env` beside the virtual environment). Select a different file with `--env-file PATH` before the command. Existing shell values win. Keep a private backup file containing [Telegram settings](telegram-login.md#credentials) and a separate viewer file containing viewer settings. Put the shared database and archive settings in both files. See the [environment reference](../reference/environment-variables.md).

## Data directory

Set `BACKUP_PATH` to a writable, absolute archive path in both files. The backup also needs a private `SESSION_DIR`. The viewer needs no Telegram credentials. Without `BACKUP_PATH`, the backup uses `/data/backups`. To choose the folder for one backup command instead, put `--data-dir PATH` before the command. It then uses `PATH/backups` and `PATH/session`. This option does not move a database whose place is set with `DATABASE_URL`, `DATABASE_PATH`, `DATABASE_DIR` or `DB_PATH`. The viewer does not accept `--data-dir`. Set `BACKUP_PATH` for it.

## First run

For a new archive, run the following in the activated environment.

```bash
archive-tg --env-file backup.env config check
archive-tg --env-file backup.env migrate
archive-tg --env-file backup.env auth
archive-tg --env-file backup.env backup
```

Check the first backup before you run `archive-tg --env-file backup.env schedule`. Stop the one-off backup before running the scheduler.

## The viewer

Set `VIEWER_USERNAME` and `VIEWER_PASSWORD` in the viewer file and use the same archive location. Start the viewer in a second terminal with the environment activated.

```bash
archive-tg --env-file viewer.env viewer config check
archive-tg --env-file viewer.env viewer
```

Open <http://127.0.0.1:8000>. For SQLite live updates, set the backup’s `VIEWER_HOST=127.0.0.1` and `VIEWER_PORT=8000`.

## Upgrading

Follow [Upgrading a pip install](../operations/upgrading.md#upgrading-a-pip-install). Keep any application that imports 9.x classes in its own pinned 9.x environment until it can use the CLI.

## From a git checkout

Build the [Rust executable](../reference/cli.md#rust-binaries) from the root of a release checkout. The Python project at the root supports comparison and rollback tests.

## Next steps

See [the CLI and Python wrapper](../reference/cli.md) and [your first backup](first-backup.md).
