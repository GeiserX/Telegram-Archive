# ta-backup

This crate captures private dialogs, groups and channels from an asynchronous
`Client`. It handles formatted text, replies and document attachments on SQLite
and PostgreSQL. The `rust-replay` executable is an offline transport for the
version 1 backup parity harness. It never opens a Telegram session.

## Integration

1. Open and provision a `ta_db::Database` before starting writers. Pass a
   clone, a trusted media directory, the owner's user ID, configuration
   index and display label to `Archive::open`. The resulting account key
   scopes messages, cursors, folders, files and listener updates.
2. Implement `Client` with one active history iterator. Begin after the
   supplied exclusive cursor and yield messages in ascending ID order.
   Return `Error::Interrupted` for cooperative cancellation. Supply UTC
   timestamps without a time zone. A history message with `reactions: None`
   leaves reactions unchanged. `Some(vec![])` clears them.
   Implement `Client::formatting` to supply album IDs, UTF-16 spans and
   rich block trees for the current message. Plain text is the default.
   Supply the rendered text in `Message::text`. The replay transport uses
   `ta-messages` to convert the original wire data.
   Return `Client::shared_dialog` metadata for marked groups and channels.
   For forums, `Client::topics` lists the topics before history and again
   after pins. The transport handles pagination and icon resolution.
   Use `Client::take_metadata` for full sender profiles, separate topic
   roots and raw data including formatting. For a channel post, supply the
   marked sender ID and title without a user profile.
   For a buffered transport, record UTC once when each history page arrives,
   before enrichment. Return that stamp from `Client::history_observed_at`
   for every message from the page. The default reads UTC on delivery and
   is suitable for unbuffered results. Replay returns the step clock.
3. Call `Archive::sweep` with the sweep start time and a nonzero batch size.
   Run one sweep per archive at a time. Each batch commits messages, media
   records, reactions, sender profiles and the high-water mark together.
   Legacy sender observations without metadata and completed files can
   outlive an interrupted batch. No database
   transaction spans a client request.
4. Use `Archive::listener` for ordered events. Call `dispatch` for each event
   and `flush` periodically and before shutdown. A failed flush retains
   pending snapshots. Live events never advance the history cursor.
   Reconciliation ignores observations older than the latest committed
   snapshot for the account, chat and message. Count changes carry their
   timestamp in `reaction_history`. Unchanged and empty observations that
   produce no change use one `reaction_observed_us:<account>:<chat>:<message>`
   metadata key until a whole-microsecond count change supersedes it.
   Delete the matching keys after deleting the chat's messages, before
   committing the purge. Bind `reaction_prefix(account, chat)` to
   `PURGE_REACTION_OBSERVATIONS` in the same transaction.

## Replay and tests

The replay binary uses the sibling `ta-db/sql` schema files to initialize
an empty SQLite file the same way as an unstamped ORM archive. Existing
archives are reused. On PostgreSQL it uses `Database::migrate` over a private Unix socket. Schema migration stays with the production caller.

Run the following in this crate. The last test starts a temporary
socket-only PostgreSQL cluster with `initdb`, `pg_ctl` and `pg_trgm`.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo test --test engine postgres_capture -- --ignored
cargo build --bin rust-replay
```

From the repository root, set `CANDIDATE` to the absolute path of the
built executable and run both comparisons.

```sh
python -m rust.parity.backup --candidate "$CANDIDATE" --all --backend both
python -m rust.parity.backup --candidate "$CANDIDATE" --fixture rust/crates/ta-backup/tests/alternate.json --backend both
```

## Scope

The transport returns whole documents in memory. The file store verifies
length, hashes bytes and publishes shared files without overwriting a
conflicting destination. Conflicts require separate repair. An edit preserves the
prior caption, entities and rich tree. Replacing a document keeps the old
media row and publishes an empty current row under a fresh ID before a
live download. A short download leaves that row pending. Concurrent late
downloads cannot overwrite a different current file. A late download can
fill an earlier version. A legacy filename can help identify a replacement
but cannot on its own block a completed download.
A live edit that adds the first attachment creates a pending row and no
media version. A repeated edit retries a pending row that names the same
file. A stored filename locates existing bytes only when it starts with the
document ID. Otherwise the writer uses its own ID-scoped name. A partial live
reaction list never removes reactions it omits. A history poll or preview
received before the newest stored state of that kind adds no snapshot.
Recovery rows commit only to the account and chat that prepared them.

History transport errors stop the sweep. Optional topic and pin lookups
leave prior values intact on request errors. Dropping a running sweep
future or killing the process can leave the progress flag set until a
subsequent sweep. Scheduling, flood control and viewer notifications
belong to the caller.

## Reaction receipt order

Use one production backup process for each account. Stop it before switching
runtimes. During a handoff, a Python listener and a native history page may
overlap. The Python listener keeps the time it received each update through
debouncing, including edits and messages that wait for storage. On PostgreSQL
the native writer locks the chat, then the message. It reads timestamps in
the next statement so it sees any confirmation committed during the wait.

The Python listener records an unchanged snapshot in the same
account, chat and message key that the native writer reads. Both compare
UTC microseconds since the Unix epoch. A native receipt with finer precision
keeps three fractional digits. The next whole-microsecond count change puts
the observation in history and retires the key. Hard deletion retires it too.

History clients supply the UTC time when they received a page. All messages
on that page keep this timestamp through later work, including file transfers.
A strictly newer observation wins. Exact ties use delivery order. Keep clocks
synchronized if the two processes run on different machines.
