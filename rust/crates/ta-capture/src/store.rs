// SPDX-License-Identifier: GPL-3.0-or-later
//! Account-scoped discovery, profile enrichment and gap recovery.
use crate::{dialogs::Dialog, migrations};
use ta_backup::Result;
use ta_config::Ids;
use ta_db::{Database, SenderProfile, Stamp};

pub(crate) struct Store {
    pub db: Database,
    pub account: i32,
}

macro_rules! with_pool {
    ($db:expr, $pool:ident, $body:expr) => {
        match &$db {
            Database::Sqlite($pool) => $body,
            Database::Postgres($pool) => $body,
        }
    };
}

impl Store {
    fn followed_key(&self) -> String {
        if self.account == 1 {
            "followed_migrations".into()
        } else {
            format!("followed_migrations_account_{}", self.account)
        }
    }

    pub async fn followed(&self, enabled: bool) -> Result<Ids> {
        if !enabled {
            return Ok(Ids::new());
        }
        let raw: Option<String> = with_pool!(
            self.db,
            p,
            sqlx::query_scalar::<_, Option<String>>("SELECT value FROM metadata WHERE key=$1")
                .bind(self.followed_key())
                .fetch_optional(p)
                .await?
                .flatten()
        );
        Ok(raw
            .as_deref()
            .map(migrations::parse_followed)
            .unwrap_or_default())
    }

    pub async fn save_followed(&self, ids: &Ids) -> Result<()> {
        // Re-read under the row write lock. A failed initial read or an
        // intervening adoption must not silently replace other decisions.
        with_pool!(self.db, p, {
            let mut tx = p.begin().await?;
            let key = self.followed_key();
            let previous: Option<String> = sqlx::query_scalar(
                "INSERT INTO metadata(key,value) VALUES($1,'[]')
                 ON CONFLICT(key) DO UPDATE SET value=metadata.value RETURNING value",
            )
            .bind(&key)
            .fetch_one(&mut *tx)
            .await?;
            let mut merged = previous
                .as_deref()
                .map(migrations::parse_followed)
                .unwrap_or_default();
            merged.extend(ids);
            sqlx::query("UPDATE metadata SET value=$1 WHERE key=$2")
                .bind(serde_json::json!(merged).to_string())
                .bind(key)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        });
        Ok(())
    }

    pub async fn migration_markers(&self) -> Result<Vec<(i64, i64)>> {
        let rows: Vec<(i64, String)> = with_pool!(
            self.db,
            p,
            sqlx::query_as(
                r#"SELECT chat_id,raw_data FROM messages
                WHERE account_id=$1 AND chat_id<0 AND chat_id>-1000000000000
                  AND raw_data LIKE '%"chat_migrate_to"%'
                ORDER BY chat_id,id"#
            )
            .bind(self.account)
            .fetch_all(p)
            .await?
        );
        Ok(rows
            .into_iter()
            .filter_map(|(old, raw)| migrations::marker(old, &raw))
            .collect())
    }

    pub async fn chat_kinds(&self) -> Result<Vec<(i64, String)>> {
        Ok(with_pool!(
            self.db,
            p,
            sqlx::query_as("SELECT id, type FROM chats WHERE account_id=$1")
                .bind(self.account)
                .fetch_all(p)
                .await?
        ))
    }

    #[cfg(test)]
    pub async fn chat_ids(&self) -> Result<Ids> {
        Ok(self
            .chat_kinds()
            .await?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }

    pub async fn chats(&self) -> Result<Vec<(i64, String, i32, i32)>> {
        Ok(with_pool!(
            self.db,
            p,
            sqlx::query_as(
                "SELECT c.id,c.type,c.is_archived,COALESCE(u.is_bot,0) FROM chats c
             LEFT JOIN users u ON u.id=c.id WHERE c.account_id=$1 ORDER BY c.id"
            )
            .bind(self.account)
            .fetch_all(p)
            .await?
        ))
    }

    pub async fn describe(
        &self,
        chat: i64,
        d: &Dialog,
        details: Option<(Option<String>, Option<i32>)>,
    ) -> Result<()> {
        let private = d.category() == "private";
        let known = details.is_some();
        let (description, count) = details.unwrap_or_default();
        let deleted = d.deleted.then(|| ta_clock::now().naive_utc());
        let preserve = private
            && (d.deleted
                || (d.name.is_empty()
                    && [&d.last, &d.username, &d.phone]
                        .iter()
                        .all(|v| v.as_deref().is_none_or(str::is_empty))));
        // A partial user only fills an empty field.
        let partial = private && d.partial && !preserve;
        with_pool!(self.db, p, {
            let mut tx = p.begin().await?;
            sqlx::query(
                "UPDATE chats SET
                username=CASE WHEN $3=1 OR ($12=1 AND username<>'') THEN username ELSE $4 END,
                last_name=CASE WHEN $3=1 OR ($12=1 AND last_name<>'') THEN last_name ELSE $5 END,
                phone=CASE WHEN $3=1 OR ($12=1 AND phone<>'') THEN phone ELSE $6 END,
                first_name=CASE WHEN $12=1 AND COALESCE(first_name,'')='' THEN $13 ELSE first_name END,
                account_deleted_at=COALESCE(account_deleted_at,$7),
                participants_count=COALESCE($8,participants_count),is_archived=$9,
                description=CASE WHEN $10=1 THEN $11 ELSE description END
                WHERE account_id=$1 AND id=$2",
            )
            .bind(self.account)
            .bind(chat)
            .bind(i32::from(!private || preserve))
            .bind(&d.username)
            .bind(&d.last)
            .bind(&d.phone)
            .bind(deleted.map(Stamp))
            .bind(count)
            .bind(i32::from(d.archived))
            .bind(i32::from(known))
            .bind(&description)
            .bind(i32::from(partial))
            .bind(&d.name)
            .execute(&mut *tx)
            .await?;
            // A deleted account sends no more messages, so no sender write
            // will record the deletion. As in 9.x, the dialog records it on
            // the users row, keeps the archived names, and keeps the phone
            // unless the dialog carries one. Other profiles come from senders.
            if private && d.deleted {
                let profile = SenderProfile {
                    first: Some(d.name.clone()).filter(|n| !n.is_empty()),
                    last: d.last.clone(),
                    username: d.username.clone(),
                    phone: d.phone.clone(),
                    bot: d.kind.is_bot,
                    deleted: true,
                    partial: d.partial,
                };
                let now = Stamp(ta_clock::now().naive_utc());
                profile.save(&mut *tx, chat, now).await?;
            }
            tx.commit().await?;
        });
        Ok(())
    }
}
