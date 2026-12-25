use crate::{Capabilities, Database, Error, Result, schema::Session};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::NaiveDateTime;
use sqlx::{Connection, PgConnection};
use std::collections::{BTreeMap, HashSet};

pub const HEAD: &str = "044";

fn folder_ref_is_well_formed(value: &str) -> bool {
    value.len() == 22
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Create an empty archive or upgrade a supported archive.
/// Required DDL, backfills and bookkeeping share a transaction and lock.
/// PostgreSQL builds optional indexes concurrently after commit.
pub async fn migrate(db: &Database) -> Result<()> {
    migrate_report(db).await.map(|_| ())
}

/// What a successful migration left undone.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Migrated {
    /// Optional indexes not created because the archive is read-only, or
    /// because of [Migrated::rights].
    pub skipped_indexes: Vec<&'static str>,
    /// What the PostgreSQL role lacks to build them on `media_transcripts`.
    pub rights: Option<MissingRights>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct MissingRights {
    /// The role owns the table.
    pub owner: bool,
    /// The role can create objects in the table's schema.
    pub create: bool,
    /// That schema, quoted where SQL needs it.
    pub schema: String,
}

impl Migrated {
    /// The warning to show the operator, if any.
    pub fn warning(&self) -> Option<String> {
        (!self.skipped_indexes.is_empty()).then(|| {
            let count = self.skipped_indexes.len();
            let noun = if count == 1 { "index" } else { "indexes" };
            let names = self.skipped_indexes.join(", ");
            let skipped = format!(
                "skipping {count} optional {noun}; queries on the change feed will be slower ({names})"
            );
            let Some(MissingRights { owner, create, schema }) = &self.rights else {
                return format!("read-only archive: {skipped}");
            };
            let grant = format!("GRANT CREATE ON SCHEMA {schema} TO <this role>");
            if *owner {
                return format!(
                    "the PostgreSQL role cannot create an index in the schema {schema}: {skipped}. Run {grant}, then run migrate again"
                );
            }
            // A new owner must already hold CREATE on the schema, so the grant goes first.
            let grant = if *create { String::new() } else { format!("{grant} and then ") };
            format!(
                "the PostgreSQL role does not own the table media_transcripts: {skipped}. Run migrate once as the role that owns the tables, or run {grant}ALTER TABLE media_transcripts OWNER TO <this role>. Then run migrate again"
            )
        })
    }
}

/// [migrate], and report what it had to leave undone.
pub async fn migrate_report(db: &Database) -> Result<Migrated> {
    migrate_report_with_progress(db, None).await
}

/// Called every [PROGRESS_STEPS] SQLite virtual machine steps on a file
/// or periodically during a concurrent PostgreSQL index build.
pub type Progress = Box<dyn FnMut() + Send>;

/// SQLite virtual machine steps between two [Progress] calls.
const PROGRESS_STEPS: i32 = 10_000;

/// [migrate_report] with a progress callback. SQLite file migrations call it
/// only while executing, so a lock wait produces no heartbeat. PostgreSQL
/// calls it during concurrent index removal and creation, including the
/// wait for pre-existing writers. In-memory archives never call it.
pub async fn migrate_report_with_progress(
    db: &Database,
    progress: Option<Progress>,
) -> Result<Migrated> {
    let mut rights = None;
    let skipped_indexes = match db {
        Database::Sqlite(pool) => {
            let mut conn = pool.acquire().await?;
            // DDL and backfills use unqualified identifiers. Never let a
            // temporary table shadow the main archive on a reused connection.
            let shadowed: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM temp.sqlite_schema
                WHERE type IN ('table','view','trigger'))",
            )
            .fetch_one(&mut *conn)
            .await?;
            if shadowed {
                return Err(Error::Incompatible);
            }
            // This hint only selects the lock mode. Re-inspect and validate
            // the entire layout after taking the lock.
            let candidate: bool = sqlx::query_scalar("SELECT EXISTS(
                SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='chats'
                AND NOT EXISTS (SELECT 1 FROM pragma_table_info('chats','main') WHERE name='account_id'))")
                .fetch_one(&mut *conn).await?;
            let file: String =
                sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name='main'")
                    .fetch_one(&mut *conn)
                    .await?;
            let exclusive = candidate && !file.is_empty();
            if !file.is_empty() {
                // Never return an exclusive WAL connection, or one without
                // foreign key enforcement, to the pool. That includes
                // cancellation and a failed lock. The pool reopens files.
                conn.close_on_drop();
                // The handler goes with the connection, which is closed.
                if let Some(mut progress) = progress {
                    conn.lock_handle()
                        .await?
                        .set_progress_handler(PROGRESS_STEPS, move || {
                            progress();
                            true
                        });
                }
            }
            // Python never enforces foreign keys on SQLite, so its archives
            // can hold orphan rows that its migrations carry forward. Match
            // that for the whole upgrade, and verify the rebuild separately.
            // The pragma is a no-op inside a transaction, so set it first.
            let enforced: bool = sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&mut *conn)
                .await?;
            let mut guard = SqliteRestore {
                runtime: tokio::runtime::Handle::current(),
                conn: Some(conn),
                enforced,
                memory: file.is_empty(),
            };
            let conn = guard.conn.as_mut().unwrap();
            let outcome = async {
                sqlx::query("PRAGMA foreign_keys=OFF")
                    .execute(&mut **conn)
                    .await?;
                upgrade_sqlite(
                    conn,
                    exclusive.then_some(pool),
                    exclusive || file.is_empty(),
                )
                .await
            }
            .await;
            let cleanup = guard.finish().await;
            let skipped = outcome?;
            cleanup.map_err(|_| Error::CommittedCleanup)?;
            skipped
        }
        Database::Postgres(pool) => {
            let mut conn = pool.acquire().await?;
            let mut tx = conn.begin().await?;
            // Match the Python Alembic environment's transaction-scoped lock.
            sqlx::query("SELECT pg_advisory_xact_lock(7483920165)")
                .execute(&mut *tx)
                .await?;
            // Caller-supplied pools may use a different time zone. Archive
            // timestamps are UTC even when the server default is local time.
            sqlx::query("SET LOCAL TIME ZONE 'UTC'")
                .execute(&mut *tx)
                .await?;
            Session::Postgres(&mut tx).upgrade(true).await?;
            tx.commit().await?;
            crate::counters::advance_id_counters(&mut conn).await;
            // CONCURRENTLY needs autocommit. Release the Alembic lock and
            // all schema locks before waiting for any existing writers.
            let skipped = Session::Postgres(&mut conn)
                .extend(true, true, progress)
                .await?;
            if !skipped.is_empty() {
                rights = missing_rights(&mut conn).await?;
            }
            skipped
        }
    };
    Ok(Migrated {
        skipped_indexes,
        rights,
    })
}

/// Why this role could not build an index on `media_transcripts`. None on a
/// standby and in a read-only session, where no right would help.
async fn missing_rights(conn: &mut PgConnection) -> Result<Option<MissingRights>> {
    let found: Option<(bool, bool, String)> = sqlx::query_as(
        "SELECT pg_has_role(c.relowner, 'USAGE'), has_schema_privilege(c.relnamespace, 'CREATE'),
                c.relnamespace::regnamespace::text
         FROM pg_class c WHERE c.oid = to_regclass('media_transcripts')
           AND current_setting('transaction_read_only') = 'off'",
    )
    .fetch_optional(conn)
    .await?;
    Ok(found
        .filter(|(owner, create, _)| !(*owner && *create))
        .map(|(owner, create, schema)| MissingRights {
            owner,
            create,
            schema,
        }))
}

async fn drain_wal_readers(pool: &sqlx::SqlitePool) -> Result<()> {
    use tokio::time::{Duration, sleep, timeout};

    // We hold one connection. SQLx returns dropped readers in background
    // tasks, so they still count toward size before try_acquire can see them.
    let drain = async {
        while pool.size() > 1 {
            if let Some(reader) = pool.try_acquire() {
                reader.close().await?;
            } else {
                sleep(Duration::from_millis(5)).await;
            }
        }
        Ok(())
    };
    // One budget for the whole pool. A checked-out handle need not hold a
    // lock, so let BEGIN EXCLUSIVE decide even if the budget expires.
    timeout(Duration::from_millis(250), drain)
        .await
        .unwrap_or(Ok(()))
}

type Pooled = sqlx::pool::PoolConnection<sqlx::Sqlite>;

// Keep the connection checked out through rollback and pragma restoration.
// Retain the runtime even if the caller later drops the future outside it.
struct SqliteRestore {
    runtime: tokio::runtime::Handle,
    conn: Option<Pooled>,
    enforced: bool,
    memory: bool,
}

impl SqliteRestore {
    async fn finish(mut self) -> Result<()> {
        if !self.memory {
            // The file can be reopened. Closing also releases the WAL lock.
            self.conn.take().unwrap().close().await?;
            return Ok(());
        }
        let conn = self.conn.as_mut().unwrap();
        let result = restore(conn, self.enforced).await;
        if result.is_err() {
            conn.close_on_drop();
        }
        self.conn.take();
        result
    }
}

async fn restore(conn: &mut Pooled, enforced: bool) -> Result<()> {
    sqlx::query(if enforced {
        "PRAGMA foreign_keys=ON"
    } else {
        "PRAGMA foreign_keys=OFF"
    })
    .execute(&mut **conn)
    .await?;
    let now: bool = sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(&mut **conn)
        .await?;
    if now != enforced {
        return Err(Error::Sql);
    }
    Ok(())
}

impl Drop for SqliteRestore {
    fn drop(&mut self) {
        if self.memory
            && let Some(mut conn) = self.conn.take()
        {
            // The transaction's Drop queued rollback on this same SQLite
            // worker. Its next command restores the caller's original setting.
            let enforced = self.enforced;
            self.runtime.spawn(async move {
                if restore(&mut conn, enforced).await.is_err() {
                    conn.close_on_drop();
                }
            });
        }
    }
}

// The caller turns foreign key enforcement off before this runs and
// restores it afterwards. Roll back explicitly so the restore never runs
// inside a still-open transaction, where SQLite ignores the pragma.
async fn upgrade_sqlite(
    conn: &mut sqlx::SqliteConnection,
    exclusive: Option<&sqlx::SqlitePool>,
    can_rebuild: bool,
) -> Result<Vec<&'static str>> {
    let mut tx = if let Some(pool) = exclusive {
        sqlx::raw_sql("PRAGMA busy_timeout=0; PRAGMA locking_mode=EXCLUSIVE")
            .execute(&mut *conn)
            .await?;
        drain_wal_readers(pool).await?;
        match conn.begin_with("BEGIN EXCLUSIVE").await {
            Ok(tx) => tx,
            Err(error) if crate::sqlite_code(&error).is_some_and(|c| c & 0xff == 5) => {
                return Err(Error::UpgradeBusy);
            }
            Err(error) => return Err(error.into()),
        }
    } else {
        conn.begin_with("BEGIN IMMEDIATE").await?
    };
    let result = Session::Sqlite(&mut tx).upgrade(can_rebuild).await;
    match result {
        Ok(skipped) => {
            tx.commit().await?;
            Ok(skipped)
        }
        Err(error) => {
            tx.rollback().await?;
            Err(error)
        }
    }
}

/// The fixed-width SQLite form of an archive timestamp that the change feed
/// sorts and pages on: `YYYY-MM-DD HH:MM:SS.ffffff`. A query matches an index
/// below only when it applies this exact expression to the table's column.
#[macro_export]
macro_rules! sqlite_event_at {
    ($column:literal) => {
        concat!(
            "substr(replace(",
            $column,
            ",'T',' '),1,19) || '.' || substr(substr(",
            $column,
            ",21) || '000000',1,6)"
        )
    };
}

// One index per change stream: its fixed-width time, then its tie-break keys,
// limited to the rows the stream reads. Transcripts lead with their status,
// or the planner prefers the plain status index and sorts.
pub(super) const CHANGE_INDEXES: &[(&str, &str, &str, &str)] = &[
    (
        "message_versions",
        "captured_at",
        "ix_message_versions_event_at",
        concat!(
            "CREATE INDEX IF NOT EXISTS ix_message_versions_event_at ON message_versions (",
            sqlite_event_at!("captured_at"),
            ", id)"
        ),
    ),
    (
        "reaction_history",
        "observed_at",
        "ix_reaction_history_event_at",
        concat!(
            "CREATE INDEX IF NOT EXISTS ix_reaction_history_event_at ON reaction_history (",
            sqlite_event_at!("observed_at"),
            ", id) WHERE count<previous_count"
        ),
    ),
    (
        "messages",
        "deleted_at",
        "ix_messages_deleted_event_at",
        concat!(
            "CREATE INDEX IF NOT EXISTS ix_messages_deleted_event_at ON messages (",
            sqlite_event_at!("deleted_at"),
            ", account_id, chat_id, id) WHERE is_deleted=1 AND deleted_at IS NOT NULL"
        ),
    ),
    (
        "media_transcripts",
        "completed_at",
        "ix_media_transcripts_event_at",
        concat!(
            "CREATE INDEX IF NOT EXISTS ix_media_transcripts_event_at ON media_transcripts (status, ",
            sqlite_event_at!("completed_at"),
            ", id) WHERE completed_at IS NOT NULL"
        ),
    ),
    #[cfg(test)]
    (
        "status_fixture",
        "event_at",
        "ix_status_fixture_event_at",
        "CREATE INDEX ix_status_fixture_event_at ON status_fixture (event_at)",
    ),
];

/// The optional indexes v10 adds to a SQLite archive at the head revision.
pub const OPTIONAL_INDEXES: [&str; CHANGE_INDEXES.len()] = {
    let mut names = [""; CHANGE_INDEXES.len()];
    let mut i = 0;
    while i < names.len() {
        names[i] = CHANGE_INDEXES[i].2;
        i += 1;
    }
    names
};

/// Optional PostgreSQL change indexes. Check readiness with [Capabilities::has_index].
pub const POSTGRES_CHANGE_INDEXES: [&str; 1] = ["ix_media_transcripts_event_at"];

fn index_name_conflict(name: &str, table: &str, owner: &str) {
    ta_say::err!(
        "Could not build index {name} on {table}. The name is already used on {owner}. Review that table, then rename or drop its index and run migrate again."
    );
}

async fn build_transcript_index(
    conn: &mut sqlx::PgConnection,
    name: &str,
    mut progress: Option<&mut Progress>,
) -> sqlx::Result<()> {
    // A concurrent build is itself INVALID until its last phase. Only
    // one migrator may decide whether an invalid entry is stale. Other
    // processes can start using the archive while this one builds.
    let lock = sqlx::postgres::PgAdvisoryLock::new(name);
    let sqlx::Either::Left(mut guard) = lock.try_acquire(conn).await? else {
        return Ok(());
    };
    // Resolving the index by name could find a namesake earlier on search_path.
    // Let PostgreSQL quote both identifiers for the standalone DROP statement.
    // Index names are unique within a schema. A namesake on another table
    // in the target schema blocks CREATE even when that index is invalid.
    // Non-index relations share this namespace but have no pg_index row.
    let state: Option<(Option<String>, bool, String)> = sqlx::query_as(
        "SELECT t.relname::text, COALESCE(x.indisvalid, false), pg_catalog.format('%I.%I', n.nspname, i.relname)
         FROM pg_catalog.pg_class target
         JOIN pg_catalog.pg_namespace n ON n.oid = target.relnamespace
         JOIN pg_catalog.pg_class i ON i.relnamespace = n.oid AND i.relname::text = $1
         LEFT JOIN pg_catalog.pg_index x ON x.indexrelid = i.oid
         LEFT JOIN pg_catalog.pg_class t ON t.oid = x.indrelid
         WHERE target.oid = to_regclass('media_transcripts')",
    )
    .bind(name)
    .fetch_optional(guard.as_mut())
    .await?;
    match state {
        Some((None, _, qualified)) => {
            ta_say::err!(
                "Could not build index {name} on media_transcripts. A database object already uses the name {qualified}. Review that object, then rename or drop it and run migrate again."
            );
            return Ok(());
        }
        Some((Some(owner), _, _)) if owner != "media_transcripts" => {
            index_name_conflict(name, "media_transcripts", &owner);
            return Ok(());
        }
        Some((_, true, _)) => return Ok(()),
        Some((_, false, qualified)) => {
            // IF NOT EXISTS alone would silently keep the failed build.
            let drop_index = sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP INDEX CONCURRENTLY IF EXISTS {qualified}"
            )))
            .execute(guard.as_mut());
            with_index_heartbeat(drop_index, progress.as_deref_mut()).await?;
        }
        None => {}
    }
    ta_say::err!(
        "Building index {name} on media_transcripts. This can take several minutes on large archives. Do not stop it."
    );
    let started = std::time::Instant::now();
    // PostgreSQL creates the index in the resolved table's schema.
    let build = sqlx::query(
        "CREATE INDEX CONCURRENTLY IF NOT EXISTS ix_media_transcripts_event_at
         ON media_transcripts (completed_at, id) WHERE status='done' AND completed_at IS NOT NULL",
    )
    .execute(guard.as_mut());
    with_index_heartbeat(build, progress).await?;
    ta_say::err!(
        "Built index {name} in {:.1} s.",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

async fn with_index_heartbeat(
    statement: impl std::future::Future<Output = sqlx::Result<sqlx::postgres::PgQueryResult>>,
    progress: Option<&mut Progress>,
) -> sqlx::Result<()> {
    if let Some(beat) = progress {
        // Only the borrow times out. Keep polling the original statement
        // under the same advisory lock until PostgreSQL finishes.
        let mut statement = std::pin::pin!(statement);
        let interval = std::time::Duration::from_secs(10);
        loop {
            match tokio::time::timeout(interval, statement.as_mut()).await {
                Ok(result) => break result?,
                Err(_) => beat(),
            }
        }
    } else {
        statement.await?
    };
    Ok(())
}

// SQLITE_READONLY and its extended codes: the connection, the file or its
// folder cannot be written. SQLITE_READONLY_DBMOVED means the file was
// replaced under the connection, which is not a read-only archive. Any other
// failure stays an error.
fn read_only(error: &sqlx::Error) -> bool {
    const DBMOVED: i32 = 1032;
    matches!(error, sqlx::Error::Database(e)
        if e.code().and_then(|c| c.parse::<i32>().ok()).is_some_and(|c| c & 0xff == 8 && c != DBMOVED))
}

/// Refuse the visible tables and views that belong to no extension, or only
/// those with one of these names.
pub(crate) async fn foreign(c: &mut PgConnection, names: Option<&[&str]>) -> Result<()> {
    let found: Vec<String> = sqlx::query_scalar(
        "SELECT format('%s %I.%I', CASE WHEN t.relkind IN ('v','m') THEN 'view' ELSE 'table' END, n.nspname, t.relname)
         FROM pg_class t JOIN pg_namespace n ON n.oid = t.relnamespace
         WHERE t.relkind IN ('r','p','v','m','f') AND pg_table_is_visible(t.oid)
           AND n.nspname <> 'pg_catalog' AND ($1::text[] IS NULL OR t.relname::text = ANY($1))
           AND NOT EXISTS (SELECT 1 FROM pg_depend d
               WHERE d.classid = 'pg_class'::regclass AND d.objid = t.oid AND d.deptype = 'e')
         ORDER BY t.relname LIMIT 5",
    )
    .bind(names)
    .fetch_all(c)
    .await?;
    match found.join(", ").replace(char::is_control, " ") {
        none if none.is_empty() => Ok(()),
        found => Err(Error::Foreign(found)),
    }
}

// PostgreSQL insufficient_privilege: the role does not own the table.
fn not_owner(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(e) if e.code().as_deref() == Some("42501"))
}

// columns.txt is the ORM's table, ordered primary key and non-key columns.
// Extra columns and private rollback tables can survive Python upgrades.
// V10_COLUMNS are v10's own: a 9.x archive at the head lacks them until
// v10 adds them.
const V10_COLUMNS: &[(&str, &str)] = &[("chat_folders", "ref")];

fn validate(schema: &Capabilities) -> Result<()> {
    for row in include_str!("../sql/columns.txt").lines() {
        let mut fields = row.split_ascii_whitespace();
        let table = fields.next().unwrap();
        let key = fields.next().unwrap().split(',');
        if !schema.primary_key(table).iter().map(String::as_str).eq(key)
            || !fields
                .all(|name| schema.has_column(table, name) || V10_COLUMNS.contains(&(table, name)))
        {
            return Err(Error::Incompatible);
        }
    }
    Ok(())
}

impl Session<'_> {
    pub(super) async fn run(&mut self, sql: impl sqlx::SqlSafeStr) -> Result<()> {
        match self {
            Self::Sqlite(c) => {
                sqlx::raw_sql(sql).execute(&mut **c).await?;
            }
            Self::Postgres(c) => {
                sqlx::raw_sql(sql).execute(&mut **c).await?;
            }
        }
        Ok(())
    }

    async fn upgrade(&mut self, can_rebuild: bool) -> Result<Vec<&'static str>> {
        let mut before = self.inspect().await?;
        let sqlite = matches!(self, Self::Sqlite(_));
        let stamp = before.revision.clone();
        if stamp.as_deref() == Some(HEAD) {
            // Refuse a broken archive before any DDL or backfill touches it.
            validate(&before)?;
            // 9.x never writes a folder ref. Add the column and fill the refs
            // 9.x left empty. A read-only archive keeps working without them:
            // the viewer lists no folder that has no ref.
            if before.has_table("chat_folders") {
                let has_ref = before.has_column("chat_folders", "ref") || {
                    const SQL: &str = "ALTER TABLE chat_folders ADD COLUMN ref VARCHAR(22)";
                    let added = match self {
                        Self::Sqlite(c) => sqlx::raw_sql(SQL).execute(&mut **c).await.map(|_| ()),
                        Self::Postgres(c) => sqlx::raw_sql(SQL).execute(&mut **c).await.map(|_| ()),
                    };
                    match added {
                        Ok(()) => true,
                        Err(error) if read_only(&error) => false,
                        Err(error) if not_owner(&error) => return Err(Error::FolderRefNotOwner),
                        Err(error) => return Err(error.into()),
                    }
                };
                if has_ref {
                    self.fill_folder_refs(true).await?;
                }
            }
            // At the head only the optional indexes can be missing, so a
            // read-only archive keeps working without them, as on 9.x.
            return if sqlite {
                self.extend(true, true, None).await
            } else {
                Ok(Vec::new())
            };
        }
        if before.has_table("alembic_version")
            && (stamp.is_none() || before.primary_key("alembic_version") != ["version_num"])
        {
            return Err(Error::Incompatible);
        }
        let revision = stamp.as_deref().or(before.legacy_revision);
        // Never provision over a view-only database or spread changes over
        // multiple search_path schemas. Inspection itself remains available.
        if let (None, Self::Postgres(c)) = (revision, &mut *self) {
            foreign(c, None).await?;
        }
        if revision.is_none() && !before.empty() {
            return Err(Error::Legacy);
        }
        let unsafe_target: bool = match self {
            Self::Sqlite(c) => {
                sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM main.sqlite_schema WHERE type='view')",
                )
                .fetch_one(&mut **c)
                .await?
                    && revision.is_none()
            }
            Self::Postgres(c) => {
                let schemas: Vec<String> = sqlx::query_scalar(
                    "SELECT DISTINCT t.relnamespace::regnamespace::text FROM pg_class t
                 WHERE t.relkind IN ('r','p','v','m','f') AND pg_table_is_visible(t.oid)
                   AND t.relnamespace <> 'pg_catalog'::regnamespace
                   AND t.relnamespace <> current_schema()::regnamespace
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d
                       WHERE d.classid = 'pg_class'::regclass AND d.objid = t.oid AND d.deptype = 'e')
                 ORDER BY 1",
                )
                .fetch_all(&mut **c)
                .await?;
                // 9.x upgraded such an archive in place. Name what is in the
                // way and send the user through 9.14.2, which reaches the
                // head, where v10 never runs this check.
                if !schemas.is_empty() {
                    return Err(Error::OtherSchemas(schemas.join(", ")));
                }
                false
            }
        };
        if unsafe_target {
            return Err(Error::Incompatible);
        }

        if let Some(rev) = revision {
            if rev < "022" {
                if !sqlite {
                    // The advisory lock serializes migrators. Block ordinary
                    // writers too, before selecting rows for any backfill.
                    let tables = include_str!("../sql/columns.txt")
                        .lines()
                        .filter_map(|line| line.split_ascii_whitespace().next())
                        .filter(|name| before.has_table(name))
                        .collect::<Vec<_>>();
                    if !tables.is_empty() {
                        self.run(sqlx::AssertSqlSafe(format!(
                            "LOCK TABLE {} IN ACCESS EXCLUSIVE MODE",
                            tables.join(",")
                        )))
                        .await?;
                    }
                }
                if rev == "020" && self.recover_batch(&before).await? {
                    before = self.inspect().await?;
                }
                if before.has_column("chats", "account_id") {
                    // The entrypoint deliberately caps create_all at 018.
                    // 022 is a no-op here, including the account registry.
                    self.validate_modern(&before).await?;
                    if rev < "019" {
                        self.phantoms(&before, true).await?;
                    }
                } else {
                    if !can_rebuild {
                        return Err(Error::Legacy);
                    }
                    self.legacy(&before, rev).await?;
                    before = self.inspect().await?;
                    self.validate_modern(&before).await?;
                }
            }
            if !before.has_table("accounts")
                || !before.has_column("chats", "ref")
                || before.primary_key("messages") != ["account_id", "chat_id", "id"]
            {
                return Err(Error::Incompatible);
            }
            // Recreating a history table after its own revision could hide
            // lost data. Only provision tables the upgrade actually adds.
            for (since, table) in [
                ("031", "avatar_history"),
                ("032", "media_transcripts"),
                ("036", "media_versions"),
                ("037", "reaction_history"),
                ("038", "message_snapshots"),
                ("040", "custom_emoji"),
            ] {
                if rev >= since && !before.has_table(table) {
                    return Err(Error::Incompatible);
                }
            }
            if rev < "025" {
                self.run(if sqlite {
                    "DROP INDEX IF EXISTS main.idx_messages_chat_id"
                } else {
                    "DROP INDEX IF EXISTS idx_messages_chat_id"
                })
                .await?;
            }
            if rev < "027" {
                self.run(if sqlite {
                    "DROP INDEX IF EXISTS main.idx_messages_topic"
                } else {
                    "DROP INDEX IF EXISTS idx_messages_topic"
                })
                .await?;
            }
        } else {
            self.run(if sqlite {
                include_str!("../sql/sqlite_core.sql")
            } else {
                include_str!("../sql/postgresql_core.sql")
            })
            .await?;
            // Let the serial sequence generate account 1 and advance itself.
            self.run("INSERT INTO accounts (label) VALUES ('default')")
                .await?;
        }
        if stamp.is_none() {
            self.run(
                "CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL,
                      CONSTRAINT alembic_version_pkc PRIMARY KEY (version_num))",
            )
            .await?;
        }

        // These six tables first appeared after 022. Build them directly at
        // head, then fill in additive columns only on pre-existing tables.
        self.run(if sqlite {
            include_str!("../sql/sqlite_history.sql")
        } else {
            include_str!("../sql/postgresql_history.sql")
        })
        .await?;
        self.add_columns(&before).await?;
        if sqlite {
            self.extend(false, !before.empty(), None).await?;
        }
        self.run(include_str!("../sql/indexes.sql")).await?;
        self.search(&before).await?;
        if let Some(rev) = revision {
            self.backfill(rev).await?;
        }
        validate(&self.inspect().await?)?;

        // Stamp last. Never replace a missing/ambiguous existing stamp.
        const UPDATE: &str = "UPDATE alembic_version SET version_num = $1 WHERE version_num = $2";
        const INSERT: &str = "INSERT INTO alembic_version (version_num) VALUES ($1)";
        let affected = match (&mut *self, stamp.as_deref()) {
            (Self::Sqlite(c), Some(old)) => sqlx::query(UPDATE)
                .bind(HEAD)
                .bind(old)
                .execute(&mut **c)
                .await?
                .rows_affected(),
            (Self::Postgres(c), Some(old)) => sqlx::query(UPDATE)
                .bind(HEAD)
                .bind(old)
                .execute(&mut **c)
                .await?
                .rows_affected(),
            (Self::Sqlite(c), None) => sqlx::query(INSERT)
                .bind(HEAD)
                .execute(&mut **c)
                .await?
                .rows_affected(),
            (Self::Postgres(c), None) => sqlx::query(INSERT)
                .bind(HEAD)
                .execute(&mut **c)
                .await?
                .rows_affected(),
        };
        if affected != 1 || self.read_revision().await?.as_deref() != Some(HEAD) {
            return Err(Error::Incompatible);
        }
        Ok(Vec::new())
    }

    async fn add_columns(&mut self, before: &Capabilities) -> Result<()> {
        macro_rules! add {
            ($table:literal, $name:literal, $ty:literal) => {
                if before.has_table($table) && !before.has_column($table, $name) {
                    self.run(concat!(
                        "ALTER TABLE ",
                        $table,
                        " ADD COLUMN ",
                        $name,
                        " ",
                        $ty
                    ))
                    .await?;
                }
            };
        }
        add!("chats", "avatar_photo_id", "BIGINT");
        add!("chat_folders", "ref", "VARCHAR(22)");
        // A pre-022 SQLite archive is rebuilt from sqlite_core.sql, which
        // already has this column. Inspect after the additive DDL so the
        // rebuild path gets the same backfill as a stamped archive.
        if before.has_table("chat_folders") {
            let schema = self.inspect().await?;
            if schema.has_column("chat_folders", "ref") {
                self.fill_folder_refs(false).await?;
            }
        }
        add!("media", "skip_reason", "VARCHAR(16)");
        add!("media_transcripts", "options_tag", "VARCHAR(16)");
        add!("messages", "edit_hide", "INTEGER");
        add!("message_versions", "entities", "TEXT");
        add!("message_versions", "source", "VARCHAR(16)");
        add!("message_versions", "rich_message", "TEXT");
        add!("media", "telegram_file_id", "VARCHAR(32)");
        // 041 repairs three columns omitted by some installs of 032.
        add!("media_transcripts", "copied_from_id", "INTEGER");
        add!("media_transcripts", "diarize", "BOOLEAN");
        add!("sync_status", "full_sync_cursor", "BIGINT");
        macro_rules! dates {
            ($ty:literal) => {
                add!("media_transcripts", "job_stored_at", $ty);
                add!("users", "account_deleted_at", $ty);
                add!("chats", "account_deleted_at", $ty);
                add!("sync_status", "full_sync_completed_at", $ty);
            };
        }
        match self {
            Self::Sqlite(_) => {
                dates!("DATETIME");
            }
            Self::Postgres(_) => {
                dates!("TIMESTAMP WITHOUT TIME ZONE");
            }
        }
        Ok(())
    }

    /// Give every chat folder a well-formed ref of its own. A NULL, malformed
    /// or repeated ref is replaced; the first row in (account_id, id) order
    /// keeps a repeated one. With `allow_read_only`, a read-only SQLite
    /// archive stops filling instead of failing.
    async fn fill_folder_refs(&mut self, allow_read_only: bool) -> Result<()> {
        let rows: Vec<(i32, i32, Option<String>)> = match self {
            Self::Sqlite(c) => {
                sqlx::query_as("SELECT account_id,id,ref FROM chat_folders ORDER BY account_id,id")
                    .fetch_all(&mut **c)
                    .await?
            }
            Self::Postgres(c) => {
                sqlx::query_as("SELECT account_id,id,ref FROM chat_folders ORDER BY account_id,id")
                    .fetch_all(&mut **c)
                    .await?
            }
        };
        let mut used = HashSet::new();
        for (account, id, reference) in rows {
            if reference.as_deref().is_some_and(|value| {
                folder_ref_is_well_formed(value) && used.insert(value.to_owned())
            }) {
                continue;
            }
            let reference = loop {
                let mut bytes = [0u8; 16];
                getrandom::fill(&mut bytes).map_err(|_| Error::Sql)?;
                let candidate = URL_SAFE_NO_PAD.encode(bytes);
                if used.insert(candidate.clone()) {
                    break candidate;
                }
            };
            const UPDATE: &str = "UPDATE chat_folders SET ref=$1 WHERE account_id=$2 AND id=$3";
            let updated = match self {
                Self::Sqlite(c) => sqlx::query(UPDATE)
                    .bind(&reference)
                    .bind(account)
                    .bind(id)
                    .execute(&mut **c)
                    .await
                    .map(|_| ()),
                Self::Postgres(c) => sqlx::query(UPDATE)
                    .bind(&reference)
                    .bind(account)
                    .bind(id)
                    .execute(&mut **c)
                    .await
                    .map(|_| ()),
            };
            match updated {
                Ok(()) => {}
                Err(error) if allow_read_only && read_only(&error) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// The change feed indexes v10 adds to a 9.x archive. Python 9.x ignores them,
    /// and the revision stays at [HEAD], so 9.14.2 still opens and writes the
    /// archive. Writes only when an index is missing.
    async fn extend(
        &mut self,
        allow_read_only: bool,
        announce: bool,
        mut progress: Option<Progress>,
    ) -> Result<Vec<&'static str>> {
        let schema = self.inspect().await?;
        let mut skipped = Vec::new();
        if let Self::Sqlite(c) = self {
            // The change feed orders SQLite timestamps by a fixed-width form,
            // so Python's six-digit fractions and bare seconds tie. Index that
            // exact expression, or every page sorts the whole stream.
            for (table, column, name, sql) in CHANGE_INDEXES {
                if !schema.has_column(table, column) || schema.has_index(name) {
                    continue;
                }
                if !skipped.is_empty() {
                    // One read-only failure answers for the rest.
                    skipped.push(*name);
                    continue;
                }
                // SQLite's IF NOT EXISTS also succeeds when the name belongs
                // to another table. Never alter that table or claim a build.
                let owner: Option<String> = sqlx::query_scalar(
                    "SELECT tbl_name FROM main.sqlite_schema WHERE type='index' AND name=? COLLATE NOCASE"
                ).bind(*name).fetch_optional(&mut **c).await?;
                if let Some(owner) = owner
                    && !owner.eq_ignore_ascii_case(table)
                {
                    index_name_conflict(name, table, &owner);
                    continue;
                }
                // On a large archive one index takes minutes, and the step
                // prints nothing else. Say what runs, so nobody stops it as
                // a hang. Stopping it is safe: the migration's transaction
                // rolls back and the next start builds the index again.
                if announce {
                    // Bound this check to 10,000 rows even on a large archive.
                    // Table names come only from the static CHANGE_INDEXES list.
                    let large: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                        "SELECT EXISTS(SELECT 1 FROM main.{table} LIMIT 1 OFFSET 9999)"
                    )))
                    .fetch_one(&mut **c)
                    .await?;
                    if large {
                        ta_say::err!(
                            "Building index {name} on {table}. This can take several minutes on large archives. Do not stop it."
                        );
                    }
                }
                let started = std::time::Instant::now();
                match sqlx::raw_sql(*sql).execute(&mut **c).await {
                    Ok(_) => {
                        if announce {
                            ta_say::err!(
                                "Built index {name} in {:.1} s.",
                                started.elapsed().as_secs_f64()
                            );
                        }
                    }
                    Err(error) if allow_read_only && read_only(&error) => skipped.push(*name),
                    Err(error) => return Err(error.into()),
                }
            }
        } else if let Self::Postgres(c) = self {
            for name in POSTGRES_CHANGE_INDEXES {
                if !schema.has_column("media_transcripts", "completed_at") || schema.has_index(name)
                {
                    continue;
                }
                match build_transcript_index(c, name, progress.as_mut()).await {
                    Ok(()) => {}
                    Err(sqlx::Error::Database(e))
                        if allow_read_only
                            && matches!(e.code().as_deref(), Some("42501" | "25006")) =>
                    {
                        skipped.push(name);
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(skipped)
    }

    async fn search(&mut self, before: &Capabilities) -> Result<()> {
        match self {
            Self::Sqlite(c) => {
                let fts5: bool =
                    sqlx::query_scalar("SELECT sqlite_compileoption_used('ENABLE_FTS5')")
                        .fetch_one(&mut **c)
                        .await?;
                if fts5 {
                    self.run(include_str!("../sql/sqlite_messages_fts.sql"))
                        .await?;
                    if !before.messages_fts {
                        self.run("INSERT INTO messages_fts(messages_fts) VALUES ('rebuild')")
                            .await?;
                    }
                    self.run(include_str!("../sql/sqlite_transcripts_fts.sql"))
                        .await?;
                    if !before.transcripts_fts {
                        self.run("INSERT INTO media_transcripts_fts(media_transcripts_fts) VALUES ('rebuild')").await?;
                    }
                }
            }
            Self::Postgres(_) => self.run(include_str!("../sql/postgresql_fts.sql")).await?,
        }
        Ok(())
    }

    async fn backfill(&mut self, from: &str) -> Result<()> {
        if from < "031" {
            self.run("INSERT INTO avatar_history (account_id, chat_id, photo_id, seen_at)
                SELECT c.account_id, c.id, c.avatar_photo_id, COALESCE(c.updated_at, CURRENT_TIMESTAMP)
                FROM chats c WHERE c.avatar_photo_id IS NOT NULL AND NOT EXISTS
                (SELECT 1 FROM avatar_history h WHERE h.account_id=c.account_id AND h.chat_id=c.id)").await?;
        }
        if from < "037" {
            self.run(include_str!("../sql/reactions.sql")).await?;
        }
        if from < "039" {
            self.run(include_str!("../sql/stickers.sql")).await?;
        }
        if from < "040" {
            self.seed_emoji().await?;
        }
        Ok(())
    }

    async fn seed_emoji(&mut self) -> Result<()> {
        const SEEN: &str = "SELECT emoji, MIN(created_at) FROM reactions WHERE emoji LIKE 'custom_%' GROUP BY emoji
            UNION ALL SELECT emoji, MIN(observed_at) FROM reaction_history WHERE emoji LIKE 'custom_%' GROUP BY emoji";
        let rows: Vec<(String, NaiveDateTime)> = match self {
            Self::Sqlite(c) => sqlx::query_as(SEEN).fetch_all(&mut **c).await?,
            Self::Postgres(c) => sqlx::query_as(SEEN).fetch_all(&mut **c).await?,
        };
        let mut first = BTreeMap::<i64, NaiveDateTime>::new();
        for (emoji, seen) in rows {
            let Some(digits) = emoji.strip_prefix("custom_") else {
                continue;
            };
            if digits.len() <= 19
                && digits.bytes().all(|b| b.is_ascii_digit())
                && let Ok(id) = digits.parse::<i64>()
            {
                first
                    .entry(id)
                    .and_modify(|t| *t = (*t).min(seen))
                    .or_insert(seen);
            }
        }
        const INSERT: &str = "INSERT INTO custom_emoji (document_id, first_seen)
                             VALUES ($1, $2) ON CONFLICT (document_id) DO NOTHING";
        for (id, seen) in first {
            match self {
                Self::Sqlite(c) => {
                    sqlx::query(INSERT)
                        .bind(id)
                        .bind(crate::Stamp(seen))
                        .execute(&mut **c)
                        .await?;
                }
                Self::Postgres(c) => {
                    sqlx::query(INSERT)
                        .bind(id)
                        .bind(seen)
                        .execute(&mut **c)
                        .await?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_warning_counts_indexes_in_words() {
        let warning = |names: &[&'static str]| {
            Migrated {
                skipped_indexes: names.to_vec(),
                rights: None,
            }
            .warning()
        };
        assert_eq!(warning(&[]), None);
        assert_eq!(
            warning(&["a"]).unwrap(),
            "read-only archive: skipping 1 optional index; queries on the change feed will be slower (a)"
        );
        assert_eq!(
            warning(&["a", "b"]).unwrap(),
            "read-only archive: skipping 2 optional indexes; queries on the change feed will be slower (a, b)"
        );
    }

    #[test]
    fn the_warning_names_the_right_the_role_lacks() {
        let warning = |owner, create| {
            Migrated {
                skipped_indexes: vec!["a"],
                rights: Some(MissingRights {
                    owner,
                    create,
                    schema: "public".into(),
                }),
            }
            .warning()
            .unwrap()
        };
        let skipped =
            "skipping 1 optional index; queries on the change feed will be slower (a). Run";
        let table = |grant: &str| {
            format!(
                "the PostgreSQL role does not own the table media_transcripts: {skipped} migrate once as the role that owns the tables, or run {grant}ALTER TABLE media_transcripts OWNER TO <this role>. Then run migrate again"
            )
        };
        let grant = "GRANT CREATE ON SCHEMA public TO <this role>";
        let again = ", then run migrate again";
        assert_eq!(warning(false, true), table(""));
        assert_eq!(warning(false, false), table(&format!("{grant} and then ")));
        assert_eq!(
            warning(true, false),
            format!(
                "the PostgreSQL role cannot create an index in the schema public: {skipped} {grant}{again}"
            )
        );
    }

    #[test]
    fn dropping_outside_runtime_restores_the_connection() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (pool, guard) = runtime.block_on(async {
            let Database::Sqlite(pool) = Database::connect("sqlite::memory:").await.unwrap() else {
                unreachable!()
            };
            sqlx::raw_sql("CREATE TABLE messages(id INTEGER); INSERT INTO messages VALUES (1);")
                .execute(&pool)
                .await
                .unwrap();
            let mut conn = pool.acquire().await.unwrap();
            sqlx::query("PRAGMA foreign_keys=OFF")
                .execute(&mut *conn)
                .await
                .unwrap();
            let guard = SqliteRestore {
                runtime: tokio::runtime::Handle::current(),
                conn: Some(conn),
                memory: true,
                enforced: true,
            };
            (pool, guard)
        });
        drop(guard);
        let enforced: bool = runtime.block_on(async {
            sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&pool)
                .await
                .unwrap()
        });
        assert!(enforced);
        runtime.block_on(async {
            let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(rows, 1);
        });
    }

    #[tokio::test]
    async fn sqlite_change_indexes_must_belong_to_the_registered_tables() {
        let dir = tempfile::tempdir().unwrap();
        let url = crate::sqlite_url(&dir.path().join("archive.db")).unwrap();
        let db = crate::connect(&url).await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("CREATE TABLE unrelated (id INTEGER)")
            .execute(pool)
            .await
            .unwrap();
        for name in OPTIONAL_INDEXES {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "DROP INDEX IF EXISTS {name}; CREATE INDEX {name} ON unrelated(id)"
            )))
            .execute(pool)
            .await
            .unwrap();
        }
        let status = crate::read_migration_status(&url).await.unwrap();
        let schema = db.capabilities().await.unwrap();
        let ready: Vec<_> = OPTIONAL_INDEXES
            .into_iter()
            .filter(|name| schema.has_index(name))
            .collect();
        assert_eq!(
            (status.pending_indexes, ready),
            (OPTIONAL_INDEXES.to_vec(), vec![]),
            "unrelated SQLite indexes must stay pending in status and capabilities"
        );
    }

    #[tokio::test]
    async fn status_follows_an_extra_registered_index() {
        let dir = tempfile::tempdir().unwrap();
        let url = crate::sqlite_url(&dir.path().join("archive.db")).unwrap();
        let db = crate::connect(&url).await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("CREATE TABLE status_fixture (event_at TEXT)")
            .execute(pool)
            .await
            .unwrap();
        let status = crate::read_migration_status(&url).await.unwrap();
        assert_eq!(status.pending_indexes, ["ix_status_fixture_event_at"]);
        db.migrate().await.unwrap();
        let status = crate::read_migration_status(&url).await.unwrap();
        assert!(status.pending_indexes.is_empty());
    }

    #[tokio::test]
    async fn cancelled_rebuild_restores_the_callers_only_connection() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql("PRAGMA foreign_keys=ON; CREATE TABLE keep(id INTEGER);")
            .execute(&pool)
            .await
            .unwrap();
        let ready = tokio::sync::Notify::new();
        // Drop the pending future with both a transaction and the override
        // live. The pool has no release hook and no spare connection.
        let pending = async {
            let conn = pool.acquire().await.unwrap();
            let mut guard = SqliteRestore {
                runtime: tokio::runtime::Handle::current(),
                conn: Some(conn),
                enforced: true,
                memory: true,
            };
            let conn = guard.conn.as_mut().unwrap();
            sqlx::query("PRAGMA foreign_keys=OFF")
                .execute(&mut **conn)
                .await
                .unwrap();
            let mut tx = conn.begin().await.unwrap();
            sqlx::query("INSERT INTO keep VALUES(1)")
                .execute(&mut *tx)
                .await
                .unwrap();
            ready.notify_one();
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = pending => unreachable!(),
            () = ready.notified() => {}
        }
        let active: bool = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(active);
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM keep")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0);
    }
}
