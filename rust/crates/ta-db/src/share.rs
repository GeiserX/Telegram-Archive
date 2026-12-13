//! Share links and the owner name their sessions and push channels carry.
//!
//! Every link with the same label mints the same owner name, and a push
//! channel records only that name, as in 9.x. A channel can therefore be
//! attributed to a link only when exactly one link mints its name, and to a
//! viewer account only when no live link mints the account's name.

use crate::Database;
use chrono::NaiveDateTime;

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

/// Who may receive the push channels stored under one owner name. The 044
/// schema records only that name, so the name alone decides. Every caller
/// that registers, delivers or prunes a channel uses [Database::push_owner].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOwner {
    /// An active viewer account, and no live share link mints the name.
    Viewer,
    /// Exactly one share link mints the name, counting revoked and expired
    /// links, it is unrevoked, its expiry time is still ahead, and no active
    /// viewer account carries the name.
    Share(i32),
    /// More than one share link mints the name. No channel with this name
    /// can be attributed to one link, so none is live.
    Ambiguous,
    /// An active viewer account and a live share link both claim the name.
    Collision,
    /// No active account and no live share link own the name.
    Dead,
}

impl Database {
    /// Resolve the owner of the push channels stored under `name`. Only
    /// [PushOwner::Viewer] and [PushOwner::Share] are live: anything else
    /// fails closed. Configured master and proxy names are the caller's.
    pub async fn push_owner(&self, name: &str, now: NaiveDateTime) -> sqlx::Result<PushOwner> {
        const LINKS: &str = concat!(
            "SELECT id, is_revoked, expires_at FROM viewer_tokens WHERE ",
            share_name!(),
            " = $1 ORDER BY id LIMIT 2"
        );
        const VIEWER: &str =
            "SELECT EXISTS(SELECT 1 FROM viewer_accounts WHERE username = $1 AND is_active = 1)";
        type Link = (i32, i32, Option<NaiveDateTime>);
        let (links, viewer): (Vec<Link>, bool) = match self {
            Database::Sqlite(pool) => (
                sqlx::query_as(LINKS).bind(name).fetch_all(pool).await?,
                sqlx::query_scalar(VIEWER)
                    .bind(name)
                    .fetch_one(pool)
                    .await?,
            ),
            Database::Postgres(pool) => (
                sqlx::query_as(LINKS).bind(name).fetch_all(pool).await?,
                sqlx::query_scalar(VIEWER)
                    .bind(name)
                    .fetch_one(pool)
                    .await?,
            ),
        };
        let live =
            |(_, revoked, expires): &Link| *revoked == 0 && expires.is_none_or(|at| at > now);
        Ok(match (viewer, links.as_slice()) {
            (true, links) if links.iter().any(live) => PushOwner::Collision,
            (true, _) => PushOwner::Viewer,
            (false, [link]) if live(link) => PushOwner::Share(link.0),
            (false, [_, _]) => PushOwner::Ambiguous,
            (false, _) => PushOwner::Dead,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_live_owner_per_name_or_none() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.initialize_viewer().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let long = "é".repeat(300);
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO viewer_tokens
                (id,label,token_hash,token_salt,created_by,allowed_chat_ids,is_revoked,expires_at) VALUES
                (1,'solo','h1','s','f','[]',0,NULL), (2,'pair','h2','s','f','[]',0,NULL),
                (3,'pair','h3','s','f','[]',0,NULL), (4,'old','h4','s','f','[]',1,NULL),
                (5,NULL,'h5','s','f','[]',0,NULL), (6,'{long}','h6','s','f','[]',0,NULL),
                (7,'mixed','h7','s','f','[]',0,NULL), (8,'mixed','h8','s','f','[]',1,NULL),
                (9,'late','h9','s','f','[]',0,'2020-01-01 00:00:00'),
                (10,'gone','h10','s','f','[]',0,'2020-01-01 00:00:00'),
                (11,'gone','h11','s','f','[]',1,NULL), (12,'','h12','s','f','[]',0,NULL),
                (13,'reader','h13','s','f','[]',0,NULL), (14,'retired','h14','s','f','[]',1,NULL);
            INSERT INTO viewer_accounts (username,password_hash,salt,created_by,is_active) VALUES
                ('token:reader','h','s','f',1), ('token:retired','h','s','f',1),
                ('plain','h','s','f',1), ('off','h','s','f',0), ('token:solo','h','s','f',0)"
        )))
        .execute(pool)
        .await
        .unwrap();
        let at = |s| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap();
        let now = at("2024-01-01 00:00:00");
        for (name, expected) in [
            ("token:solo", PushOwner::Share(1)),
            ("token:pair", PushOwner::Ambiguous),
            ("token:old", PushOwner::Dead),
            ("token:token:5", PushOwner::Share(5)),
            ("token:token:12", PushOwner::Share(12)),
            (&share_username(6, Some(&long)), PushOwner::Share(6)),
            ("token:mixed", PushOwner::Ambiguous),
            ("token:late", PushOwner::Dead),
            ("token:gone", PushOwner::Ambiguous),
            ("token:missing", PushOwner::Dead),
            ("token:reader", PushOwner::Collision),
            ("token:retired", PushOwner::Viewer),
            ("plain", PushOwner::Viewer),
            ("off", PushOwner::Dead),
            ("operator", PushOwner::Dead),
        ] {
            assert_eq!(db.push_owner(name, now).await.unwrap(), expected, "{name}");
        }
        // A link expires at its expiry time, as 9.x push delivery decides.
        let before = at("2019-12-31 23:59:59");
        assert_eq!(
            db.push_owner("token:late", before).await.unwrap(),
            PushOwner::Share(9)
        );
        let edge = at("2020-01-01 00:00:00");
        assert_eq!(
            db.push_owner("token:late", edge).await.unwrap(),
            PushOwner::Dead
        );
        assert_eq!(share_username(6, Some(&long)).chars().count(), 255);
        assert_eq!(share_username(5, None), "token:token:5");
        assert_eq!(share_username(12, Some("")), "token:token:12");
    }
}
