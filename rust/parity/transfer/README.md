# Offline transfer parity

Run from the repository root with Python 3.14, the project's backup and test dependencies (including Alembic, beautifulsoup4 and ijson), SQLite 3.37+ and a filesystem that supports symlinks.

```sh
python -m rust.parity.transfer --candidate /absolute/path/to/telegram-archive
python -m rust.parity.transfer --candidate /absolute/path/to/telegram-archive --case import --case resume
python -m pytest -q rust/parity/transfer
```

The first command runs all cases. The second selects two. The pytest suite checks the driver using independent Python processes and a deliberately divergent executable. It changes a committed message, one byte of an attachment, a link target and the exit status after a real repair.

The driver runs the Python CLI's migrations once, seeds synthetic SQLite fixtures and copies the complete input tree for each implementation. Every step runs a fresh process in its own side's directory with a private home, an explicit SQLite path, dotenv disabled and no inherited account settings. Only use a trusted local executable. The driver provides no OS sandbox. It never requests an account login, download, Telegram replay or external database.

| Case | Operations |
| --- | --- |
| `import` | Preview and load a Desktop account export with a private chat, a supergroup, styled text, a service reply, a forwarded message, an invalid date and a document. Retry the populated-chat refusal twice on the identical file, then edit and reimport with `--merge`. |
| `resume` | Abort the second group batch with a SQLite trigger on message 502. Check the first chat, the 500 committed group messages, attachment and exact cursor. Drop the trigger and resume from the unchanged export without `--merge`. |
| `html` | Reject a missing chat ID, preview and import two Desktop HTML pages. Check the joined sender across pages, service text, inline formatting, reply and attachment. Refuse a duplicate, merge a new message while preserving the title, then add `result.json` and verify it takes precedence. |
| `merge` | Preview and copy a selected account into an existing archive with a shared user. Repeat to exercise overlap refusal. Inspect both databases and media trees throughout. |
| `export` | Export JSON for the archive, apply an end-date filter, export a single chat through that day and refuse to overwrite the chat file. |
| `media` | Inspect, run `check-media --repair` and inspect again. Restore a missing entry from a hashed shared copy, queue an absent file for later download and recover a returned file. |

## What fails a comparison

Each step checks the expected exit status and compares every committed ordinary table, including empty tables and the migration stamp. Rows are unordered with duplicates retained. Stored JSON strings, identifiers, message dates, paths and seeded timestamps must match exactly. SQLite database files, WAL and shared memory are represented by committed rows. SQLite system tables, virtual search tables and shadow tables are outside this comparison.

The directory tree, literal link targets and regular file bytes must match, including JSON field order, whitespace and final newlines. The following generated values vary across runs.

- On Desktop import only, each new chat ref must encode 16 bytes as unpadded URL-safe base64, remain unique and stay bound to its account and chat across restarts.
- Generated import times must fall within the command interval, allowing whole seconds for SQLite defaults. The driver records which step last changed each creation, update, download, version capture and sync timestamp. Retaining a previous timestamp on just one side fails.
- The archive-wide JSON header's UTC `export_date` must fall inside the exporting process's interval. Only that value is replaced. Single-chat JSON has no such exception.

A different exit status, row, file or link produces a unified diff and a nonzero driver exit. The driver reports a command to reproduce each failed case. A timeout of 180 seconds per process or an invalid reference result also fails the run. Console wording, file metadata, PostgreSQL, generating HTML, abrupt process termination and sending a chat back to Telegram are outside this test.

## Overlapping imports

One intentional difference is reported at the HTML merge and the following JSON selection. Python 9.14.2 adds the two batch sizes (3 + 4) even though they share three messages. Rust reports the four distinct rows stored for the account and chat. The driver requires the exact Python value of seven, checks the four messages independently on each side, and requires the candidate counter to equal four. Only the reference counter for that chat and those two steps is restated as the row count for the remaining comparison. Python self-comparisons retain the raw values.

The HTML fixture includes a day separator with a negative ID. Only positive message IDs can establish a complete history starting at message 1. The importer recounts stored rows on merge, even if it only filled an earlier gap. Later backups can still increment the counter. The viewer counts messages from the rows themselves.

## Import checkpoints

A second intentional difference: 9.x and 10.x keep separate JSON import checkpoints. Neither version reads or clears the other's progress (`docs/operations/maintenance.md`, "What the importer does"). 10.x writes `import_progress_v10` and starts the fingerprint with `sha256:` in place of the export's length. On the candidate side only, the driver reads that row as the 9.x `import_progress` row, with the export's length in the fingerprint. The recorded chats and the hash must still match. A candidate that writes the 9.x row fails. Python self-comparisons keep the raw values.

## Refused reruns

A third intentional difference covers rerunning a finished JSON import without `--merge`. 10.x does not mark a refused chat as started, so every rerun stays refused until `--merge` (`docs/operations/maintenance.md`, "What the importer does"). 9.14.2 records the refused chat in its checkpoint, resumes it on the next run and succeeds on the third rerun. Only the `refuse`, `retry-first` and `retry-second` steps of the import case use this rule. On them the candidate must exit 1 with the `chat 101 already has 1 message.` and `--merge` message on stderr. At `refuse` only the 9.x checkpoint row is restated, so the rest is compared as usual. At the two retries the candidate must leave the archive exactly as the 9.x load left it. Load, resume and every other step stay full comparisons.
