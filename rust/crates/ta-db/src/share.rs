//! Share links, the owner name their sessions and push channels carry, and
//! the two functions that own push channels: [push_owner] decides who owns a
//! name and [purge_channels] removes a name's channels.
//!
//! The 9.x schema stores a push channel under its owner name only. A channel
//! therefore cannot say which principal registered it, so a name may have an
//! owner only while exactly one principal can claim it, and every change that
//! ends or moves a principal removes the channels of its names in the same
//! transaction. Nothing else decides ownership or writes channels, apart from
//! the subscribe upsert, the unsubscribe and the prune of a dead endpoint.

use std::{collections::HashSet, future::Future};

use crate::Database;
use chrono::NaiveDateTime;
use sqlx::{PgConnection, SqliteConnection};

/// SQL for the owner name the `viewer_tokens` row in scope mints. It matches
/// [share_username] on SQLite and PostgreSQL, both of which count characters.
#[macro_export]
macro_rules! share_name {
    () => {
        "substr('token:' || CASE WHEN label IS NULL OR label = '' \
         THEN 'token:' || CAST(id AS TEXT) ELSE label END, 1, 255)"
    };
}

/// The owner name a share link mints: `token:` and its label, or
/// `token:token:<id>` without a label. `viewer_sessions.username` holds 255
/// characters, so a long label is cut to fit, counting characters.
pub fn share_username(id: i32, label: Option<&str>) -> String {
    let label = match label {
        Some(label) if !label.is_empty() => label.to_owned(),
        _ => format!("token:{id}"),
    };
    format!("token:{label}").chars().take(255).collect()
}

/// The principal that owns the push channels of a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claimant {
    /// A configured master, proxy admin, OIDC admin or anonymous viewer.
    Configured,
    /// An active viewer account.
    Viewer,
    /// The share link with this id.
    Share(i32),
}

/// Why a name has no owner although something claims it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Collision {
    /// More than one share link mints the name, live or not.
    SharedLabel,
    /// A viewer account or configured principal carries the name, and an
    /// expired or revoked share link still mints it.
    DeadLink,
    /// Two live principals claim the name: a viewer account, a configured
    /// principal or a live share link.
    SharedName,
}

/// Who receives the push channels stored under one name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOwner {
    /// Exactly one principal claims the name, and it is live.
    Owner(Claimant),
    /// More than one principal claims the name. Nobody receives its
    /// channels, and nobody may register one.
    Collision(Collision),
    /// Nothing live claims the name.
    Nobody,
}

/// What claims a name in the database: the share links that mint it, in any
/// state, the first of them, and whether an active viewer account has it.
#[doc(hidden)]
pub struct Claims {
    links: i64,
    first: Option<(i32, i32, Option<NaiveDateTime>)>,
    viewer: bool,
}

/// The ownership rule. Every principal that claims the name counts: each
/// share link that mints it, live, expired or revoked; an active viewer
/// account; a configured principal. Only a single claimant can own the name,
/// and only while it is live. A dead link keeps claiming its name, so its old
/// channels never pass to a viewer or configured principal created later.
fn decide(claims: &Claims, configured: bool, now: NaiveDateTime) -> PushOwner {
    let others = usize::from(claims.viewer) + usize::from(configured);
    let live = claims
        .first
        .is_some_and(|(_, revoked, expires)| revoked == 0 && expires.is_none_or(|at| at > now));
    match (claims.links, others) {
        (0, 0) => PushOwner::Nobody,
        (0, 1) if configured => PushOwner::Owner(Claimant::Configured),
        (0, 1) => PushOwner::Owner(Claimant::Viewer),
        (0, _) => PushOwner::Collision(Collision::SharedName),
        (1, 0) => match claims.first {
            Some((id, _, _)) if live => PushOwner::Owner(Claimant::Share(id)),
            _ => PushOwner::Nobody,
        },
        (1, _) if live => PushOwner::Collision(Collision::SharedName),
        (1, _) => PushOwner::Collision(Collision::DeadLink),
        _ => PushOwner::Collision(Collision::SharedLabel),
    }
}

/// A connection or open transaction on either backend. Callers pass
/// `&mut *tx`, so ownership is read and channels are removed inside the
/// caller's transaction.
pub trait PushStore: Send {
    #[doc(hidden)]
    fn claims<'a>(
        &'a mut self,
        name: &'a str,
    ) -> impl Future<Output = sqlx::Result<Claims>> + Send + 'a;

    #[doc(hidden)]
    fn purge_channels<'a>(
        &'a mut self,
        name: &'a str,
    ) -> impl Future<Output = sqlx::Result<()>> + Send + 'a;

    #[doc(hidden)]
    fn link_name(&mut self, id: i64) -> impl Future<Output = sqlx::Result<Option<String>>> + Send;

    #[doc(hidden)]
    fn lock_name<'a>(
        &'a mut self,
        name: &'a str,
    ) -> impl Future<Output = sqlx::Result<()>> + Send + 'a;
}

macro_rules! push_store {
    ($connection:ty, $lock:expr, $row_lock:literal) => {
        impl PushStore for $connection {
            fn claims<'a>(
                &'a mut self,
                name: &'a str,
            ) -> impl Future<Output = sqlx::Result<Claims>> + Send + 'a {
                async move {
                    const LINKS: &str = concat!(
                        "SELECT COUNT(*) FROM viewer_tokens WHERE ",
                        share_name!(),
                        " = $1"
                    );
                    const FIRST: &str = concat!(
                        "SELECT id, is_revoked, expires_at FROM viewer_tokens WHERE ",
                        share_name!(),
                        " = $1 ORDER BY id LIMIT 1"
                    );
                    const VIEWER: &str = "SELECT EXISTS(SELECT 1 FROM viewer_accounts \
                         WHERE username = $1 AND is_active = 1)";
                    let links: i64 = sqlx::query_scalar(LINKS)
                        .bind(name)
                        .fetch_one(&mut *self)
                        .await?;
                    let first = if links == 1 {
                        sqlx::query_as(FIRST)
                            .bind(name)
                            .fetch_optional(&mut *self)
                            .await?
                    } else {
                        None
                    };
                    let viewer: bool = sqlx::query_scalar(VIEWER)
                        .bind(name)
                        .fetch_one(&mut *self)
                        .await?;
                    Ok(Claims {
                        links,
                        first,
                        viewer,
                    })
                }
            }

            fn lock_name<'a>(
                &'a mut self,
                name: &'a str,
            ) -> impl Future<Output = sqlx::Result<()>> + Send + 'a {
                async move {
                    if let Some(sql) = $lock {
                        sqlx::query(sql).bind(name).execute(&mut *self).await?;
                    }
                    Ok(())
                }
            }

            fn purge_channels<'a>(
                &'a mut self,
                name: &'a str,
            ) -> impl Future<Output = sqlx::Result<()>> + Send + 'a {
                async move {
                    self.lock_name(name).await?;
                    // An empty name also covers the channels stored without
                    // one: both belong to the configured master.
                    let deleted = sqlx::query(
                        "DELETE FROM push_subscriptions WHERE username = $1 \
                         OR ($1 = '' AND username IS NULL)",
                    )
                    .bind(name)
                    .execute(&mut *self)
                    .await?
                    .rows_affected();
                    if deleted > 0 {
                        crate::viewer_log::info(format_args!(
                            "Deleted {deleted} push subscription(s) for a revoked principal"
                        ));
                    }
                    Ok(())
                }
            }

            fn link_name(
                &mut self,
                id: i64,
            ) -> impl Future<Output = sqlx::Result<Option<String>>> + Send {
                async move {
                    sqlx::query_scalar(concat!(
                        "SELECT ",
                        share_name!(),
                        " FROM viewer_tokens WHERE id = $1",
                        $row_lock
                    ))
                    .bind(id)
                    .fetch_optional(&mut *self)
                    .await
                }
            }
        }
    };
}

// SQLite has one writer, and a transaction that read before another
// committed cannot write after it. PostgreSQL serializes the changes of one
// name with a transaction-scoped lock instead, and locks the token row when
// reading its current name so a concurrent rename cannot slip between read
// and update or delete.
push_store!(SqliteConnection, None::<&'static str>, "");
push_store!(
    PgConnection,
    Some("SELECT pg_advisory_xact_lock(1182, hashtext($1))"),
    " FOR UPDATE"
);

/// Decide who owns the push channels stored under `name`. `configured` holds
/// the configured principals' names; this crate never reads the environment.
/// This is the only place that decides ownership: registration and delivery
/// both call it.
pub async fn push_owner<C: PushStore + ?Sized>(
    conn: &mut C,
    name: &str,
    configured: &HashSet<String>,
    now: NaiveDateTime,
) -> sqlx::Result<PushOwner> {
    let claims = conn.claims(name).await?;
    // A channel stored without an owner name predates accounts and belongs
    // to the configured master, as 9.x delivers it (`push.py:362`).
    Ok(decide(
        &claims,
        name.is_empty() || configured.contains(name),
        now,
    ))
}

/// Hold the name until the caller's transaction ends, so a registration
/// that checked [push_owner] cannot interleave with a change that removes
/// the name's channels. [purge_channels] takes the same lock.
///
/// Lock order on PostgreSQL: a purge may hold `viewer_sessions` and
/// `viewer_tokens` rows when it takes the name, so a caller that takes the
/// name first must not lock or write those rows afterwards.
pub async fn lock_name<C: PushStore + ?Sized>(conn: &mut C, name: &str) -> sqlx::Result<()> {
    conn.lock_name(name).await
}

/// Remove every push channel stored under `name`, inside the caller's
/// transaction. Every change that ends, moves or newly claims a principal
/// calls it for each name the principal or its ended sessions carried, before
/// it commits. A new claim purges too: a channel left under a name, by a
/// configured principal removed at a restart for one, must not reach the
/// next owner. So a channel exists only if it was registered after its
/// current owner took the name.
pub async fn purge_channels<C: PushStore + ?Sized>(conn: &mut C, name: &str) -> sqlx::Result<()> {
    conn.purge_channels(name).await
}

/// [purge_channels] for several names, in one fixed order. On PostgreSQL
/// each name takes a lock held to the end of the transaction, so two
/// transactions that purge overlapping names must take the locks in the
/// same order or they deadlock. Duplicates are purged once.
pub async fn purge_channels_many<C, I, S>(conn: &mut C, names: I) -> sqlx::Result<()>
where
    C: PushStore + ?Sized,
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let names: std::collections::BTreeSet<String> =
        names.into_iter().map(|n| n.as_ref().to_owned()).collect();
    for name in &names {
        conn.purge_channels(name).await?;
    }
    Ok(())
}

/// The owner name the share link `id` mints now, if the link exists.
pub async fn share_link_name<C: PushStore + ?Sized>(
    conn: &mut C,
    id: i64,
) -> sqlx::Result<Option<String>> {
    conn.link_name(id).await
}

impl Database {
    /// [push_owner] on a pooled connection, for callers outside a
    /// transaction.
    pub async fn push_owner(
        &self,
        name: &str,
        configured: &HashSet<String>,
        now: NaiveDateTime,
    ) -> sqlx::Result<PushOwner> {
        match self {
            Database::Sqlite(pool) => {
                push_owner(&mut *pool.acquire().await?, name, configured, now).await
            }
            Database::Postgres(pool) => {
                push_owner(&mut *pool.acquire().await?, name, configured, now).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINKS: &str = "INSERT INTO viewer_tokens
        (id,label,token_hash,token_salt,created_by,allowed_chat_ids,is_revoked,expires_at) VALUES
        (1,'solo','h1','s','f','[]',0,NULL), (2,'pair','h2','s','f','[]',0,NULL),
        (3,'pair','h3','s','f','[]',0,NULL), (4,'old','h4','s','f','[]',1,NULL),
        (5,NULL,'h5','s','f','[]',0,NULL), (6,'{long}','h6','s','f','[]',0,NULL),
        (7,'mixed','h7','s','f','[]',0,NULL), (8,'mixed','h8','s','f','[]',1,NULL),
        (9,'late','h9','s','f','[]',0,'2020-01-01 00:00:00'),
        (10,'gone','h10','s','f','[]',0,'2020-01-01 00:00:00'),
        (11,'gone','h11','s','f','[]',1,NULL), (12,'','h12','s','f','[]',0,NULL),
        (13,'reader','h13','s','f','[]',0,NULL), (14,'retired','h14','s','f','[]',1,NULL),
        (15,'crowd','h15','s','f','[]',1,NULL), (16,'crowd','h16','s','f','[]',0,'2020-01-01 00:00:00'),
        (17,'crowd','h17','s','f','[]',0,NULL), (18,'ops','h18','s','f','[]',0,'2020-01-01 00:00:00'),
        (19,'live-ops','h19','s','f','[]',0,NULL);
        INSERT INTO viewer_accounts (username,password_hash,salt,created_by,is_active) VALUES
        ('token:reader','h','s','f',1), ('token:retired','h','s','f',1), ('token:crowd','h','s','f',1),
        ('plain','h','s','f',1), ('off','h','s','f',0), ('token:solo','h','s','f',0),
        ('both','h','s','f',1)";

    #[tokio::test]
    async fn one_live_claimant_per_name_or_none() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.initialize_viewer().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let long = "é".repeat(300);
        sqlx::raw_sql(sqlx::AssertSqlSafe(LINKS.replace("{long}", &long)))
            .execute(pool)
            .await
            .unwrap();
        let configured: HashSet<String> = ["operator", "both", "token:ops", "token:live-ops"]
            .map(String::from)
            .into();
        let at = |s| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap();
        let now = at("2024-01-01 00:00:00");
        use super::Collision::*;
        use Claimant::*;
        use PushOwner::{Collision, Nobody, Owner};
        for (name, expected) in [
            ("token:solo", Owner(Share(1))),
            ("token:pair", Collision(SharedLabel)),
            ("token:old", Nobody),
            ("token:token:5", Owner(Share(5))),
            ("token:token:12", Owner(Share(12))),
            (&share_username(6, Some(&long)), Owner(Share(6))),
            ("token:mixed", Collision(SharedLabel)),
            ("token:late", Nobody),
            ("token:gone", Collision(SharedLabel)),
            ("token:missing", Nobody),
            // A viewer account and a live link both claim the name.
            ("token:reader", Collision(SharedName)),
            // A revoked link still claims its name against a viewer account.
            ("token:retired", Collision(DeadLink)),
            // Two dead links and one live link besides a viewer account: the
            // whole set counts, not the first two rows.
            ("token:crowd", Collision(SharedLabel)),
            ("plain", Owner(Viewer)),
            ("off", Nobody),
            ("operator", Owner(Configured)),
            ("", Owner(Configured)),
            // A viewer account and a configured principal with one name.
            ("both", Collision(SharedName)),
            // An expired link still claims its name against a configured one.
            ("token:ops", Collision(DeadLink)),
            ("token:live-ops", Collision(SharedName)),
        ] {
            assert_eq!(
                db.push_owner(name, &configured, now).await.unwrap(),
                expected,
                "{name}"
            );
        }
        // A link expires at its expiry time, as 9.x push delivery decides.
        let before = at("2019-12-31 23:59:59");
        assert_eq!(
            db.push_owner("token:late", &configured, before)
                .await
                .unwrap(),
            Owner(Share(9))
        );
        let edge = at("2020-01-01 00:00:00");
        assert_eq!(
            db.push_owner("token:late", &configured, edge)
                .await
                .unwrap(),
            Nobody
        );
        assert_eq!(share_username(6, Some(&long)).chars().count(), 255);
        assert_eq!(share_username(5, None), "token:token:5");
        assert_eq!(share_username(12, Some("")), "token:token:12");
        let mut tx = pool.begin().await.unwrap();
        assert_eq!(
            share_link_name(&mut *tx, 6).await.unwrap(),
            Some(share_username(6, Some(&long)))
        );
        assert_eq!(share_link_name(&mut *tx, 99).await.unwrap(), None);
    }
}
