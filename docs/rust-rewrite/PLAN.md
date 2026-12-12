# Port Telegram Archive to Rust

People must be able to open an existing archive, resume backups and use the same viewer after upgrading. We keep shipping Python until both implementations pass the same checks. The switch needs a separate release decision.

Use [9.14.2](https://github.com/GeiserX/Telegram-Archive/tree/47ba67af12a1dfc44c9a6dc0ea8549036fdb1d82) as the initial reference. When Python changes on main, add the changed behavior to the fixtures before marking that part complete.

## Milestones and dependencies

Each row names its prerequisites. Work on independent rows can proceed together. Update the status and link the PR and test evidence as each slice lands. Start the next change at the first incomplete dependency.

| ID | Work and acceptance check | Needs | Status |
| --- | --- | --- | --- |
| A | Document the contracts and [test baseline](TESTS.md) | None | [Baseline recorded](https://github.com/GeiserX/Telegram-Archive/pull/676) |
| B | Build the Cargo workspace and CI. Prove both comparators reject a planted difference | A | [Workspace](https://github.com/GeiserX/Telegram-Archive/pull/677) and [controls](https://github.com/GeiserX/Telegram-Archive/pull/678) tested. Expanded backup and viewer controls pending |
| C | Parse the same environment and command arguments. Check account and folder filters | B | [Settings and schedules](https://github.com/GeiserX/Telegram-Archive/pull/680) tested. CLI integration pending |
| D | Open, create and upgrade both databases. Compare schema, indexes and rows | B | [SQLite and PostgreSQL](https://github.com/GeiserX/Telegram-Archive/pull/681) passed migration comparisons from 022. Earlier revisions need Python |
| E | Replay Telegram requests, login states, messages and media through a common client interface | B | Offline client tests and 173 conversion comparisons passed. CDN, QR login and MTProxy pending |
| F | Check the existing viewer shell, assets, health, auth and account scope | C, D | [Account scope](https://github.com/GeiserX/Telegram-Archive/pull/679) tested. Integrated viewer checks in progress |
| G | Compare lists, search, history, statistics, admin, exports and file responses | F | 626 checks passed in an integrated build on both databases, including JSON export, legacy data and OIDC. CI integration pending |
| H | Check WebSocket updates, web push, webhooks, sessions and revocation | F | WebSocket and push registration comparisons passed on both databases. Live delivery pending |
| I | Verify backup, listener, file recovery and scheduling against replayed traffic | C, D, E | Five synthetic SQLite checkpoints matched. Group coverage pending |
| J | Compare Desktop import, merge, repair commands and exports on copies | C, D | Desktop JSON import persisted rows on both databases in synthetic tests. CLI integration in progress |
| K | Exercise transcription jobs, callbacks, search and worker recovery | C, D | Provider mocks and SQLite queue recovery tested. Runtime integration pending |
| L | Generate a demo with real media and check the viewer in dark mode | D, G, H, K | Generated 16 chats, 409 messages and 49 media rows. Desktop and mobile dark mode, album, video and voice playback passed |
| M | Verify both images, the Python API bridge, performance and rollback | G, H, I, J, K, L | Candidate images and benchmarks in progress |
| N | Propose the Dockerfile, documentation and release switch in its own PR | M and full parity gate | Awaiting evidence |

## Release 10.0 prerequisites

- iOS 0.2.6 with 0892e19a must be live on the App Store before v10 ships. The model check at that revision accepted UTC timestamps and both 9.x and 10.0 flags in chats, search results and messages. The edit indicator was correct for null, 0, 1, false and true. All four client compatibility tests passed.
- [First-start compatibility](https://github.com/GeiserX/Telegram-Archive/pull/697) landed on main at `06b497b`. The database stays at revision 044 through 10.0.x. Stop 9.x before starting 10.0. Import must stop if 9.x is still writing. Startup must reject an empty `SESSION_NAME`, a trailing slash, or a final component of `.` or `..`. A phone mismatch must stop capture, discard only the newly created store and retry import on the next start.

### Upgrade results from synthetic archives

- Source rounds 1 to 3 uncovered a SQLite lock held by an idle reader and problems preparing several historical fixtures. After the fixes, all 36 releases passed on both databases. A separate test confirmed an active reader still prevents an exclusive upgrade.
- Round 4 found a comparison error when migration timestamps straddled the window used to identify generated values. Rounds 5 and 6 passed with viewer checks after migration and after Python reopened each copy.
- Round 7 pinned the rollback program to Python 9.14.2. All 72 comparisons passed. The image workflow still has to repeat the full matrix twice with the published images and the two source builds. Source runs alone do not satisfy this requirement.
- The configuration comparison passed 506 cases with the Python deployment files and 483 with the proposed 10.0 files. Both sets include the public issue examples with synthetic values. Separate CLI checks compare the two migration reports, including the exit code and diagnostics.
- The first iOS check at `01c778d` failed on boolean edit flags. The corrected model kept every message and displayed its edit indicator correctly. The release prerequisite above remains open.

## Contracts

These figures describe the reference at the pinned commit. The [test inventory](TESTS.md) lists all 243 modules and 8,213 collected cases. Collection alone gives no evidence of a pass.

| Surface | Reference behavior to exercise |
| --- | --- |
| Configuration | Parse 171 fixed environment names across the package and scripts, plus 21 indexed account patterns. Preserve aliases, missing and empty values, validation order and separate viewer defaults. |
| Commands | Preserve 16 commands, exit codes, startup checks, health probes and the legacy module entry point. Retain the public Python imports with a thin binding to Rust. Keep Python out of both Rust images. |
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

Use [SQLx](https://docs.rs/sqlx/0.9/sqlx/) with separate SQLite and PostgreSQL queries where their types or search features differ. Check pre-Alembic databases against the entrypoint's detection rules through revision 018. Replay later migrations idempotently through 044. Reject unknown future revisions without changing the archive. Reopen Rust writes in Python and check both directions.

Keep [grammers](https://docs.rs/grammers-client/0.12/grammers_client/) behind an interface shared with a deterministic replay client. Use generated TL requests for operations the high-level client lacks. Test takeout, data center changes, CDN redirects, forum topics, reactions and reconnects separately. Never mark an incomplete file as archived. Preserve the original Telethon session and provide an explicit account migration flow with interactive authorization when required.

Use [reqwest](https://docs.rs/reqwest/0.13/reqwest/) for providers and [web-push](https://docs.rs/web-push/0.11/web_push/) for notifications. Use [image](https://docs.rs/image/0.25/image/) and FFmpeg for previews, and [qrcode](https://docs.rs/qrcode/0.14.1/qrcode/) for console login. Verify the five-field schedule against APScheduler before using [tokio-cron-scheduler](https://docs.rs/tokio-cron-scheduler/0.15/tokio_cron_scheduler/). Compare weekday numbering, time zones, daylight saving, coalescing and the one-hour grace period.

## Differential tests

1. Freeze the clock and use synthetic accounts. Start Python and Rust on independent copies of each fixture. Include empty, generated, multi-account, restricted, legacy, deleted, edited and partial-media archives on SQLite and PostgreSQL. Give each mutating scenario a fresh copy.
2. Discover the Python route set at runtime with callbacks on and off. Fail the full run on an uncovered method and path, missing fixture, skipped backend or unexpected route. Test success, denial, invalid input and missing records wherever applicable. A shared 404 does not prove success.
3. Compare HTTP status, redirects, headers, cookies, JSON types and order within arrays. Check binary bytes or decoded media properties as appropriate. Compare socket event order, payloads and close codes. Bind generated identifiers across requests. Record every normalization and keep timestamps and identifiers that carry archive meaning.
4. Feed the same recorded synthetic events to both backup engines. Compare requested pages, retries, table rows, cursors, file names, hashes and symlink targets after each checkpoint and after restart. Interrupt writes, replay duplicates and deliver late updates.
5. Port the regression tests for account isolation, migration idempotence, data retention, failed downloads, access control, pagination, scheduling and recovery. Keep the full Python reference suite running. Check the Rust demo in Playwright with dark screenshots and playback assertions.
6. Report case counts, skips and differences by fixture and backend. During development label partial runs with their scope. The release gate requires all cases, both databases, the ported tests and the browser checks to pass. Unexplained differences block release.

## Delivery and rollback

Run formatting, Clippy with warnings denied, tests and comparisons on GitHub-hosted Ubuntu runners. Keep changes small enough for review. Use separate changelog fragments for concurrent changes and verify the combined tree before landing a batch.

Build candidate images for Linux amd64 and arm64. Publish only versioned candidate image tags from a dedicated workflow. A matching Git tag would trigger the existing Python release workflows. Verify both image manifests and health checks.

Benchmark release binaries and Python on the same host and fixture copies. Record versions, row counts, media bytes, concurrency and cache state. Report startup time, median and p95 request latency, backup throughput and peak resident memory across repeated runs.

Before proposing the switch, stop writers in the test environment and snapshot the database, media and session directories. Test upgrade and rollback on those copies. Reopen the archive with the previous images and verify counts, search, history and media. Keep production deployments and normal image tags on Python until the switch is approved.
