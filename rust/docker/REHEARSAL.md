# Rehearse a 9.14.2 upgrade and rollback

Use an isolated synthetic archive. See [Upgrading to 10.0](../../docs/operations/upgrading.md#upgrading-to-100) for the operator procedure.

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
from `Dockerfile` using `--target python-rollback` and `--target python-viewer-rollback`.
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
