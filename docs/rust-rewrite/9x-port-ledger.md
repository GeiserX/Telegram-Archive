# 9.x to v10 port ledger

There is no further 9.x release. v10.0.0 must carry every Python change made on `main` after tag `v9.14.2` (2026-12-11T23:16:54Z). This ledger lists each of those changes and where v10 carries it.

**Cut-over rule:** the cut-over waits until no row says `GAP` or `pending`.

**Source range:** commits on `main` that touch `telegram_archive/` or `tests/` since `v9.14.2`. There are 39 commits from four PRs: #687 (reactions), #703 (viewer filters, rollback, image tags), #716 (session lock) and #715 (session copies). The release commit for 9.14.2 is not counted. PR #726 is still open.

**Rust references:** `cutover` is `rust/cutover-preview`, the assembled v10 candidate. `batch-5` is the tip of the batch-5 stack, which contains `main`. A behaviour present on either branch counts, and the row names the branch. Test names are `crate: file: test`.

**Statuses**

- `carried`: Rust code does it, and a Rust test fails without it.
- `carried unchanged (frontend)`: the v10 viewer serves the same `index.html` and `static/` files. Any API the change depends on has its own Rust row or test.
- `carried unchanged (tooling)` / `(CI)`: the file stays in the v10 tree as it is, and its Python tests still run in v10 CI.
- `GAP`: v10 does not do it yet, or does it without a test.
- `not applicable`: v10 has no counterpart. The row gives the reason.

## Ledger

### Session lock (#716) and session copies (#715)

No released 9.x holds `.tg-archive.lock`. The lock was merged on `main` but never released. v10 therefore never meets a 9.x that holds it. The `-wal` and metadata checks are the only guard against a running 9.x, and "stop 9.x first" stays the rule. v10 has its own lock: the lock on its account store marker.

| 9.x commit | Behaviour added | Status | Rust location | Rust test |
| --- | --- | --- | --- | --- |
| 5e45bbc5 (#716) | Each command that opens the session takes an exclusive, non-blocking lock for the whole run. A second process stops at start. | carried | Both branches: `ta-telegram` `src/store.rs` `open()` calls `try_lock` on the store marker and holds it while the account is open. batch-5 only: e0bb78b (#718) refuses the first-start import while 9.x holds `.tg-archive.lock`. No released 9.x takes that lock. | `ta-telegram: src/store/tests.rs: only_fresh_directories_and_exclusive_reopens` (both). `ta-telegram: src/telethon/tests.rs: firststart81_a_9x_holding_its_session_lock_stops_the_first_start_before_any_copy` (batch-5) |
| d18b3f16 (#716) | The lock is taken on the real path of the folder and keyed by device and inode. It is taken before any session file is written. | carried | `ta-telegram` `src/store.rs`: `canonicalize` plus `still_at()` (device and inode check). The marker is locked before the database file is created. | `ta-telegram: src/telethon/tests.rs: a_lock_on_a_marker_moved_away_guards_nothing` (both). `firststart81_a_symlinked_session_is_locked_in_the_folder_9x_locks` (batch-5) |
| 719bfaf1 (#716) | Every client that owns the session takes the lock. A lock error refuses to run, except where the file system cannot lock. | carried (stricter) | `ta-telegram` `src/store.rs`: `store::open` is the only way to open a store. Any `try_lock` error returns `Error::Store`. v10 also refuses on a file system that cannot lock (see open questions). | `ta-telegram: src/store/tests.rs: only_fresh_directories_and_exclusive_reopens` |
| 49d1d5e4 (#716) | `backfill-topics` takes the lock before it resets the chat cursor. A refused run no longer changes the archive. | **GAP** | `ta-command` `src/lib.rs` `dispatch()` resets the cursor before the configuration is read and before `runtime::resume` takes the store lock. | `ta-command: tests/cli.rs: topic_reset_is_before_validation_and_stops_on_no_match` asserts the opposite order. |
| 8d5051e3 (#716) | Threads of one process share the lock. A passing ENOLCK warns and retries. `run_backup()` takes the lock before it creates the database. | not applicable | A v10 process holds one store lease per account. It never shares a lock between threads. v10 refuses on ENOLCK instead of running unlocked (see open questions). The v10 backup never creates the database: `check_schema` requires `migrate` first. | n/a |
| e351b2e9 (#716) | The standalone listener banner says it cannot run beside the scheduler and points to `schedule`. | **GAP** | v10 keeps a hidden `Listener` command (`ta-cli` `runtime::standalone`). When the store is held, `runtime::resume` maps the error to a generic "could not resume an authorized Telegram account" message. It names neither the other process nor `schedule`. | none |
| 30e83c22 (#716) | Docstring only. | not applicable | No behaviour change. | n/a |
| 91661229 (#716) | Windows lock test: deny only data access so the ACL can be restored. | not applicable | Test harness for the Python lock code. v10 uses `std::fs::File::try_lock`. | n/a |
| 3e8b5274 (#716) | Windows lock test: wait up to 15 s for a dead process's lock to clear. | not applicable | Test harness for the Python lock code. | n/a |
| 52795720 (#716) | Lock tests run in the test process, with Windows coverage. | not applicable | Test harness for the Python lock code. | n/a |
| 2ae2bca7 (#716) | The unopenable lock file test also runs on Windows. | not applicable | Test harness for the Python lock code. | n/a |
| a4a25bee (#715) | Golden and snapshot copies of the live session use SQLite's backup API: no lost `-wal` commits, a short temp name, UNC paths, real paths, and no copy over the live file. | not applicable | v10 makes no backup copies of its own store. It only reads the 9.x copies, once, at the first-start import. Since #718 the import refuses while a `-wal` file exists and never copies `-wal` (`ta-telegram` `src/telethon.rs`, `no_wal()`). | n/a |

### Viewer timeline filters (#703)

| 9.x commit | Behaviour added | Status | Rust location | Rust test |
| --- | --- | --- | --- | --- |
| 26311296 (#703) | Two menu switches, "Hide messages with pending media" and "Hide service messages", stored per browser. | carried unchanged (frontend) | Same `index.html` and i18n files on both branches. The API it depends on is the e9579567 row. | Python frontend tests in `tests/` |
| e9579567 (#703) | `hide_pending_media` and `hide_service` on `/messages` and `/search-count`, for every page mode. The `x-viewer-pending-media-hidden` header is set when a hidden pending row exists. Service rows stay visible on PostgreSQL before 16. | carried | Both branches: `ta-viewer-messages` `src/page.rs` (bc077ce, 30f50b3, 67192e8). The PostgreSQL fallback before 16 is `JsonDialect::PostgresLegacy`. | `ta-viewer-messages: tests/routes.rs: pending_media_filter_hides_only_actionable_rows`, `pending_media_filter_keeps_search_count_aligned`, `service_filter_hides_only_action_type_rows`, `service_filter_reads_only_valid_string_action_types`, `service_and_pending_filters_compose`, `filters_apply_to_cursor_poll_and_search_count`, `pending_media_notice_needs_the_filter_and_an_actionable_row`, `filter_flags_follow_the_boolean_contract`. Unit tests in `src/page.rs` for the SQL clause. |
| 346e644c (#703) | Rows from an explicit jump stay visible, and new arrivals are kept during filtered polls. | carried unchanged (frontend) | Same `index.html` on both branches. | Python frontend tests |
| 5b150ff5 (#703) | A missing jump target is hidden only after one unfiltered page confirms that it was deleted. | carried unchanged (frontend) | Same `index.html` on both branches. It uses the unfiltered `/messages` page. | Python frontend tests |
| 53e020f2 (#703) | A failed jump check keeps the poll results already received. | carried unchanged (frontend) | **batch-5 only.** The `index.html` on cutover predates this change. | Python frontend tests |
| 7e44d4a2 (#703) | Filtered arrivals are recovered across pages, and edited media is checked again. | carried unchanged (frontend) | Same `index.html` on both branches. It depends on `after_id` with filters returning the nearest eligible rows. | `ta-viewer-messages: tests/routes.rs: filters_apply_to_cursor_poll_and_search_count` (`after_id=2&limit=1` returns the nearest eligible row) |
| bfae8950 (#703) | The tag search applies both filters only with `scope=chat`. Search navigation follows the selected filters. | carried | Both branches: `ta-viewer-search` `src/tags.rs:76-77` (6426f40). | `ta-viewer-search: src/tests.rs: tag_filters_apply_before_the_scan_only_in_this_chat` |
| a82f5a5e (#703) | Test: the filters stay local to a tag search inside the chat. | carried | As in the bfae8950 row. | `ta-viewer-search: src/tests.rs: tag_filters_apply_before_the_scan_only_in_this_chat` |
| b80d4710 (#703) | Test fixtures supply filter state to the navigation and calendar frontend tests. | not applicable | Python frontend test fixtures. They run unchanged in the v10 tree. | n/a |
| 8cb8b234 (#703) | Test fixture supplies the default media filter. | not applicable | Python frontend test fixture. | n/a |

### Rollback to 9.x and image tags (#703)

| 9.x commit | Behaviour added | Status | Rust location | Rust test |
| --- | --- | --- | --- | --- |
| 2820540e (#703) | `rollback-viewer.sh --revoke-all` revokes all viewer logins and checks the result before the 9.14.2 viewer starts. The Python viewer refuses session rows it did not write. | carried unchanged (tooling) | Both branches keep `scripts/rollback-viewer.sh` and `scripts/prepare_viewer_rollback.py`. The Dockerfile `python-rollback` stage copies them. The startup refusal in `telegram_archive/web/main.py` is in no released 9.x. It ships only in rollback images built from the v10 tree (see open questions). | `tests/test_prepare_viewer_rollback.py`, `tests/test_rollback_viewer_command.py`, `tests/test_lifespan_restore.py`. `rust/docker/smoke.sh --rollback` in `docker-check.yml` |
| 13dcef76 (#703) | The refusal points to the host wrapper. The rollback checks the tagged digest format of v10 session rows. | carried unchanged (tooling) | **batch-5 only.** cutover has only the cherry-pick of 2820540e. | `tests/test_prepare_viewer_rollback.py` |
| 9c4f22b6 (#703) | The rollback reads the SQLite URL through the viewer's own SQLAlchemy dialect. | carried unchanged (tooling) | **batch-5 only.** | `tests/test_prepare_viewer_rollback.py` |
| 2fb78d18 (#703) | SQLite resolves the rollback database path, and its identity is checked. | carried unchanged (tooling) | **batch-5 only.** | `tests/test_prepare_viewer_rollback.py` |
| 65f4f2c6 (#703) | The rollback `DATABASE_URL` accepts SQLite connection options. | carried unchanged (tooling) | **batch-5 only.** | `tests/test_prepare_viewer_rollback.py` |
| 0b6da16b (#703) | Development builds never get stable image tags. | carried unchanged (CI) | Both branches: `docker-publish.yml`, `docker-publish-viewer.yml`. | `tests/test_image_tags.py` (same file on both branches) |
| 4b588b87 (#703) | A verified image is promoted only on the release lines it leads. | carried unchanged (CI) | Both branches: `.github/scripts/release_aliases.py` (same file). | `tests/test_image_tags.py` |
| c869ce62 (#703) | Tag promotion is serialized per image. | carried unchanged (CI) | Both branches: publish workflows. | `tests/test_image_tags.py` |
| d46332e3 (#703) | Shellcheck covers the maintained shell scripts. Synthetic rollback test data is labelled. | carried unchanged (CI) | Both branches: `shellcheck.yml`, `package_smoke.sh`. | shellcheck job |

### Reaction receipt order (#687)

| 9.x commit | Behaviour added | Status | Rust location | Rust test |
| --- | --- | --- | --- | --- |
| ca181b9b (#687) | Buffered backup pages commit reactions in receipt order. A chat purge deletes that chat's observation keys in the same transaction. | carried | Same commit, both branches: `ta-backup` `src/lib.rs` (`reaction_prefix`, `PURGE_REACTION_OBSERVATIONS`) and `src/store.rs`. cutover: the chat exclusion purge in `ta-capture` `src/exclusions.rs` (0403e95). Parity fixture `rust/parity/backup/fixtures/history.json`. | `ta-backup: tests/engine.rs: checkpoint_orders_buffered_pages_by_receipt_and_rolls_back_on_failure`, `deleting_a_chat_removes_only_its_watermarks_and_rolls_back_together`. `ta-capture: src/exclusions.rs: sqlite_keeps_shared_files_and_only_removes_the_selected_account` (cutover) |
| 4a7bb270 (#687) | A backup page keeps its original receipt time through delayed writes. Timed backup receipts and listener receipts share one freshness order. | carried | Both branches: `ta-backup` `src/lib.rs` passes `item.observed_at` from `Client::history_observed_at` to `reconcile`. `src/store.rs` compares full receipts. | `ta-backup: tests/engine.rs: checkpoint_orders_buffered_pages_by_receipt_and_rolls_back_on_failure`, `unchanged_and_empty_snapshots_block_delayed_flush_across_restart`, `delayed_flush_preserves_newer_history_and_legacy_baseline` |
| 355ccfe8 (#687) | Debounced receipts are ordered under the shared message lock, chat first and then message. | carried | Same commit, both branches: `ta-backup` `src/store.rs` `reconcile()` takes the message row lock after the chat lock. | `ta-backup: tests/engine.rs: postgres_capture` (the PostgreSQL block added by this commit; it needs a PostgreSQL server) |
| 4b13fff1 (#687) | A delayed page never reverts a newer observation from either listener, including changes below one microsecond. | carried | Same commit, both branches: `ta-backup` `src/lib.rs`, `src/store.rs` (`encode_receipt`, kept fractional digits). | `ta-backup: tests/engine.rs: buffered_page_cannot_revert_submicrosecond_change_or_confirmation` |
| 845b5bbe (#687) | The page receipt time survives slow media downloads and gap filling. | **GAP (test missing)** | cutover: the production transport stamps `received` when the page arrives (`ta-capture` `src/transport.rs:91`, returned by `src/lib.rs` `history_observed_at`). The gap filler passes its own `received` (`ta-cli` `src/gaps/telegram.rs:139`). | Engine tests use a stub client with fixed times. No test shows that the real transport or the gap filler stamps the time before downloads. |
| 9204388d (#687) | Test: buffered pages go through the real Python archive writer. | not applicable | Python test only. The Rust engine test `checkpoint_orders_buffered_pages_by_receipt_and_rolls_back_on_failure` runs buffered pages through the real store. | n/a |
| 2c8da51f (#687) | Test: deletion takes the parent lock first and removes only the scoped reaction rows. | not applicable | Python test only. Rust counterparts are in the ca181b9b and 2d5bd2ec rows. | n/a |
| 2d5bd2ec (#687) | Deleting one message under `DELETION_MODE=hard` removes its observation key, after a chat lock. The chat cleanup is bounded by a key range. | **GAP (test missing)** for the PostgreSQL chat lock; key retirement and bounded cleanup carried | **cutover only:** `ta-listener` `src/store.rs` `remove()` and `ta-reconcile` `src/store.rs` lock the chat row (`FOR UPDATE` on PostgreSQL), then delete `reaction_observed_us:<a>:<c>:<id>` (79ad678). The cited tests run on SQLite only, so removing the PostgreSQL lock fails no test. Both branches: the bounded `PURGE_REACTION_OBSERVATIONS`. | `ta-listener: tests/offline.rs: hard_delete_removes_dependent_rows_after_soft_mark`. `ta-reconcile: src/tests.rs: replacement_keeps_media_then_hard_delete_cleans_only_target_dependencies`. `ta-backup: tests/engine.rs: deleting_a_chat_removes_only_its_watermarks_and_rolls_back_together` (neighbouring prefixes `1:440` and `2:44` survive) |

### Open pull requests

| 9.x commit | Behaviour added | Status | Rust location | Rust test |
| --- | --- | --- | --- | --- |
| #726 (open) | Fixes for open CodeRabbit findings in the viewer, backup sweep, i18n and docs. | **pending** | Add one row per commit after it merges. | n/a |

## Upstream 9.x gaps fixed in v10

These are 9.x defects that v10 fixes and 9.x never will. The upgrade notes list each one as a v10 behaviour change. The IDs are kept from their triage. The same number can appear in both lists, so each ID is shown with its triage PR.

### From the #714 triage (landed on `main`)

| ID | 9.x defect | Status | Rust commit | Rust test |
| --- | --- | --- | --- | --- |
| #714 F003 | The legacy-folder fallback in exports and live media can reach another chat's folder. | fixed | 6782f281 (export). #723 8886bd4 (viewer media) | `ta-export: tests/html.rs: legacy_folder_fallback_stays_inside_the_exported_chat`. `ta-viewer-media: src/files.rs: files::tests::fallback_never_reaches_another_chats_folder`. `ta-viewer-export: html_export_reads_only_the_chats_own_legacy_folder` |
| #714 F012/F013/F014 | Verify restores over a newer file, does not fsync the folder, and leaves `.verify-bak` behind. | fixed | 430b586a | `ta-media-db: tests/verify_recovery.rs: verification_recovers_a_backup_left_by_an_interrupted_replacement` |
| #714 F018 | A merge never marks media rows pending. | fixed | 3d3eb630, b1da4810 | `ta-merge: tests/merge.rs: a_missing_source_file_never_adopts_another_target_file` |
| (#714, no ID) | A Telegram file-id name accepts 12 or more digits instead of 15 to 20. | fixed | d71de900 | `ta-merge: tests/merge.rs: a_numeric_name_proves_identity_only_as_a_file_id_without_a_hash` |
| #714 F020 | The PostgreSQL merge target is not locked. | fixed | 77ced0e4, fcff282d | `ta-merge: tests/backends.rs: postgres_target_locks_accounts_before_reading_owners` |
| #714 F021 | A transcript copy drops links to later rows. | fixed | 84af9510 | `ta-merge: tests/merge.rs: a_transcript_link_to_a_later_row_survives` |
| #714 F022/F026 | A merged account takes an ID that metadata or grants name. | fixed | f23b6624 | `ta-merge: tests/merge.rs: ids_named_by_target_metadata_and_grants_stay_reserved` |
| #714 F027 | A shared-file link dangles through an aliased chat folder. | fixed | ca46e067 | `ta-merge: tests/merge.rs: a_link_through_an_aliased_chat_folder_reaches_its_blob` |

### From the #725 triage (series 5)

| ID | 9.x defect | Status | Rust commit | Rust test |
| --- | --- | --- | --- | --- |
| #725 F004 | A long share label overflows the session username. | fixed | #721 7f3937b | `long_share_labels_mint_a_username_that_fits` |
| #725 F007 | A token and its audit row are not in one transaction. | fixed | #721 0845803 | `a_token_and_its_audit_row_commit_together` |
| #725 F034 | Notification settings accept a disabled account or a revoked token. | fixed | #724 8775f5c | `notifications_require_a_current_cookie_when_password_auth_is_on` |
| #725 F044 | Logout removes push channels only on a best-effort basis. | fixed | #721 9c7f50d | `logout_and_end_all_fail_rather_than_leave_push_channels` |
| #725 F045 | Share links with the same label share one push identity. | fixed | #721 ce5f690, 9c7f50d | `share_links_with_one_label_keep_separate_push_channels`, `revoking_a_token_removes_its_push_channels_and_keeps_its_siblings`, `push_channels_gain_their_share_link_on_a_head_archive` (the backfill fix is still in progress) |
| #725 F049 | A revoked token's device stays armed while a token with the same label lives. | fixed | #724 5fc3d7a | `push_channel_liveness_follows_the_registering_share_link` |
| #725 F052 | The avatar fallback serves another account's photo. | fixed (search and sender follow-up in progress) | #723 4e5103c, #722 a146c74, bb701f9 | `avatar_fallback_stays_within_the_accounts_own_photos`, `avatar_url_ignores_photos_only_another_account_recorded`, `ta-viewer-search: src/tests.rs: avatar_urls_ignore_photos_only_another_account_recorded` |
| #725 F060 | The transcript twin fallback ignores the viewer grant. | fixed | #722 6a1d672, #723 4685cee, #724 9e9fa15 | `transcript_twins_stay_inside_the_served_chat`, `twins_from_another_chat_or_without_an_owner_are_not_served` |
| #725 F047 | Folder tabs are merged across accounts. | fixed | #722 a2a35f4b | `ta-viewer-chats: tests/routes.rs` (two accounts' folder 2). `tests/test_chat_list_refresh_frontend.py: test_a_folder_tab_names_its_account` |
| #725 F009 | A folder is listed as an avatar. | **open** | — | — |
| #725 F010 | The avatar index expires only when the folder mtime changes. | **open** | — | — |
| #725 F011 | Cached stats are keyed by chat ID instead of the chat ref. | **open** | — | — |
| #725 F012 | The chat page and its total come from different reads. | **open** | — | — |
| #725 F013 | The folder count and the folder list use different chat sets. | **open** | — | — |
| #725 F017 | Unicode case variants drop out of the hashtag candidate set. | **open** | — | — |
| #725 F018 | Truncation is reported without checking for one more candidate. | **open** | — | — |
| #725 F020 | Avatar files that the media route rejects are still listed. | **open** | — | — |
| #725 F021 | Emoji readiness is reported without checking that the file can be served. | **open** | — | — |
| #725 F022 | 416 is returned for a range set that has a satisfiable member. | **open** | — | — |
| #725 F023 | Range is applied before cache validators are checked. | **open** | — | — |
| #725 F025 | `has_more` is counted over storage rows, not gallery items. | **open** | — | — |
| #725 F027 | Web Push keys are stored without validation. | **open** | — | — |
| #725 F028 | A failed unsubscribe write is not reported as retryable. | **open** | — | — |
| #725 F035 | Stats setup is skipped without checking that the cache exists. | **open** | — | — |
| #725 F036 | The stats timestamp is read apart from its cached data. | **open** | — | — |
| #725 F037 | A byte read in flight can fill a cache that was just cleared. | **open** | — | — |
| #725 F039 | The notification owner of historical media is not resolved. | **open** | — | — |
| #725 F040 | A failed notification is no longer retryable once the transcript commits. | **open** | — | — |
| #725 F043 (major) | A share exchange succeeds when the issued cookie cannot sign the user in. | **open** | — | — |
| #725 F050 (major) | A generic 403 deletes push subscriptions. | **open** | — | — |
| #725 F051 (major) | Gallery items without a type get no usable cursor. | **open** | — | — |
| #725 F053 (major) | The media root cannot become available after startup. | **open** | — | — |
| #725 F058 (major) | The audio hash alone binds a callback to an unassigned attempt. | **open** | — | — |
| #725 F059 (major) | A redelivery without a job fails a later attempt. | **open** | — | — |

The 9.x `file:line` for each open item is in the #725 triage. Two Python-only defects are dropped because no Python release follows: a Windows `.tg-session-copy-*.tmp` file can stay behind when the replace fails, and one test leaves a ticker task unawaited.


## Work items

Each item is fixed or answered before the cut-over. The numbers are stable: review replies cite them as "ledger row N".

1. **49d1d5e4: `backfill-topics` changes the archive before it takes the session lock.** Crates: `ta-command` and `ta-cli`. Open the account (take the store lease) before `reset_chat_sync_cursor`. A run refused because another process holds the store must leave `sync_status` unchanged. Replace `topic_reset_is_before_validation_and_stops_on_no_match` with a test that holds the store and checks that the cursor did not move.
2. **e351b2e9: a refused listener does not say why.** Crates: `ta-telegram` and `ta-cli`. Give "store held by another process" its own error, separate from other `Error::Store` cases. The refusal from `Listener`, `backup` or `schedule` names the other process and points a standalone listener at `schedule`. A test holds the store and checks the message.
3. **845b5bbe: no test for the page receipt time in production.** Crates: `ta-capture` and `ta-cli` (gaps). A test uses a transport with a slow media download and a listener confirmation that arrives during the download. The page's reaction rows keep the page arrival time, and the newer confirmation wins. The same test covers the gap-fill path in `ta-cli/src/gaps`.
4. **2d5bd2ec: the PostgreSQL chat lock on a single-message hard delete has no test.** Crates: `ta-listener` and `ta-reconcile`. The hard-delete tests also run on PostgreSQL. A test goes red when the `FOR UPDATE` chat lock is removed: for example, a concurrent chat delete must wait for it.
4b. **#726: pending.** When #726 merges, add its rows and classify them.
5. **Branch alignment, not a ledger gap.** cutover is missing parts of `main` that batch-5 has: #718 (the first-start import refuses while 9.x holds its lock), 53e020f2 (`index.html`), and 13dcef76, 9c4f22b6, 2fb78d18 and 65f4f2c6 (rollback script and viewer message). The cut-over tree must include them. 2d5bd2ec's per-message key retirement lives only on cutover, in `ta-listener` and `ta-reconcile`. Both halves must reach the release tree.
6. **The published 9.14.2 against a v10 database.** The upgrade matrix starts the published 9.14.2 image on a database v10 has written, and proves that it is refused or that the data is unchanged. A control run shows the leg can go red.
7. **An empty reaction list writes no observation key (4a7bb270 parity).** Crates: `ta-listener` and `ta-reconcile`, wherever `reconcile` writes the key. Test: an empty list on a message with no reactions and no key leaves no key. A mutation that writes the key goes red.
8. **MTProxy on macOS (#789).** Crate: `ta-telegram`. Two MTProxy tests time out on macOS and pass on Linux. v10 ships macOS wheels, so either the tests' macOS assumption or the bridge on macOS is fixed before the cut-over.
9. **The live SQLite identity is bound to the path, not the open file (#791).** Crate: `ta-db` (`location()`). Fixed before any runtime consumer of the live identity lands. The plan is in the issue: stat before and after the stamp query, a Linux `/proc/self/fd` check, and `null` elsewhere. No `unsafe` file-pointer route.
10. **Push-channel lock order on PostgreSQL (#793).** Crates: `ta-db` (`purge_channels_many`), `ta-viewer-access`, `ta-viewer-admin` and `ta-viewer-events`. Purge paths take row locks before the per-name advisory locks, and subscribe takes the name lock first. Before the cut-over, this is fixed or proven deadlock-free by a test with a red control. The same issue tracks 9.x channels left after a rollback.
11. **No panicking print in runtime code.** `print!`, `println!`, `eprint!` and `eprintln!` panic on a closed pipe and skip cleanup. #767 adds the never-panicking `ta-say` helper and a crate-level `deny(clippy::print_stdout, clippy::print_stderr)` for its crates. A follow-up sweep converts the remaining sites and moves the deny into `[workspace.lints.clippy]`. Before the cut-over: the workspace denies both lints, with 0 non-test hits.
12. **Release-readiness findings, batches 1-3 (2026-12-15).** Each is fixed or answered before the cut-over.
    - Viewer, after #781 lands: A4-07, A6-05, A6-06, A6-07, A6-03, A6-08.
    - Settings, after #790 lands: A6-04, A2-07, A1-08, A1-02, A1-07, A1-10, A1-11, A1-13, A1-15, A1-16, A2-06 (warning), A1-14.
    - Consumer wiring, after the capture and commands stacks land: A1-11 (`ta-notify`), A1-12, A1-14, A1-16, A1-10 (export).
    - Database, on #784 and #782: A4-05, A4-09, A4-04, A4-06, A4-11.
    - Compose and scripts, on #742: A2-03, A2-10/A6-02, A1-03, A1-09, A2-09, A2-08.
    - Docs, on #742: A4-01, A4-02, A4-12, A2-04/A3-01, A2-06, A2-11, A6-01.
    - Merge points: #780 with #781 (hashed session keys), #775 with #782 (migrate warnings). A4-10 is in #791.

## Behaviour decisions and gaps found during v10 review

`9.14.2 reference` points at tag `v9.14.2`. Statuses are the same as above, plus `same as 9.14.2`: v10 keeps the 9.14.2 behaviour on purpose, and a later release may change it.

| # | What v10 does | 9.14.2 reference | Status |
| --- | --- | --- | --- |
| 13 | A component that installs a `log` logger lands only after #784, which strips unrecognized connection parameters before SQLx parses the URL. Otherwise SQLx can log a connection secret. | n/a (v10 only) | process rule |
| 14 | The Windows wheel job is red on `rust/v10-switch`. #807 (7e34cc14) fixes it and rides as the first car of #806. | n/a (v10 only) | release gate until #806 lands |
| 15 | Listener downloads have no time limit. `DOWNLOAD_TIMEOUT_SECONDS` applies to the backup only, and the environment reference says so. A separate listener setting can come after 10.0. | `telegram_archive/listener.py:1396`, `:1444` (`download_media` with no `wait_for`) | pending (fixed on #749 with a red-then-green test) |
| 16 | When the refresh of an expired media reference fails with a timeout, RPC, connection or OS error, the download is retried anyway. | `telegram_archive/telegram_backup.py:4913-4915`, `:5013-5017` | carried in ee1a5809 (`rust/v10-capture-7`); proof runs pending |
| 17 | `MEDIA_REFRESH_MAX_ATTEMPTS` also counts download timeouts and short downloads, not only expired references. | `telegram_archive/telegram_backup.py:4964`, `:4981-4987`, `:5020-5035` | carried in 8439a615 (`rust/v10-capture-7`); proof runs pending |
| 18 | `LOCATION_NOT_AVAILABLE` and `LOCATION_INVALID` lead to a reference refresh and a retry. | `telegram_archive/telegram_backup.py:4993-4996`; `telegram_archive/media_errors.py:27` | **GAP** (after #749) |
| 19 | A refresh that returns no message leads to another download attempt, not the end of the transfer. | `telegram_archive/telegram_backup.py:4916-4917`, `:5013-5017` | **GAP** (after #749) |
| 20 | Short downloads in `ta-backup` use their own fixed budget (`HISTORY_TRIES = 3`, `ta-backup` `src/media.rs`) instead of `MEDIA_REFRESH_MAX_ATTEMPTS`. Align the two, or document the difference. | `telegram_archive/telegram_backup.py:4964` (one shared budget) | **GAP** (after #749) |
| 21 | A failed exclusion cleanup leaves files behind and is not retried. Since 95d9428d, cleanup deletes only the files the purged rows named, and removes the folder only when it is empty. So files with no row also stay, and keep the folder: `.ta-publish.lock`, `.part` staging files, unpublished map previews, and files whose rows are already gone. 9.14.2 removed the whole folder. A durable retry can come after 10.0. | `telegram_archive/db/adapter.py:7723-7730` (`rmtree`, logged, no retry) | same as 9.14.2 for the retry; narrower cleanup by design |
| 22 | `MEDIA_REFRESH_MAX_ATTEMPTS` and `MEDIA_REFRESH_TIMEOUT_SECONDS` are parsed in one place. `ta-cli` uses the `ta-capture` parser, and a test checks that both read the settings the same way. | n/a (v10 only) | pending (commands train) |
| 23 | When the chat or media lookup or the broadcast fails, the live transcript notification is dropped and not retried. | `telegram_archive/web/main.py:4966-4969` | same as 9.14.2 |
| 24 | The transcript callback looks up notification targets after the transcript row commits, outside its transaction. If that lookup fails, a retry sends no notification. | `telegram_archive/web/main.py:4948-4952` | same as 9.14.2 |
| 25 | When the listener completes a cut-off message, it uses the fetched copy only when the edit date matches. 9.14.2 also requires the fetched text to start with the text that arrived. | `telegram_archive/telegram_backup.py:821-824` | **GAP** (after #749) |
| 26 | An unknown `DB_TYPE` value falls back to SQLite. `config check` warns: `DB_TYPE=<v> is not sqlite or postgresql; using SQLite at <path>`. | `telegram_archive/db/base.py:79-81` (any value other than postgres/postgresql falls through to the SQLite default) | same as 9.14.2 |
| 27 | `config check` rejects an unparseable `DATABASE_URL` offline, with the same parser the runtime uses (no connection). At runtime an unparseable URL is refused at startup. | `telegram_archive/db/base.py:73-76` (any value accepted), `:135`, `:147` (a bad URL fails only at engine creation) | pending (#775, commands train) |
| 28 | A WAL archive in a read-only folder fails at open with a named error and read-only advice. SQLite must create the `-shm` file before the first read, so read-only folders work only for rollback-journal archives. After a database file goes from read-only back to writable, its `-wal` and `-shm` files can stay read-only, so the advice names them too. | `telegram_archive/db/base.py:257` (WAL on every connect), `:260-264` (a failed PRAGMA is logged and ignored; the first read then fails) | same as 9.14.2 (#782/#784, T-fix tip #822) |
| 29 | Standalone backup omits `DELETION_MODE`. Schedule and listener report it when both listener and deletion handling are enabled. | `telegram_archive/config.py:1429-1447`, `telegram_archive/telegram_backup.py:6562` | same as 9.14.2 |
| 30 | `ENABLE_NOTIFICATIONS=true` makes the viewer report notifications as enabled even when `PUSH_NOTIFICATIONS=off`. | `telegram_archive/web/main.py:4626-4630`, `:5850-5857` | same as 9.14.2 |
| 31 | 10.0 accepts `CHECKPOINT_INTERVAL` and ignores its value, with no warning. The backup saves a chat's position after every batch, which is the 9.x default. A value above 1 does not delay the save. | `telegram_archive/config.py:823` (parsed, minimum 1), `telegram_archive/telegram_backup.py:3246-3251`, `:3351` (position saved every N batches) | pending (port on `wip/rr-checkpoint-interval`, lands with the capture train) |
| 32 | The backup checks all include lists for archived chats and chats it resolves directly. It can pick up a chat from a type-specific list even when the global list omits it. Explicit exclusions still apply. | `telegram_archive/telegram_backup.py:1697-1735` | same as 9.14.2 (#749) |
| 33 | On each poll update, the listener reads every poll snapshot for the message to find the newest valid JSON object. | `telegram_archive/db/adapter.py:1466-1486`, `:1540-1551` | same as 9.14.2 (#749) |
| 34 | During recovery, the listener timestamps reactions as it processes each message in a batch. After a slow download, an older count for the next message can overwrite a newer one. | `telegram_archive/telegram_backup.py:3842`, `:3866`, `:3920-3935`, `telegram_archive/db/adapter.py:6932-6946`, `:7004-7015` | same as 9.14.2 (#749) |
| 35 | If the insert into `avatar_history` fails, the chat update still commits the new `avatar_photo_id`. | `telegram_archive/db/adapter.py:2166-2180`, `:2294-2297` | same as 9.14.2 (#749) |
| 36 | A profile photo with `photo_id = 0` uses `<chat_id>_current.jpg`. The archive records `NULL` for the photo ID, just as it does for a removal. | `telegram_archive/avatar_utils.py:26-30`, `:45-52` (no fallback `id` on a chat or user profile photo) | same as 9.14.2 (#749) |
| 37 | The last avatar write wins. A backup that saw an older photo can replace the newer one the listener just saved. | `telegram_archive/db/adapter.py:2271-2297` | same as 9.14.2 (#749) |
| 38 | The 60-second timeout for a custom emoji download includes the wait before a flood retry. If the timer expires without a complete file, the download counts as a failed attempt. | `telegram_archive/custom_emoji.py:47`, `:115-125`, `:148-150`, `:230-240` | same as 9.14.2 (#749) |
| 39 | During a flood wait, the listener defers new map previews before it checks for a picture on disk. | `telegram_archive/listener.py:1206-1221`, `telegram_archive/map_preview.py:201-207` | same as 9.14.2 (#749) |
| 40 | If the target file has zero bytes, a new map download does not replace it. | `telegram_archive/map_preview.py:107-124`, `:228-240`, `telegram_archive/listener.py:1230-1248` | v10 stricter: refuses to attach the empty file (#749) |
| 41 | For a live location, the listener reuses the message's map preview without checking whether the coordinates still match. | `telegram_archive/listener.py:1206-1207` | same as 9.14.2 (#749) |
| 42 | If the contacts lookup fails, the backup still refreshes folder membership. It counts only the account owner as a contact. | `telegram_archive/telegram_backup.py:6105-6118`, `:6265-6275` | same as 9.14.2 (#749) |
| 43 | If the chat cursor starts at zero, a successful sweep leaves the previous `frozen_id` and retry count in place. | `telegram_archive/telegram_backup.py:3393-3403` | same as 9.14.2 (#749) |
| 44 | Exclusion cleanup looks for chat media only in `<base>/<chat_id>`. Files under legacy folder names stay on disk. | `telegram_archive/db/adapter.py:7705-7725` | same as 9.14.2 (#749) |
| 45 | Another account can reuse a file after exclusion cleanup checks for references and before it removes the file. The new media row can then point to a missing file. | `telegram_archive/db/adapter.py:7715-7725` | same as 9.14.2 (#749) |
| 46 | When the edit dates match, sync fills a missing `edit_hide` flag but leaves a partial caption and its `rich_message` tree as they are. | `telegram_archive/telegram_backup.py:3892-3901` | same as 9.14.2 (#749) |
| 47 | After a flood wait, the reaction sweep skips as many messages as it already checked. If the list changes between runs, the sweep can miss a message or check it twice. | `telegram_archive/telegram_backup.py:4132-4145` | same as 9.14.2 (#749) |
| 48 | When two message versions have the same `change_hash` and `entities`, sync keeps only one even if their `rich_message` trees differ. | `telegram_archive/db/adapter.py:1332-1355` | same as 9.14.2 (#749) |
| 49 | Sync timestamps poll and link preview snapshots when it writes them. A delayed write can make an older state the newest snapshot. | `telegram_archive/telegram_backup.py:3915-3918`, `telegram_archive/db/adapter.py:1498-1512` | same as 9.14.2 (#749) |
| 50 | A delayed reaction update can undo a sweep that confirmed an empty list or wrote only a history baseline. The older count can also win when the observations fall in the same microsecond. | `telegram_archive/db/adapter.py:6932-6946`, `:6987-7020`, `:7102-7104` (9.14.2 keeps no receipts) | same as 9.14.2 (#749) |
| 51 | If saving replacement media fails, the listener still announces the edit. It sends no second notification when a retry saves only the media. | `telegram_archive/listener.py:1662-1670`, `:1698-1701`, `:1725-1731` (9.14.2 sends the current media row and does not retry) | same as 9.14.2 (#749) |
| 52 | When a poll update names no chat, the listener uses the copies it remembers. If it knows of any copy, it skips the archive lookup and can miss other copies. | `telegram_archive/listener.py:1519-1543` | same as 9.14.2 (#749) |
| 53 | On a repeated soft delete, the archive keeps the first `deleted_at`. The listener sends the viewer the time of the latest delete. | `telegram_archive/db/adapter.py:3386-3397`, `telegram_archive/listener.py:842-856` | same as 9.14.2 (#749) |
| 54 | The listener sends the new message to the viewer even if another writer deleted it during the media download. | `telegram_archive/listener.py:1991-2024` | same as 9.14.2 (#749) |
| 55 | With `DOWNLOAD_YOUTUBE_VIDEOS=false`, the listener skips the whole YouTube preview attachment if it contains a document, even when it also contains a photo. | `telegram_archive/message_utils.py:1241-1264`, `telegram_archive/listener.py:1081-1082` | same as 9.14.2 (#749) |
| 56 | During the whitelist dialog scan, a dialog that matches a configured ID only by its bare ID (for example group `-2` for `CHAT_IDS=2`) resolves that ID at once. The scan stops when no configured IDs remain. A later dialog with the exact ID is not checked. | `telegram_archive/telegram_backup.py:1476-1481` (pending IDs grouped by bare ID; a bare ID shared by two configured IDs is ambiguous), `:1506-1531` (a unique bare match is removed from pending, and the scan breaks when pending is empty) | same as 9.14.2 (#749) |
| 57 | After a FloodWait while fetching custom emoji, the listener runs its next fetch after the fixed interval, even when Telegram asked for a longer wait. | `telegram_archive/listener.py:2444-2448` (fixed sleep between fetches), `telegram_archive/custom_emoji.py:172-176` (a flood only records its wait and stops the batch) | same as 9.14.2 (#749) |
| 58 | The record that a whitelist scan did not find some chats is keyed only by the scan limit. It does not record which configured IDs shared a bare ID during that scan. | `telegram_archive/telegram_backup.py:1462-1475` (the stored result is discarded only when the limit grows) | same as 9.14.2 (#749) |
| 59 | In the dialog sweep, a private chat whose user arrives with a first name but no last name, username or phone clears those three fields on the account's `chats` row. Only a deleted account, or a user with no names at all, keeps the archived values (`ta-capture` `src/store.rs:149-154`, `:171-182`). The `users` row, and the `chats` row the live listener writes, behave differently: see row 63. | `telegram_archive/telegram_backup.py:5771-5779`, `telegram_archive/db/adapter.py:2189-2198`, `:2247-2261` (`upsert_chat`) | same as 9.14.2 (#749) |
| 60 | A forum topic found from its messages gets the text of its first message as its title. When that message is the topic-creation service message, which has no text, the title is `Topic <id>`, not the title in the action. | `telegram_archive/telegram_backup.py:6037-6047` | same as 9.14.2 (#749) |
| 61 | A reaction re-sweep run with no FloodWait clears all saved re-sweep progress, including the progress of chats this run skipped. | `telegram_archive/telegram_backup.py:4050-4081` (a clean run writes an empty cycle state) | same as 9.14.2 (#749) |
| 62 | When the listener stops, a failure to clear `listener_active_since` is ignored, so the status can still show the listener as active. | `telegram_archive/listener.py:2516-2520` | same as 9.14.2 (#749) |
| 63 | **GAP.** On the `users` table, 10.0 keeps a user's archived `username`, `last_name` and `phone` when a new profile has them empty (NULL). All three user writers do this: the dialog sweep (`ta-capture` `src/store.rs:158-166`), history senders (`ta-backup` `src/store.rs:270-280`, `profile()`) and live senders (`ta-listener` `src/store.rs:498-500`). A fifth path does the same: for a plain private message, the live listener hands the rows to the backup writer (`ta-listener` `src/store.rs:416-465`), whose `sender()` sets only `first_name` (`ta-backup` `src/store.rs:264-268`). A removed `username`, `phone` or `last_name` stays on the `users` row, and a removed `username` or `last_name` stays on the `chats` row. The live listener does the same on the `chats` row: it keeps a removed `username`, `first_name` or `last_name` (`ta-listener` `src/store.rs:485-491`, values from `peers.identity`, `:411`), while 9.14.2 clears it. `phone` is not affected, because 9.14.2's listener does not write it. `title` is not a gap: 9.14.2 clears it only for private chats, where it is already empty. The `chats` row written by the dialog sweep follows 9.14.2: see row 59. 9.14.2 clears these fields when a profile that still has a name drops them, and keeps them only for a deleted account or a profile with no names at all. 9.14.2 also writes no `users` row from the dialog sweep. | `telegram_archive/db/adapter.py:2717-2741` (present keys overwrite, including `None`), `:2189-2198` (kept only for a deleted or unnamed profile), `telegram_archive/telegram_backup.py:5836-5848` and `telegram_archive/listener.py:1915-1923` (every key passed, so a removal clears it); `telegram_archive/listener.py:1885-1897`, `:2172-2192` (the listener's chat data carries title, username and names, `None` when removed) with `telegram_archive/db/adapter.py:2247-2261` (`upsert_chat` writes present keys) | **pending, blocks release** (fix in its own PR after #749) |
| 64 | The viewer's daily statistics refresh reads the counts, walks the media folder, then writes the cached statistics. A backup that finishes during the walk writes newer counts, and the refresh then overwrites them with its older ones until the next refresh. | `telegram_archive/web/main.py:582-608` (daily task), `telegram_archive/telegram_backup.py:1922-1925` (backup calls the same calculator), `telegram_archive/db/adapter.py:7495-7577` (read, walk, then write), `:1911-1922` (unconditional upsert) | same as 9.14.2 (#823) |

## Decisions (2026-12-13)

- **No-lock file systems and ENOLCK.** v10 keeps refusing to open its store when the file system cannot lock or returns ENOLCK. The 10.0 section of the upgrade guide says the session folder must be on a file system that supports locks.
- **Direct start of the published 9.14.2 on a v10 database.** The 9.x startup refusal (2820540e) shipped in no release. The upgrade matrix gets a leg that starts the published 9.14.2 image against a v10 database and proves the database is refused or left unharmed. Work item 6.
- **Empty reaction list.** v10 matches 9.x: when the reaction list is empty and the message has no reactions and no key yet, v10 writes no observation key. Covered by a test. Work item 7.
