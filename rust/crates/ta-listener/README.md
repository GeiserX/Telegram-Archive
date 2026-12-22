# ta-listener

The listener captures updates for one authorized account. The scheduler owns
login, backup scheduling, database migration and shutdown. It decides whether
to start a listener from `enable_listener`. This revision supplies the
listener and its offline replay only. The scheduler and CLI do not start it
yet, so an integrator opens it and calls `with_delivery` as below.

1. Open a migrated `ta_db::Database`. Pass a clone, the account view from
   `Config::for_account`, and the authenticated `account.me().id()` to
   `Listener::open`. The backup writer resolves the archive account by Telegram
   identity. The configuration index selects the account filters.
2. Call `run` with the shared account, channel states collected while paging
   dialogs, the backup client and a shutdown future. The account supplies a
   single receiver and resumes existing checkpoints. Use `drive` to retain
   control of an existing receiver and retry it on error. Use `apply` for a
   single envelope when the caller owns acknowledgment.
3. On shutdown the driver finishes the current batch, drains reactions,
   flushes status and clears active-since. It leaves the heartbeat. Drop the
   listener before shutting down the account. If `run` returns a transport
   error, reopen the account to resume from the last durable checkpoint.
4. Refresh archived chat membership with `reload_scope`. Folder snapshots
   and topic exclusions are shared with the configuration. Use `recover`
   with a resolved peer and up to 100 known message IDs after a gap. It
   honors the listener switches and only treats a verified deletion as a
   tombstone. Keep periodic history backup enabled to collect missed messages.

## Persistence and delivery

The production Telegram source enables `Source::TIMED_REACTIONS`. With
`LISTEN_REACTIONS` enabled, `run`, `run_when_ready` and `drive` on that source
coalesce full snapshots across envelopes by chat and message. Raw updates and
edits replace earlier snapshots. A new message only fills an empty slot.
Partial snapshots are ignored. Empty aggregates remove all reactions.

The timer runs every `REACTION_DEBOUNCE_SECONDS` (default 1.5, minimum 0.1).
New arrivals do not reset it. A slow envelope can delay a tick until the write
and checkpoint finish. The driver drains early before exceeding 512 distinct
messages. Larger individual envelopes reconcile directly before acknowledgment.

Before each live checkpoint the listener commits changed snapshots and their
observation times to account-scoped `metadata` rows in the archive. A failed
journal write leaves the envelope unacknowledged. Each drain reconciles entries
independently, removes successful rows after commit and retries failures on the
next tick. Shutdown and transport errors trigger a final drain. A failed final
drain returns an error and leaves durable work for the next live start, which
drains it before consuming updates. Replays use the original observation time
so they cannot replace newer reaction history.

Custom sources opt into this behavior with `const TIMED_REACTIONS: bool = true`.
By default they reconcile before each acknowledgment. Standalone `apply` and
`recover` always reconcile before returning. Empty envelopes are acknowledged
too. A failed write or checkpoint can replay prior operations. Live capture
never advances history or full-sync cursors.

The account lock serializes extended writes with the backup writer. It is
released before transfers. Media transfer failures leave the message in place
for later reconciliation. Downloads use the account transport during `run`.
For standalone `drive` or `apply`, the supplied backup client can provide
document bytes. Photos and rich-message expansion require the account transport.

An update can name a sender, or the person in a service line, only by id. The
listener stores the message, sends its viewer event and puts the row in a queue
of its own account, in memory, for at most 4096 rows. `run` serves the queue
beside the updates with the account's own client. With `drive` or `apply`, the
caller takes the one `sender_lookup()` and serves it. One request answers all
rows of a person that wait. A flood wait pauses the lookups with the backoff of
the other reads, up to `MAX_FLOOD_RETRIES` waits of at most
`MAX_FLOOD_WAIT_SECONDS` each. Nothing is remembered after the answer.

One conditional statement per row, in transactions of 100, fills an empty
`sender_name` and a service line that still says "Someone". It requires the row
the listener stored: the same ids, sender and `created_at`, not deleted. A
message the viewer shows then gets a second `edit` event with `sender_name`. Its
`new_message` event carried `name_pending: true`, and the viewer holds the push
for up to five seconds. A lookup that brings no name ends that wait with an
`edit` event that carries only `name_pending: false`. A later backup fills a
missing sender name, not a line.

A partial user in an update (`min`) only fills empty fields. A full one
replaces the stored fields. 9.x lets a partial user clear them too. The backup,
gap-fill and the import store a person with the same statement
(`ta_db::SenderProfile`).

`subscribe` provides best-effort account-tagged viewer events. A subscriber
must enforce its own visibility rules, tolerate replays and reload on lag.
Opening a listener keeps replay offline. Call `with_delivery` after checking
the resolved archive account. This uses the existing PostgreSQL pool
or the configured SQLite viewer push endpoint. The listener awaits each viewer
push after the corresponding write commits. Applied edits and first deletions
also queue filtered webhooks with the archived sender and prior text. A message
that the listener itself stores queues `message_new` once, before its media.
If its sender's name must be looked up first, the event waits for that lookup
or for the close, and later events of the same message wait behind it. Delivery
is best effort. A later failure in the same envelope can replay earlier commits.
A webhook, viewer push or transcription setting that passed config
validation but cannot build a client turns that part off instead of failing
setup. `disabled_delivery` lists those parts, and the CLI names the settings
to check without printing their values.

A current, successfully downloaded audio or video file matching the transcription
configuration is passed to `ta_jobs::Runner::download` in the background. Each
listener retains up to 32 tasks sharing one provider client. The scheduled drain
can pick up deferred or interrupted work. No webhook retry or transcription
request holds a database lock or blocks acknowledgment. On exit, `drive` gives
the tasks two seconds to finish, then cancels and joins the rest. Call
`close_delivery` after standalone `apply` or `recover` use.

The listener queues custom emoji, refreshes chat avatars on eligible service events
and shares the history renderer for rich text. Live and archived media can share
a file through a validated link into the archive's shared directory. An incomplete
attachment does not prevent the message from being stored.
