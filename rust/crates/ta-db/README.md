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
  The SQLx pool enables foreign keys, uses NORMAL synchronous mode, sets a
  64,000 KiB cache and reads `DATABASE_TIMEOUT` in seconds. It preserves the
  file's journal mode. In-memory archives use one persistent pool connection.
- `capabilities()` returns a snapshot of tables, columns, ordered primary keys,
  index names, independent message and transcript search support, and the
  Alembic version. Refresh it after upgrading. The PostgreSQL probes follow
  the active search path. A legacy estimate follows the entrypoint's checks
  through `018`. It never authorizes a stamp.
- Call `db.migrate().await?` on a writable connection with other writers
  stopped. Empty databases get all 24 tables, indexes, search objects,
  default account 1 and Alembic bookkeeping. SQLite uses FTS5 when compiled
  in. PostgreSQL needs generated column support and permission to install
  `pg_trgm` if absent. Run migrations in one application schema.
- A single transaction holds SQLite's immediate write lock or Python
  Alembic's PostgreSQL advisory lock. Native upgrades from `022` through
  `043` add missing columns and indexes, rebuild newly added FTS5 indexes,
  seed avatar, reaction and custom emoji history, and repair sticker types.
  Expected model columns and ordered primary keys are checked before
  updating the existing version row. A stamped `044` is checked without
  replaying backfills. This check does not audit every existing constraint,
  trigger, column type or index definition.
- Nonempty unstamped databases (including ORM-only installs) and revisions
  before `022` require the original Python upgrade path on a backup copy.
  This crate does not perform the pre-account key rewrite or convert viewer
  grants. Unknown and multiple revisions are rejected on open and migration.
  There is no downgrade or cross-engine copy. A malformed custom emoji
  timestamp may abort an upgrade instead of substituting the current clock.
- The pools expose raw SQLx access. Consumers must bind values and preserve
  the account key in every scoped operation. The crate does not implement
  viewer authorization or the Python adapter's application queries.

## Verification

Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and
`cargo test` in this crate. Run `python tests/parity.py` with the repository
test dependencies, PostgreSQL tools and `pg_trgm` installed. It creates an
isolated socket-only cluster and temporary SQLite files, runs the otherwise
ignored Rust fixture test, compares against the repository's ORM and Alembic
schema snapshots, verifies synthetic rows and reopens results in Python.
The fixtures cover fresh creation, ORM-only and Alembic head archives, and
upgrades from `022`, `030` and a partial `040` on both engines.
