# Rehearse the upgrade from Python 9.14.2

Keep Python as the default. Evaluate the native archiver and viewer together
on a writable copy. Keep a separate, untouched recovery point. Switching
back means restoring that point, so later writes need separate reconciliation.
This opt-in procedure assumes no published native image or release decision.

## Check for blockers

- **Proxies** need a separate rehearsal. Rust supports standard MTProxy
  secrets and the `dd` prefix. Keep Python for FakeTLS.
  SOCKS5 has no separate remote DNS control in
  this transport. Local tests use a simulated proxy.
- **Python callers** still need the Python package for imports such as
  `run_backup(config, client=...)`, module commands, or the ASGI app. The
  candidate images include no Python API bridge.
- **Owner authorization** requires a fresh native store for each account.
  If an owner cannot authorize, keep that installation on Python.
- **Storage** must support the archive's links, permissions, and locking.
  Stop on an unknown revision, failed migration, or unexplained discrepancy.
  Never edit the revision stamp to get past an error.

## Rehearse with synthetic data

Run the Bash blocks below in order in one disposable shell. Start at the
root of a clean Python `v9.14.2` checkout with its dependencies installed.
Use Python 3.14 or later, the `sqlite3` CLI with FTS5, FFmpeg with the
Opus, H.264, AAC, and VP9 encoders, curl, and jq. Set `NATIVE` to the
absolute directory containing the candidate `telegram-archive` executable. Keep the
Python interpreter on `PATH`.

Run the Bash rehearsal with only loopback available. The checks use
no Telegram credentials, external services, or existing data directories.
Both viewers allow anonymous access only for this synthetic test.

### Create the Python baseline

```bash
set -euo pipefail
umask 077
ref=$PWD
test -x "${NATIVE:?Set NATIVE to the candidate binary directory}/telegram-archive"
lab=$(mktemp -d "${TMPDIR:-/tmp}/ta-XXXXXX")
cd "$lab"
lab=$PWD
echo "Rehearsal directory $lab"
clean=(env -i PATH="$PATH" HOME="$lab" PYTHON_DOTENV_DISABLED=1)
py=("${clean[@]}" PYTHONPATH="$ref" PYTHONDONTWRITEBYTECODE=1 python)
"${py[@]}" "$ref/scripts/generate_dummy_db.py" --data-dir "$lab/source" </dev/null
db=backups/telegram_backup.db
test -s "source/$db"
test -d source/backups/media
```

The generator creates ordinary files. Turn one downloaded photo into a
relative link to a shared blob before taking the recovery point.

```bash
inventory() {
	local root=$1
	test -s "$root/$db"
	test -L "$root/$media/$photo"
	test "$(readlink "$root/$media/$photo")" = "../$blob"
	test -s "$root/$media/$photo"
	sqlite3 -bail "$root/$db" '
		PRAGMA quick_check;
		PRAGMA foreign_key_check;
		SELECT version_num FROM alembic_version;
		SELECT a.id,
			(SELECT count(*) FROM chats WHERE account_id=a.id),
			(SELECT count(*) FROM messages WHERE account_id=a.id),
			(SELECT count(*) FROM media WHERE account_id=a.id)
		FROM accounts a ORDER BY a.id;
		SELECT account_id,id,ref,last_synced_message_id FROM chats ORDER BY 1,2;
		SELECT account_id,chat_id,last_message_id,full_sync_cursor,full_sync_completed_at
		FROM sync_status ORDER BY 1,2;'
}
prepare_fixture() {
	row=$(sqlite3 "source/$db" "
		SELECT m.file_path, m.content_hash, c.ref, m.message_id
		FROM media m JOIN chats c ON (c.account_id,c.id)=(m.account_id,m.chat_id)
		WHERE m.type='photo' AND m.downloaded=1 AND m.content_hash IS NOT NULL
		ORDER BY m.file_path LIMIT 1")
	IFS='|' read -r photo hash chat message <<< "$row"
	test -n "$photo"
	test -n "$hash"
	media=backups/media
	blob="_shared/${hash:0:2}/${photo##*/}"
	mkdir -p "source/$media/${blob%/*}"
	mv "source/$media/$photo" "source/$media/$blob"
	ln -s "../$blob" "source/$media/$photo"
	history=$(sqlite3 "source/$db" "
		SELECT c.ref || '/messages/' || v.message_id || '/versions'
		FROM message_versions v JOIN chats c ON (c.account_id,c.id)=(v.account_id,v.chat_id)
		ORDER BY v.id LIMIT 1")
	test -n "$history"
	inventory source > before
	head -4 before
	test "$(head -4 before)" = "$(printf '%s\n' ok 044 '1|11|331|49' '2|5|78|0')"
}
prepare_fixture
```

Expect `ok`, no foreign key violations, `044`, then `1|11|331|49` and
`2|5|78|0` for account, chats, messages, and media. Stop if they differ.
Leave the source database closed. Copy only the stopped archive tree.

### Open a copy with the native tools

```bash
compare_copy() {
	local root=$1 step=$2
	inventory "$root" > "$root.$step"
	diff -u before "$root.$step"
	cmp "source/$media/$photo" "$root/$media/$photo"
}
migrate_twice() {
	local root=$1 pass
	for pass in 1 2; do
		"${clean[@]}" "$NATIVE/telegram-archive" --data-dir "$lab/$root" migrate
		compare_copy "$root" "$pass"
	done
}

mkdir candidate older
cp -a source/backups candidate/
migrate_twice candidate

# Exercise an actual schema change on another disposable copy.
cp -a source/backups older/
"${clean[@]}" PYTHONPATH="$ref" PYTHONDONTWRITEBYTECODE=1 \
	DATABASE_PATH="$lab/older/$db" python -m alembic \
	-c "$ref/telegram_archive/alembic.ini" downgrade 043
test "$(sqlite3 "older/$db" 'SELECT version_num FROM alembic_version')" = 043
test "$(sqlite3 "older/$db" "SELECT count(*) FROM pragma_table_info('sync_status')
	WHERE name IN ('full_sync_cursor','full_sync_completed_at')")" = 0
migrate_twice older

native=("${clean[@]}" "$NATIVE/telegram-archive" --data-dir "$lab/candidate")
"${native[@]}" stats
demo_check() {
	local report status=0
	report=$("$@" check-media) || status=$?
	printf '%s\n' "$report"
	test "$status" = 1
	grep -Eq 'Broken links: +0 ' <<< "$report"
	grep -Eq 'Missing files: +1 ' <<< "$report"
}
demo_check "${native[@]}"
```

Require an empty diff after **each** pass on both copies. At `044` the
migrator validates the existing schema. Starting at `043` also tests that
migration restores both nullable rotation fields and advances the revision.
Use Alembic only on the synthetic copy. Never change a stamp by hand.

Native `stats` reads cached totals. The demo shows 45 media files for 49
media rows. Use the SQL counts for comparison. The demo deliberately lacks
one file. Expect a dry-run report with one missing file,
zero broken links, and exit 1. Stop on any other error, including exit 1
without that report. Leave `--repair` off.

### Check the viewer and restore Python

Use the same requests against both viewers. Reserve loopback port 18765.
The helper stops each process before the next step.

```bash
check_viewer() {
	local root=$1 base=http://127.0.0.1:18765
	curl -fsS --retry 20 --retry-connrefused --retry-delay 1 \
		"$base/api/health" | jq -e '.status=="ok" and .database=="connected"'
	curl -fsS "$base/api/accounts" | jq -e '(.accounts | map(.id) | sort)==[1,2]'
	curl -fsS "$base/api/chats/$chat/messages" | jq -e 'type=="array" and length>0'
	curl -fsS "$base/api/chats/$history" | jq -e 'select(length>0) | map(.text)' > "$root.versions"
	curl -fsS "$base/api/search/messages?q=morning" | jq -e 'select(.indexed and .total>0) | .total' > "$root.hits"
	curl -fsS "$base/media/$chat/${message}_photo" -o "$root.jpg"
	cmp "source/$media/$photo" "$root.jpg"
	if [ "$root" != candidate ]; then
		diff -u candidate.versions "$root.versions"
		diff -u candidate.hits "$root.hits"
	fi
}
probe() (
	set -euo pipefail
	local root=$1
	shift
	"${clean[@]}" BACKUP_PATH="$lab/$root/backups" ALLOW_ANONYMOUS_VIEWER=true \
		"$@" > "$root.log" 2>&1 &
	local pid=$!
	trap 'kill -INT "$pid" 2>/dev/null || true; wait "$pid" || true' EXIT
	check_viewer "$root"
	kill -0 "$pid"
)
probe candidate VIEWER_WEB_DIR="$ref/telegram_archive/web" \
	VIEWER_HOST=127.0.0.1 VIEWER_PORT=18765 "$NATIVE/telegram-archive" viewer

mkdir restored
cp -a source/backups restored/
mkdir native_readback
cp -a older/backups native_readback/
for root in restored native_readback; do
	compare_copy "$root" before_python
	"${py[@]}" -m telegram_archive --data-dir "$lab/$root" stats
	demo_check "${py[@]}" -m telegram_archive --data-dir "$lab/$root"
	probe "$root" PYTHONPATH="$ref" PYTHONDONTWRITEBYTECODE=1 \
		python -m uvicorn telegram_archive.web.main:app --host 127.0.0.1 --port 18765
	compare_copy "$root" after_python
done
```

Expect the same media report, version text, search count and linked bytes.
Inspect the logs if a request fails. The restore uses only the untouched
Python baseline. The separate readback checks Python against a schema
written by the native migrator. It does not establish compatibility with
later capture writes.

### Rehearse the Python containers

For a Docker deployment, repeat the rehearsal on Linux amd64 and arm64.
Use an isolated host with UID 1000, local Docker and both recorded Python
images already loaded for that platform. Allow only local container traffic
and loopback for the published viewer port. Keep the same shell and synthetic
files. The example uses the pinned images. For a checkout that includes
`python-rollback` stages, repeat on fresh copies with the local tags built
from `Dockerfile` using `--target python-rollback` and
`--target python-viewer-rollback`.
Leave the backup entrypoint and the viewer command intact.

```bash
test "$(id -u)" = 1000
rollback_backup=drumsergio/telegram-archive:9.14.2
rollback_viewer=drumsergio/telegram-archive-viewer:9.14.2
image_check() (
	set -euo pipefail
	local root=$1 from=$2 cid
	mkdir "$root"
	cp -a "$from/backups" "$root/"
	compare_copy "$root" before_images
	local opts=(--pull=never --read-only --tmpfs /tmp -v "$lab/$root/backups:/data/backups")
	docker run --rm --network none "${opts[@]}" "$rollback_backup" python -m telegram_archive stats
	compare_copy "$root" after_stats
	cid=$(docker run -d "${opts[@]}" -p 127.0.0.1:18765:8000 \
		-e ALLOW_ANONYMOUS_VIEWER=true "$rollback_viewer")
	trap 'docker logs "$cid" > "$root.log" 2>&1 || true; docker rm -fv "$cid" >/dev/null' EXIT
	check_viewer "$root"
	docker stop -t 30 "$cid"
	case "$(docker inspect -f '{{.State.ExitCode}}' "$cid")" in
		0|143) ;;  # Uvicorn may re-raise SIGTERM after shutdown.
		*) exit 1 ;;
	esac
	compare_copy "$root" after_viewer
)
image_check image_restore source
image_check image_readback older
```

Check the viewer logs for a clean shutdown. To check native-created
messages and media separately, also load the local native backup image
for each platform. Generate a new synthetic archive on one writable mount.
Its chat references differ, so derive the comparison files again inside
a subshell. Leave the recovery point and the earlier results untouched.

```bash
(
	mkdir native_content
	cd native_content
	lab=$PWD
	mkdir source candidate
	docker run --pull=never --rm --network none --read-only --tmpfs /tmp \
		-v "$lab/source:/data" --entrypoint generate-dummy-db \
		ta-backup:local --data-dir /data
	prepare_fixture
	cp -a source/backups candidate/
	probe candidate VIEWER_WEB_DIR="$ref/telegram_archive/web" \
		VIEWER_HOST=127.0.0.1 VIEWER_PORT=18765 "$NATIVE/telegram-archive" viewer
	image_check generated_readback source
)
```

## Prepare an opt-in copy

Use these steps for a separately approved evaluation. Leave the original
installation stopped and recoverable throughout the change.

1. Record the exact Python 9.14.2 images or package, commands, environment,
   mounts, ownership, and restart policies. Disable automatic restarts.
   Stop both viewers, every scheduler, listener, backup, import, merge,
   and maintenance job. Check that no process still uses the database,
   media, or account stores. A migration lock does not enforce this.
2. Record the schema, per-account counts, chat references, cursors, history,
   search results, and media checks privately. Preserve the matching
   configuration and viewer state, including `.push-secret` where present.
   Exclude any custom Telethon session paths from the snapshot. Leave the
   original sessions in place, protected and unmounted from the candidate.
   Never copy, convert, or extract them.
3. Take a consistent snapshot of the stopped archive. For SQLite, keep
   the database with any matching `-wal` and `-shm` files. Restore into
   an empty directory. For PostgreSQL, take a consistent dump and restore
   into a separate empty database on the same engine. Check
   `current_database()`, `current_schema()`, and the search path on the
   target. Keep the original connection settings out of the test.
4. Preserve media paths, relative links, `media/_shared` buckets, and
   hidden markers such as `.sharded`. Compare link text, resolved targets,
   file sizes, and sample hashes. Reject links escaping the copy. Mount
   absolute paths at equivalent locations inside isolation. An export of
   messages alone cannot restore this archive.
5. Give both native processes the same archive and media settings. Check
   the resolved database **before** running `migrate`. A wrong path can
   create an empty archive that still passes health checks. Run
   `telegram-archive migrate` twice with exclusive access. Compare the
   inventory after each pass. For PostgreSQL, check search indexes and
   the first generated ID on a disposable restore as well.

### Verify paths and entrypoints

| Setting | Effect |
| --- | --- |
| `DATABASE_URL` | Wins over `DB_TYPE` and local file settings. Otherwise `DB_TYPE=postgresql` selects the `POSTGRES_*` settings. |
| SQLite file | First nonempty setting wins in order of `DATABASE_PATH`, `DATABASE_DIR/telegram_backup.db`, `DB_PATH`, then `BACKUP_PATH/telegram_backup.db`. |
| `BACKUP_PATH` | Defaults to `/data/backups`. Media lives in its `media` child even with a separate database. |
| `SESSION_DIR` | Defaults to the sibling `/data/session` with the standard layout. Give native capture its own private, writable directory. |
| CLI `--data-dir ROOT` | Sets `BACKUP_PATH=ROOT/backups` and `SESSION_DIR=ROOT/session`. It overrides a custom session directory and leaves database overrides in effect. |

For a checkout containing the candidate Dockerfiles, build from the
repository root. Use local tags for both images.

```sh
docker buildx build --load -f rust/docker/Dockerfile --target backup -t ta-backup:local .
docker buildx build --load -f rust/docker/Dockerfile --target viewer -t ta-viewer:local .
docker run --rm --network none ta-backup:local --help
```

Both images run as UID 1000. Pre-create the host directories and check
access before starting either service. Keep a writable `/tmp` on each
read-only root. Share only the archive at `/data/backups` and any separate
SQLite directory. Give both services the same database settings **and**
mounts. For example, with `DATABASE_DIR=/data/other`, bind the same restored
directory at `/data/other` on both. SQLite needs the directory writable for
the database, sidecars and `.push-secret`. Give only backup the writable
account mount. Never mount the old data root containing Telethon sessions.

The backup wrapper sets `TA_CONTAINER_MIGRATE=1`. After parsing arguments,
the CLI migrates the resolved target before commands such as `stats` and
the default `schedule`. Help, parse errors, `auth` and `check-health` skip
migration. Explicit `migrate` runs once. Use it first with exclusive access.
Both native backup images translate `python -m telegram_archive` and
`python -m src` prefixes and their `.setup_auth` forms for login. The
`check-heartbeat` executable aliases `telegram-archive check-health`.

Remove custom viewer `entrypoint` overrides so the wrapper runs. The wrapper
accepts the stock 9.x Uvicorn command and translates `--host` and `--port`.
For a new installation omit the command and set
`VIEWER_HOST=0.0.0.0` and `VIEWER_PORT=8000` (image defaults). Keep the
published port on loopback. For SQLite pushes from a separate backup
container on the same network, set **its** `VIEWER_HOST=telegram-viewer`
(the viewer service name) and `VIEWER_PORT=8000`. Adjust the container port
in both services, publishing rule and any custom probe URL together.
Check a clean stop with a request in progress before enabling restarts.

Start the viewer after migration, without Telegram credentials. It can
initialize empty SQLite storage without a revision stamp and write viewer
state. It leaves existing schemas alone. Check an expected account and
message even when health passes. For PostgreSQL with read-only media,
pre-create `/data/backups/media` and verify any cache writes separately.

For offline demos only, run `generate-dummy-db --data-dir /data` as the
entrypoint with a fresh writable volume covering **all** of `/data`.
A separate `/data/backups` mount breaks cross-directory renames and hard
links. For `export-chat`, pass `-o /data/backups/chat.json` or use `-o -`
for JSON on stdout. The default working directory `/app` is unwritable.

### Check first-start failures

Stop 9.x before starting 10.0. A Telethon file that is still being written
stops import. An empty `SESSION_NAME`, a trailing slash or a final component
of `.` or `..` stops startup. See the [rename note](https://github.com/GeiserX/Telegram-Archive/blob/06b497b/changelog.d/rust%252Ftelethon-session-import.md)
if you previously used an empty name.

A phone mismatch stops capture. Only the newly created store is discarded.
Check the account mapping before restarting. The next start retries import.
Record these outcomes separately from a successful database comparison.

### Authorize owners who need a fresh login

Proceed only when the owners approve connecting to Telegram.
Keep all Telegram operations out of the offline rehearsal.

1. Keep the Python session directory untouched. Set `SESSION_DIR` to a
   fresh sibling such as `/data/session-native` on a separate mount. Omit
   `--data-dir` here and set `BACKUP_PATH` explicitly. Use simple, distinct
   session names with no path separators. Let the CLI create each leaf.
2. Supply the owner's settings privately. For one account use
   `TELEGRAM_API_ID`, `TELEGRAM_API_HASH`, and `TELEGRAM_PHONE`. For indexed
   accounts use contiguous `TG_ACCOUNT_1_*`, `TG_ACCOUNT_2_*`, and so on,
   with `API_ID`, `API_HASH`, `PHONE_NUMBER`, and distinct `SESSION_NAME`
   values. Check labels and per-account filters.
3. Have each owner complete the prompts in a private terminal with
   `telegram-archive auth` or `telegram-archive auth --qr`. The command
   visits every configured account in order. Keep codes, passwords, and
   QR images out of logs. An interrupted attempt can leave a directory
   that a fresh login refuses. For a retry, configure just the affected
   owner with a new unused name. Preserve successful stores and restore
   the full mapping before capture. QR login needs a terminal on both
   standard input and output.
4. Use the same native settings for subsequent runs. The native store
   lives under `SESSION_DIR/SESSION_NAME/` and includes `session.sqlite`
   and `ta-telegram-sqlx-v1`. Keep directories private (0700) and files
   private (0600). Never share one store across running clients.

### Decide whether to continue

Run one approved `telegram-archive backup` before enabling `schedule`.
Both can reorganize shared media before capture. Review cleanup flags
first. Check every account's result, unresolved items, failed downloads,
and cursor progression. Map each owner to the existing `accounts` row
by Telegram identity. Configuration positions and labels are insufficient.
Stop on a duplicate or unexpected account, missing history, or lost grants.

Compare the two viewers with equivalent access. Check both copies of a
private conversation and the lowest entitled account for a shared chat.
Use opaque chat refs for HTTP lookups. Verify restricted access, denied
downloads, edit history, search, and playback. Check integrations you
depend on separately, including OIDC, push, webhooks, transcription,
listener updates, and exports. A passing synthetic test covers none of
those live services. The scheduler heartbeat measures liveness only.
The CLI forwards `TELEGRAM_DEVICE_MODEL` when connecting. Verify the device
label in Telegram. Keep Python if a required workflow remains unverified.

## Roll back

1. Disable native restarts. Stop native capture, jobs, and the viewer.
   Preserve the candidate archive separately for any changes since the
   snapshot. Never overlay its database, sidecars, media, or sessions on
   the recovery point.
2. Return to the stopped Python archive or restore the matching database
   and media snapshot together into clean paths. Restore the recorded
   Python configuration, commands, permissions, and original Telethon
   mount on backup only. Restore any separate SQLite bind on both services. Keep
   the native store separate. Have owners review any unused new Telegram
   authorizations.
3. Reopen with the pinned Python 9.14.2 tools and viewer. Compare the
   original schema, per-account counts, references, cursors, search,
   versions, access rules, and linked media. Leave automatic jobs off
   until the checks pass. Resume only the Python writer and verify the
   next successful run for every account.

## Interrupted Desktop imports

Finish an in-progress import with Python before upgrading when possible. For a JSON export larger than 1 MiB, Python records a fingerprint of the beginning of the file. Rust checks the entire file before resuming. It keeps the older marker available during recovery but cannot use it to skip chats. Check that the export and destination account are correct and use `--merge` to complete the import in one run. Repeat the original `--chat-id` if one was set.

If Python stopped while copying an attachment and left a matching prefix without a database row, Rust saves the complete attachment under a separate name and preserves the partial file. Check the linked attachment before removing the partial copy.
