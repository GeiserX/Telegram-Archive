//! The same parameterized SQL runs on both engines. Time comparisons for
//! SQLite use the archive's UTC, space-separated datetime representation.
use super::{Config, Failure, Identity, RequestInfo, log, now};

use sqlx::{ConnectOptions, Connection, Error};
use std::time::Duration;
use ta_db::Database;
use tokio::time::{Instant, timeout};

macro_rules! on_pool {
    ($db:expr, $pool:ident, $body:expr) => {
        match $db {
            Database::Sqlite($pool) => $body,
            Database::Postgres($pool) => $body,
        }
    };
}

type Columns = (Option<String>, Option<String>, Option<String>, i32);
type Viewer = (
    String,
    String,
    i32,
    Option<String>,
    Option<String>,
    Option<String>,
    i32,
);
type OidcGrant = (i32, Option<String>, Option<String>, Option<String>, i32);
type ShareGrant = (Option<String>, Option<String>, Option<String>, String, i32);
pub(super) type Candidate = (i32, String, String);

/// The database work of one login. All of it except the COMMIT together takes
/// at most the time one query waits for a connection. Checking the password
/// does not count. After one failed wait the login asks the database nothing
/// more: each next step would wait as long again.
pub(super) struct Waits {
    left: Duration,
    away: Option<String>,
}

/// When PostgreSQL last answered a new connection. The pool cannot tell: its
/// open connections to a paused server look alive. Logins that wait together
/// share one attempt at a time and its answer.
#[derive(Default)]
pub(super) struct Probe(tokio::sync::Mutex<Option<Instant>>);

impl Probe {
    /// Return once PostgreSQL has answered after this call. It may also refuse
    /// the connection, such as with too many clients. A server that starts or
    /// stops (class 57P) is not there.
    async fn answered(&self, pool: &sqlx::PgPool) {
        let asked = Instant::now();
        let mut last = self.0.lock().await;
        while last.is_none_or(|at| at < asked) {
            let there = match pool.connect_options().connect().await {
                Ok(conn) => conn.close().await.is_ok(),
                Err(Error::Database(e)) => !e.code().is_some_and(|code| code.starts_with("57P")),
                Err(_) => false,
            };
            if there {
                *last = Some(Instant::now());
            } else {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    }
}

impl Waits {
    pub(super) fn new(db: &Database) -> Self {
        Self {
            left: on_pool!(db, pool, pool.options().get_acquire_timeout()),
            away: None,
        }
    }

    /// The first step of a password or share login, which only reads. While no
    /// connection to PostgreSQL can be made it waits no longer than a session
    /// lookup does. A PostgreSQL that is only slow or busy gets the whole wait,
    /// and so does SQLite: its file is there, and a lock that ends in time lets
    /// the login be stored.
    pub(super) async fn first<T, W: Future<Output = Result<T, Error>>>(
        &mut self,
        db: &Database,
        probe: &Probe,
        read: impl Fn() -> W,
    ) -> Result<T, Failure> {
        let Database::Postgres(pool) = db else {
            return self.step(read()).await;
        };
        let half = super::LOOKUP_DEADLINE / 2;
        // The pool doubles its pause between two attempts to connect: 2.5 s
        // after the first one it would sleep past the limit. A second read
        // starts with short pauses again, so a short outage ends in time.
        let again = async {
            tokio::time::sleep(half).await;
            read().await
        };
        let away = async {
            tokio::time::sleep(half).await;
            if timeout(half, probe.answered(pool)).await.is_ok() {
                std::future::pending::<()>().await;
            }
            Err(Error::PoolTimedOut)
        };
        self.step(async {
            tokio::select! {
                done = read() => done,
                done = again => done,
                gone = away => gone,
            }
        })
        .await
    }

    pub(super) async fn step<T>(
        &mut self,
        work: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Failure> {
        // The wait for a locked SQLite file can be set below a second.
        self.limited(work, |e| {
            matches!(e, Error::PoolTimedOut)
                || ta_db::sqlite_code(e).is_some_and(|code| matches!(code & 0xff, 5 | 6))
        })
        .await
    }

    /// Run `work` in the time that is left. The statements of a transaction
    /// can wait for a lock here: dropped before the COMMIT, they roll back.
    async fn limited<T, E: Into<Failure>>(
        &mut self,
        work: impl Future<Output = Result<T, E>>,
        timed_out: impl Fn(&E) -> bool,
    ) -> Result<T, Failure> {
        if let Some(cause) = &self.away {
            return Err(Failure::db_cause(cause.clone()));
        }
        let begun = Instant::now();
        let result = timeout(self.left, work).await;
        let waited = begun.elapsed();
        self.left = self.left.saturating_sub(waited);
        match result {
            Ok(done) => done.map_err(|e| {
                let timed_out = timed_out(&e);
                self.failed(e.into(), waited, timed_out)
            }),
            Err(_) => Err(self.failed(Error::PoolTimedOut.into(), waited, true)),
        }
    }

    /// Wait for the real result of a COMMIT, without a limit. Dropped on the
    /// way, it could still store the session of a login that reports a
    /// failure.
    async fn finish(
        &mut self,
        commit: impl Future<Output = Result<(), Error>>,
    ) -> Result<(), Failure> {
        let begun = Instant::now();
        let result = commit.await;
        result.map_err(|e| self.failed(e.into(), begun.elapsed(), false))
    }

    /// An error that comes at once, such as a connection the server dropped,
    /// does not stop the next step.
    fn failed(&mut self, e: Failure, waited: Duration, timed_out: bool) -> Failure {
        if e.is_db() && (timed_out || waited >= Duration::from_secs(1)) {
            self.away = e.2.clone();
        }
        e
    }

    pub(super) async fn audit(
        &mut self,
        db: &Database,
        meta: &RequestInfo,
        name: &str,
        role: &str,
        action: &str,
        endpoint: &str,
    ) {
        let written = self
            .step(write_audit(db, meta, name, role, action, endpoint))
            .await;
        if let Err(e) = written {
            // 9.x also names who signed in. The name stays out of the log here:
            // at a failed login it can be a password typed in the wrong field.
            let event = match (endpoint, action, role) {
                ("/api/login", "login_failed", _) => " for failed login",
                ("/api/login", _, "master") => " for master login",
                ("/api/login", ..) => " for viewer login",
                (super::oidc::CALLBACK, "login_failed", _) => " for failed OIDC login",
                (super::oidc::CALLBACK, ..) => " for OIDC login",
                _ => "",
            };
            log::warn(format_args!(
                "Failed to write audit log{event} ({})",
                e.2.as_deref().unwrap_or("DatabaseError")
            ));
        }
    }
}

pub(super) async fn viewer(db: &Database, username: &str) -> Result<Option<Viewer>, Error> {
    on_pool!(
        db,
        pool,
        sqlx::query_as(
            "SELECT password_hash, salt, is_active, allowed_accounts, allowed_chat_refs,
         allowed_chat_ids, no_download FROM viewer_accounts WHERE username=$1"
        )
        .bind(username)
        .fetch_optional(pool)
        .await
    )
}

pub(super) async fn proxy(db: &Database, username: &str, all: bool) -> Result<Identity, Failure> {
    let mut row = viewer(db, username).await?;
    if row.is_none() {
        let refs = (!all).then_some("[]");
        // A new account claims the name, so channels left under it, by a
        // configured principal removed at a restart for one, go with the
        // insert. A concurrent login that won the insert purged them.
        on_pool!(db, pool, {
            let mut tx = pool.begin().await?;
            let created = sqlx::query("INSERT INTO viewer_accounts
                (username,password_hash,salt,allowed_chat_ids,allowed_chat_refs,created_by,is_active,no_download)
                VALUES ($1,'','proxy-auth',$2,$2,'proxy-auth',1,0) ON CONFLICT (username) DO NOTHING")
                .bind(username).bind(refs).execute(&mut *tx).await?.rows_affected();
            if created == 1 {
                ta_db::purge_channels(&mut *tx, username).await?;
            }
            tx.commit().await?;
            if created == 1 {
                log::info("Auto-created proxy-auth viewer account");
            }
        });
        // Concurrent provisioning must use the winning row's grants.
        row = viewer(db, username).await?;
    }
    let (_, _, active, accounts, refs, legacy, no_download) =
        row.ok_or_else(|| Failure::db_cause("RowNotFound"))?;
    if active != 1 {
        return Err(Failure::fixed(403, "Account disabled"));
    }
    Ok(Identity::viewer(
        username,
        (accounts, refs, legacy, no_download),
    ))
}

pub(super) async fn candidates(db: &Database) -> Result<Vec<Candidate>, Error> {
    on_pool!(
        db,
        pool,
        sqlx::query_as(
            "SELECT id,token_salt,token_hash FROM viewer_tokens
         WHERE is_revoked=0 AND (expires_at IS NULL OR expires_at >= $1)"
        )
        .bind(ta_db::Stamp(ta_clock::now().naive_utc()))
        .fetch_all(pool)
        .await
    )
}

pub(super) enum Login<'a> {
    Master(&'a str),
    Viewer {
        username: &'a str,
        hash: &'a str,
        salt: &'a str,
    },
    Oidc {
        username: &'a str,
        mapped: bool,
        all: bool,
    },
    Share(Candidate),
}

// Keep the final credential check and the grant snapshot in the same
// transaction as the session insert. No connection is held while hashing.
pub(super) async fn issue(
    db: &Database,
    key: &str,
    login: Login<'_>,
    waits: &mut Waits,
) -> Result<(Identity, f64, Vec<String>), Failure> {
    let key = ta_scope::viewer_session_id(key);
    macro_rules! insert {
        ($tx:ident, $row_lock:literal, $lock:ident) => {{
            let mut new_account = false;
            let (user, source) = match login {
                Login::Master(name) => (Identity::new(name, "master"), None),
                Login::Viewer { username, hash, salt } => {
                    let grants: Columns = sqlx::query_as(concat!(
                        "SELECT allowed_accounts,allowed_chat_refs,allowed_chat_ids,no_download
                         FROM viewer_accounts WHERE username=$1 AND password_hash=$2 AND salt=$3 AND is_active=1", $row_lock))
                        .bind(username).bind(hash).bind(salt)
                        .fetch_optional(&mut *$tx).await?.ok_or(Failure::INVALID)?;
                    (Identity::viewer(username, grants), None)
                }
                Login::Oidc { username, mapped, all } => {
                    // Check the winning row under the same lock as session creation.
                    // Only explicit mappings may attach to password or proxy accounts.
                    let refs = (!all).then_some("[]");
                    let created = sqlx::query("INSERT INTO viewer_accounts
                        (username,password_hash,salt,allowed_chat_ids,allowed_chat_refs,created_by,is_active,no_download)
                        VALUES ($1,'','proxy-auth',$2,$2,'oidc',1,0) ON CONFLICT (username) DO NOTHING")
                        .bind(username).bind(refs).execute(&mut *$tx).await?.rows_affected();
                    // A new account claims the name: no channel left under it
                    // may reach the new owner.
                    if created == 1 {
                        ta_db::purge_channels(&mut *$tx, username).await?;
                        new_account = true;
                    }
                    let row: OidcGrant =
                        sqlx::query_as(concat!("SELECT is_active,allowed_accounts,allowed_chat_refs,allowed_chat_ids,no_download
                        FROM viewer_accounts WHERE username=$1 AND ($2 OR (created_by='oidc' AND password_hash=''))", $row_lock))
                        .bind(username).bind(mapped).fetch_optional(&mut *$tx).await?.ok_or(Failure::DENIED)?;
                    let (active, accounts, refs, legacy, no_download) = row;
                    if active != 1 { return Err(Failure::fixed(403, "Account disabled")); }
                    (Identity::viewer(username, (accounts, refs, legacy, no_download)), None)
                }
                Login::Share((id, salt, hash)) => {
                    let row: Option<ShareGrant> = sqlx::query_as(
                        "UPDATE viewer_tokens SET last_used_at=$1, use_count=COALESCE(use_count,0)+1
                         WHERE id=$2 AND token_salt=$3 AND token_hash=$4 AND is_revoked=0
                         AND (expires_at IS NULL OR expires_at >= $1)
                         RETURNING label,allowed_accounts,allowed_chat_refs,allowed_chat_ids,no_download"
                    ).bind(ta_db::Stamp(ta_clock::now().naive_utc())).bind(id).bind(salt).bind(hash)
                     .fetch_optional(&mut *$tx).await?;
                    let (label, accounts, refs, legacy, no_download) = row.ok_or(Failure::TOKEN)?;
                    let mut user = Identity::viewer(
                        &ta_db::share_username(id, label.as_deref()), (accounts, refs, Some(legacy), no_download)
                    );
                    user.role = "token";
                    user.source = Some(id.into());
                    (user, Some(id))
                }
            };
            $lock!($tx, user);
            let timestamp = now();
            let restricted = user.accounts.is_some() || user.refs.is_some();
            sqlx::query("INSERT INTO viewer_sessions
                (token,username,role,allowed_chat_ids,allowed_accounts,allowed_chat_refs,
                 no_download,source_token_id,created_at,last_accessed)
                VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$9)")
                .bind(&key).bind(&user.username).bind(user.role).bind(restricted.then_some("[]"))
                .bind(&user.accounts).bind(&user.refs).bind(i32::from(user.no_download))
                .bind(source).bind(timestamp).execute(&mut *$tx).await?;
            // Keep the new session and the newest nine others, as Python
            // evicts before it creates. Clock steps or equal times cannot
            // sort the new session out. The caller ends the pruned ones in
            // its cache.
            let pruned: Vec<String> = sqlx::query_scalar("DELETE FROM viewer_sessions WHERE username=$1 AND token<>$2 AND token NOT IN
                (SELECT token FROM viewer_sessions WHERE username=$1 AND token<>$2
                 ORDER BY created_at DESC,token DESC LIMIT 9) RETURNING token")
                .bind(&user.username).bind(key).fetch_all(&mut *$tx).await?;
            Ok((user, timestamp, pruned, new_account))
        }};
    }
    // The SQLite writer already owns the lock. On Postgres serialize only
    // the same username's logins, without blocking other users' activity.
    macro_rules! sqlite_lock {
        ($tx:ident, $user:ident) => {};
    }
    macro_rules! postgres_lock {
        ($tx:ident, $user:ident) => {
            sqlx::query("SELECT pg_advisory_xact_lock(1181, hashtext($1))")
                .bind(&$user.username)
                .execute(&mut *$tx)
                .await?;
        };
    }
    let (user, timestamp, pruned, new_account) = match db {
        Database::Sqlite(pool) => {
            let mut tx = waits.step(pool.begin_with("BEGIN IMMEDIATE")).await?;
            let work = async { insert!(tx, "", sqlite_lock) };
            let stored = waits.limited(work, |_: &Failure| false).await?;
            waits.finish(tx.commit()).await?;
            stored
        }
        Database::Postgres(pool) => {
            let mut tx = waits.step(pool.begin()).await?;
            let work = async { insert!(tx, " FOR SHARE", postgres_lock) };
            let stored = waits.limited(work, |_: &Failure| false).await?;
            waits.finish(tx.commit()).await?;
            stored
        }
    };
    if new_account {
        log::info("Auto-created oidc viewer account");
    }
    Ok((user, timestamp, pruned))
}

type Stored = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i32,
    f64,
    Option<i32>,
);
/// Read a session within `wait`. PostgreSQL ends the read itself just before.
/// Dropped here instead, a read that waits for a lock would keep its connection
/// of the pool until the lock ends.
pub(super) async fn session(
    db: &Database,
    key: &str,
    cfg: &Config,
    wait: Duration,
) -> Result<(Identity, f64), Failure> {
    // The session is the grant snapshot. Expiry of a share link prevents
    // further exchanges only. Explicit revocation ends its sessions too.
    let stored_key = ta_scope::viewer_session_id(key);
    macro_rules! sql {
        ($key:literal) => {
            concat!(
                "SELECT username,role,allowed_accounts,allowed_chat_refs,allowed_chat_ids,
         no_download,created_at,source_token_id FROM viewer_sessions s WHERE token=",
                $key,
                " AND
         (role='master' OR (role='viewer' AND EXISTS
           (SELECT 1 FROM viewer_accounts a WHERE a.username=s.username AND a.is_active=1))
         OR (role='token' AND EXISTS
           (SELECT 1 FROM viewer_tokens t WHERE t.id=s.source_token_id AND t.is_revoked=0)))"
            )
        };
    }
    let row: Option<Stored> = match db {
        Database::Sqlite(pool) => {
            let read = sqlx::query_as(sql!("$1")).bind(&stored_key);
            read.fetch_optional(pool).await?
        }
        Database::Postgres(pool) => {
            // One message is one transaction and one round trip, but takes no
            // parameters. The stored key is a digest: it needs no quoting.
            let limit = wait.saturating_sub(Duration::from_millis(50)).as_millis();
            let read = format!(
                concat!("SET LOCAL statement_timeout={}; ", sql!("'{}'")),
                limit, stored_key
            );
            let read = sqlx::raw_sql(sqlx::AssertSqlSafe(read));
            let row = read.fetch_optional(pool).await?;
            row.as_ref().map(sqlx::FromRow::from_row).transpose()?
        }
    };
    let (username, role, accounts, refs, legacy, no_download, created, source) =
        row.ok_or(Failure::DENIED)?;
    let timestamp = now();
    if !created.is_finite() || created > timestamp || timestamp - created > cfg.lifetime as f64 {
        let _ = remove(db, key).await;
        return Err(Failure::fixed(401, "Session expired"));
    }
    let mut user = Identity::viewer(&username, (accounts, refs, legacy, no_download));
    user.role = match (role.as_str(), source) {
        ("master", None)
            if username == cfg.master
                || cfg
                    .oidc
                    .as_ref()
                    .is_some_and(|o| o.admins.contains(&username)) =>
        {
            "master"
        }
        ("viewer", None) => "viewer",
        ("token", Some(_)) if username.starts_with("token:") => "token",
        _ => {
            let _ = remove(db, key).await;
            return Err(Failure::DENIED);
        }
    };
    user.source = source.map(i64::from);
    Ok((user, created))
}

/// The database for session lookups. On a SQLite file it is a small pool of
/// its own that never waits for a lock another process holds: a cached
/// session answers at once and an uncached one fails with 503. Every other
/// query keeps the archive's long busy timeout, which the backup writer needs.
pub(super) fn reader(db: &Database) -> Database {
    match db {
        Database::Sqlite(pool)
            if !ta_db::sqlite_in_memory(&pool.connect_options())
                && tokio::runtime::Handle::try_current().is_ok() =>
        {
            let options = (*pool.connect_options())
                .clone()
                .busy_timeout(Duration::ZERO);
            Database::Sqlite(
                sqlx::sqlite::SqlitePoolOptions::new()
                    .max_connections(4)
                    .acquire_timeout(Duration::from_secs(5))
                    .connect_lazy_with(options),
            )
        }
        _ => db.clone(),
    }
}

/// Best-effort update of `last_accessed` through the session reader, so it
/// never waits for a lock. A failure is ignored.
pub(super) async fn touch_last_accessed(db: &Database, stored_key: &str, timestamp: f64) {
    on_pool!(db, pool, {
        let update = sqlx::query("UPDATE viewer_sessions SET last_accessed=$1 WHERE token=$2")
            .bind(timestamp)
            .bind(stored_key)
            .execute(pool);
        let _ = tokio::time::timeout(Duration::from_secs(2), update).await;
    })
}

pub(super) async fn remove(db: &Database, key: &str) -> Result<Option<(String, String)>, Error> {
    on_pool!(
        db,
        pool,
        sqlx::query_as("DELETE FROM viewer_sessions WHERE token=$1 RETURNING username,role")
            .bind(ta_scope::viewer_session_id(key))
            .fetch_optional(pool)
            .await
    )
}

/// End one session and remove its owner's push channels in one transaction.
/// On an error nothing changes, so the same cookie can retry the logout.
#[cfg(test)]
pub(super) type AfterReadHook = Box<
    dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

#[cfg(test)]
tokio::task_local! {
    /// Runs inside the next end_session or revoke_share of the task that
    /// set it, after its first read. Task-local, so a parallel test cannot
    /// take it.
    static AFTER_READ: std::cell::RefCell<Option<AfterReadHook>>;
}

/// Run `fut` with `hook` installed for the end_session and revoke_share
/// calls it makes.
#[cfg(test)]
pub(super) async fn with_after_read_hook<F: std::future::Future>(
    hook: AfterReadHook,
    fut: F,
) -> F::Output {
    AFTER_READ
        .scope(std::cell::RefCell::new(Some(hook)), fut)
        .await
}

/// Run this task's after-read hook, if a test set one.
async fn after_read() {
    #[cfg(test)]
    {
        let hook = AFTER_READ
            .try_with(|hook| hook.borrow_mut().take())
            .ok()
            .flatten();
        if let Some(hook) = hook {
            hook().await;
        }
    }
}

pub async fn end_session(db: &Database, key: &str) -> Result<Option<(String, String)>, Error> {
    // viewer_sessions stores the hashed session id, never the cookie.
    let stored = ta_scope::viewer_session_id(key);
    macro_rules! run {
        ($tx:expr) => {{
            let mut tx = $tx;
            // Lock the share link before deleting the session row so concurrent
            // token updates/deletes take locks in the same order, and so a stale
            // pre-rename session purges only the link's current name, never a
            // name now owned by another principal.
            let meta: Option<(String, Option<i32>)> =
                sqlx::query_as("SELECT role, source_token_id FROM viewer_sessions WHERE token=$1")
                    .bind(&stored)
                    .fetch_optional(&mut *tx)
                    .await?;
            after_read().await;
            let current_link = match meta {
                Some((ref role, Some(source_id))) if role == "token" => {
                    ta_db::share_link_name(&mut *tx, source_id.into()).await?
                }
                _ => None,
            };
            let row: Option<(String, String)> = sqlx::query_as(
                "DELETE FROM viewer_sessions WHERE token=$1 RETURNING username,role",
            )
            .bind(&stored)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((name, role)) = &row {
                let target = if role == "token" {
                    current_link.as_deref()
                } else {
                    Some(name.as_str())
                };
                if let Some(owner) = target {
                    ta_db::purge_channels(&mut *tx, owner).await?;
                }
            }
            tx.commit().await?;
            Ok(row)
        }};
    }
    // On SQLite, take the write lock up front so the initial SELECT cannot
    // open a deferred read snapshot whose upgrade to DELETE fails with
    // SQLITE_BUSY_SNAPSHOT under a concurrent writer.
    match db {
        Database::Sqlite(pool) => run!(pool.begin_with("BEGIN IMMEDIATE").await?),
        Database::Postgres(pool) => run!(pool.begin().await?),
    }
}

/// End every session except `keep`, and remove the push channels of every
/// owner whose session ended, including `extra` owners of sessions that only
/// live in memory. One transaction: on an error nothing changes. Returns the
/// ended sessions, and whether `keep` is still a live session: stored, or
/// `keep_in_memory` when it lives only in this process.
pub(super) async fn end_all(
    db: &Database,
    keep: Option<&str>,
    extra: Option<&str>,
    keep_in_memory: bool,
) -> Result<(Vec<(String, String)>, bool), Error> {
    let keep = keep.map(ta_scope::viewer_session_id);
    macro_rules! attempt {
        ($tx:expr) => {{
            let mut tx = $tx;
            // Lock the share links of the sessions about to end, in id order,
            // before deleting them. Token updates and deletes also lock the
            // link before its sessions, and a locked link cannot be renamed,
            // so the name purged below still belongs to that link.
            let ids: Vec<i32> = sqlx::query_scalar(
                "SELECT DISTINCT source_token_id FROM viewer_sessions
                 WHERE (CAST($1 AS TEXT) IS NULL OR token<>$1)
                   AND role='token' AND source_token_id IS NOT NULL
                 ORDER BY source_token_id",
            )
            .bind(&keep)
            .fetch_all(&mut *tx)
            .await?;
            let mut links = std::collections::HashMap::new();
            for id in ids {
                links.insert(id, ta_db::share_link_name(&mut *tx, id.into()).await?);
            }
            let ended: Vec<(String, String, String, Option<i32>)> = sqlx::query_as(
                "DELETE FROM viewer_sessions WHERE CAST($1 AS TEXT) IS NULL OR token<>$1
                 RETURNING token,username,role,source_token_id",
            )
            .bind(&keep)
            .fetch_all(&mut *tx)
            .await?;
            // A share login can commit between the scan and the DELETE. Its
            // link is not locked, and locking it now would take the link
            // after its session, the reverse order: roll back and start again.
            let unlocked = ended.iter().any(|(_, _, role, id)| {
                role == "token" && id.is_some_and(|id| !links.contains_key(&id))
            });
            if unlocked {
                tx.rollback().await?;
                None
            } else {
                // A logout can end the kept session while this runs. Then no
                // master session is kept, whatever the request asked.
                let kept = match &keep {
                    Some(id) => {
                        keep_in_memory
                            || sqlx::query_scalar::<_, bool>(
                                "SELECT EXISTS(SELECT 1 FROM viewer_sessions WHERE token=$1)",
                            )
                            .bind(id)
                            .fetch_one(&mut *tx)
                            .await?
                    }
                    None => false,
                };
                let mut owners: Vec<String> = Vec::new();
                for (_, name, role, source_id) in &ended {
                    if role == "token" {
                        if let Some(name) =
                            source_id.and_then(|id| links.get(&id).cloned().flatten())
                        {
                            owners.push(name);
                        }
                    } else {
                        owners.push(name.clone());
                    }
                }
                owners.extend(extra.map(str::to_owned));
                // Only purge legacy unnamed 9.x channels (owned by the
                // configured master) when no master session is kept.
                if !kept {
                    owners.push(String::new());
                }
                ta_db::purge_channels_many(&mut *tx, owners).await?;
                tx.commit().await?;
                let ended: Vec<(String, String)> = ended
                    .into_iter()
                    .map(|(token, name, _, _)| (token, name))
                    .collect();
                Some((ended, kept))
            }
        }};
    }
    for _ in 0..END_ALL_ATTEMPTS {
        // On SQLite, take the write lock before the scan, so no login can
        // land between the scan and the DELETE.
        let done = match db {
            Database::Sqlite(pool) => attempt!(pool.begin_with("BEGIN IMMEDIATE").await?),
            Database::Postgres(pool) => attempt!(pool.begin().await?),
        };
        if let Some(done) = done {
            return Ok(done);
        }
    }
    Err(Error::Protocol(
        "new sessions kept starting while every session was ended; try again".into(),
    ))
}

/// Each attempt fails only when a share login commits inside it.
const END_ALL_ATTEMPTS: usize = 8;

/// Remove the push channels of a session owner that has no stored session.
pub(super) async fn purge(db: &Database, name: &str) -> Result<(), Error> {
    on_pool!(db, pool, {
        let mut tx = pool.begin().await?;
        ta_db::purge_channels(&mut *tx, name).await?;
        tx.commit().await?;
    });
    Ok(())
}

pub(super) async fn sweep(db: &Database, cutoff: f64) {
    on_pool!(db, pool, {
        let swept = sqlx::query("DELETE FROM viewer_sessions WHERE created_at<$1")
            .bind(cutoff)
            .execute(pool)
            .await;
        match swept.map(|done| done.rows_affected()) {
            Ok(0) => {}
            Ok(n) => log::info(format_args!(
                "Cleaned up {n} expired sessions from database"
            )),
            Err(e) => log::warn(format_args!(
                "DB session cleanup failed: {}",
                ta_db::describe_sqlx_error(&e)
            )),
        }
    })
}

pub(super) async fn audit(
    db: &Database,
    meta: &RequestInfo,
    name: &str,
    role: &str,
    action: &str,
    endpoint: &str,
) {
    Waits::new(db)
        .audit(db, meta, name, role, action, endpoint)
        .await;
}

async fn write_audit(
    db: &Database,
    meta: &RequestInfo,
    name: &str,
    role: &str,
    action: &str,
    endpoint: &str,
) -> Result<(), Error> {
    fn clamp(value: &str, n: usize) -> String {
        value.chars().filter(|&c| c != '\0').take(n).collect()
    }
    let ip = match endpoint {
        "/api/login" | "/auth/token" | super::oidc::CALLBACK => Some(meta.ip.as_str()),
        _ => meta.peer.as_deref(),
    };
    let agent =
        matches!(endpoint, "/api/login" | super::oidc::CALLBACK).then(|| clamp(&meta.agent, 500));
    on_pool!(db, pool, {
        sqlx::query("INSERT INTO viewer_audit_log
            (username,role,action,endpoint,ip_address,user_agent,created_at) VALUES ($1,$2,$3,$4,$5,$6,$7)")
            .bind(clamp(name,255)).bind(clamp(role,20)).bind(action).bind(endpoint)
            .bind(ip.map(|s|clamp(s,45))).bind(agent).bind(ta_db::Stamp(ta_clock::now().naive_utc())).execute(pool).await?;
    });
    Ok(())
}

/// Invalidate a viewer after a grant change, disable or deletion.
pub async fn revoke_viewer(db: &Database, username: &str) -> ta_db::Result<()> {
    on_pool!(db, pool, {
        let mut tx = pool.begin().await?;
        sqlx::query("DELETE FROM viewer_sessions WHERE username=$1")
            .bind(username)
            .execute(&mut *tx)
            .await?;
        ta_db::purge_channels(&mut *tx, username).await?;
        tx.commit().await?;
    });
    Ok(())
}

/// Invalidate sessions and push channels minted by a changed or revoked share.
/// Only the link's current name is purged: an earlier rename already purged
/// the old name, which may now belong to another principal.
pub async fn revoke_share(db: &Database, source_id: i32) -> ta_db::Result<()> {
    macro_rules! run {
        ($tx:expr) => {{
            let mut tx = $tx;
            let current = ta_db::share_link_name(&mut *tx, source_id.into()).await?;
            after_read().await;
            sqlx::query("DELETE FROM viewer_sessions WHERE source_token_id=$1")
                .bind(source_id)
                .execute(&mut *tx)
                .await?;
            if let Some(name) = current {
                ta_db::purge_channels(&mut *tx, &name).await?;
            }
            tx.commit().await?;
        }};
    }
    // As in end_session: on SQLite, take the write lock before the name read,
    // so the DELETE never has to upgrade a stale read snapshot.
    match db {
        Database::Sqlite(pool) => run!(pool.begin_with("BEGIN IMMEDIATE").await?),
        Database::Postgres(pool) => run!(pool.begin().await?),
    }
    Ok(())
}

/// Convert pre-v10 viewer rows in one transaction before serving requests.
/// Older installations may add more rows after a rollback, so inspect the
/// values on every startup instead of writing a schema or completion marker.
pub async fn protect_sessions(db: &Database) -> Result<u64, Error> {
    macro_rules! convert {
        ($tx:ident) => {{
            let mut changed = 0;
            loop {
                let rows: Vec<String> = sqlx::query_scalar(
                    "SELECT token FROM viewer_sessions WHERE substr(token,1,7)<>'sha256:' ORDER BY token LIMIT 128"
                ).fetch_all(&mut *$tx).await?;
                if rows.is_empty() {break;}
                for value in rows {
                    let result = sqlx::query("UPDATE viewer_sessions SET token=$1 WHERE token=$2")
                        .bind(ta_scope::viewer_session_id(&value))
                        .bind(value)
                        .execute(&mut *$tx).await?;
                    if result.rows_affected()!=1 {return Err(Error::RowNotFound);}
                    changed+=1;
                }
            }
            $tx.commit().await?;
            Ok(changed)
        }};
    }
    match db {
        Database::Sqlite(pool) => {
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            convert!(tx)
        }
        Database::Postgres(pool) => {
            let mut tx = pool.begin().await?;
            sqlx::query("LOCK TABLE viewer_sessions IN SHARE ROW EXCLUSIVE MODE")
                .execute(&mut *tx)
                .await?;
            convert!(tx)
        }
    }
}
