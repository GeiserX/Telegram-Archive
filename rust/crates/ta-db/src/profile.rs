// SPDX-License-Identifier: GPL-3.0-or-later
//! The one statement that stores a person, for the backup, gap-fill, the live
//! listener and the import.
use crate::Stamp;
use sqlx::{PgConnection, SqliteConnection};

/// A person as one source shows them.
#[derive(Clone, Default)]
pub struct SenderProfile {
    pub first: Option<String>,
    pub last: Option<String>,
    pub username: Option<String>,
    pub phone: Option<String>,
    pub bot: bool,
    pub deleted: bool,
    /// The source can leave fields out: Telegram marked the object (`min`), the
    /// reply may be old, or an export knows only a name.
    pub partial: bool,
}

/// The open transaction of either database.
pub enum Connection<'a> {
    Sqlite(&'a mut SqliteConnection),
    Postgres(&'a mut PgConnection),
}

impl<'a> From<&'a mut SqliteConnection> for Connection<'a> {
    fn from(c: &'a mut SqliteConnection) -> Self {
        Self::Sqlite(c)
    }
}

impl<'a> From<&'a mut PgConnection> for Connection<'a> {
    fn from(c: &'a mut PgConnection) -> Self {
        Self::Postgres(c)
    }
}

// $9 says what happens to a stored field: 0 the new value replaces it, 1 it
// changes only when it is empty, 2 it stays, except for a phone that is sent.
const SAVE: &str = "INSERT INTO users(id,first_name,last_name,username,phone,is_bot,account_deleted_at,created_at,updated_at)
     VALUES($1,$2,$3,$4,$5,$6,$7,$8,$8) ON CONFLICT(id) DO UPDATE SET
     first_name=CASE WHEN $9=0 THEN NULLIF(excluded.first_name,'')
       WHEN $9=1 AND TRIM(COALESCE(users.first_name,''))='' THEN COALESCE(NULLIF(excluded.first_name,''),users.first_name)
       ELSE users.first_name END,
     last_name=CASE WHEN $9=0 THEN NULLIF(excluded.last_name,'')
       WHEN $9=1 AND TRIM(COALESCE(users.last_name,''))='' THEN COALESCE(NULLIF(excluded.last_name,''),users.last_name)
       ELSE users.last_name END,
     username=CASE WHEN $9=0 THEN NULLIF(excluded.username,'')
       WHEN $9=1 AND TRIM(COALESCE(users.username,''))='' THEN COALESCE(NULLIF(excluded.username,''),users.username)
       ELSE users.username END,
     phone=CASE WHEN $9=0 THEN NULLIF(excluded.phone,'')
       WHEN $9=2 OR TRIM(COALESCE(users.phone,''))='' THEN COALESCE(NULLIF(excluded.phone,''),users.phone)
       ELSE users.phone END,
     is_bot=CASE WHEN $9=1 AND users.is_bot=1 THEN 1 ELSE excluded.is_bot END,
     account_deleted_at=COALESCE(users.account_deleted_at,excluded.account_deleted_at),
     updated_at=excluded.updated_at";

impl SenderProfile {
    /// Add the person, or bring the stored row up to date. A full profile
    /// replaces every field, so a name or username that the person removed is
    /// cleared. A partial one only fills empty fields. As in 9.15.1, a deleted
    /// or completely unnamed one keeps the archived names, and the phone unless
    /// it carries one. All accounts share this table and no account lock covers
    /// it, so one statement decides on the row as it is.
    pub async fn save<'a>(
        &self,
        connection: impl Into<Connection<'a>>,
        id: i64,
        now: Stamp,
    ) -> sqlx::Result<()> {
        let names = [&self.first, &self.last, &self.username];
        let mode = if self.partial {
            1
        } else if self.deleted || names.iter().all(|n| n.as_deref().is_none_or(str::is_empty)) {
            2
        } else {
            0
        };
        macro_rules! save {
            ($c:expr) => {
                sqlx::query(SAVE)
                    .bind(id)
                    .bind(&self.first)
                    .bind(&self.last)
                    .bind(&self.username)
                    .bind(&self.phone)
                    .bind(i32::from(self.bot))
                    .bind(self.deleted.then_some(now))
                    .bind(now)
                    .bind(mode)
                    .execute($c)
                    .await
                    .map(|_| ())
            };
        }
        match connection.into() {
            Connection::Sqlite(c) => save!(c),
            Connection::Postgres(c) => save!(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row that an import made says "no bot" because an export cannot know.
    #[tokio::test]
    async fn a_partial_profile_can_only_add_the_bot_mark() {
        let db = crate::Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let crate::Database::Sqlite(pool) = db else {
            unreachable!()
        };
        let mut connection = pool.acquire().await.unwrap();
        let now = Stamp(chrono::NaiveDateTime::default());
        for (bot, partial, stored) in [
            (false, true, 0),
            (true, true, 1),
            (false, true, 1),
            (false, false, 0),
        ] {
            let profile = SenderProfile {
                first: Some("Test".into()),
                bot,
                partial,
                ..Default::default()
            };
            profile.save(&mut *connection, 7, now).await.unwrap();
            let row: i32 = sqlx::query_scalar("SELECT is_bot FROM users WHERE id=7")
                .fetch_one(&mut *connection)
                .await
                .unwrap();
            assert_eq!(row, stored, "{bot} {partial}");
        }
    }
}
