//! The same parameterized SQL runs on both engines. Time comparisons for
//! SQLite use the archive's UTC, space-separated datetime representation.
use super::{Config, Failure, Identity, RequestInfo, now};

use sqlx::Error;
use ta_db::Database;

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
        });
        // Concurrent provisioning must use the winning row's grants.
        row = viewer(db, username).await?;
    }
    let (_, _, active, accounts, refs, legacy, no_download) = row.ok_or(Failure::DB)?;
    if active != 1 {
        return Err(Failure(403, "Account disabled"));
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
pub(super) async fn issue(db: &Database, key: &str, login: Login<'_>) -> Result<Identity, Failure> {
    let key = ta_scope::viewer_session_id(key);
    macro_rules! insert {
        ($tx:ident, $row_lock:literal, $lock:ident) => {{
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
                    }
                    let row: OidcGrant =
                        sqlx::query_as(concat!("SELECT is_active,allowed_accounts,allowed_chat_refs,allowed_chat_ids,no_download
                        FROM viewer_accounts WHERE username=$1 AND ($2 OR (created_by='oidc' AND password_hash=''))", $row_lock))
                        .bind(username).bind(mapped).fetch_optional(&mut *$tx).await?.ok_or(Failure::DENIED)?;
                    let (active, accounts, refs, legacy, no_download) = row;
                    if active != 1 { return Err(Failure(403, "Account disabled")); }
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
            // sort the new session out.
            sqlx::query("DELETE FROM viewer_sessions WHERE username=$1 AND token<>$2 AND token NOT IN
                (SELECT token FROM viewer_sessions WHERE username=$1 AND token<>$2
                 ORDER BY created_at DESC,token DESC LIMIT 9)")
                .bind(&user.username).bind(key).execute(&mut *$tx).await?;
            $tx.commit().await?;
            Ok(user)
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
    match db {
        Database::Sqlite(pool) => {
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            insert!(tx, "", sqlite_lock)
        }
        Database::Postgres(pool) => {
            let mut tx = pool.begin().await?;
            insert!(tx, " FOR SHARE", postgres_lock)
        }
    }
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
pub(super) async fn session(
    db: &Database,
    key: &str,
    cfg: &Config,
    touch: bool,
) -> Result<Identity, Failure> {
    // The session is the grant snapshot. Expiry of a share link prevents
    // further exchanges only. Explicit revocation ends its sessions too.
    let stored_key = ta_scope::viewer_session_id(key);
    let row: Option<Stored> = on_pool!(
        db,
        pool,
        sqlx::query_as(
            "SELECT username,role,allowed_accounts,allowed_chat_refs,allowed_chat_ids,
         no_download,created_at,source_token_id FROM viewer_sessions s WHERE token=$1 AND
         (role='master' OR (role='viewer' AND EXISTS
           (SELECT 1 FROM viewer_accounts a WHERE a.username=s.username AND a.is_active=1))
         OR (role='token' AND EXISTS
           (SELECT 1 FROM viewer_tokens t WHERE t.id=s.source_token_id AND t.is_revoked=0)))"
        )
        .bind(&stored_key)
        .fetch_optional(pool)
        .await
    )?;
    let (username, role, accounts, refs, legacy, no_download, created, source) =
        row.ok_or(Failure::DENIED)?;
    let timestamp = now();
    if !created.is_finite() || created > timestamp || timestamp - created > cfg.lifetime as f64 {
        let _ = remove(db, key).await;
        return Err(Failure(401, "Session expired"));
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
    if touch {
        let changed = on_pool!(
            db,
            pool,
            sqlx::query("UPDATE viewer_sessions SET last_accessed=$1 WHERE token=$2")
                .bind(timestamp)
                .bind(&stored_key)
                .execute(pool)
                .await?
                .rows_affected()
        );
        if changed == 0 {
            return Err(Failure::DENIED);
        }
    }
    Ok(user)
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
pub async fn end_session(db: &Database, key: &str) -> Result<Option<(String, String)>, Error> {
    on_pool!(db, pool, {
        let mut tx = pool.begin().await?;
        let row: Option<(String, String)> =
            sqlx::query_as("DELETE FROM viewer_sessions WHERE token=$1 RETURNING username,role")
                .bind(ta_scope::viewer_session_id(key))
                .fetch_optional(&mut *tx)
                .await?;
        if let Some((name, _)) = &row {
            ta_db::purge_channels(&mut *tx, name).await?;
        }
        tx.commit().await?;
        Ok(row)
    })
}

/// End every session except `keep`, and remove the push channels of every
/// owner whose session ended, including `extra` owners of sessions that only
/// live in memory. One transaction: on an error nothing changes.
pub(super) async fn end_all(
    db: &Database,
    keep: Option<&str>,
    extra: Option<&str>,
) -> Result<Vec<(String, String)>, Error> {
    on_pool!(db, pool, {
        let mut tx = pool.begin().await?;
        let ended: Vec<(String, String)> = sqlx::query_as(
            "DELETE FROM viewer_sessions WHERE CAST($1 AS TEXT) IS NULL OR token<>$1 RETURNING token,username",
        )
        .bind(keep.map(ta_scope::viewer_session_id))
        .fetch_all(&mut *tx)
        .await?;
        // Every session ends, the configured master's too, so the channels
        // stored without a name (theirs, as in 9.x) go as well.
        let owners = ended
            .iter()
            .map(|(_, name)| name.as_str())
            .chain(extra)
            .chain([""]);
        ta_db::purge_channels_many(&mut *tx, owners).await?;
        tx.commit().await?;
        Ok(ended)
    })
}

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
        let _ = sqlx::query("DELETE FROM viewer_sessions WHERE created_at<$1")
            .bind(cutoff)
            .execute(pool)
            .await;
    })
}

pub(super) async fn normalize(db: &Database, ids: &[i64]) -> Result<Vec<i64>, Error> {
    let mut normalized = ids.to_vec();
    for id in &mut normalized {
        if *id > 0
            && let Some(marked) = (-1_000_000_000_000i64).checked_sub(*id)
        {
            let replace:bool=on_pool!(db,pool,sqlx::query_scalar(
                "SELECT NOT EXISTS(SELECT 1 FROM chats WHERE id=$1) AND EXISTS(SELECT 1 FROM chats WHERE id=$2)"
            ).bind(*id).bind(marked).fetch_one(pool).await)?;
            if replace {
                *id = marked
            }
        }
    }
    Ok(normalized)
}

pub(super) async fn audit(
    db: &Database,
    meta: &RequestInfo,
    name: &str,
    role: &str,
    action: &str,
    endpoint: &str,
) {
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
        let _=sqlx::query("INSERT INTO viewer_audit_log
            (username,role,action,endpoint,ip_address,user_agent,created_at) VALUES ($1,$2,$3,$4,$5,$6,$7)")
            .bind(clamp(name,255)).bind(clamp(role,20)).bind(action).bind(endpoint)
            .bind(ip.map(|s|clamp(s,45))).bind(agent).bind(ta_db::Stamp(ta_clock::now().naive_utc())).execute(pool).await;
    })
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
/// A channel records only its owner name, and every link with the same label
/// mints that name, so every channel with the link's name goes, the siblings'
/// too, with the channels of the ended sessions' names.
pub async fn revoke_share(db: &Database, source_id: i32) -> ta_db::Result<()> {
    on_pool!(db, pool, {
        let mut tx = pool.begin().await?;
        // Ended sessions may carry a name from before a rename.
        let mut owners: Vec<String> = sqlx::query_scalar(
            "DELETE FROM viewer_sessions WHERE source_token_id=$1 RETURNING username",
        )
        .bind(source_id)
        .fetch_all(&mut *tx)
        .await?;
        owners.extend(ta_db::share_link_name(&mut *tx, source_id.into()).await?);
        ta_db::purge_channels_many(&mut *tx, owners).await?;
        tx.commit().await?;
    });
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
