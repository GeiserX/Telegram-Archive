# Backup reconciliation

Scheduled and one-shot backups are to call `ta_reconcile::sweep` before
emoji processing and media verification. No backup entry point calls it yet
in this revision. It calls capture once and uses its transactional pin pass
even when both scans are off.

The lower-level `reconcile(&db, &client, account_id, &config, &successful)`
returns `ta_backup::Result<Changes>` and performs its own pin pass.
Use it only with a caller-provided slice of successful, already selected
marked chat IDs for the authenticated archive account. Do not run both
entry points on the same sweep. Neither opens a session or migrates a DB.

## Scope and failure handling

The archive client reports the marked IDs of peers whose last history page
was accessible during the current sweep. Reconciliation visits only that
ordered list, including peers with no new messages. A listener write cannot
change this set. Reconciliation runs after capture has cleared its progress flag
and calculated statistics, so a hard deletion can leave cached totals stale
until the next refresh.

The sync window uses post dates, includes fractional days and excludes soft
deletions. Zero selects all history. The older pass shares a request budget
across peers and only updates the full-sync cursor. A flood leaves the current
older batch for next time. The independent reaction pass also includes soft
deletions, uses one-shot reads and resumes by count after a flood. Neither
pass reapplies topic exclusions to stored messages.

Only an explicit empty constructor in an exact, peer-checked, ordered reply
can be a deletion. A separate peer-dialog read must show an accessible
entity and a live top message. In a channel or supergroup, only an ID above
`available_min_id` can be deleted, and a second lookup must miss it too. A
group that hides its history without that limit confirms nothing. This can
defer genuine deletions, especially in empty dialogs. A partial reply can
still update unique, matching live messages. Missing IDs, service messages,
failed reads and minimal reaction snapshots never authorize deletion.
A successful empty pin search clears pins. The standalone pin pass rejects
partial searches and retains the first 100 pins.

SQLite uses an immediate transaction and PostgreSQL locks the owning account
like the capture writer. The owner is rechecked inside each write transaction.
A sync batch commits edits, displaced versions, snapshots, reactions and
confirmed deletions together. A failed batch write rolls back that batch
only. It counts in `failed_batches`, the pass goes on, and it does not by
itself make `sweep` or `reconcile` return an error. This holds for the recent
pass, the older rotation and the reaction re-sweep. The next pass retries the
batch. A failed archive read still stops the run. Hard deletion
uses the migrated schema's foreign-key cascades plus explicit transcript and
aggregate cleanup. No files are unlinked.

## Edits and replacement media

Sync compares UTC edit times under the account lock. A missing or zero edit
time cannot replace content. An equal time can fill an unknown `edit_hide`
flag. A newer hidden edit can reveal a media swap, but a reaction alone
creates no version. The displaced text and media share the prior visible edit
time, or the send time when the prior edit was hidden or absent.

Wire text takes precedence. For rich messages, sync uses capture's block
converter and the shared UTF-16 entity renderer. A newer partial edit gets
one optional expansion request before the write transaction. Only a complete
tree matching peer, message ID, edit time and rendered prefix can supply the
rest. A flood pauses these requests across both scans for this run. If the
tree stays partial, an archived caption beginning with that prefix keeps
its text and formatting, even if the media changed. A different prefix is
recorded as an edit with the partial tree.

Photos, documents and file-backed link previews use the recorded Telegram
file ID first. For older rows, the shared filename parser recognizes a
15–20 digit ID with an optional minus sign followed by `_` or `.`. Unknown
IDs and preview-to-preview refreshes cannot establish a swap. Reclassifying
the same file keeps its row ID and attempt count.

A changed identity preserves the old row, including pending or skipped media,
in `media_versions`. The replacement starts pending with a fresh ID above
the matching suffixes in both tables for this account. Reconciliation does
no replacement downloads. Capture's own pin handling applies to the wrapper.

## Validation

Run `cargo test --offline -p ta-reconcile` for synthetic TL replies against
a migrated in-memory SQLite archive. Coverage includes access refusal,
rollback, rich edits, media history, scope, both deletion modes and flood
resumption. PostgreSQL shares the SQL. The tests use no external database
or Telegram connection.
