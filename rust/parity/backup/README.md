# Offline backup comparison

Run from the repository root with Python 3.14, the project's backup and test dependencies, SQLite 3.37+ and a filesystem that supports symlinks.

```sh
python -m rust.parity.backup
python -m pytest -q rust/parity/backup
python -m rust.parity.backup --candidate /absolute/path/to/rust-replay
python -m rust.parity.backup --candidate /absolute/path/to/rust-replay --all --backend both
```

The last command runs all bundled fixtures against SQLite and PostgreSQL. Use `--backend postgres` for PostgreSQL alone. SQLite remains the default. PostgreSQL requires `initdb` and `pg_ctl` on PATH, `pg_trgm`, Alembic, asyncpg, psycopg2 and a non-root user. Missing prerequisites fail an explicitly requested comparison.

The first command runs the Python implementation twice on independent, initially empty archives. The third replaces the second implementation with a trusted local executable. For fixtures with a `dialog`, the CLI first requires independent Python runs to agree on every selected backend before launching any external candidate. The comparisons exit zero only for a complete match, print unified differences by checkpoint and remove the temporary archives. The tests also check the expected archive state and use an executable that plants a text change, a same-length byte change and a broken link.

## Check upgrade and rollback between writes

Add `--handoff` to the last command to repeat each comparison twice more. One archive always uses Python. On the second archive the writers alternate at every restart, first with Rust starting and then with Python starting. Both orders must match every checkpoint, including the request sequence, stored rows, generated chat references, symlink targets and media bytes. A fixture with fewer than two steps cannot exercise a handoff and fails this check.

## Candidate interface

Each step starts a fresh process from the repository root. The driver supplies absolute paths and a zero-based step index, for example

```sh
/absolute/path/to/rust-replay --fixture "$PWD/rust/parity/backup/fixtures/history.json" --step 0 --root "$archive"
```

Read the JSON file and run only the requested step. Reuse the contents of the supplied directory on subsequent invocations. Write the SQLite archive to `archive.sqlite` and the backup tree under `backup/media/` inside that directory. The reference creates an empty `session/` directory. A sweep creates `backup/media/avatars/users/` for private dialogs or `backup/media/avatars/chats/` for shared dialogs, even without a photo. Close all writers before exiting. The driver inspects the actual files and committed rows itself. Diagnostics go to stderr. Exit zero on successful completion, including an expected interruption. Nonzero exit, invalid JSON or a timeout of 120 seconds per step fails the run.

For PostgreSQL the driver also passes `--pg-socket PATH` and creates independent, empty databases named `reference` and `candidate`. Use the latter as user `synthetic` on port 5432 via the supplied socket directory, and provision the schema with `ta_db::Database::migrate`. The Python reference runs the bundled Alembic migrations on step zero. The cluster listens only on the Unix socket inside a private temporary directory and shuts down after each fixture, including on comparison errors. No external database URL is accepted.

Emit one JSON array on stdout with the logical client requests in call order. For example, step zero produces

```json
[
  ["dialogs", 0],
  ["dialogs", 1],
  ["history", 202, 0, true],
  ["download", 2, 9007199254740993, 5],
  ["download", 2, 9007199254740993, 6]
]
```

| Request | Arguments after the name | Synthetic response |
| --- | --- | --- |
| `dialogs` | folder | One fixture dialog in folder 0, none in folder 1 |
| `history` | peer, exclusive minimum ID, ascending flag | Messages in ascending ID order through the step's inclusive upper bound |
| `download` | message ID, document ID, bytes served | Document bytes, including each retry |
| `pinned` | peer, limit | Empty list |
| `topics` | peer, offset message ID, offset topic ID, limit | One page containing the configured forum topic |
| `folders` | none | Empty list |

Startup, self and input-peer lookups are local. Traffic uses marked peer IDs. A completed sweep requests pins with limit 100 and then folders. Forum sweeps also request topics before history and again after pins, with both offsets zero and limit 100. Listener steps without a download return `[]`. Do not load credentials, read a session or contact any service. The driver supplies a minimal environment and sets HOME to the run directory. The Python reference disables dotenv, rejects network connections and permits only the selected PostgreSQL socket and substitutes the viewer notifier. The driver does not sandbox an external binary.

## Replay format, version 1

Use `--fixture PATH` to select another replay. The bundled [history.json](fixtures/history.json) contains only synthetic data. All IDs are integers, including one document ID above the exact integer range of an IEEE 754 double. Times are UTC ISO 8601 strings.

- `owner` is a user ID. `peer` is a positive bare ID, a private user by default. Resolve the owner at account index 1 with label `Replay`. A step may override `owner` and its configuration index `account` together to share the archive across accounts. Private display names are `Owner` and `Peer`.
- Optional `dialog` supplies a `title` and a `kind`. A basic `group` has `participants_count` and uses marked ID `-peer`. A `supergroup` or broadcast `channel` may have a `username` and uses `-(1000000000000 + peer)`. The archive stores both group kinds as `group`.
- Each incoming group message names a `sender` ID from `senders`, a list of user profiles with `id`, `first_name` and optional `last_name`, `username` and `bot`. Broadcast posts omit the sender and use the channel itself. A supergroup with a `topic` enables forum discovery. The mock returns its ID, title, date, icon color and pinned flag. A reply with `forum_topic: true` belongs to `reply_to_top_id` or, if absent, to `reply_to`.
- `history` is an ordered list of messages with unique ascending `id`, `date` and `text`. Optional `out` selects the owner as sender and `reply_to` references a message. A `document` has an `id`, `name` and hex-encoded bytes in `hex`. Its MIME type is `application/octet-stream`. With `short_once`, omit the last byte on the first download in that step while declaring the full size.
- Optional `entities` contains Telethon-style `MessageEntityBold`, `MessageEntityItalic` or `MessageEntitySpoiler` records with UTF-16 offsets and lengths. `grouped_id` carries a numeric album ID. For empty text, `blocks` supplies the rich message tree. See [rich.json](fixtures/rich.json) for the supported heading, paragraph, nested span and preformatted constructors.
- Each entry in `steps` has a diagnostic `name` and frozen observation time `now`. A `through` step runs an incremental sweep with batches of two, checkpointing every batch and using shared media. At `interrupt_after`, cancel iteration just after yielding that message, run cleanup and discard the uncommitted batch. The next process must resume from durable state.
- An `updates` step dispatches events in order, each with a `kind` and message `id`. A `new` delivers the history record, an `edit` overrides its `text` and `edit_date` and optionally its `document`, `entities` or `blocks`, a `delete` requests soft deletion and a `reaction` supplies a complete single-emoji aggregate with `emoji` and `count`. Flush buffered reactions at the end. Events do not rewrite the history input.

The reference uses `TelegramBackup.backup_all`, handlers registered by `TelegramListener.attach` and the real database adapter on both backends. The fixture checks a restart with one buffered message, duplicate live delivery, a stale edit, reaction coalescing, deletion, overlapping history and a final empty sweep.

The additional fixtures cover the following behavior.

- [restart.json](fixtures/restart.json) cancels before, exactly at and after a commit. Completed downloads survive an uncommitted batch.
- [accounts.json](fixtures/accounts.json) switches owners for the same peer and message IDs. Only the second account receives an edit, a reaction and a deletion.
- [replacement.json](fixtures/replacement.json) replaces a document twice, first without changing the caption. Stale and duplicate deliveries must preserve both earlier versions and trigger no downloads.
- [rich.json](fixtures/rich.json) checks astral characters, live rich replies, removal of a block tree and distinct formatting edits within one second.
- [group.json](fixtures/group.json) uses the same bare ID for the group and a member, a bot reply and a resumed outgoing reply.
- [forum.json](fixtures/forum.json) checks a pinned topic, direct and nested replies, live delivery and the overlapping history sweep.
- [channel.json](fixtures/channel.json) checks broadcast posts without a user sender, a reaction and a channel-scoped deletion.
- [anonymous.json](fixtures/anonymous.json) checks anonymous admins in a supergroup, as 9.15.1 stores them. A message with `anonymous` has no `from_id`. The group is its sender, under the group's title, also when the account itself posts anonymously. An optional `post_author` signature goes to `raw_data` from the sweep and from the listener.
- [short_live.json](fixtures/short_live.json) interrupts a first live attachment. The next history sweep must recover its bytes and record the later creation time.

## Comparison scope

Compare every ordinary application table, including empty tables, column names and unordered rows with duplicates preserved. Keep timestamps, cursors, IDs and stored JSON text exact. Replace only the run directory prefix in `file_path` and bind each generated 22-character URL-safe `chats.ref` to its account and chat, checking uniqueness and stability across restarts. Compare request order and JSON types. Compare directories, file paths, SHA-256 of regular files and literal symlink targets without following links. SQLite, WAL and shared-memory files are represented by committed rows.

PostgreSQL comparisons include public tables, generated search columns and the migration stamp. Sequence values are observed through assigned row IDs. SQLite uses the fresh ORM schema and excludes virtual FTS internals and system tables. Schema constraints, upgrades of existing databases, multi-dialog ordering, protocol-level pagination, scheduling, viewer notifications and abrupt process death remain outside this check. Cancellation allows cleanup to run.

## Group and attachment checks

Compare both forum topic passes, nested replies, group titles and membership counts, sender identities and reactions on channel posts. The fixtures distinguish a marked peer ID from a user ID with the same magnitude. Shared document delivery verifies the media row and bytes immediately after the listener update and after the next history overlap.

The transport runner exercises the archive writer and its update interface. The production listener's raw Telegram decoding and acknowledgment order have separate integration tests. A matching pair of missing files alone cannot establish successful delivery.

Licensed under GPL-3.0-or-later.
