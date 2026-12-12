# Offline backup comparison

Run from the repository root with Python 3.14, the project's backup and test dependencies, SQLite 3.37+ and a filesystem that supports symlinks.

```sh
python -m rust.parity.backup
python -m pytest -q rust/parity/backup
python -m rust.parity.backup --candidate /absolute/path/to/rust-replay
```

The first command runs the Python implementation twice on independent, initially empty archives. The third replaces the second implementation with a trusted local executable. Both commands exit zero only for a complete match, print unified differences by checkpoint and remove the temporary archives. The tests also check the expected archive state and use an executable that plants a text change, a same-length byte change and a broken link.

## Candidate interface

Each step starts a fresh process from the repository root. The driver supplies absolute paths and a zero-based step index, for example

```sh
/absolute/path/to/rust-replay --fixture "$PWD/rust/parity/backup/fixtures/history.json" --step 0 --root "$archive"
```

Read the JSON file and run only the requested step. Reuse the contents of the supplied directory on subsequent invocations. Write the SQLite archive to `archive.sqlite` and the backup tree under `backup/media/` inside that directory. The reference also creates empty `session/` and `backup/media/avatars/users/` directories. Close all writers before exiting. The driver inspects the actual files and committed rows itself. Diagnostics go to stderr. Exit zero on successful completion, including an expected interruption. Nonzero exit, invalid JSON or a timeout of 120 seconds per step fails the run.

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
| `dialogs` | folder | One private dialog in folder 0, none in folder 1 |
| `history` | peer, exclusive minimum ID, ascending flag | Messages in ascending ID order through the step's inclusive upper bound |
| `download` | message ID, document ID, bytes served | Document bytes, including each retry |
| `pinned` | peer, limit | Empty list |
| `folders` | none | Empty list |

Startup and self lookups are local. A completed sweep requests pins with limit 100 and then folders. The included listener step returns `[]`. Do not load credentials, read a session or contact any service. The driver supplies a minimal environment and sets HOME to the run directory. The Python reference disables dotenv, rejects socket connections and substitutes the viewer notifier. The driver does not sandbox an external binary.

## Replay format, version 1

Use `--fixture PATH` to select another replay. The bundled [history.json](fixtures/history.json) contains only synthetic data. All IDs are integers, including one document ID above the exact integer range of an IEEE 754 double. Times are UTC ISO 8601 strings.

- `owner` and `peer` are user IDs. Resolve the owner at account index 1 with label `Replay`. Display names are `Owner` and `Peer`.
- `history` is an ordered list of messages with unique ascending `id`, `date` and `text`. Optional `out` selects the owner as sender and `reply_to` references a message. A `document` has an `id`, `name` and hex-encoded bytes in `hex`. Its MIME type is `application/octet-stream`. With `short_once`, omit the last byte on the first download in that step while declaring the full size.
- Each entry in `steps` has a diagnostic `name` and frozen observation time `now`. A `through` step runs an incremental sweep with batches of two, checkpointing every batch and using shared media. At `interrupt_after`, cancel iteration just after yielding that message, run cleanup and discard the uncommitted batch. The next process must resume from durable state.
- An `updates` step dispatches events in order, each with a `kind` and message `id`. A `new` delivers the history record, an `edit` overrides its `text` and `edit_date`, a `delete` requests soft deletion and a `reaction` supplies a complete single-emoji aggregate with `emoji` and `count`. Flush buffered reactions at the end. Events do not rewrite the history input.

The reference uses `TelegramBackup.backup_all`, handlers registered by `TelegramListener.attach` and the real database adapter's fresh SQLite schema. The fixture checks a restart with one buffered message, duplicate live delivery, a stale edit, reaction coalescing, deletion, overlapping history and a final empty sweep.

## Comparison scope

Compare every ordinary application table, including empty tables, column names and unordered rows with duplicates preserved. Keep timestamps, cursors, IDs and stored JSON text exact. Replace only the run directory prefix in `file_path` and bind each generated 22-character URL-safe `chats.ref` to its account and chat, checking uniqueness and stability across restarts. Compare request order and JSON types. Compare directories, file paths, SHA-256 of regular files and literal symlink targets without following links. SQLite, WAL and shared-memory files are represented by committed rows.

This is a partial SQLite check for one private dialog. It excludes FTS internals, SQLite system tables, schema constraints, migrations, PostgreSQL, multiple accounts, protocol-level pagination, scheduling, viewer notifications and abrupt process death. Cancellation allows cleanup to run.

Licensed under GPL-3.0-or-later.
