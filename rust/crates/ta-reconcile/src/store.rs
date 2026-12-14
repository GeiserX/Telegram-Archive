// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Changes, Time, now, wire};
use sqlx::{Encode, Postgres, Sqlite, Transaction, Type, encode::IsNull, error::BoxDynError};
use std::collections::{BTreeMap, BTreeSet};
use ta_backup::{Error, Result};
use ta_config::DeletionMode;
use ta_db::Database;
use ta_telegram::tl::enums as e;

/// SQLAlchemy's SQLite DATETIME codec always includes six fractional digits.
/// Keep native timestamp binds on PostgreSQL.
struct Stamp(Time);
impl<DB: sqlx::Database> Type<DB> for Stamp
where
    Time: Type<DB>,
{
    fn type_info() -> DB::TypeInfo {
        <Time as Type<DB>>::type_info()
    }
}
impl Encode<'_, Sqlite> for Stamp {
    fn encode_by_ref(
        &self,
        buf: &mut sqlx::sqlite::SqliteArgumentsBuffer,
    ) -> std::result::Result<IsNull, BoxDynError> {
        Encode::<Sqlite>::encode(self.0.format("%F %T%.6f").to_string(), buf)
    }
}
impl Encode<'_, Postgres> for Stamp {
    fn encode_by_ref(
        &self,
        buf: &mut sqlx::postgres::PgArgumentBuffer,
    ) -> std::result::Result<IsNull, BoxDynError> {
        Encode::<Postgres>::encode(self.0, buf)
    }
}

pub(super) enum Tx {
    Lite(Transaction<'static, Sqlite>),
    Pg(Transaction<'static, Postgres>),
}

// Both drivers accept numbered $n parameters. Dispatch only at the SQLx
// boundary, so the transaction logic and SQL stay shared.
macro_rules! run {
    ($tx:expr,$sql:literal $(,$arg:expr)* $(,)?) => {{
        match &mut *$tx {
            Tx::Lite(c)=>sqlx::query($sql)$(.bind($arg))*.execute(&mut **c).await?.rows_affected(),
            Tx::Pg(c)=>sqlx::query($sql)$(.bind($arg))*.execute(&mut **c).await?.rows_affected(),
        }
    }};
}
macro_rules! rows {
    ($tx:expr,$how:ident,$sql:literal $(,$arg:expr)* $(,)?) => {{
        match &mut *$tx {
            Tx::Lite(c)=>sqlx::query_as($sql)$(.bind($arg))*.$how(&mut **c).await?,
            Tx::Pg(c)=>sqlx::query_as($sql)$(.bind($arg))*.$how(&mut **c).await?,
        }
    }};
}

macro_rules! read {
    ($db:expr,$how:ident,$sql:literal $(,$arg:expr)* $(,)?) => {{
        match $db {
            Database::Sqlite(p)=>sqlx::query_as($sql)$(.bind($arg))*.$how(p).await?,
            Database::Postgres(p)=>sqlx::query_as($sql)$(.bind($arg))*.$how(p).await?,
        }
    }};
}

mod edits;
mod reactions;

pub(crate) struct Store<'a> {
    db: &'a Database,
    pub account: i32,
    owner: i64,
}

#[derive(Clone, Copy)]
struct Key {
    account: i32,
    chat: i64,
    id: i64,
}

impl<'a> Store<'a> {
    pub async fn new(db: &'a Database, account: i32, owner: i64) -> Result<Self> {
        let row: Option<(i32,)> = read!(
            db,
            fetch_optional,
            "SELECT id FROM accounts WHERE id=$1 AND telegram_user_id=$2",
            account,
            owner
        );
        if row.is_none() || owner <= 0 {
            return Err(Error::Invalid);
        }
        Ok(Self { db, account, owner })
    }

    async fn writer(&self) -> Result<Tx> {
        let mut tx = match self.db {
            Database::Sqlite(p) => Tx::Lite(p.begin_with("BEGIN IMMEDIATE").await?),
            Database::Postgres(p) => Tx::Pg(p.begin().await?),
        };
        if let Tx::Pg(t) = &mut tx {
            sqlx::query("SELECT id FROM accounts WHERE id=$1 AND telegram_user_id=$2 FOR UPDATE")
                .bind(self.account)
                .bind(self.owner)
                .fetch_one(&mut **t)
                .await?;
        } else {
            let _: (i32,) = rows!(
                &mut tx,
                fetch_one,
                "SELECT id FROM accounts WHERE id=$1 AND telegram_user_id=$2",
                self.account,
                self.owner
            );
        }
        Ok(tx)
    }

    pub async fn meta(&self, key: &str) -> Result<Option<String>> {
        let row: Option<(String,)> = read!(
            self.db,
            fetch_optional,
            "SELECT value FROM metadata WHERE key=$1 AND value IS NOT NULL",
            key
        );
        Ok(row.map(|r| r.0))
    }

    pub async fn save_meta(&self, key: &str, value: String) -> Result<()> {
        let mut tx = self.writer().await?;
        run!(
            &mut tx,
            "INSERT INTO metadata(key,value) VALUES($1,$2)
            ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            key,
            value
        );
        tx.commit().await
    }

    pub async fn ids(
        &self,
        chat: i64,
        since: Option<Time>,
        before: Option<Time>,
        below: Option<i32>,
        limit: i64,
        include_deleted: bool,
    ) -> Result<Vec<i32>> {
        let rows: Vec<(i64,)> = read!(
            self.db,
            fetch_all,
            "SELECT id FROM messages WHERE account_id=$1 AND chat_id=$2
             AND id>0 AND id<=2147483647 AND ($3=1 OR is_deleted=0)
             AND (CAST($4 AS TIMESTAMP) IS NULL OR date >= $4)
             AND (CAST($5 AS TIMESTAMP) IS NULL OR date < $5)
             AND id < $6
             ORDER BY id DESC LIMIT $7",
            self.account,
            chat,
            i32::from(include_deleted),
            since.map(Stamp),
            before.map(Stamp),
            below.map(i64::from).unwrap_or(i64::from(i32::MAX) + 1),
            limit
        );
        Ok(rows.into_iter().map(|(id,)| id as i32).collect())
    }

    pub async fn rotation(&self, chat: i64) -> Result<(Option<i32>, Option<Time>)> {
        let row: Option<(Option<i64>, Option<Time>)> = read!(
            self.db,
            fetch_optional,
            "SELECT full_sync_cursor,full_sync_completed_at FROM sync_status WHERE account_id=$1 AND chat_id=$2",
            self.account,
            chat
        );
        let (id, completed) = row.unwrap_or_default();
        Ok((id.and_then(|v| v.try_into().ok()), completed))
    }

    pub async fn progress(&self, chat: i64, cursor: Option<i32>) -> Result<()> {
        let mut tx = self.writer().await?;
        run!(&mut tx,"INSERT INTO sync_status(account_id,chat_id,last_message_id,message_count,full_sync_cursor,full_sync_completed_at)
             VALUES($1,$2,0,0,$3,$4) ON CONFLICT(account_id,chat_id) DO UPDATE SET full_sync_cursor=excluded.full_sync_cursor,
             full_sync_completed_at=COALESCE(excluded.full_sync_completed_at,sync_status.full_sync_completed_at)",
            self.account,chat,cursor.map(i64::from),cursor.is_none().then(||Stamp(now())));
        tx.commit().await
    }

    pub async fn pins(&self, chat: i64, ids: BTreeSet<i32>) -> Result<()> {
        let mut tx = self.writer().await?;
        run!(
            &mut tx,
            "UPDATE messages SET is_pinned=0 WHERE account_id=$1 AND chat_id=$2 AND is_pinned=1",
            self.account,
            chat
        );
        for id in ids {
            run!(
                &mut tx,
                "UPDATE messages SET is_pinned=1 WHERE account_id=$1 AND chat_id=$2 AND id=$3",
                self.account,
                chat,
                i64::from(id)
            );
        }
        tx.commit().await
    }

    // Avoid a rich-message request for unchanged or stale edits. The
    // authoritative comparison is repeated under the writer lock.
    pub async fn needs_edit(&self, chat: i64, id: i32, remote: Time) -> Result<bool> {
        let row: Option<(Option<Time>,)> = read!(
            self.db,
            fetch_optional,
            "SELECT edit_date FROM messages WHERE account_id=$1 AND chat_id=$2 AND id=$3 AND is_deleted=0",
            self.account,
            chat,
            i64::from(id)
        );
        Ok(row.is_some_and(|(edited,)| edited.is_none_or(|old| remote > old)))
    }

    pub async fn apply(
        &self,
        chat: i64,
        mut batch: wire::Batch<'_>,
        mode: DeletionMode,
        report: &mut Changes,
    ) -> Result<()> {
        let mut tx = self.writer().await?;
        // Match the reaction writer and chat purge before touching child rows.
        if let Tx::Pg(transaction) = &mut tx {
            sqlx::query("SELECT id FROM chats WHERE account_id=$1 AND id=$2 FOR UPDATE")
                .bind(self.account)
                .bind(chat)
                .fetch_optional(&mut **transaction)
                .await?;
        }
        let mut deleted = 0;
        let mut edited = 0;
        let mut emoji = BTreeSet::new();
        for id in batch.deleted {
            deleted += tx
                .delete(
                    Key {
                        account: self.account,
                        chat,
                        id: id.into(),
                    },
                    mode,
                )
                .await?;
        }
        for m in batch.present {
            let key = Key {
                account: self.account,
                chat,
                id: m.id().into(),
            };
            if let e::Message::Message(m) = m {
                edited += usize::from(
                    tx.edit(key, m, batch.expanded.remove(&m.id), &mut emoji)
                        .await?,
                );
            }
            if let Some(counts) = wire::reactions(m) {
                tx.reactions(key, counts, false, &mut emoji).await?;
            }
        }
        tx.emoji(emoji).await?;
        tx.commit().await?;
        report.deleted += deleted;
        report.edited += edited;
        report.unknown += batch.unknown;
        Ok(())
    }

    pub async fn refresh(&self, chat: i64, updates: BTreeMap<i32, wire::Counts>) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut tx = self.writer().await?;
        let mut emoji = BTreeSet::new();
        for (id, counts) in updates {
            tx.reactions(
                Key {
                    account: self.account,
                    chat,
                    id: id.into(),
                },
                counts,
                true,
                &mut emoji,
            )
            .await?;
        }
        tx.emoji(emoji).await?;
        tx.commit().await
    }
}

impl Tx {
    async fn commit(self) -> Result<()> {
        match self {
            Self::Lite(t) => t.commit().await?,
            Self::Pg(t) => t.commit().await?,
        }
        Ok(())
    }

    async fn emoji(&mut self, ids: BTreeSet<i64>) -> Result<()> {
        for id in ids {
            run!(
                self,
                "INSERT INTO custom_emoji(document_id) VALUES($1) ON CONFLICT DO NOTHING",
                id
            );
        }
        Ok(())
    }

    async fn delete(
        &mut self,
        Key {
            account: a,
            chat: c,
            id: i,
        }: Key,
        mode: DeletionMode,
    ) -> Result<usize> {
        if mode == DeletionMode::Soft {
            return Ok(run!(
                self,
                "UPDATE messages SET is_deleted=1, deleted_at=COALESCE(deleted_at,$4)
                WHERE account_id=$1 AND chat_id=$2 AND id=$3 AND is_deleted=0",
                a,
                c,
                i,
                Stamp(now())
            ) as usize);
        }
        let live: Option<(i64,)> = rows!(
            self,
            fetch_optional,
            "SELECT id FROM messages WHERE account_id=$1 AND chat_id=$2 AND id=$3 AND is_deleted=0",
            a,
            c,
            i
        );
        if live.is_none() {
            return Ok(0);
        }
        // Media IDs are unique within each table only, so another message's
        // current or earlier media can own the same transcript key.
        run!(self,"DELETE FROM media_transcripts WHERE account_id=$1 AND media_id IN (
            SELECT id FROM media WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 UNION ALL
            SELECT media_id FROM media_versions WHERE account_id=$1 AND chat_id=$2 AND message_id=$3)
            AND NOT EXISTS (SELECT 1 FROM media WHERE account_id=$1 AND id=media_transcripts.media_id
                AND (chat_id<>$2 OR chat_id IS NULL OR message_id<>$3 OR message_id IS NULL))
            AND NOT EXISTS (SELECT 1 FROM media_versions WHERE account_id=$1 AND media_id=media_transcripts.media_id
                AND (chat_id<>$2 OR message_id<>$3))",a,c,i);
        run!(
            self,
            "DELETE FROM reactions WHERE account_id=$1 AND chat_id=$2 AND message_id=$3",
            a,
            c,
            i
        );
        run!(
            self,
            "DELETE FROM metadata WHERE key=$1",
            format!("{}{i}", ta_backup::reaction_prefix(a, c))
        );
        // The migrated schema cascades media, both version tables, snapshots and reaction history.
        Ok(run!(
            self,
            "DELETE FROM messages WHERE account_id=$1 AND chat_id=$2 AND id=$3 AND is_deleted=0",
            a,
            c,
            i
        ) as usize)
    }
}
