# ta-db

SQLx storage and schema management for Telegram Archive 9.14.2 (Alembic head
`044`). The library has no Python runtime dependency.

```rust,no_run
use ta_db::{Database, Result};

async fn open_viewer(url: &str) -> Result<Database> {
    let db = Database::connect(url).await?;
    let schema = db.capabilities().await?;
    if !schema.has_column("chats", "ref") {
        return Err(ta_db::Error::Legacy);
    }
    Ok(db)
}
```

`connect(url)` and `migrate(&db)` are also available as free functions.
Match `Database::Sqlite(pool)` or `Database::Postgres(pool)` for typed queries.
Applications that use dotenv should pass the resolved configuration to
`Database::from_config(&config)` to preserve backend selection and timeout.
Use `Database::connect` for explicit URLs. SQLite follows Python URL conventions,
including `sqlite:///relative.db`, `sqlite:////absolute.db`, `sqlite::memory:`
and the `sqlite+aiosqlite` scheme. PostgreSQL accepts `postgres` or `postgresql`
with an optional `+asyncpg` suffix and SQLx connection parameters.

## Opening and upgrading

- Connecting never runs DDL. SQLite creates missing directories and files by
  default. Use `?mode=ro` for a viewer or `?mode=rw` to require an existing file.
  The SQLx pool enables foreign keys, sets a 64,000 KiB cache and reads
  `DATABASE_TIMEOUT` in seconds. A new or empty file starts in WAL mode, as
  under 9.x. An existing file keeps its journal mode. Synchronous mode is
  NORMAL in WAL and SQLite's FULL otherwise, because NORMAL with a rollback
  journal can corrupt the file on power loss. In-memory archives use one
  persistent pool connection.
- `capabilities()` returns a snapshot of tables, columns, ordered primary keys,
  index names, independent message and transcript search support, and the
  Alembic version. Refresh it after upgrading. The PostgreSQL probes follow
  the active search path. A legacy estimate follows the entrypoint's checks
  through `018`. Migration validates the layout separately before using it.
- Call `db.migrate().await?` on a writable connection with other writers
  stopped. After commit PostgreSQL builds a partial index on completion
  time and id for finished transcripts with `CREATE INDEX CONCURRENTLY`.
  Writes can continue during this step. The next migration retries an
  interrupted build. A role that does not own `media_transcripts`, or cannot
  create in its schema, can continue without it: `Migrated::rights` holds what
  the role lacks, and `Migrated::warning()` says how to give it. A read-only SQLite archive already at the head revision still
  migrates: `migrate_report()` lists the optional change feed indexes it could
  not create, and `Migrated::warning()` gives the line to show. A read-only
  archive that needs a required migration fails. Empty databases get all 24 tables, indexes, search objects,
  default account 1 and Alembic bookkeeping. SQLite uses FTS5 when compiled
  in. PostgreSQL needs generated column support and permission to install
  `pg_trgm` if absent. Run migrations in one application schema.
- A single transaction covers the rewrite, data repairs, required search indexes,
  and final stamp. PostgreSQL takes the Alembic advisory lock and reshapes
  keys in place. For a SQLite file that needs a key rewrite, stop readers
  too. The migrator claims exclusive access and checks for free space of at
  least three times the file and WAL size combined. It copies parents before
  children, drops old children first, and checks foreign keys before commit.
- Python never enforces foreign keys on SQLite, so archives can hold rows
  whose parent is gone, such as members of a deleted folder. As in Python,
  a SQLite upgrade runs with enforcement off and keeps those rows. The rebuild
  may not add violations. The connection gets its previous setting back
  after success, failure or cancellation. File connections are closed.
  A `CommittedCleanup` error means the upgrade committed and only the
  connection cleanup failed. Check the revision before retrying.
  PostgreSQL keeps the existing reaction user key and does not re-check it.
- Stamped single-account archives from `001` through `021` and supported
  unstamped layouts upgrade directly to `044`. This includes the 005 media
  backup, path correction, 019 phantom cleanup, null repairs, placeholder
  chats for missing parents, account 1, random chat references and viewer
  grant conversion. Malformed grant lists become empty grants. The original
  `allowed_chat_ids` column is retained.
- An unstamped account-aware ORM schema runs the pending data migrations,
  preserving existing account rows, references and grants. As in Python,
  a fully provisioned ORM schema with an empty account registry stays empty.
  Viewer initialization never invokes this migration path.
- Mixed key layouts, incomplete required tables, unknown revisions, ambiguous
  stamps and unsupported single-account extensions are rejected. SQLite
  rejects custom indexes, views, table triggers and new foreign key
  violations during a legacy rebuild. Existing rollback rows are retained.
  A stamped `044` is checked for model columns and ordered primary keys
  without replaying backfills. The checks do not audit every column type,
  constraint or index definition. There is no downgrade or cross-engine copy.
  A malformed custom emoji timestamp may abort an upgrade.
- The pools expose raw SQLx access. Consumers must bind values and preserve
  the account key in every scoped operation. The crate does not implement
  viewer authorization or the Python adapter's application queries.

## Verification

Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and
`cargo test` in this crate. `tests/parity.py` compares the migrations with
Python 9.14.2. Set `TA_PYTHON_REFERENCE` to a checkout of that release and run
it with that checkout's Python environment, PostgreSQL tools and `pg_trgm`.
`.github/workflows/rust.yml` has the exact steps. It creates an
isolated socket-only cluster and temporary SQLite files, runs the otherwise
ignored Rust fixture test, compares against the 9.14.2 ORM and Alembic
schema snapshots, verifies synthetic rows and reopens results in Python.
The fixtures cover fresh creation, ORM-only and Alembic head archives, all
stamped revisions through `021`, every inferred rung from `002` to `018`,
an unstamped `021`, and upgrades from `022`, `030` and a partial `040`.
Use `python tests/parity.py --sqlite-only` to run just the SQLite comparison.
Python is used only to build and check differential fixtures.
