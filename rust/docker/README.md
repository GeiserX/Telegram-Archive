# Rust candidate images

Use these images for isolated evaluation with synthetic data. Keep the
Python deployment intact. See the [upgrade and rollback rehearsal](../../docs/rust-rewrite/UPGRADE.md)
before evaluating an existing archive.

Use a checkout with the integrated Rust workspace and its committed
`rust/Cargo.lock`. One Dockerfile builds both images from the same
`telegram-archive` binary. Run both builds from the repository root so the
viewer can copy the existing frontend. The second build reuses the first
build's compile stage.

```sh
docker buildx build --load -f rust/docker/Dockerfile --target backup -t ta-backup:local .
docker buildx build --load -f rust/docker/Dockerfile --target viewer -t ta-viewer:local .
```

A build without `--target` produces the backup image.

## Try a disposable archive

The following commands use a new Docker volume. They need no Telegram
account, environment file or external database. Both containers can run
with networking disabled. The HTTP checks run inside the viewer.

```sh
set -eu
data=$(docker volume create)
viewer=''
cleanup() {
    if [ -n "$viewer" ]; then docker rm -fv "$viewer"; fi
    docker volume rm "$data"
}
trap cleanup EXIT

docker run --rm --network none ta-backup:local --help
docker run --rm --network none --read-only --tmpfs /tmp \
    -v "$data:/data" --entrypoint generate-dummy-db \
    ta-backup:local --data-dir /data
docker run --rm --network none --read-only --tmpfs /tmp -v "$data:/data" ta-backup:local stats
viewer=$(docker run -d --network none --read-only --tmpfs /tmp \
    -e ALLOW_ANONYMOUS_VIEWER=true -v "$data:/data" ta-viewer:local)
docker exec "$viewer" curl --retry 15 --retry-connrefused --retry-delay 1 \
    -fsS http://127.0.0.1:8000/api/health
docker exec "$viewer" check-viewer
docker exec "$viewer" sh -ec 'curl -fsS http://127.0.0.1:8000/api/accounts | jq -e "(.accounts | map(.id) | sort)==[1,2]"'
docker stop -t 30 "$viewer"
test "$(docker inspect -f '{{.State.ExitCode}}' "$viewer")" = 0
```

Run this block as a script so cleanup runs on exit. For interactive use,
publish the viewer on loopback with `-p 127.0.0.1:8000:8000` in place of
its `--network none` and keep the container running while inspecting it.
Keep anonymous access limited to this disposable fixture.

## Storage and commands

Both images run as UID 1000 in `/app` with `LOG_LEVEL=INFO`, FFmpeg,
ffprobe, MIME types, CA certificates and timezone data. On a read-only
root, give each a writable `/tmp`. Pre-create writable host directories
for the following mounts.

| Container path | Access |
| --- | --- |
| `/data/backups` | Both services use this default `BACKUP_PATH`. It holds `telegram_backup.db` and `media/`. SQLite needs write access to the database directory for sidecars and `.push-secret`. |
| Separate SQLite directory | Bind the same directory at the same path on both services. Match `DATABASE_URL`, `DB_TYPE`, `DATABASE_PATH`, `DATABASE_DIR` and `DB_PATH`. |
| `/data/session` or custom `SESSION_DIR` | Backup only. The viewer image has no session folder. Use a fresh private store outside the shared tree. Keep Telegram credentials and existing account directories out of the viewer. |

With PostgreSQL, match connection settings and pre-create
`/data/backups/media` before mounting it read-only in the viewer.

The demo needs Opus, H.264, AAC and VP9 encoders for its nine encoded
files. Mount a **single disposable volume** at `/data`
and pass `--data-dir /data` to `generate-dummy-db`. It stages under `/data`
and publishes into `/data/backups` using renames and hard links. A separate
child mount can cause `EXDEV`. The default `/app/demo-data` is unwritable.
For `export-chat`, specify `-o /data/backups/chat.json` or stream JSON with
`-o -`. The default output directory is also under `/app`.

Backup runs `telegram-archive schedule` by default. Arguments replace
`schedule`. The viewer runs `telegram-archive viewer` by default.

Each image runs only its own role. The backup image refuses `viewer`. The
viewer image accepts `viewer`, `config <command>` and `--version`, with or
without a leading `telegram-archive`, and runs other installed programs such
as `sh` unchanged. Anything else exits 2, so a backup command never runs in
the viewer. Config commands check the settings of the image they run in:

```sh
docker compose run --rm --no-deps telegram-backup config check
docker compose run --rm --no-deps telegram-viewer config check
```

The viewer wrapper turns the second command into
`telegram-archive viewer config check`. Config commands never migrate,
connect to a database or create files. The wrapper sets `TA_CONTAINER_MIGRATE=1` and the CLI resolves
the target **after** parsing flags. Commands including `stats` can migrate
it. Help, parse errors, `auth` and `check-health` skip migration. Explicit
`migrate` runs once. Run it before starting the viewer. The viewer can
initialize an empty SQLite file without a migration stamp. It leaves
existing schemas alone and can write viewer state.

The backup wrapper accepts legacy `python -m telegram_archive` and
`python -m src` prefixes. Both `python -m telegram_archive.setup_auth`
and `python -m src.setup_auth` map to `auth`. These aliases also accept
`python3`. Neither native image includes a Python interpreter.

The viewer accepts the old `uvicorn` and `python -m uvicorn` commands for
`telegram_archive.web.main:app` or `src.web.main:app`, with `--host` and
`--port`, and run `telegram-archive viewer`. Both wrappers print a notice on stderr when translating a command.
Remove custom `entrypoint` overrides so Docker runs the wrapper. Other Uvicorn
flags fail with an explanation. Set `VIEWER_PORT` to match a custom port so
the Docker health check uses it too. New installations can omit the command
and set `VIEWER_HOST=0.0.0.0` and `VIEWER_PORT=8000` directly.

For SQLite pushes from a separate backup container,
set its destination to `VIEWER_HOST=telegram-viewer` on the shared network
and `VIEWER_PORT=8000`. Otherwise backup defaults to `localhost:8080`.
Update both ports, the published mapping and any custom probe URL together.

## Health checks

- `check-heartbeat` aliases `telegram-archive check-health`. The scheduler
  updates `HEARTBEAT_FILE` (default `/tmp/telegram-archive.heartbeat`).
  Check for a fresh regular file within `HEARTBEAT_MAX_AGE_SECONDS`
  (default 180). Review each account's backup result separately.
- `check-viewer` requires HTTP 200 and JSON `status=ok` within five seconds
  from `HEALTHCHECK_URL`, defaulting to `/api/health` on the loopback
  viewer port. An empty database can pass. Verify accounts and messages.
  `VIEWER_WEB_DIR=/app/telegram_archive/web` holds `templates/index.html`
  and `static/`. The legacy wallpaper path `/app/src/web/static` points
  to that static directory.

## Manual workflow

Use **Rust candidate images** in GitHub Actions with a version such as
`v10.0.0-rc.1`. Only `vX.Y.Z-rc.N` is accepted, with a positive candidate
number and no leading zeroes. Choose a fresh number for each publication.
Do not create a Git tag. Version tags can trigger the Python release workflows.

Leave **publish** unchecked for validation. The workflow runs locked workspace
tests and the FFmpeg demo test, then gates publication on those results and
native Linux amd64 and arm64 builds. Both platforms check that both images
hold the same binary, CLI startup, each image's role and config commands,
fresh and stale synthetic heartbeats, generated media, viewer health, the page,
the web manifest and the service worker. This smoke check does not connect
a live scheduler or establish full archive parity.

Select `main` and enable **publish** to transfer the tested images to the publish
job. The run title records the candidate version and source branch. That job uses the existing `DOCKERHUB_USERNAME` and `DOCKERHUB_TOKEN`
secrets to push and read back both multi-platform manifests. The only
registry destinations are `drumsergio/telegram-archive:vX.Y.Z-rc.N` and
`drumsergio/telegram-archive-viewer:vX.Y.Z-rc.N`. The two pushes are separate.
If one fails, verify both repositories before using either image. The
workflow leaves stable, `latest` and `dev` tags alone.
