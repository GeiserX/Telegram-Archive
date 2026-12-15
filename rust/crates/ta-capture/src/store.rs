// SPDX-License-Identifier: GPL-3.0-or-later
//! Account-scoped discovery, profile enrichment and gap recovery.
use crate::{dialogs::Dialog, mapping::Extra, migrations};
use ta_backup::Result;
use ta_config::Ids;
use ta_db::Database;
use ta_db::Stamp;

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

    pub async fn chat_ids(&self) -> Result<Ids> {
        let ids: Vec<i64> = with_pool!(
            self.db,
            p,
            sqlx::query_scalar("SELECT id FROM chats WHERE account_id=$1")
                .bind(self.account)
                .fetch_all(p)
                .await?
        );
        Ok(ids.into_iter().collect())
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

    pub async fn pins(&self, chat: i64) -> Result<Vec<i64>> {
        Ok(with_pool!(
            self.db,
            p,
            sqlx::query_scalar(
                "SELECT id FROM messages WHERE account_id=$1 AND chat_id=$2 AND is_pinned=1"
            )
            .bind(self.account)
            .bind(chat)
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
        with_pool!(self.db, p, {
            let mut tx = p.begin().await?;
            if private {
                sqlx::query("INSERT INTO users(id,first_name,last_name,username,phone,is_bot,account_deleted_at)
                    VALUES($1,NULLIF($2,''),$3,$4,$5,$6,$7)
                    ON CONFLICT(id) DO UPDATE SET
                    first_name=COALESCE(CASE WHEN $8=1 THEN users.first_name END,excluded.first_name,users.first_name),
                    last_name=COALESCE(CASE WHEN $8=1 THEN users.last_name END,excluded.last_name,users.last_name),
                    username=COALESCE(CASE WHEN $8=1 THEN users.username END,excluded.username,users.username),
                    phone=COALESCE(CASE WHEN $8=1 THEN users.phone END,excluded.phone,users.phone),
                    is_bot=excluded.is_bot,account_deleted_at=COALESCE(users.account_deleted_at,excluded.account_deleted_at),
                    updated_at=CURRENT_TIMESTAMP")
                    .bind(chat).bind(&d.name).bind(&d.last).bind(&d.username).bind(&d.phone)
                    .bind(i32::from(d.kind.is_bot)).bind(deleted.map(Stamp)).bind(i32::from(preserve)).execute(&mut *tx).await?;
            }
            sqlx::query(
                "UPDATE chats SET
                username=CASE WHEN $3=1 THEN username ELSE $4 END,
                last_name=CASE WHEN $3=1 THEN last_name ELSE $5 END,
                phone=CASE WHEN $3=1 THEN phone ELSE $6 END,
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
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        });
        Ok(())
    }

    pub async fn enrich(&self, chat: i64, rows: &[Extra]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        with_pool!(self.db, p, {
            let mut tx = p.begin().await?;
            for r in rows {
                if r.top.is_some() || r.quote.is_some() || r.hidden {
                    sqlx::query(
                        "UPDATE messages SET reply_to_top_id=COALESCE(reply_to_top_id,$4),
                         reply_to_text=COALESCE(reply_to_text,$5),
                         edit_hide=CASE WHEN $6=1 THEN 1 ELSE edit_hide END
                         WHERE account_id=$1 AND chat_id=$2 AND id=$3",
                    )
                    .bind(self.account)
                    .bind(chat)
                    .bind(r.id)
                    .bind(r.top)
                    .bind(&r.quote)
                    .bind(i32::from(r.hidden))
                    .execute(&mut *tx)
                    .await?;
                }
                if let Some((kind, file)) = r.media {
                    sqlx::query(
                        "UPDATE media SET type=$4 WHERE account_id=$1 AND chat_id=$2 AND message_id=$3
                         AND telegram_file_id=$5 AND type='document' AND id=$6"
                    ).bind(self.account).bind(chat).bind(r.id).bind(kind).bind(file.to_string())
                     .bind(format!("{chat}_{}_document",r.id)).execute(&mut *tx).await?;
                }
            }
            tx.commit().await?;
        });
        Ok(())
    }
}
