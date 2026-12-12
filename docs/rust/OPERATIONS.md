# Rust deployment operations

This is the runbook for the Rust build of Telegram Archive that is deployed on
`192.168.31.28`. It documents the live stack, not the stock Python
`docker-compose.yml` in this repository. The Python package remains the
behavioural reference until the cutover is accepted.

The live stack is described in `rust/HANDOFF.md`:

- Compose project: `/data/dockge/stacks/telegram-archive`
- Compose file: `compose.yaml`, rollback copy `compose.yaml.pre-rust`
- Image: `telegram-archive-rust:9.13.0-rust3` for both services
- Image bases: the repo's `Dockerfile.rust` builds from `debian:bookworm-slim`;
  the image currently deployed on the NAS reuses the Python viewer base only to
  inherit its exact `i18n-lean` web assets and ffmpeg.
- Viewer: host `127.0.0.1:8010` → container `8000`
- Backup: Rust `schedule`, no published port
- Database: SQLite at `data/backups/telegram_backup.db`, schema head `044`
- Media: `data/backups/media`, backfill in progress
- Telegram: imported Telethon session, SOCKS5 proxy required

Confirm the names before running anything:

```bash
cd /data/dockge/stacks/telegram-archive
docker compose config --services
docker compose ps
docker compose port telegram-viewer 8000
```

## Services and day-to-day commands

| Service | Image / command | Port | Data |
| --- | --- | --- | --- |
| `telegram-backup` | `telegram-archive-rust:9.13.0-rust3`, `telegram-archive schedule` | none | `./data:/data`, session under `/data/session` |
| `telegram-viewer` | same image, `telegram-archive viewer --host 0.0.0.0 --port 8000` | `127.0.0.1:8010:8000` | `./data:/data`, read-only root filesystem |

```bash
cd /data/dockge/stacks/telegram-archive

# Status and logs
docker compose ps
docker compose logs -f --tail=200 telegram-backup
docker compose logs -f --tail=200 telegram-viewer
docker compose exec telegram-backup telegram-archive status
docker compose exec telegram-backup telegram-archive status --json

# Viewer health (the health route is public; it does not need a login)
curl -fsS http://127.0.0.1:8010/api/health

# One manual backup (stop the scheduler first so two processes do not write
# the SQLite database at the same time)
docker compose stop telegram-backup
docker compose run --rm telegram-backup backup
docker compose up -d telegram-backup

# Read-only maintenance
docker compose run --rm telegram-backup check-media
docker compose run --rm telegram-backup list-chats
```

`telegram-archive status` exits `1` when the archive is unhealthy. It reports
"no backup has run yet" until the first backup writes `last_backup_time`.

Rust logging honours `RUST_LOG` first, then the Python `LOG_LEVEL`
(`DEBUG`/`INFO`/`WARNING`/`ERROR`; unknown values fall back to `info`). The
default is `info`. Set `RUST_LOG=debug` on the backup container for a debugging
run, then restart it; `RUST_LOG` wins when both are set.

## Cutover from the Python image

The Rust build only supports the last Python schema. Upgrade the Python
deployment first so `alembic_version` is at `044`, then switch the image. An
archive stamped below `044` is refused by the Rust build before it writes
anything; see `rust/MIGRATIONS.md`.

### 0. Preflight

```bash
cd /data/dockge/stacks/telegram-archive
test -f compose.yaml.pre-rust
test -f data/backups/telegram_backup.db
docker image ls | grep -E 'telegram-archive(-viewer)?:9\.13\.0'
docker image ls | grep telegram-archive-rust
df -h /data
```

Do not start the Rust and Python backup services together against the same
SQLite database. Stop one before starting the other. The Rust image runs as
uid `1000` (`telegram`), so the host `data/` tree and the session file must be
writable by that uid.

### 1. Upgrade Python and confirm schema `044`

With `compose.yaml.pre-rust` (or the current Python compose file) in place:

```bash
docker compose pull telegram-backup telegram-viewer
docker compose up -d telegram-backup telegram-viewer

# The Python image entrypoint runs Alembic before the scheduler starts.
docker compose logs --tail=100 telegram-backup | grep -iE 'migration|alembic|schema'

# Confirm the stamp. Both commands should work while the Python image is up.
docker compose exec telegram-backup alembic current
docker compose exec telegram-backup python -m telegram_archive migrate
```

`alembic current` should print `044`. If it prints an older revision, let the
Python entrypoint finish, or run the Python `migrate` once; do not hand-edit
`alembic_version`.

For PostgreSQL, confirm with the same URL the deployment uses:

```bash
psql "$DATABASE_URL" -c 'SELECT version_num FROM alembic_version;'
```

### 2. Stop the Python services and snapshot DB + media

```bash
cd /data/dockge/stacks/telegram-archive
docker compose stop telegram-backup telegram-viewer

SNAP="backups/pre-rust-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$SNAP"

# SQLite: the services are stopped, so a byte copy (including any WAL sidecars)
# is consistent. Keep the schema stamp with the snapshot.
cp -a data/backups/telegram_backup.db* "$SNAP/"
cp -a compose.yaml "$SNAP/compose.yaml"
[ -f compose.yaml.pre-rust ] && cp -a compose.yaml.pre-rust "$SNAP/compose.yaml.pre-rust"
docker image ls --digests | grep telegram-archive > "$SNAP/images.txt" || true

# Media. This is a copy, not a move; the live tree stays in place.
rsync -a data/backups/media/ "$SNAP/media/"

# Record the schema revision for the rollback notes.
python3 - "$PWD/data/backups/telegram_backup.db" > "$SNAP/alembic_version.txt" <<'PY'
import sqlite3, sys
con = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
try:
    row = con.execute("SELECT version_num FROM alembic_version").fetchone()
except sqlite3.Error:
    row = None
print(row[0] if row else "unstamped")
PY
```

For PostgreSQL, replace the SQLite copy with a dump:

```bash
docker compose exec -T postgres pg_dump -U "$POSTGRES_USER" "$POSTGRES_DB" > "$SNAP/postgres.sql"
```

Keep `$SNAP` local. Do not copy `.env` into a shared or committed directory;
it contains Telegram credentials and proxy secrets.

### 3. Build and load the Rust image

Build from the repository root (the directory containing `Dockerfile.rust`).
The Dockerfile needs `rust/Cargo.toml`, `rust/Cargo.lock`, `rust/src`,
`rust/tests`, and the full `telegram_archive/web` tree: the builder embeds
`static/export/style.css` at compile time, and the runtime stage copies the
whole tree to `/app/telegram_archive/web` (`TA_ASSETS_DIR`).

```bash
# On the build host
git -C /path/to/telegram-archive rev-parse --short HEAD
docker build -f Dockerfile.rust \
  -t telegram-archive-rust:9.13.0-rust3 .

# If the image is built somewhere else, transfer it:
docker save telegram-archive-rust:9.13.0-rust3 | gzip -1 > /tmp/telegram-archive-rust.tgz
scp /tmp/telegram-archive-rust.tgz root@192.168.31.28:/tmp/

# On 192.168.31.28
gzip -dc /tmp/telegram-archive-rust.tgz | docker load
docker image inspect telegram-archive-rust:9.13.0-rust3 --format '{{.Id}}'
```

Use a new immutable tag (for example `9.13.0-rust4`) when the source changes;
do not silently replace the tag that the rollback copy expects.

### 4. Run the Rust `migrate` check before swapping

This opens the archive with the Rust guard and does not start the viewer or the
scheduler. For SQLite:

```bash
cd /data/dockge/stacks/telegram-archive
docker run --rm \
  --env-file "$PWD/.env" \
  -e BACKUP_PATH=/data/backups \
  -v "$PWD/data:/data" \
  telegram-archive-rust:9.13.0-rust3 migrate
```

For PostgreSQL, add the compose network and omit the `data` mount:

```bash
NETWORK=$(docker inspect -f '{{range $k,$v := .NetworkSettings.Networks}}{{$k}}{{end}}' telegram-backup)
docker run --rm --network "$NETWORK" \
  --env-file "$PWD/.env" \
  telegram-archive-rust:9.13.0-rust3 migrate
```

Accept either success line:

```text
Database schema is at Alembic head 044
Database schema has no Alembic revision; the schema matches this build (044-era objects present).
```

A refusal such as `Database schema is at revision 030; this build requires 044`
means the Python upgrade in step 1 did not finish. Start the final Python image
once (or run its `migrate`), then repeat this step. Do not edit the
`alembic_version` row by hand.

### 5. Swap the viewer

Change only the image, command, port, and healthcheck for the viewer in
`compose.yaml`. Keep its existing environment allowlist, volumes, and
read-only hardening. Remove any `entrypoint:` override that points at the
Python `/app/scripts/entrypoint.sh`; the Rust image's entrypoint is the
`telegram-archive` binary.

```yaml
services:
  telegram-viewer:
    image: telegram-archive-rust:9.13.0-rust3
    command: ["telegram-archive", "viewer", "--host", "0.0.0.0", "--port", "8000"]
    ports:
      - "127.0.0.1:8010:8000"
    # The Rust image declares no HEALTHCHECK and has no curl/wget/python, so
    # there is no in-container HTTP probe. Probe /api/health from the host or
    # an external monitor; this disable only keeps an inherited check off.
    healthcheck:
      disable: true
```

```bash
docker compose up -d --no-deps telegram-viewer
docker compose logs -f --tail=100 telegram-viewer
curl -fsS http://127.0.0.1:8010/api/health
```

Sign in, open a chat with media, run a search, and open the export dialog
before touching the backup service.

### 6. Swap the backup service

```yaml
services:
  telegram-backup:
    image: telegram-archive-rust:9.13.0-rust3
    command: ["telegram-archive", "schedule"]
```

Keep `env_file`, `stop_grace_period: 90s`, the log caps, and `./data:/data`.
The image declares no built-in `HEALTHCHECK`. Probe this service with
`telegram-archive status` (exit `1` means unhealthy) or with the heartbeat file;
see Monitoring.

```bash
docker compose up -d --no-deps telegram-backup
docker compose logs -f --tail=200 telegram-backup
```

The Rust client imports the existing Telethon `<SESSION_NAME>.session` file
read-only and writes a grammers `<SESSION_NAME>.json` beside it on first use.
Confirm that `SESSION_NAME` matches the Python deployment (`telegram_backup` by
default) and that `/data/session` is writable by uid 1000. Do not delete the
Telethon file; it is the rollback path.

The live host uses `TELEGRAM_PROXY_TYPE=socks5`. `mtproxy` is rejected at
startup; the Rust build does not support it.

### 7. Verify

```bash
cd /data/dockge/stacks/telegram-archive

# HTTP and process health
curl -fsS http://127.0.0.1:8010/api/health
docker compose ps
docker compose exec telegram-backup telegram-archive status
docker compose exec telegram-backup telegram-archive status --json
docker compose exec telegram-backup telegram-archive list-chats | head

# No crash loop or unexpected errors (normal startup warnings are not fatal)
docker compose logs --since 30m telegram-backup | grep -Ei 'ERROR|panic|panicked' || true

# Scheduler liveness: age in seconds; missing means the loop has not started
docker compose exec telegram-backup sh -c \
  'f=/tmp/telegram-archive.heartbeat; [ -f "$f" ] && echo $(( $(date +%s) - $(stat -c %Y "$f") )) || echo missing'

# Read-only host healthcheck
HEALTHCHECK_URL=http://127.0.0.1:8010/api/health \
BACKUP_PATH="$PWD/data/backups" \
CHECK_CONTAINERS=1 \
bash /path/to/telegram-archive/rust/scripts/healthcheck.sh
```

Wait for the first scheduled run (up to 5 minutes) and then re-check `status`
and the viewer. A manual full backup is optional and can
take hours; if you run one, stop the scheduler first as shown above.

## Rollback

Rollback is image + compose + database snapshot. The media layout is shared
between the Python and Rust builds, so restoring media is only needed if the
Rust run changed or deleted files you need back.

```bash
cd /data/dockge/stacks/telegram-archive
SNAP="backups/pre-rust-YYYYmmdd-HHMMSS"   # the directory from step 2

docker compose stop telegram-backup telegram-viewer

# 1. Put the Python compose file back.
cp -f compose.yaml.pre-rust compose.yaml

# 2. Restore the SQLite database and remove stale WAL sidecars.
rm -f data/backups/telegram_backup.db-wal data/backups/telegram_backup.db-shm
cp -a "$SNAP/telegram_backup.db" data/backups/telegram_backup.db
# Only if the snapshot has sidecars:
[ -f "$SNAP/telegram_backup.db-wal" ] && cp -a "$SNAP/telegram_backup.db-wal" data/backups/

# 3. Optional exact media rollback. This deletes files created after the
#    snapshot; verify the snapshot first.
# rsync -a --delete "$SNAP/media/" data/backups/media/

# 4. Start the Python images again.
docker compose up -d telegram-backup telegram-viewer
docker compose logs -f --tail=100 telegram-backup
```

For PostgreSQL, restore the dump into the database named by the Python compose
file (or a fresh database and repoint `DATABASE_URL`). Stop every writer first.
The old Python images are still present locally; if one was pruned, run
`docker compose pull` while the pre-rust compose file is restored.

Data written by Rust after the snapshot is lost if you restore the database.
Media files written after the snapshot are harmless if you do not run the
optional media rollback; the Python build reads the same paths.

## Monitoring

### Per-service probes

The image declares no `HEALTHCHECK`: `telegram-archive status` is backup-oriented
and the runtime stage has no `curl`/`wget`/`python` for an HTTP probe. Probe each
service at its own level:

| Service | Probe | Healthy when |
| --- | --- | --- |
| `telegram-viewer` | `curl -fsS --max-time 5 http://127.0.0.1:8010/api/health` | `200` with `{"status":"ok",...}` |
| `telegram-backup` | `docker compose exec -T telegram-backup telegram-archive status` | exit `0` (`Archive status: healthy`) |
| `telegram-backup` (liveness) | heartbeat file age (below) | younger than `HEARTBEAT_MAX_AGE_SECONDS` (180 s) |

`status --json` exposes the same backup probe as JSON. The viewer has no
in-container HTTP probe; run the `curl` from the host or an external monitor.

### Health endpoint

`GET /api/health` is public and returns:

```json
{"status":"ok","database":"connected"}
```

`200` means the viewer and its database handle are up. A database failure
returns `503` with `{"status":"degraded","database":"unreachable"}`. Probe it
from the host:

```bash
curl -fsS --max-time 5 http://127.0.0.1:8010/api/health
```

The Rust image declares no healthcheck and has no curl, wget, or python, so do
not add an in-container HTTP healthcheck without also adding a probe binary. Use
the host probe or an external monitor; `rust/scripts/healthcheck.sh` is the
host-side collector.

### `status` and `status --json`

```bash
docker compose exec telegram-backup telegram-archive status
docker compose exec -T telegram-backup telegram-archive status --json
```

The plain output includes:

```text
Archive status: healthy
  Last backup started:  ...
  Statistics updated:   ...
  Listener, account 1:  active since ...
  Media files:          N downloaded, N pending, N exhausted, N skipped
  Database:             sqlite, ...
```

`status` exits `1` for any reported problem (no backup yet, unfinished backup,
missed schedule, missing listener). `--json` exposes the same data under
`backup`, `listeners`, `media`, and `database`. The `listeners` entries also
carry `last_rate_limit_at`, which is the quickest way to see whether a
listener is being throttled.

### Logs

Rust logs go to stderr in the Python-style format and include the level name
(`INFO`, `WARNING`, `ERROR`).

```bash
# Crashes and hard failures
docker compose logs --since 24h telegram-backup | grep -Ei 'ERROR|panic|panicked'

# Rate limiting
docker compose logs --since 24h telegram-backup | grep -Ei 'flood|rate limit|FLOOD_WAIT'

# Media trouble
docker compose logs --since 24h telegram-backup | grep -Ei 'media|download|\.part'
```

`RUST_LOG=debug` increases verbosity; `RUST_LOG=warn` reduces it. Restart the
container after changing it. Startup lines that say a variable "is not
supported in the Rust build" are warnings, not crashes; see the table below.

### Media backfill counters

`status` prints the canonical split: downloaded, pending, exhausted (at or above
`MEDIA_MAX_DOWNLOAD_ATTEMPTS`), and skipped. On the host, query the same rows
read-only:

```bash
DB=data/backups/telegram_backup.db
python3 - "$DB" <<'PY'
import os, sqlite3, sys
con = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
max_attempts = int(os.environ.get("MEDIA_MAX_DOWNLOAD_ATTEMPTS", "5"))
total, downloaded = con.execute(
    "SELECT COUNT(*), COALESCE(SUM(downloaded), 0) FROM media"
).fetchone()
print(f"media: {downloaded}/{total} downloaded, {total - downloaded} not downloaded")

# The pending queue excludes metadata-only rows and rows with a skip_reason,
# exactly like the media counts in `telegram-archive status`.
metadata_only = (
    "contact", "geo", "poll", "venue", "dice", "invoice", "story",
    "giveaway", "giveaway_results", "geo_live", "game", "unsupported",
)
placeholders = ",".join("?" for _ in metadata_only)
pending_where = (
    f"COALESCE(downloaded, 0) = 0 AND type NOT IN ({placeholders}) "
    "AND skip_reason IS NULL"
)
print("pending download_attempts distribution:")
for attempts, count in con.execute(
    f"SELECT COALESCE(download_attempts, 0), COUNT(*) FROM media "
    f"WHERE {pending_where} GROUP BY 1 ORDER BY 1",
    metadata_only,
):
    print(f"  {attempts:>2} attempt(s): {count} row(s)")
print(f"exhausted (>= {max_attempts}):", con.execute(
    f"SELECT COUNT(*) FROM media WHERE {pending_where} "
    "AND COALESCE(download_attempts, 0) >= ?",
    (*metadata_only, max_attempts),
).fetchone()[0])
PY
```

`download_attempts` is per row. A success resets it; each failed retry adds
one. Raising `MEDIA_MAX_DOWNLOAD_ATTEMPTS` makes rows that were exhausted at
the old cap pending again on the next run. Lowering it moves rows into
`exhausted`.

`.part` files are resumable transfers, not garbage. Count them and look at the
oldest mtime before deleting anything:

```bash
find data/backups/media -type f -name '*.part' -printf '%TY-%Tm-%Td %TH:%TM:%TS %s %p\n' \
  | sort
find data/backups/media -type f -name '*.part' | wc -l
```

A `.part` whose mtime is older than `STALE_PART_MINUTES` (24 h by default in
`rust/scripts/healthcheck.sh`) has made no progress across several runs. Do
not delete one while the backup service is running. Stop the service, confirm
the row will retry, then remove it; the next attempt restarts that file from
byte 0. The healthcheck walks the whole media tree and runs SQLite
`quick_check`, so on a multi-TB archive schedule it less often than the HTTP
probe.

### Heartbeat

The scheduler rewrites `HEARTBEAT_FILE` every 30 seconds with the current epoch
second. The default is `/tmp/telegram-archive.heartbeat`; the file lives inside
the backup container, not on the host bind mount.

```bash
docker compose exec telegram-backup sh -c \
  'f=/tmp/telegram-archive.heartbeat; [ -f "$f" ] && echo $(( $(date +%s) - $(stat -c %Y "$f") )) || echo missing'
```

The Python healthcheck treats an age of 180 s or more as unhealthy
(`HEARTBEAT_MAX_AGE_SECONDS` default `180`). The Rust image declares no
healthcheck of its own, but the scheduler writes the same heartbeat file, so use
this probe (or `status`) for backup liveness. If you run a sidecar that reads the
file, mount the same path or run the probe in the backup container.

### Rate-limit symptoms

Look for `FloodWait`, `FLOOD_WAIT`, `FLOOD_PREMIUM_WAIT`, `rate limit`, and repeated
`last_rate_limit_at` values in `status --json`. A media backfill that is being
throttled usually shows a growing pending count and `.part` files whose mtimes
stop moving. `FLOOD_PREMIUM_WAIT` is Telegram's normal free-account download
throttle; it is not a bug. The Rust build absorbs it in place (single flood
budget) and the parallel path gives each chunk to its own sender connection.
Do not raise everything at once: the 2026-12-10 A/B in
`docs/rust/backup-speed/REPORT.md` showed 2 vs 4 dedicated senders both at
~0.187 MB/s, and Python 9.11 measured 0.183–0.194 MB/s on the same account/proxy.
That is an external Telegram-path limit, not a reason to add connections. Keep
2, or temporarily set `PARALLEL_DOWNLOAD_ENABLED=false` to reduce flood noise.

## Known ignored or divergent environment variables

The audit in `tmp/agent-env-audit/REPORT.md` is a snapshot taken before the P0
and P1 fixes. For the current tree, the authoritative runtime warning list is
`Config::log_unsupported_warnings` in `rust/src/config.rs`. The table below
starts with the variables that produce a startup `WARNING`; the later rows are
silent or divergent and are marked as such.

| Variable | What happens when set | Operator action |
| --- | --- | --- |
| `PARALLEL_DOWNLOAD_ENABLED=true` | Implemented. Files ≥ `PARALLEL_DOWNLOAD_MIN_SIZE_MB` use `PARALLEL_DOWNLOAD_CONNECTIONS` dedicated sender connections (2..8, one `upload.getFile` each), `PARALLEL_DOWNLOAD_PART_SIZE_KB` chunks. Default OFF. | Enable only when media throughput is the bottleneck; A/B connections 2 vs 4. Keep flood thresholds at their defaults. |
| `FOLLOW_CHAT_MIGRATIONS=true` | Warning; a group→supergroup migration keeps the old id, so capture of the migrated chat stops. | Add the new id to the filters or keep the Python image. |
| `EXCLUDE_DELETE_EXISTING=true` | Warning; rows and media of excluded chats are kept. | Delete the data manually if required. |
| `REACTION_RESWEEP_DAYS` > 0, `REACTION_RESWEEP_MAX_PER_CHAT` ≠ 500, `REACTION_RESWEEP_BATCH_DELAY_SECONDS` ≠ 2.0 | Warning per non-default value; reactions are not re-swept. Listener updates still apply. | Do not rely on the sweep; keep the defaults or use Python. |
| `DOWNLOAD_CHAT_DESCRIPTION=true` | Warning; descriptions and member counts are not fetched. | Accept, or fill them from Python. |
| `YOUTUBE_VIDEOS_DELETE_EXISTING=true` | Warning; existing link-preview videos are kept. | Clean up manually. |
| `SKIP_MEDIA_DELETE_EXISTING=true` | Warning; existing media of skipped chats is kept. | Clean up manually. |
| `SYNC_DELETIONS_EDITS_OLDER_PER_RUN` > 0 | Warning; older messages are not re-checked. | The listener still handles live edits/deletions. |
| `TRANSCRIPTION_WEBHOOK_SECRET` non-empty | Warning; the viewer has no signed callback route and polls the provider instead. | Remove the secret or keep Python for callback-based completion. |
| `TG_ACCOUNT_<N>_<FILTER>` (16 filter suffixes) non-empty | Warning; the global filters apply and the per-account override is ignored. | Use global filters or do not declare per-account filters. |
| `TELEGRAM_PROXY_TYPE=mtproxy` | Hard startup error before login; only `socks5` is supported. | Use a SOCKS5 proxy or keep Python. |
| `LOG_LEVEL` | Honoured when `RUST_LOG` is unset: `DEBUG`/`INFO`/`WARNING`/`ERROR` map to tracing directives; unknown values become `info`. | Set either; `RUST_LOG` wins. |
| `DB_ECHO=true` | Ignored; the Rust equivalent is `TA_DEBUG_SQL`. | Use `TA_DEBUG_SQL` only for debugging. |
| `MASS_OPERATION_BUFFER_DELAY` | Parsed but consumed by neither implementation. | Leave unset. |
| `MEDIA_REFRESH_MAX_ATTEMPTS` / `MEDIA_REFRESH_TIMEOUT_SECONDS` | Values outside `1..=10` / `1..=3600` are clamped, unlike Python. `0` does not disable the refresh. | Keep the defaults (`3`, `120`) or stay inside the range. |
| `REACTION_DEBOUNCE_SECONDS` | Default is `2.0` in Rust, `1.5` in Python; not unsupported, but a default difference. | Set it explicitly if the window matters. |

`VERIFY_MEDIA=true` and `EVENT_WEBHOOK_ENABLED=true` are implemented in the
current source: the backup runs media verification, and the listener fires the
edit/delete webhook. If the deployed image still logs "not supported" for
either, it predates that change; rebuild and redeploy before relying on it.

`LISTEN_DELETIONS` is not unsupported, but it is safety-critical. The default
is `false` (the archive is protected). Setting it to `true` makes the listener
apply deletions according to `DELETION_MODE` (`soft` marks them deleted,
`hard` removes them). Do not enable it casually on the live archive.

### P1 audit reconciliation

For the specific P1 table in `tmp/agent-env-audit/REPORT.md`:

- Implemented since the report: P1-1 `MEDIA_MAX_DOWNLOAD_ATTEMPTS` cap,
  P1-2 `DOWNLOAD_TIMEOUT_SECONDS`, P1-3 `FILL_GAPS` after a scheduled sweep,
  P1-4 `GAP_THRESHOLD=50`, P1-5 listener-dependent `SCHEDULE`, P1-6
  `TRANSCRIPTION_MAX_SECONDS=1800`, P1-9 `VERIFY_MEDIA`, P1-13 event webhooks,
  P1-15 `HEARTBEAT_FILE`, P1-16 secure-cookie auto-detection, P1-17 indexed
  session-name defaults.
- Still ignored: P1-7 reaction re-sweep, P1-8 older edits/deletions budget,
  P1-10 `FOLLOW_CHAT_MIGRATIONS`, P1-11 `EXCLUDE_DELETE_EXISTING`, P1-12
  parallel downloads, P1-14 transcription callback secret, P1-18 per-account
  filters.
- Still divergent: P1-19 clamps for `MEDIA_REFRESH_*` (see the table above).
- Still rejected: P1-20 MTProxy.

## Rate-limit knobs and recommended values

The startup configuration is read once; restart the backup container after
changing these values. `MEDIA_REFRESH_MAX_ATTEMPTS` and
`MEDIA_REFRESH_TIMEOUT_SECONDS` are re-read while a download runs in this
build. The values below are the current defaults in `rust/src/config.rs` and
the Python reference docs.

| Variable | Default | Effect | Recommendation |
| --- | --- | --- | --- |
| `MEDIA_FLOOD_SLEEP_THRESHOLD` | `60` | Absorb a media FloodWait up to this many seconds and resume the transfer in place. `0` fails at once. | Keep `60`; use `120`–`300` for a backfill that repeatedly sees 30–120 s waits. |
| `DIALOG_FLOOD_SLEEP_THRESHOLD` | `60` | Absorb a FloodWait while listing dialogs and resume the same page. | Keep `60`; raise to `120` only if dialog listing floods repeatedly. |
| `MAX_FLOOD_RETRIES` | `5` | Retries for one call after a FloodWait or transient error. | Keep `5`; raise to `8` only for a known transient network. |
| `MAX_FLOOD_WAIT_SECONDS` | `3600` | A longer FloodWait fails immediately; the chat/file is retried on the next run. | Keep `3600`. Raising it makes a single worker sleep longer and delays the pass. |
| `BACKOFF_MIN_SECONDS` | `2.0` | First delay of the exponential backoff. | Keep. |
| `BACKOFF_MAX_SECONDS` | `300.0` | Ceiling of the backoff. | Keep. |
| `FLOOD_WAIT_LOG_THRESHOLD` | `10` | Do not log a first history FloodWait shorter than this. | Keep `10`; use `0` while debugging. |
| `DOWNLOAD_TIMEOUT_SECONDS` | `3600` | Limit for one download attempt; `0` disables it. Time spent waiting out a FloodWait counts toward the limit. | Keep it above `MEDIA_FLOOD_SLEEP_THRESHOLD`; use `7200` for very large files. |
| `MEDIA_MAX_DOWNLOAD_ATTEMPTS` | `5` | Failed attempts before a row is exhausted. | Keep `5`; raise to `8` before a flaky backfill. Set the same value on the viewer service if you want its pending/exhausted split to match. |
| `CHECKPOINT_MAX_SECONDS` | `300` | Commit a partial batch and write `sync_status` after this long, so a media-heavy first batch cannot hide progress for hours. `0` disables the time bound. | Keep `300`; lower it to `60` while diagnosing a long sweep. |
| `CHECKPOINT_MAX_MEDIA_MB` | `512` | Commit a partial batch after this many completed media bytes. `0` disables the byte bound. | Keep `512`; partial commits are idempotent upserts. |
| `PENDING_MEDIA_DRAIN_BEFORE_SWEEP` | `true` | Run one bounded pending drain before the dialog sweep so rows below the cursor are not starved. | Keep `true`. |
| `PENDING_MEDIA_DRAIN_INTERVAL_SECONDS` | `3600` | Run the same bounded drain at batch/album checkpoints every this many seconds. `0` restores "only after the whole sweep". | Keep `3600`; lower it if a partial `.part` must finish sooner. |
| `PENDING_MEDIA_DRAIN_BATCH_LIMIT` | `10` | Rows one automatic in-sweep drain may touch. | Keep it small; the drain runs inline with the sweep. |
| `PENDING_MEDIA_DRAIN_MAX_SECONDS` | `300` | Wall-clock budget for one pending drain; `0` is unbounded. | Keep `300` so a drain cannot monopolise the sweep. |
| `MEDIA_BACKFILL_FIRST` | `false` | Strict media-first mode: before the message sweep, drain the entire eligible pending-media backlog oldest first. While any eligible row remains the round ends without sweeping new messages. Explicit oversize/filter decisions and attempt-capped rows do not block. `MEDIA_RUN_BUDGET_GB`/disk reserve still stop the pass. | Enable only after the disk/backlog decision is made. With the 20.6 TiB production backlog and a 13 T disk, enabling it pauses new-message capture until space exists. |
| `MEDIA_BACKFILL_MAX_SECONDS` | `0` | Wall-clock bound for one media-first pass; `0` leaves only the capacity guard, run budget and queue as bounds. | Keep `0` while `MEDIA_RUN_BUDGET_GB=64` bounds each round; set e.g. `21600` if a round must yield after six hours. |
| `MEDIA_DISK_RESERVE_MB` | `512` | Pause starting new media downloads when the media filesystem has less than this many MiB free; rows stay pending for a later run. `0` disables. | Keep at least 512 MiB and never less than the largest expected file. |
| `MEDIA_RUN_BUDGET_GB` | `64` | Stop starting new media downloads after this many GiB in one backup run. `0` is unlimited. In strict mode the round then ends without a new-message sweep. | 64 GiB bounds one run; raise only after checking free space and throughput. |
| `MEDIA_ALLOW_OVERSIZE` | `false` | Allow the pending-drain reconciliation to clear historical `oversize` reasons when the size cap no longer applies. Off by default: those rows can total hundreds of GB. It is also gated on the release fitting above `MEDIA_DISK_RESERVE_MB`. | Leave off until the disk/backlog decision is made; set `true` only after increasing free space. |
| `MEDIA_REFRESH_MAX_ATTEMPTS` | `3` (Rust clamps `1..=10`) | Attempts to refresh an expired file reference. | Keep `3`; stay inside the clamp. |
| `MEDIA_REFRESH_TIMEOUT_SECONDS` | `120` (Rust clamps `1..=3600`) | Timeout for one reference refresh. | Keep `120`. |
| `MASS_OPERATION_THRESHOLD` | `10` | Deletions allowed per chat per window before the listener blocks them. | Keep the safety default; do not raise without a reason. |
| `MASS_OPERATION_WINDOW_SECONDS` | `30` | Sliding window for the deletion guard. | Keep `30`. |
| `MAX_MEDIA_SIZE_MB` | `100` | Files larger than this are skipped. | Raise only if you accept the bandwidth and storage cost. |

For the live backfill, the conservative profile is:

```text
DOWNLOAD_MEDIA=true
MAX_MEDIA_SIZE_MB=100
MEDIA_FLOOD_SLEEP_THRESHOLD=120
DIALOG_FLOOD_SLEEP_THRESHOLD=60
DOWNLOAD_TIMEOUT_SECONDS=7200
MEDIA_MAX_DOWNLOAD_ATTEMPTS=5
CHECKPOINT_MAX_SECONDS=300
CHECKPOINT_MAX_MEDIA_MB=512
PENDING_MEDIA_DRAIN_BEFORE_SWEEP=true
PENDING_MEDIA_DRAIN_INTERVAL_SECONDS=3600
PENDING_MEDIA_DRAIN_BATCH_LIMIT=10
PENDING_MEDIA_DRAIN_MAX_SECONDS=300
# Strict backlog-first mode: off until the disk/backlog decision is made.
MEDIA_BACKFILL_FIRST=false
MEDIA_BACKFILL_MAX_SECONDS=0
MEDIA_DISK_RESERVE_MB=512
MEDIA_RUN_BUDGET_GB=64
MEDIA_ALLOW_OVERSIZE=false
MAX_FLOOD_RETRIES=5
MAX_FLOOD_WAIT_SECONDS=3600
BACKOFF_MIN_SECONDS=2.0
BACKOFF_MAX_SECONDS=300.0
FLOOD_WAIT_LOG_THRESHOLD=10
```

`PARALLEL_DOWNLOAD_ENABLED` is implemented; its default remains OFF. When a
backfill is flood-bound, verify with the A/B in
`docs/rust/backup-speed/REPORT.md` before changing connections, and do not raise
every retry knob at once. If waits keep growing after the A/B, reduce the
number of chats processed per run (`BATCH_SIZE`) or pause the backfill instead.
