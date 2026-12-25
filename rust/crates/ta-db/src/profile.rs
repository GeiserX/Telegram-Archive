// SPDX-License-Identifier: GPL-3.0-or-later
//! The one statement that stores a person, for the backup, gap-fill, the live
//! listener and the import.
use crate::{Stamp, clean};
use sqlx::{Database, Encode, Executor, IntoArguments, Type};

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

/// SQL for a stored name or phone that a partial object may only fill, given the
/// column and the new value. Blank is what the import calls blank: nothing but
/// Unicode white space.
#[macro_export]
#[rustfmt::skip]
macro_rules! fill {
    ($stored:literal, $new:literal) => {
        concat!("CASE WHEN TRIM(COALESCE(", $stored, ",''),
            '\t\n\u{b}\u{c}\r \u{85}\u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}')='' THEN COALESCE(NULLIF(", $new, ",''),", $stored, ") ELSE ", $stored, " END")
    };
}

/// SQL for a stored field, given the column, the new value, the parameter with the
/// mode from [`SenderProfile::stored`] and what mode 2 leaves. Import [`fill`] too.
#[macro_export]
#[rustfmt::skip]
macro_rules! update {
    ($stored:literal, $new:literal, $mode:literal, $kept:expr) => {
        concat!("CASE ", $mode, " WHEN 0 THEN NULLIF(", $new, ",'') WHEN 1 THEN ", fill!($stored, $new), " ELSE ", $kept, " END")
    };
}

const SAVE: &str = concat!(
    "INSERT INTO users(id,first_name,last_name,username,phone,is_bot,account_deleted_at,created_at,updated_at)
     VALUES($1,$2,$3,$4,$5,$6,$7,$8,$8) ON CONFLICT(id) DO UPDATE SET
     first_name=", update!("users.first_name", "$2", "$9", "users.first_name"), ",
     last_name=", update!("users.last_name", "$3", "$9", "users.last_name"), ",
     username=", update!("users.username", "$4", "$9", "users.username"), ",
     phone=", update!("users.phone", "$5", "$9", "COALESCE(NULLIF($5,''),users.phone)"), ",
     is_bot=CASE WHEN $9=1 AND users.is_bot=1 THEN 1 ELSE excluded.is_bot END,
     account_deleted_at=COALESCE(users.account_deleted_at,excluded.account_deleted_at),
     updated_at=excluded.updated_at"
);

impl SenderProfile {
    /// The first name, last name, username and phone to store, cleaned when `pg` is
    /// true, and what happens to a stored field. 0: the new value replaces it, so a name or username that the person
    /// removed is cleared. 1, for a partial profile: it changes only when it is
    /// blank. 2, as in 9.15.1 for a deleted or completely unnamed one: it stays,
    /// except for a phone that is sent. A deleted account brings no name.
    pub fn stored(&self, pg: bool) -> ([Option<String>; 4], i32) {
        let names =
            [&self.first, &self.last, &self.username].map(|n| n.clone().filter(|_| !self.deleted));
        let unnamed = names.iter().all(|n| n.as_deref().is_none_or(str::is_empty));
        let mode = if self.partial {
            1
        } else {
            2 * i32::from(unnamed)
        };
        let [first, last, username] = names;
        let mut fields = [first, last, username, self.phone.clone()];
        for (field, limit) in fields.iter_mut().zip([255, 255, 255, 50]) {
            field.iter_mut().for_each(|s| clean::fix(pg, s, limit));
        }
        (fields, mode)
    }

    /// Add the person, or bring the stored row up to date. All accounts share this
    /// table and no account lock covers it, so one statement decides on the row as
    /// it is.
    pub async fn save<'c, DB: Database>(
        &self,
        connection: impl Executor<'c, Database = DB>,
        id: i64,
        now: Stamp,
    ) -> sqlx::Result<()>
    where
        DB::Arguments: IntoArguments<DB>,
        for<'q> i64: Encode<'q, DB> + Type<DB>,
        for<'q> i32: Encode<'q, DB> + Type<DB>,
        for<'q> Stamp: Encode<'q, DB> + Type<DB>,
        for<'q> Option<Stamp>: Encode<'q, DB>,
        for<'q> Option<String>: Encode<'q, DB>,
        String: Type<DB>,
    {
        let ([first, last, username, phone], mode) = self.stored(DB::NAME == "PostgreSQL");
        sqlx::query(SAVE)
            .bind(id)
            .bind(first)
            .bind(last)
            .bind(username)
            .bind(phone)
            .bind(i32::from(self.bot))
            .bind(self.deleted.then_some(now))
            .bind(now)
            .bind(mode)
            .execute(connection)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_means_what_the_import_calls_blank() {
        let spaces: String = ('\0'..=char::MAX).filter(|c| c.is_whitespace()).collect();
        assert!(fill!("a", "b").contains(&format!("'{spaces}'")));
    }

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
