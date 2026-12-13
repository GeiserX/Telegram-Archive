# Port Telegram Archive to Rust

People must be able to open an existing archive, resume backups and use the same viewer after upgrading. We keep shipping Python until both implementations pass the same checks. The switch needs a separate release decision.

Use [9.14.2](https://github.com/GeiserX/Telegram-Archive/tree/47ba67af12a1dfc44c9a6dc0ea8549036fdb1d82) as the initial reference. When Python changes on main, add the changed behavior to the fixtures before marking that part complete.

## Milestones and dependencies

Each row names its prerequisites. Work on independent rows can proceed together. Update the status and link the PR and test evidence as each slice lands. Start the next change at the first incomplete dependency.

| ID | Work and acceptance check | Needs | Status |
| --- | --- | --- | --- |
| A | Document the contracts and [test baseline](TESTS.md) | None | [Baseline recorded](https://github.com/GeiserX/Telegram-Archive/pull/676) |
| B | Build the Cargo workspace and CI. Prove both comparators reject a planted difference | A | [Workspace](https://github.com/GeiserX/Telegram-Archive/pull/677) and [controls](https://github.com/GeiserX/Telegram-Archive/pull/678) tested. An integrated build passed 858 default Rust tests and all 17 opt-in tests, including three merges across SQLite and PostgreSQL. The harness passed 73 tests and 39 subtests |
| C | Parse the same environment and command arguments. Check account and folder filters | B | [Settings and schedules](https://github.com/GeiserX/Telegram-Archive/pull/680) tested. 87 command comparisons matched in an integrated build. CI integration pending |
| D | Open, create and upgrade both databases. Compare schema, indexes and rows | B | [SQLite and PostgreSQL](https://github.com/GeiserX/Telegram-Archive/pull/681) passed migration comparisons from 022. Earlier revisions passed the same comparison on both databases |
| E | Replay Telegram requests, login states, messages and media through a common client interface | B | [Native client and normalization](https://github.com/GeiserX/Telegram-Archive/pull/683) tested offline. CDN transfers, QR login and MTProxy have synthetic coverage. Live interoperability unverified |
| F | Check the existing viewer shell, assets, health, auth and account scope | C, D | [Account scope](https://github.com/GeiserX/Telegram-Archive/pull/679) tested. Integrated viewer passed eight additional regression checks for pagination, calendar boundaries and socket events |
| G | Compare lists, search, history, statistics, admin, exports and file responses | F | 698 checks passed in an integrated build on both databases, including JSON export, legacy data and OIDC. CI integration pending |
| H | Check WebSocket updates, web push, webhooks, sessions and revocation | F | WebSocket and push registration comparisons passed on both databases. Both viewers delivered two committed PostgreSQL messages once each and 50 edits in order. Quiet inserts and a rolled-back transaction produced no frames. External Web Push delivery remains untested |
| I | Verify backup, listener, file recovery and scheduling against replayed traffic | C, D, E | Ten fixtures matched 74 checkpoints across both databases, including a short live download recovered by a later sweep, shared files, group history, forums, channels and restart. Another 148 checks alternating Python and Rust at each restart matched all ten fixtures on both databases, starting with each writer. The production listener matched all 11 envelopes on SQLite and all 11 on PostgreSQL. Both listeners record unchanged reaction counts without adding a history row. A delayed native page cannot replace a newer observation during a handoff. A changed count retires its marker unless a finer receipt must keep the final nanoseconds |
| J | Compare Desktop import, merge, repair commands and exports on copies | C, D | [Desktop import](https://github.com/GeiserX/Telegram-Archive/pull/686) persisted rows on both databases in synthetic tests. All 24 SQLite transfer checkpoints passed, including JSON recovery and multi-page HTML. For an overlapping HTML merge, the test checks the four stored messages and the two counters separately. Python 9.14.2 adds the two batch sizes and reports seven. Rust counts the four distinct messages |
| K | Exercise transcription jobs, callbacks, search and worker recovery | C, D | Provider mocks, scheduled drains, recovery and concurrent queue limits passed on synthetic archives. SQLite and PostgreSQL returned the same job priorities. Live providers unverified. The listener keeps completed transcripts visible when a later download exceeds the duration limit. Only a backup sweep requests a missing file again |
| L | Generate a demo with real media and check the viewer in dark mode | D, G, H, K | [Generator](https://github.com/GeiserX/Telegram-Archive/pull/684) produced 16 chats, 409 messages and 49 media rows. Desktop and mobile dark mode, album, video and voice playback passed. Both demos matched all 50 rendered media and export checks |
| M | Verify both images, the PyPI binary, performance and rollback | G, H, I, J, K, L | Three release trials completed for local SQLite reads and a five-step replay. The installed macOS arm64 wheel passed the command, migration and viewer checks. Python reopened a copy migrated from 043 by Rust. The restored original and the migrated copy returned the same search count, message history and linked image bytes. Image builds pending |
| N | Propose the Dockerfile, documentation and release switch in its own PR | M and full parity gate | Release switch staged. Two consecutive full upgrade runs, the isolated rehearsal and release approval are outstanding |

## Reviewed changes

- [Initial capture, media and import](https://github.com/GeiserX/Telegram-Archive/pull/687) covers 4 reviewed changes. The initial backup replay passed the SQLite controls. File checks, demo generation and import recovery run in the workspace tests.
- [Legacy upgrades and history](https://github.com/GeiserX/Telegram-Archive/pull/693) covers 4 reviewed changes. The migration comparison checks pre-account archives against Alembic. The replay also exercises edited attachments, cancellation, forum threads and PostgreSQL.
- [Timeline options, release policy and upgrade decisions](https://github.com/GeiserX/Telegram-Archive/pull/703) covers 3 reviewed changes. The Python viewer supports both optional filters. The image workflows reserve the stable aliases for releases. The plan records the 10.0 decisions and the release checks that remain open.

### Release 10.0 upgrade requirements

Keep the schema at revision 044 throughout 10.0.x. A rollback must reopen the archive with Python 9.14.2 or stop with a clear diagnostic before any write. Implement the [v10 decisions](https://github.com/GeiserX/Telegram-Archive/pull/696) through a single typed loader in `ta-config`.

| Check | Evidence required before switching |
| --- | --- |
| Account continuity | [First-start compatibility](https://github.com/GeiserX/Telegram-Archive/pull/697) landed on main at `06b497b`. The database stays at revision 044 through 10.0.x. Stop 9.x before starting 10.0. Import must stop if 9.x is still writing. Startup must reject an empty `SESSION_NAME`, a trailing slash, or a final component of `.` or `..`. A phone mismatch must stop capture, discard only the newly created store and retry import on the next start. Verify that the expected account stays authorized across restart and rollback. Keep live authorization data outside fixtures, logs and CI. |
| Old Compose commands | Replay the 9.x backup and viewer commands with their arguments. Translate supported forms with a notice on stderr. Check JSON stays parseable and unknown commands fail clearly. |
| Runtime permissions and health | Both runtime users must be unable to write under /app. Check the scheduler heartbeat and viewer health response on both image architectures. |
| Database and media | Start each schema-changing Python image with synthetic inputs on SQLite and PostgreSQL. Compare all rows, media paths and bytes, access grants, viewer answers and share links. Repeat migration and reopen with Python. Include interrupted writes, pending downloads, missing files and read-only mounts. |
| Configuration | Use environment variables only. Check the shared `.env` and backup-only `telegram.env`, file inputs for secrets and ID lists, all five aliases and their precedence. Keep empty `CHAT_TYPES` empty with a warning. Refuse ambiguous security booleans before opening storage. Test the grouped diagnostics, the viewer database mismatch warning, and side-effect-free `config check`, `show`, `migrate` and `docs`. |
| Preview release | Prepare a separate final 9.x minor on the Python line. Publish only after comparison against the Rust migration report proves both warn about the same settings. |
| Packaging | Pin Unraid to `9` and reserve `latest` for releases before switching. Build two UID 1000 images from one Dockerfile and binary. Test `schedule` and `viewer` defaults. Retire the Python library in v10 and check installation of the binary from a wheel. Remove the legacy command and setting aliases in v11. |
| Viewer contract | Store viewer session tokens as hashes without changing revision 044. Test first start, restart and rollback. Document the timestamp offsets and JSON booleans field by field. Check the shared UI and iOS client against those responses. Defer chat selection in the viewer to a later 10.x minor. |
| Release decision | Record two consecutive clean runs of the complete matrix before an isolated, owner-approved rehearsal on a local snapshot. Keep the original deployment unchanged. |

#### Upgrade runs

- Source round 1 found that a pooled SQLite revision reader held a WAL database open during the legacy rebuild. Separate fixture failures involved unstamped 5.x archives and the PostgreSQL transaction in 6.2.0. An existing timestamp in the migration's starting second could also be mistaken for a generated value.
- Source round 2 passed all 36 selected releases on both databases after releasing idle readers, using the Python image's detector for unstamped archives, explicitly committing the 6.2.0 PostgreSQL fixture setup and protecting pre-existing timestamps in comparisons. These runs used tagged source and shared dependencies. The image matrix remains open.
- All five interrupted SQLite cases passed, including uncommitted WAL pages, a committed checkpoint with and without shared memory, damaged or missing files and a read-only copy. Twelve harness checks passed.
- Source round 3 passed all 72 comparisons. The run recorded the binary digest, journal mode and legacy layout. File-backed rollback, idle pool readers and refusal with an active external reader passed. All 29 comparison tests passed, including deliberate changes to a share link, access grant and attachment.
- Source round 4 compared viewer answers before and after Python reopened each migrated archive. The comparison reported false differences on 6.0.0 and 7.23.0 when an equal timestamp fell into just one migration window. The correction preserves equal values and limits masking to differing generated timestamp fields.
- Source round 5 passed all 36 releases on SQLite and PostgreSQL with viewer comparisons after migration and after reopening in Python. All 49 viewer comparison controls passed. The separate run against the published Docker images remains open.
- Source round 6 passed all 36 releases on both engines with the v10 response contract. Both viewers answered before and after reopening each archive in Python. This round used the ORM for the 3.0.0 archive, matching its Dockerfile. The 83 controls and 19 subtests passed. This still leaves the published images to check.
- Source round 7 used the pinned Python 9.14.2 reference throughout. All 36 releases passed on SQLite and PostgreSQL. A separate check verified the migration, repeat run, Python reopen and viewer evidence in every report. Published image checks remain open.
- Source round 8 added a private file and a group reaction on the same message ID. Version 3.0.0 could not map its reaction relationship, so the fixture uses that release's own table and transaction. All 36 versions passed on both databases. Each result matched the source SQLite file, the migration executable and the viewer by digest. Negative controls separated the two chats and rejected a missing shard and a stale rerun. The published image runs remain open.
- The first run against the v10 manual found two comparison bugs. The reader missed settings listed without values in Compose and treated examples in Python validation errors as rejected settings. New controls cover both cases.
- A rerun with a separate probe binary matched 506 pre-cutover cases and 483 cutover cases. Neither run skipped a case. The first attempt had rebuilt the probe while five checks were running. The repeat verified its hash before and after both runs.
- The cutover parity tests passed 320 tests and 451 subtests. The image checks now reject a report from a different release directory, viewer or SQLite fixture. They also reject a saved result that disagrees with its summary. The controls and comparisons for 3.0.0, 5.0.0, 6.2.0, 7.18.0 and 9.14.2 passed on both databases.
- The v10 response contract passed 698 viewer checks across SQLite and PostgreSQL. The comparison changes only the documented UTC dates and boolean fields on the Python side. The Rust converter passed 32 tests and the Python comparison passed 33. PostgreSQL delivered two committed messages and 50 edits in order. A rollback and a silent insert produced no frames.
- The single-file 9.x configuration and the split v10 examples passed all 19 configuration tests. Compose resolved the default and custom push destinations correctly with both file layouts. The viewer received no synthetic backup credentials.
- iOS 0.2.6 with 0892e19a must be live on the App Store before v10 ships. The original model check failed on boolean `edit_hide` at `01c778d`. At `0892e19a` the same chat, search and message checks passed, including UTC dates, null and the integer and boolean edit flags. All four upstream compatibility tests also passed.
- The original configuration checks matched all 417 documented combinations. After fixing Unicode numeric input, both loaders also matched 30 public issue combinations in two input forms. Single-setting stress tests still differ on 112 rejected-input messages and 21 integers outside the native range. One set of log-level words was excluded from the issue list because it contained no setting names.
- Backup command translation and viewer argument forwarding passed 12 cases and four negative controls outside Docker. The viewer used a test executable to record the forwarded arguments. The image checks remain open.
- The first configuration review found that an incomplete proxy hid errors from later settings and that rollback diagnostics missed the global `CHAT_TYPES=none` spelling and multiline ID lists. The corrected loader initially passed 67 CLI checks. A separate run passed 165 Rust tests with two optional integrations excluded.
- The last Python minor's migration preview passed 41 tests. In 27 synthetic cases its output and exit code matched the native command, including invalid settings and file inputs. A planted conflict between a viewer value and its file input produced an error in both reports. The installed 9.x wheel also matched the native command’s output and diagnostics.
- On a disposable PostgreSQL cluster the read-only status command reported an unstamped database, revision 043 and revision 044 without migrating them. After shutdown, the viewer accepted a matching database marker and rejected a mismatch in strict mode.
- The SQLite marker now compares the device and inode for identical paths across mounts. Missing file identity leaves the location unverified. A disappearing file below a symlinked directory exposed a path comparison bug on macOS. Resolving the parent fixed it. All three identity tests and 69 command checks passed. PostgreSQL status and offline comparison passed again.
- The [image and wheel changes](https://github.com/GeiserX/Telegram-Archive/pull/705), [site and checklist](https://github.com/GeiserX/Telegram-Archive/pull/706) and [viewer and command labels](https://github.com/GeiserX/Telegram-Archive/pull/707) are stacked on the held release preview. Their combined tree matches the original rename. The first layer passed 158 release and Compose tests and 37 packaging tests. The site passed all 31 page checks. The macOS arm64 upgrade from the published 9.14.2 wheel retained the new command when the compatibility package was removed.
- The Linux image smoke test stopped on a broken comment, then on a missing inventory comparison operand. Both fixes are in the held preview and the candidate image source. Linux controls passed for unchanged data, changed counts and a reader error. Both architecture runs are still required.
- Replaying the remaining changes one by one passed formatting and locked Cargo metadata checks at all 29 boundaries. The final dependency lock matched the tested build byte for byte. These checks do not replace compiler or integration tests. The 64-file release switch and all three rename changes applied cleanly in sequence, retaining the native rollback instructions.
- The release rehearsal passed 135 packaging, deployment and Compose tests plus 360 subtests. The strict manual build caught two broken links to the API contract. Publishing that page alongside the HTTP reference corrected both.
- The complete Rust workspace passed 1,022 default tests plus 17 integration tests with strict Clippy. The backup handoff passed 148 checkpoints across both databases and both writer orders.
- An older release could move the stable image tags backwards. Both sets of publishing workflows now pass 44 checks each. After verifying both architectures, the publisher compares versions numerically and updates only the release lines that the tag leads. Main builds use `edge`. Release candidates and manual builds leave the stable aliases alone.
- A second configuration review reproduced a failed liveness probe after a command separator. It also found that an unstamped viewer database could mask a mismatch. The corrected probe and marker checks passed in a run of 166 Rust tests with two optional integrations excluded. The read-only PostgreSQL status checks passed again.
- All 87 command cases and 24 export and import comparisons passed. The command checks include the diagnostics for translated settings.
- The interrupted download controls passed all seven tests. A stopped Python write in a temporary file recovered in the first native replay. A short file at the final chat path remained pending, even though Python completed it. Both layouts passed after applying the shared publisher’s byte-for-byte prefix check. A second sweep downloaded nothing. The backup and media suites passed 111 checks plus the separate PostgreSQL capture test.
- The installed macOS arm64 wheel opened a synthetic SQLite archive and served the viewer. Other wheel targets still require native installation checks.
- After [the first-start change](https://github.com/GeiserX/Telegram-Archive/pull/697) landed, the combined build exposed a panic when an invalid nested command requested a diagnostic from the old help table. The parser now uses the command definition for nested diagnostics. All 28 parser tests and 87 Python comparisons passed. The full build passed 1,046 default tests and all 17 integration checks, including PostgreSQL and generated media.
- All 70 configuration and command compatibility checks passed. A missing `SESSION_NAME` used the default. Each of six invalid values gave a configuration error without writing files. These runs used synthetic data only.
- Nine offline first-start tests passed on macOS arm64 using synthetic accounts and a local test server. A simulated writer stopped startup before any network request and left the source unchanged. Two starts with a mismatched phone removed only the newly staged store. Both cases recovered on retry after correcting the cause. The tests caught all four deliberately introduced failures. They did not exercise a writer changing only the SQLite WAL.
- The rollback wrapper stopped on revision 043 and while the viewer was running. With the applications stopped on revision 044 it revoked viewer logins, verified the result and started the published 9.14.2 viewer. Both SQLite and PostgreSQL passed the health and mount checks on Linux arm64. The broader Python suite passed 414 tests, including checks for a late session write and an unexpected share link change. The updated Python viewer refused the 50-character tagged digest in the 9.14.2 runtime on both databases. The published image predates that guard, so the host wrapper provides the check for a downgrade to that image.
- All 680 frontend tests passed. Filtered polls retained hidden jump targets and removed a hard-deleted target after a second, unfiltered read. The new regression failed against the previous template. The catch-up test accounted for all eligible arrivals across the 50-row boundary. When the separate existence check failed or returned invalid JSON, the poll still applied the 50 filtered rows and two recovered arrivals. A chat change discarded the stale result.
- The published 9.14.2 viewer passed its health check on Linux arm64 with a synthetic revision 044 SQLite database, a read-only root and a private temporary session directory. Only the archive was bind-mounted. The backup’s session directory was absent from the viewer. The updated rollback guide passed the strict manual build.
- A direct jump now keeps a hidden message visible through live edits and polling. The same message loaded by a filtered search still follows the switches. A separate test recovered all 101 arrivals during an empty poll without showing the pending row. Both tests failed on the previous template. All 680 frontend tests and 118 subtests passed after the fixes.
- The historical image harness passed 57 Linux control tests. The published 5.0.0 image passed a preliminary upgrade on SQLite and PostgreSQL. The 3.0.0 and 7.18.0 image builds hit a Debian signature error under amd64 emulation. Both builds succeeded on native arm64 with the original Dockerfiles and signature checks. The preliminary run does not count toward the two full rounds.
- Image round 1 stopped after the first five releases passed. QEMU 8.2.2 crashed while starting Python in the published 7.0.0 image, before any migration ran for that release. QEMU 10.2.1 started the same image and reported Python 3.14.3 and SQLAlchemy 2.0.47. Restart the full matrix from 3.0.0 and exclude the interrupted run from the release gate.
- Image round 2 is in progress. The first 31 releases through 9.3.0 passed both databases. Count this round only if all 36 releases and the aggregate check pass.
- The updated configuration examples matched Python in 508 cases before the switch and 486 with the proposed 10.0 files. Neither run skipped a case.
- On the updated branch the parity harness passed 326 tests and 457 subtests. The historical image runs remain a separate release requirement.
- The next group of database, export, media, notification and transcription changes also passed independently with 608 default tests and 6 integration checks.

### Contributor comparison

[Alkaid's port](https://github.com/GeiserX/Telegram-Archive/pull/688) adds a separate application at the repository root. Its 728-file change leaves the Cargo workspace under `rust/` untouched. It starts from 9.13.0, removes Python and replaces the viewer template. The changes in [legacy upgrades](https://github.com/GeiserX/Telegram-Archive/pull/689), [downloads](https://github.com/GeiserX/Telegram-Archive/pull/690), [history](https://github.com/GeiserX/Telegram-Archive/pull/691) and [commands](https://github.com/GeiserX/Telegram-Archive/pull/692) stay together in the [workspace comparison](https://github.com/GeiserX/Telegram-Archive/pull/693).

Two independent reviews and the 9.14.2 comparison of commit `f6c97c7` informed the selection. The external viewer differed at the first request in each of 24 scenarios across SQLite and PostgreSQL, leaving 626 later checks unexecuted. Differences included the page bytes, login cookies and denial responses. The PostgreSQL socket connection needed an explicit host. Of 87 command cases, 85 differed in output, status or file effects. Four of six transfer cases differed. Merge and media inspection passed.

- Carry over Alkaid's two timeline switches, translations, hidden-message notice and corresponding query logic with the original authorship. Keep both switches off for existing installations. Apply them consistently to chat pages, polling and in-chat search. Keep the Unread folder visible. The Python viewer and shared template come first, followed by the native handlers and the same fixtures.
- Keep the existing rule for incomplete media. Record a retryable row and continue archiving text. The alternate media-first drain can delay capture indefinitely and counts failed lookups toward the retry limit. Keep failed lookups separate from completed download attempts.
- Keep the shipped Python applications and the parity suites through the release decision. The separate root runtime and unrelated template changes would prevent the same archive and frontend from serving as controls.

### Upgrade verification

Translate the five legacy names until v11 and report each translation. Collect process and dotenv input in `ta-config` and pass typed settings to consumers. Keep the loader independent of the archive, viewer and workers. Loading viewer settings must leave capture directories untouched.

Check the 35 releases that introduced the 44 migration revisions, plus 9.14.2, with synthetic archives on SQLite and PostgreSQL. The public backup registry has Linux amd64 images for 34 of those 36 versions. Tags for 3.0.0 and 7.18.0 are missing. Check those source tags separately and identify any substitute image explicitly. The 7.18.1 tag has the same database and Alembic sources as 7.18.0.

Compare every stored table and media file, view the upgraded archives and verify rollback to Python. Include an interrupted transaction, partial and missing downloads, unwritable storage, documented configurations and 30 combinations of setting names found in public issue reports. Use synthetic values throughout. Require two consecutive clean rounds and record each result here. Keep production data outside the harness and CI.

### Upgrade and export decisions

- On SQLite, measure foreign key violations by child and parent after accounting for the keys Alembic adds in 021. A 021 archive missing a declared key cannot carry a new violation into 022. Preserve existing orphan rows. Reject a rebuild that would silently weaken a standalone unique or partial index.
- If a PostgreSQL restore has an unvalidated foreign key on a table being rebuilt, leave the archive untouched. Resolve and validate the restored key before retrying. A renamed unique key with the original columns remains eligible for the upgrade.
- For an unstamped legacy archive, inspect individual media paths even when other tables indicate a later revision. A converted row can otherwise hide older paths in the same archive. Leave a stamped 013 archive unchanged at this step.
- Viewer and command-line exports share the poster cache. A read-only cache can still supply posters. If a generated poster cannot be saved, include it in the export from memory. No shared system temporary cache is required.

## Contracts

These figures describe the reference at the pinned commit. The [test inventory](TESTS.md) lists all 243 modules and 8,213 collected cases. Collection alone gives no evidence of a pass.

| Surface | Reference behavior to exercise |
| --- | --- |
| Configuration | Parse 171 fixed environment names across the package and scripts, plus 21 indexed account patterns. Preserve aliases, missing and empty values, aggregate validation errors and separate viewer defaults. |
| Commands | Preserve 16 commands, exit codes, startup checks, health probes and the legacy module entry point. Retire the Python import API in 10.0 and publish the binary on PyPI. Keep Python out of both Rust images. |
| Storage | Compare 24 tables, 263 mapped columns, 50 declared indexes, 12 foreign keys and 7 unique constraints. Also compare the Alembic stamp, full-text search objects, sequences and triggers. |
| Capture | Backup and listener share one conversion path. Preserve account scope, folder selection, gap filling, forum topics, edits, reactions, deletions and every durable resume point. |
| Media | Check direct files, shared shards, relative symlinks, duplicate content, historic versions, missing mounts and interrupted downloads. Preserve original files during repair. |
| Transfer | Verify Desktop import, archive merge, export and restore. The Python SQLite-to-PostgreSQL copier skips `avatar_history`. Test that case explicitly and document any improvement before release. |
| Viewer | Exercise 63 decorated HTTP operations, the conditional transcription callback and one WebSocket. Include the 23 static files, four framework routes, preflights and redirects. |
| Speech and events | Compare provider requests, retries, completed transcripts, webhook delivery, push, revocation and live updates. Use local provider responses. |
| Demo | Expect 16 chat rows, 409 messages, 49 media rows and 44 current media files when all encoders are available. Check the 15 conversations visible to an unrestricted viewer. |

Serve the existing HTML, translations, service worker and static assets. Apply the same theme, background and media controls before the first paint. Keep the original files under `telegram_archive/web/` as the single source for both viewers.

## Implementation boundaries

Keep the workspace under `rust/` with one lockfile and the repository's GPL-3.0-or-later license. Build separate backup and viewer executables. The viewer needs no Telegram credentials or MTProto dependency.

Use [Tokio](https://docs.rs/tokio/1/) for I/O and [Serde](https://docs.rs/serde/1/) for typed wire records. Use [Axum](https://docs.rs/axum/0.8/axum/extract/ws/) with explicit error responses. Preserve missing fields, nulls, validation details, media ranges and cookie attributes. Resolve access before every account query, file read and subscription.

Use [SQLx](https://docs.rs/sqlx/0.9/sqlx/) with separate SQLite and PostgreSQL queries where their types or search features differ. Check pre-Alembic databases against the entrypoint's detection rules through revision 018. Replay later migrations idempotently through 044. Reject unknown future revisions without changing the archive. Reopen Rust writes in Python and check both directions. Both writers remove reaction observation times for a chat in the same transaction that purges its messages. This keeps stale observations out of later imports without changing the schema or requiring trigger privileges. Python and Rust record a single receipt time per history page before processing attachments. Edit sync and resweeps record the time each response arrives.

Keep [grammers](https://docs.rs/grammers-client/0.12/grammers_client/) behind an interface shared with a deterministic replay client. Use generated TL requests for operations the high-level client lacks. Use ordinary history requests, as the Python backup does. It does not open a Takeout session. Test data center changes, CDN redirects, forum topics, reactions and reconnects separately. Never mark an incomplete file as archived. Preserve the original Telethon session for rollback. On the first start after the upgrade, build each account's native store once from its Telethon session, read from a private copy. New logins use a code or QR and any required second factor in a fresh native store. Match the account to the configured phone before capture, for imported and new logins alike.

Use reqwest for speech providers, webhooks and push delivery. Keep VAPID signing and payload encryption in the viewer, with offline tests against a simulated subscriber. Use TurboJPEG, Lanczos resampling, quality-80 WebP and FFmpeg to match the existing previews. Use qrcode for console login.

Interpret five-field schedules in local wall time and keep execution and health timestamps in UTC. The scheduler implements APScheduler's weekday numbering, daylight saving behavior, coalescing and one-hour grace period directly. Its status check visits each repeated local time once, in UTC order.

## Differential tests

1. Freeze the clock and use synthetic accounts. Start Python and Rust on independent copies of each fixture. Include empty, generated, multi-account, restricted, legacy, deleted, edited and partial-media archives on SQLite and PostgreSQL. Give each mutating scenario a fresh copy.
2. Discover the Python route set at runtime with callbacks on and off. Fail the full run on an uncovered method and path, missing fixture, skipped backend or unexpected route. Test success, denial, invalid input and missing records wherever applicable. A shared 404 does not prove success.
3. Compare HTTP status, redirects, headers, cookies, JSON types and order within arrays. Check binary bytes or decoded media properties as appropriate. Compare socket event order, payloads and close codes. Bind generated identifiers across requests. Record every normalization and keep timestamps and identifiers that carry archive meaning.
4. Feed the same recorded synthetic events to both backup engines. Compare requested pages, retries, table rows, cursors, file names, hashes and symlink targets after each checkpoint and after restart. Interrupt writes, replay duplicates and deliver late updates.
5. Port the regression tests for account isolation, migration idempotence, data retention, failed downloads, access control, pagination, scheduling and recovery. Keep the full Python reference suite running. Check the Rust demo in Playwright with dark screenshots and playback assertions.
6. Report case counts, skips and differences by fixture and backend. During development label partial runs with their scope. The release gate requires all cases, both databases, the ported tests and the browser checks to pass. Unexplained differences block release.

## Measurements from the integrated build

These are medians from three alternating trials of Python 3.14.7 and a Rust release build on the same shared macOS host. Each trial ran against a fresh copy of a synthetic SQLite archive. The viewer returned matching JSON for 600 timed requests per implementation across accounts, chats, messages and search. The offline replay includes process startup at each of five checkpoints. Each generator produced 16 chats, 409 messages and 49 media rows. Generator memory covers the parent process.

| Measurement | Python | Rust |
| --- | ---: | ---: |
| Viewer startup | 657 ms | 21 ms |
| Sequential viewer requests per second | 77.5 | 776.5 |
| Peak viewer resident memory | 129.2 MiB | 22.5 MiB |
| Five replay checkpoints | 7.007 s | 0.087 s |
| Peak resident memory of a replay step | 146.9 MiB | 9.1 MiB |
| Demo generation | 10.91 s | 6.23 s |
| Peak generator resident memory | 167.6 MiB | 164.9 MiB |

Each viewer trial used one loopback connection. The first request to each route warmed the application. We kept the operating system cache between trials. For each route the table shows median and 95th percentile latency in milliseconds over 150 requests per implementation.

| Route | Python median | Python p95 | Rust median | Rust p95 |
| --- | ---: | ---: | ---: | ---: |
| Accounts | 2.56 | 5.62 | 0.22 | 0.37 |
| Chats | 11.63 | 27.90 | 0.97 | 1.47 |
| Messages | 16.06 | 46.05 | 2.29 | 3.32 |
| Search | 11.18 | 30.61 | 1.50 | 2.47 |

The offline backup processed 0.71 checkpoints per second in Python and 57.34 in Rust, including process startup. These early results describe the measured fixtures. They exclude external Telegram traffic, live transcription, concurrent viewers and production archive sizes. Repeat the measurements on the release candidate before making capacity decisions.

A separate debug test exercised the history writer with sparse 1 MiB and 128 MiB files. Two runs at each size used 17.8 to 18.2 MiB of peak resident memory. The test checked the file hash, a retry after a short transfer, and publication of the original file without an attachment-sized copy. It did not include network buffers.

## Compatibility decisions for unusual archives

- If two account rows have the same Telegram owner, search labels a sender with the oldest account, as account resolution does. Python search could select a different label depending on the database scan order.
- Folder totals count only chats that still exist. An old SQLite archive can contain memberships for deleted chats. Upgrades retain those rows, and the viewer omits them from folder totals.
- Export date bounds include the start and exclude the end for chat downloads. The archive command retains its inclusive end. SQLite values with trailing fractional zeros compare at the same boundary as shorter timestamps.
- Export from a stable copy. If an attachment changes size during ZIP creation, Rust stops the export to avoid presenting an incomplete file as a successful download. Python can finish the ZIP using whatever bytes were available.
- A numeric parent directory can share its name with a legacy chat ID. The path upgrade changes only the chat folder. PostgreSQL connections write UTC timestamps with the original schema defaults.
- An invalid optional notification endpoint disables that delivery path and leaves live capture running. A successful webhook response acknowledges delivery even if its body ends early. Internal push uses a direct connection. A shared push token file must have private permissions.
- A missing media mount defers cleanup of rows with files. Verification may replace a digest that describes the damaged file itself once a fresh download passes the size checks.
- A share session's username is `token:` and the link's label. v10 cuts it to the 255 characters the session table holds, so a link with a long label still works. Python fails the session insert on PostgreSQL, so such a link can never be redeemed (`telegram_archive/web/main.py:3191-3193`, `:3222`).
- A new share link and its audit row commit in one transaction. If the audit write fails, no link is left that nobody holds the secret for. Python commits the link first and can leave a link without an audit row (`telegram_archive/web/main.py:5680-5699`).
- Logout and ending all sessions remove the ended owners' push channels in the same transaction as the sessions. If that fails, the request fails and the session stays, so a retry finishes the cleanup. A master session kept in memory during a database outage cannot log out until the database is back. Python logs the failure and reports success, so a logged-out device can keep getting the master's alerts (`telegram_archive/web/main.py:3110-3131`, `:1280-1303`).
- A push channel that a share session registers records its link in a new nullable `push_subscriptions.source_token_id` column. The revision stays 044, and Python 9.14.2 ignores the column. Revoking a link removes its own channels by that ID, even when none of its sessions is left, and keeps the channels of other links with the same label. On upgrade a share channel gets a link ID only when exactly one link, revoked or not, mints its owner name and that link is unrevoked. Otherwise the channel stays NULL, counts as not live and must subscribe again, so a revoked link's channel never takes a live sibling's ID. The viewer page sends its existing browser subscription again on every load, so such a device recovers the next time it opens the viewer with its link. Python keys share channels on the shared `token:<label>` name: revoking one link removes its siblings' channels, and a revoked link's channel stays live while a sibling lives (`telegram_archive/web/push.py:369-428`, `telegram_archive/web/main.py:1325-1344`).
- A transcript borrowed from identical audio (a twin with the same content hash) is shown only when the media that owns it sits in the served chat, in `media` or in `media_versions`. This holds on the message page, the chat media gallery and the chat transcript route. Python 9.x matches twins by account and content hash alone, so a viewer granted one chat can read the transcript of the same audio in a chat outside the grant (`telegram_archive/db/adapter.py:11017-11073`, `telegram_archive/web/main.py:4212`, `4420`, `4523`). A twin whose owner chat cannot be resolved is not shown.
- The chat list and global search advertise a chat avatar under the same rule as the avatar route: once the chat's account recorded photo ids, only a file for one of those ids counts, and a photo only another account recorded does not.
- Folder ids are per account, so two accounts can both have folder 2. `/api/folders` adds each folder's `account_id`, the chat list accepts `folder_account_id` beside `folder_id`, and the viewer's folder tabs send both, so each tab lists only its own account's members. A request with only `folder_id` keeps the merged answer for older clients. Python 9.x returns the bare id and matches members across every visible account (`telegram_archive/db/adapter.py:10170-10175`, `2384-2392`; `telegram_archive/web/templates/index.html:12315-12316`). The viewer grant still applies first.

## Delivery and rollback

Run formatting, Clippy with warnings denied, tests and comparisons on GitHub-hosted Ubuntu runners. Keep changes small enough for review. Use separate changelog fragments for concurrent changes and verify the combined tree before landing a batch.

Build candidate images for Linux amd64 and arm64. Publish only `v10.0.0-rc.N` image tags from a dedicated workflow. Reserve version 10.0.0, the upgrade instructions and the release notes for a separate cutover PR that requires maintainer approval. A matching Git tag would trigger the existing Python release workflows. Verify both image manifests and health checks.

Benchmark release binaries and Python on the same host and fixture copies. Record versions, row counts, media bytes, concurrency and cache state. Report startup time, median and p95 request latency, backup throughput and peak resident memory across repeated runs.

Before proposing the switch, stop writers in the test environment and snapshot the database, media and session directories. Test upgrade and rollback on those copies. Reopen the archive with the previous images and verify counts, search, history and media. Keep production deployments and normal image tags on Python until the switch is approved.
