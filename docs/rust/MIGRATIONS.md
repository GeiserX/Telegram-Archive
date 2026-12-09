# Upgrading older Python archives from Rust

This note answers two questions:

1. Why the Rust build **refuses** an archive that is stamped at an older
   revision (and how it treats an unstamped but current one), instead of
   opening it blindly.
2. What it would take to port the Python migration chain `031..044` so the Rust
   binary can upgrade an older archive itself.

## Scope policy (decided 2026-12-08)

Only the **last Python release** is supported. The cutover procedure is: upgrade
the Python deployment to the final version (which migrates the archive to head
`044`), then switch the image to Rust. An archive stamped below `044` is
therefore out of scope by policy, not a missing feature: the Rust build refuses
it (safely) and the operator runs `telegram_archive migrate` as part of the
final Python upgrade they were already doing.

This makes the native `031..044` port **not planned**. The assessment below is
kept as a reference in case the policy ever changes (e.g. running Rust on
archives that never touched the final Python release).

## The contract today

- `rust/src/db/mod.rs` owns `ALEMBIC_HEAD = "044"`.
- `Database::connect()` probes `alembic_version` on every open, before any
  command can read or write a row:
  - SQLite: table looked up in `sqlite_master`.
  - PostgreSQL: table looked up in `information_schema` (`public`), then
    `SELECT version_num FROM alembic_version LIMIT 1`; a vanished table
    (`42P01` / "no such table") is treated as unstamped.
- A brand-new database (no tables) still passes, and `init_schema()` creates
  the full 044 schema and stamps `044`, exactly as before.
- A stamped archive is refused unless the stored revision is `044`:
  - `== 044` → allow.
  - anything else → refuse before `init_schema()` runs; nothing is written.
- An **unstamped** archive (tables, no `alembic_version`) is not refused
  outright. This shape is legitimate: real Python deployments build the
  schema with `create_all()` and the entrypoint's stamping ladder never writes
  a revision. Python's ordinary commands read such an archive normally.
  Python's own `migrate` does **not** work on it (Alembic tries to `CREATE`
  tables that already exist), so the schema itself is the only honest signal.
  The guard probes the objects introduced by the newest migrations:
  - `sync_status.full_sync_cursor`, `sync_status.full_sync_completed_at`
    (044), plus `sync_status.account_id` (022);
  - `chats.account_deleted_at` (043) and `chats.account_id`;
  - `users.account_deleted_at` (043);
  - `messages.edit_hide` (034) and `messages.account_id`;
  - `media.account_id` (022);
  - the `accounts` table (022);
  - the newer tables `avatar_history` (031), `media_transcripts` (032),
    `media_versions` (036), `reaction_history` (037),
    `message_snapshots` (038), `custom_emoji` (040).
  - All present → treat as current: allow, and `init_schema()` logs the same
    "Existing schema found - leaving it to Alembic, no tables created" line.
  - Any missing → refuse, naming the first missing object.
- `migrate` reports honestly: it prints "Database schema is at Alembic head
  044" only when the stamp says `044`. On an unstamped but current archive it
  prints "Database schema has no Alembic revision; the schema matches this
  build (044-era objects present)." and exits 0.
- The stamped refusal is:

  ```text
  Database schema is at revision 030; this build requires 044. Run the Python
  `telegram_archive migrate` once (or start the Python image once) before the
  Rust build opens this archive.
  ```

  The unstamped, outdated refusal adds the first missing object:

  ```text
  Database schema has no Alembic revision and is missing
  `sync_status.full_sync_cursor`; this build requires 044. Run the Python …
  ```


## Which revisions matter, and why `030` is the line

The Rust port targets the current schema. The last revision *before* the chain
that still has to be applied is `030` (`add_media_skip_reason`). It is also the
revision named in the observed bug. Anything at `030` or newer is a realistic
archive for this release; anything older is at least eleven revisions behind
and includes the two heaviest migrations in the tree (`021`, 539 lines, and
`022`, 1,081 lines, with data rewrites). For context, `019..030` alone is
2,364 Python lines, versus 1,168 for `031..044`. That is why this assessment
scopes the port to `031..044` and keeps "older than 030" on the Python side.

## Revision inventory: `031..044`

`Lines` is total / non-blank non-comment from the files under
`telegram_archive/alembic/versions/`. Docstrings inflate the total; the second
number is the realistic porting surface.

| Rev | File | Lines | Kind | What it changes | Data logic | Runs on a 030 archive |
| --- | --- | --- | --- | --- | --- | --- |
| 031 | `20260924_031_add_avatar_history.py` | 78 / 61 | DDL + seed | New `avatar_history` table + `ix_avatar_history_account_chat_seen`; seeds one row per chat with `avatar_photo_id` and no history | One `INSERT .. SELECT` from `chats` | Yes; seed no-op if no chat has an avatar id |
| 032 | `20260925_032_add_media_transcripts.py` | 174 / 146 | DDL | New `media_transcripts` table + 5 indexes (one partial); SQLite external-content FTS5 table + 3 triggers + rebuild; PostgreSQL generated `text_search` tsvector + GIN | No archive-row rewrite; FTS rebuild only indexes rows already present | Yes; FTS rebuild is a no-op because the table is created empty in this revision |
| 033 | `20260927_033_add_transcript_options_tag.py` | 46 / 35 | Pure DDL | `media_transcripts.options_tag` | None | Yes |
| 034 | `20260930_034_add_message_edit_hide.py` | 45 / 34 | Pure DDL | `messages.edit_hide` | None | Yes |
| 035 | `20260930_035_add_message_version_entities_source.py` | 65 / 50 | Pure DDL | `message_versions.entities`, `rich_message`, `source` | None | Yes |
| 036 | `20260930_036_add_media_versions.py` | 110 / 90 | Pure DDL | `media.telegram_file_id`; new `media_versions` table + `ix_media_versions_message`; `skip_reason`, `first_seen` on the new table | None | Yes |
| 037 | `20261001_037_add_reaction_history.py` | 145 / 118 | DDL + seed | New `reaction_history` table + 2 indexes; baseline row per reaction emoji and a `count = 0` row for fully taken-back emoji | Two `INSERT .. SELECT` statements from `reactions` | Yes; seeds no-op if `reactions` is empty |
| 038 | `20261001_038_add_message_snapshots.py` | 73 / 57 | Pure DDL | New `message_snapshots` table + `ix_message_snapshots_message` | None | Yes |
| 039 | `20261003_039_retype_archived_stickers.py` | 77 / 58 | Data only | `UPDATE media` and `UPDATE media_versions` to `type = 'sticker'` using Telegram's sticker file-name/size/duration rules | Yes, two full-table scans with heuristics | Yes, but matches only rows written before 9.2.0; no-op on recent rows |
| 040 | `20261004_040_add_custom_emoji.py` | 121 / 95 | DDL + seed | New `custom_emoji` table; reads `custom_<id>` emoji values from `reactions` and `reaction_history`, inserts one pending row each with `ON CONFLICT DO NOTHING` | Python regex + date folding, then parameterised insert | Yes; no-op if there are no custom-emoji reactions |
| 041 | `20261012_041_repair_transcript_columns.py` | 53 / 37 | Pure DDL | Adds `job_stored_at`, `copied_from_id`, `diarize` to `media_transcripts` if missing | None | Yes, but **guaranteed no-op** after 032 creates the table with all three columns |
| 042 | `20261028_042_add_changed_since_indexes.py` | 61 / 46 | Pure DDL | Six indexes on the timestamp columns used by `export --changed-since` | None | Yes |
| 043 | `20261123_043_add_account_deleted_at.py` | 55 / 40 | Pure DDL | `chats.account_deleted_at`, `users.account_deleted_at` (nullable, no backfill) | None | Yes |
| 044 | `20261124_044_add_full_sync_rotation.py` | 65 / 49 | Pure DDL | `sync_status.full_sync_cursor`, `full_sync_completed_at` (nullable, no backfill) | None | Yes |

Totals: **1,168 lines / 953 non-blank**. Nine of the fourteen revisions are
pure DDL. Only four carry archive data: `031`, `037`, `039`, `040`.

### Unreachable or effectively dead in practice

- **`041` is dead code for a `030` archive.** It only exists because an
  unreleased build of `032` shipped without three columns. Revision `032` in
  this tree creates them itself, so `041` always finds the columns present.
  Porting it is cheap (one guarded `ADD COLUMN` helper) but it is not required
  for correctness against released archives.
- **`032`'s FTS rebuild is dead for a `030` archive.** The rebuild only fills
  the FTS index when the FTS table was just created; here `media_transcripts`
  is created empty in the same revision, so there is nothing to index.
- **`039` is data-dependent.** It only matches media written before 9.2.0.
  It still reads both tables, so it must be ported, but most modern archives
  see zero updates.
- **`031`, `037`, `040` seeds are data-dependent.** They are no-ops on an
  archive without avatars, reactions, or custom emoji, but they cannot be
  skipped blindly: an old archive may have all three.
- All other revisions (`033`, `034`, `035`, `036`, `038`, `042`, `043`, `044`)
  always do work on a `030` archive and must be ported.

## Port size and shape

A faithful port is not "run the final `schema.sql` again": that file creates
whole tables and would fail on an existing archive, and it would forget the
`031`/`037`/`040` seeds and the `039` retype. The port needs per-object,
idempotent steps.

Suggested shape:

```text
rust/src/db/migrate.rs          // revision chain, helpers, seeds
rust/src/db/sql/migrate.*.sql   // optional per-dialect fragments
```

| Work item | Estimate |
| --- | --- |
| Plumbing: table/column/index existence per backend, `ADD COLUMN`, transaction, revision stamp/update | 120–200 Rust lines |
| Pure-DDL revisions `033,034,035,036,038,042,043,044` (mostly `CREATE TABLE`/`ADD COLUMN`/`CREATE INDEX`) | 150–250 lines |
| `031`/`032`/`037` tables, indexes, SQLite FTS5 objects, PostgreSQL tsvector/GIN, partial indexes | 200–350 lines |
| Data revisions `039` (two guarded `UPDATE`s) and `040` (scan + insert) | 80–150 lines |
| `041` (optional, guarded adds) | 20–30 lines |
| Parity fixtures and tests (below) | 250–400 lines, not production code |
| **Production total** | **~600–900 Rust lines** |
| **With tests and fixtures** | **~900–1,300 lines** |

Rough effort: 4–7 engineer-days including the parity harness, or 2–3 days for
"schema only, seeds best-effort" — which is **not** recommended, because the
seeds are the part that makes the result indistinguishable from Python.

## Risks

1. **Partial upgrade is the dangerous failure.** Today `migrate` does one
   `create_all` and one stamp. A real chain must run every step in a single
   transaction and update `alembic_version` last, only after all steps commit.
   SQLite and PostgreSQL both support transactional DDL; the current
   `Database::execute` API does not expose a transaction, so this is new
   plumbing.
2. **Idempotency must match Python's.** Python revisions are written to
   tolerate databases built by `create_all()` and by the frozen entrypoint
   stamping ladder (stamps up to 018). A Rust step that assumes an empty table
   will fail on archives that already carry some of the 044 objects.
3. **Dialect drift.** `SERIAL` vs `INTEGER`/rowid, `DATETIME` vs `TIMESTAMP`,
   boolean storage, partial-index syntax (`sqlite_where` /
   `postgresql_where`), and generated `tsvector` columns. The Rust full schema
   already carries both dialects, but each `ALTER` still has to be written
   twice.
4. **FTS5 availability.** Python's `032` tolerates SQLite builds without FTS5
   and upgrades anyway. The Rust fresh schema does not. A port must decide
   whether to match that tolerance or refuse.
5. **Data-heuristic drift.** `039` is a set of Telegram-specific rules and
   `040` parses `custom_<document_id>` in Python. A small difference produces
   an archive that differs from Python's, silently. These need fixture tests
   with real old rows, not just schema comparison.
6. **Concurrent writers.** Python's `migrate` does not lock against a running
   backup either, but a Rust chain that takes seconds introduces a wider
   window. Check `metadata.backup_in_progress` and/or require an explicit
   `migrate` invocation with the archive otherwise idle.
7. **Future drift.** `ALEMBIC_HEAD` is a constant in Rust. If a later Python
   release adds `045`, the guard must move in lockstep, or the Rust binary
   will refuse a valid archive. A test that reads the newest filename under
   `telegram_archive/alembic/versions/` and compares it to `ALEMBIC_HEAD`
   would catch that in CI.
8. **Read-only deployments.** The viewer is sometimes mounted read-only.
   Upgrading must only happen from the `migrate` command (or an explicit
   opt-in), never from `viewer`, `stats`, or any read command.

## Options

### (a) Port `031..044` — **not planned under the current scope policy**

The chain is only fourteen revisions, nine are pure DDL, and the whole port is
roughly 600–900 production lines. That is bounded work with a clear parity
oracle (run the Python upgrade on an identical copy and diff).

### (b) Port only the newest N — not recommended

Alembic's chain is linear. Skipping `031` while applying `033` still leaves the
`avatar_history` table and its seed missing; skipping `037`/`040` leaves
reaction history and custom emoji missing; skipping `032` leaves the
transcription table and all search objects missing. To reach `044` you must
either run every revision's effect or reproduce the union of all of them — and
the "logic-bearing" revisions (`031`, `037`, `039`, `040`) are exactly the ones
worth not skipping. `041` is the only truly skippable revision, and it is ~20
lines. "Newest N" saves effort on paper and adds divergence risk in practice.

### (c) Keep "run Python migrate once" + the guard — safe fallback

This is what ships today. It has zero new write risk, is exact by
construction, and is the right answer if a Python process is acceptable in the
upgrade path. Its only cost is operational: a user who replaces the Python
image with the Rust binary must start the Python image (or run the Python
module) once per archive generation before the Rust build will touch it.

## Recommended plan

Ship (c) now; implement (a) behind the explicit `migrate` command next. Never
upgrade implicitly from another command.

1. **Now (done):** truthful stamped-revision probe; unstamped archives are
   accepted when the 044-era object probe passes and refused with the first
   missing object otherwise; fresh databases still initialize and stamp `044`;
   `migrate` never claims head without a stamp; success-path logs unchanged.
2. **Plumbing:** a `Database::transaction` path and dialect-aware
   `table_exists` / `column_exists` / `index_exists` / `add_column` /
   `create_index` helpers. Unit-test the helpers on both backends.
3. **DDL-only batch:** `033`, `034`, `035`, `036`, `038`, `042`, `043`, `044`,
   plus the `031`/`032`/`037` tables and indexes (FTS objects last).
4. **Data batch:** `039` retype and the `031`/`037`/`040` seeds. Add `041` for
   completeness even though it is a no-op.
5. **Stamp last:** update the single `alembic_version` row to `044` only after
   every step commits. On any error, roll back and leave the old revision
   untouched so Python can still finish the job.
6. **Parity gate:** for each backend, take a 044 fixture, run
   `alembic downgrade 030` on a copy, then:
   - Rust `migrate` on one copy, Python `migrate` on the other;
   - compare normalized `sqlite_master` / `information_schema` objects and
     seed rows (`avatar_history`, `reaction_history`, `custom_emoji`,
     `media.type`);
   - run Python `migrate` afterwards and assert it is a no-op;
   - run Rust `migrate` twice and assert the second run changes nothing;
   - run the recorded CLI replay.
7. **Failure injection:** break one statement and assert the revision did not
   move and the Python binary still opens the archive.

Until step 5 passes both backends, the guard stays in place and option (c)
remains the documented upgrade path.
