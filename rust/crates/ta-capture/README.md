# ta-capture

Run `ta_capture::sweep(db.clone(), &account, config.for_account(index)?)` with
the matching authorized user account, migrated database and a Tokio runtime
with I/O and time enabled. Await the result before starting the next account.
The caller owns login, shutdown and scheduling. Backup progress keys are
global. `Report` counts observed messages and completed transfers, excluding
media files reused from disk. A map picture counts once for each message that
gets one, also when it reuses the picture of an earlier message. Respect the
delay in `CaptureError::Flood`.

## Live history

- Normalize IDs against this account. Main dialogs win over archived
  duplicates. Priority chats come first. Direct mode uses the peer cache,
  a bounded scan and a second lookup. An exact match wins and ambiguous
  bare IDs stay unresolved. Migration reconciliation requires a nonempty
  selection in either dialog list. A complete scan records unresolved configured IDs per
  account and scan limit. A new missing ID or a higher limit allows another
  scan. The five-minute deadline covers regular and archived dialogs together.
- Outside whitelist mode, `EXCLUDE_DELETE_EXISTING=true` applies to explicitly
  excluded chats observed with a known type in a dialog listing. A missing
  lookup cannot authorize deletion. File cleanup follows the account-scoped
  database commit and retains shared files when ownership is uncertain.
- Inclusion folders use pinned and explicit peers. Display folders also
  apply contact, bot, group, broadcast and archive flags. Private dialogs
  retain names, phone, bot and deletion information. Optional descriptions
  stop on a flood. Forum topics include icon IDs and available emoji labels.
- Fetch ascending pages from the exclusive sync cursor at least one second
  apart. Skip configured topics before fetching rich content. A partial
  tree is completed only for the same peer, message, edit date and rendered
  prefix. Failed expansion keeps the partial tree. A flood pauses rich
  requests for this sweep. Use `ta-messages` for UTF-16 spans, service text,
  forward pointers, quotes and typed payloads.
- The writer takes `HistoryMetadata` immediately after each message. User
  profiles, message fields, raw JSON, custom emoji references, media rows,
  versions, poll and preview changes, reactions and the sync cursor commit
  together. Partial reaction counts can seed an empty archive. They cannot
  retire known counts. Only actual user profiles populate the users table.
  Chat and topic setup precede history. A second topic pass follows pins
  before folders are refreshed. When Telegram cannot list topics, use archived
  reply roots to recover available titles. The report counts each topic once
  per chat.
- A failed batch rolls back, including its cursor. A filtered suffix can
  advance the cursor with zero additional messages after all preceding
  rows commit. Placeholders alone never advance durable progress. Files
  are published before the transaction and may be reused after rollback.
  No database lock spans a Telegram request.

## Repeated message failures

A valid history row can still have an invalid sender or forward reference.
On the first local conversion failure, keep the cursor at the last safe ID
and archive later valid rows in their usual transactions. A filtered topic
or a later batch cannot release the freeze. Only the first unresolved ID
earns an attempt on that sweep. A successful retry archives the message.

On the second failed sweep for that ID, persist the give-up before allowing
any checkpoint to pass it. The metadata key is `message_failures_<chat>` for
archive account 1 and `message_failures_<chat>_account_<id>` otherwise.
The JSON fields `frozen_id` and `runs` track the retry. `given_up_total` and
the highest 500 sorted `given_up_ids` retain the history of skips. A crash
before the checkpoint can replay a recorded skip without counting it twice.
Missing or unreadable evidence, a failed metadata write or an ID that cannot
fit in the retained history keeps the cursor behind the failure. Warnings
include counts only.

Wrong peers, invalid page order, transport failures and writer errors never
qualify for this policy. Download failures keep their existing pending-row
behavior. Gap recovery, listener events and synthetic writer replays retain
their own error and cursor contracts.

## Group migrations

The account sweep reads `followed_migrations` for archive account 1 and
`followed_migrations_account_<id>` for other archive accounts when
`FOLLOW_CHAT_MIGRATIONS` is enabled. The listener can read the same sorted
JSON array of marked channel IDs. Explicit `CHAT_IDS` keep their usual
precedence. Global, group and channel exclusions suppress follow additions
without purging either history or removing a stored follow decision.

After the first pass commits, reconcile selected basic groups' live
`migrated_to` pointers with this account's stored `chat_migrate_to`
service actions. A live pointer wins for the same group. Skip destinations
already captured, configured, excluded, normally eligible as groups or
already followed. With the switch off, warn once by count. With it on,
merge decisions in a transaction before resolving new destinations.
A metadata failure warns and leaves capture best effort. An inaccessible
destination remains eligible for a later sweep. No database transaction
spans a lookup. No history or cursor moves between peers.

## Media and integration

Capture payloads even with downloads off. When downloads are enabled for
the chat, record metadata-only items except polls, which live in raw JSON.
File admission considers YouTube previews, allowed types, document MIME or
extension, then size. Filtered and oversized files retain their identity
and skip reason. New rows use `{chat}_{message}_{kind}`. Reclassification
keeps the current ID. A confirmed replacement keeps the old caption,
formatting and media row, then allocates a fresh suffix for the incoming
kind across current and historical IDs, including when a filter blocks it.

Live transfers call `Backup::download_with` using the scoped API ID and
configured proxy route for CDN support. A missing ID or unrepresentable
route disables CDN. The parallel switch passes the configured threshold,
request count and part size. Refreshes recheck peer, message, type, file
ID and length. History saves directly into the writer's private staging
directory. Hashing uses bounded reads and publication normally hard-links
the staged file into the shared store. Dropping the transfer removes its
partial files.

The public gap helpers `names`, `convert`, `download_attachment` and `enrich`
retain their signatures. Existing gap callers still use a separate
enrichment step and never advance the history cursor. The gap download
helper receives only media settings, so it supports parallel reads without
CDN. `download_attachment` still returns a byte buffer. File-backed gap
clients can use `download_attachment_to` with the writer's destination.
Existing replay and listener clients can keep using `Client::formatting`.

## Differences from Python

- Checkpoint every batch. Only local history conversion errors qualify for
  bounded retries. Unexpected history transport and batch errors stop the
  sweep for retry. Dialog pages and media chunks honor their respective short-wait
  thresholds independently. A retry resumes at the same page or chunk. The
  configured retry count and maximum server wait still bound each read.
- A temporary folder lookup failure preserves the last filter snapshot and stored folders. Flood waits and authorization errors still stop discovery.
  Names use page companions without
  remote fallback. History and listener messages share a converter for nested
  blocks, embeds and inline formatting. Embedded media inventories and access
  hashes stay out of the archive.
- The shared writer deduplicates attachments,
  preserves late downloads in media history and repairs managed links.
  Map previews use the asset worker. Older history reconciliation, avatars
  and deferred downloads run separately from the history iterator.

## Offline tests

Run `cargo test --offline -p ta-capture`. To include PostgreSQL, put
`initdb` and `pg_ctl` on PATH and run
`cargo test --offline -p ta-capture -- --include-ignored`. The same scripted
history scenario runs against migrated SQLite and a disposable Unix-socket
PostgreSQL cluster with the production core, history and index SQL. It
does not require the search extension. No test uses an existing database,
Telegram account or network service.
