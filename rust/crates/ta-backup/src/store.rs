// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Archive, Database, Error, Folder, Message, Prepared, Result, User};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{NaiveDateTime as Time, Timelike};
use sha2::{Digest, Sha256};
use sqlx::{Encode, Postgres, Sqlite, Transaction, Type, encode::IsNull, error::BoxDynError};
use std::collections::{BTreeMap, BTreeSet};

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
fn iso(t: Time) -> String {
    t.format(if t.nanosecond() == 0 {
        "%FT%T"
    } else {
        "%FT%T%.6f"
    })
    .to_string()
}

// History stores whole microseconds. Keep the same decimal microsecond
// watermark for finer receipts, with three fractional digits only when
// necessary. Use integer arithmetic even for dates before the Unix epoch.
fn encode_receipt(ns: i128) -> String {
    if ns % 1000 == 0 {
        return (ns / 1000).to_string();
    }
    let sign = if ns < 0 { "-" } else { "" };
    let magnitude = ns.unsigned_abs();
    format!("{sign}{}.{:03}", magnitude / 1000, magnitude % 1000)
}

fn decode_receipt(value: &str) -> Result<i128> {
    let (us, fraction) = value.split_once('.').unwrap_or((value, "000"));
    if fraction.len() != 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Invalid);
    }
    let whole = us.parse::<i64>().map_err(|_| Error::Invalid)?;
    let ns = fraction.parse::<i128>().map_err(|_| Error::Invalid)?;
    Ok(i128::from(whole) * 1000 + if us.starts_with('-') { -ns } else { ns })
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

impl Tx {
    async fn begin(db: &Database) -> Result<Self> {
        Ok(match db {
            Database::Sqlite(p) => Self::Lite(p.begin_with("BEGIN IMMEDIATE").await?),
            Database::Postgres(p) => Self::Pg(p.begin().await?),
        })
    }
    pub(super) async fn commit(self) -> Result<()> {
        match self {
            Self::Lite(t) => t.commit().await?,
            Self::Pg(t) => t.commit().await?,
        }
        Ok(())
    }
    pub(super) async fn resolve(db: &Database, owner: i64, index: u32, label: &str) -> Result<i32> {
        let mut t = Self::begin(db).await?;
        // No unique constraint on accounts.telegram_user_id.
        if let Tx::Pg(c) = &mut t {
            sqlx::query("LOCK TABLE accounts IN SHARE ROW EXCLUSIVE MODE")
                .execute(&mut **c)
                .await?;
        }
        let found: Option<(i32,)> = rows!(
            &mut t,
            fetch_optional,
            "SELECT id FROM accounts WHERE telegram_user_id=$1 ORDER BY id LIMIT 1",
            owner
        );
        let id = if let Some((id,)) = found {
            run!(
                &mut t,
                "UPDATE accounts SET label=$1 WHERE id=$2",
                label,
                id
            );
            id
        } else if index == 1
            && run!(
                &mut t,
                "UPDATE accounts SET telegram_user_id=$1,label=$2 WHERE id=1 AND telegram_user_id IS NULL",
                owner,
                label
            ) == 1
        {
            1
        } else {
            let (id,): (i32,) = rows!(
                &mut t,
                fetch_one,
                "INSERT INTO accounts(telegram_user_id,label) VALUES($1,$2) RETURNING id",
                owner,
                label
            );
            id
        };
        t.commit().await?;
        Ok(id)
    }
    async fn meta(&mut self, key: &str, value: &str) -> Result<()> {
        run!(
            self,
            "INSERT INTO metadata(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            key,
            value
        );
        Ok(())
    }
    pub(super) async fn chat(
        &mut self,
        a: i32,
        peer: &User,
        archived: Option<bool>,
        now: Time,
    ) -> Result<()> {
        let token = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>());
        run!(self,"INSERT INTO chats(account_id,id,ref,type,first_name,is_archived,last_synced_message_id,created_at,updated_at)
            VALUES($1,$2,$3,'private',$4,COALESCE($5,0),0,$6,$6)
            ON CONFLICT(account_id,id) DO UPDATE SET first_name=excluded.first_name,
            updated_at=excluded.updated_at,is_archived=COALESCE($5,chats.is_archived)",
            a,peer.id,token,&peer.first_name,archived.map(i32::from),Stamp(now));
        Ok(())
    }
    pub(super) async fn sender(&mut self, user: &User, now: Time) -> Result<()> {
        run!(self,"INSERT INTO users(id,first_name,is_bot,created_at,updated_at) VALUES($1,$2,0,$3,$3)
            ON CONFLICT(id) DO UPDATE SET first_name=excluded.first_name,updated_at=excluded.updated_at",
            user.id,&user.first_name,Stamp(now));
        Ok(())
    }
    pub(super) async fn cursor(&mut self, a: i32, chat: i64) -> Result<i64> {
        let row: Option<(i64,)> = rows!(
            self,
            fetch_optional,
            "SELECT last_message_id FROM sync_status WHERE account_id=$1 AND chat_id=$2",
            a,
            chat
        );
        Ok(row.map_or(0, |r| r.0))
    }
    pub(super) async fn advance(
        &mut self,
        a: i32,
        chat: i64,
        last: i64,
        count: i32,
        now: Time,
    ) -> Result<()> {
        run!(self,"INSERT INTO sync_status(account_id,chat_id,last_message_id,last_sync_date,message_count)
            VALUES($1,$2,$3,$4,$5) ON CONFLICT(account_id,chat_id) DO UPDATE SET
            last_message_id=CASE WHEN sync_status.last_message_id>$3 THEN sync_status.last_message_id ELSE $3 END,
            last_sync_date=$4,message_count=sync_status.message_count+$5",a,chat,last,Stamp(now),count);
        Ok(())
    }
    pub(super) async fn insert(
        &mut self,
        a: i32,
        chat: i64,
        item: &Prepared,
        owner: i64,
        now: Time,
        source: &str,
    ) -> Result<()> {
        let m = &item.message;
        let inserted=run!(self,"INSERT INTO messages(account_id,chat_id,id,sender_id,sender_name,date,text,reply_to_msg_id,
            edit_date,edit_hide,raw_data,created_at,is_outgoing,is_pinned)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,0,$10,$11,$12,0) ON CONFLICT(account_id,chat_id,id) DO NOTHING",
            a,chat,m.id,m.sender.id,&m.sender.first_name,Stamp(m.date),&m.text,m.reply_to,m.edit_date.map(Stamp),
            r#"{"entities": []}"#,Stamp(now),i32::from(m.sender.id==owner));
        if inserted == 0 {
            self.edit(a, chat, m, now, source, false).await?;
        }
        if let (Some(doc), Some(file)) = (&m.document, &item.file) {
            let id = format!("{chat}_{}_document", m.id);
            run!(self,"INSERT INTO media(account_id,id,chat_id,message_id,type,file_path,file_name,file_size,mime_type,
                content_hash,downloaded,download_date,created_at,telegram_file_id)
                VALUES($1,$2,$3,$4,'document',$5,$6,$7,$8,$9,1,$10,$10,$11)
                ON CONFLICT(account_id,id) DO UPDATE SET file_path=excluded.file_path,file_name=excluded.file_name,
                file_size=excluded.file_size,content_hash=excluded.content_hash,downloaded=1,download_date=excluded.download_date
                WHERE media.chat_id=excluded.chat_id AND media.message_id=excluded.message_id
                AND media.telegram_file_id=excluded.telegram_file_id AND media.downloaded=0",
                a,id,chat,m.id,file.path.to_str().ok_or(Error::Storage)?,&file.name,file.size,&doc.mime_type,
                &file.hash,Stamp(now),doc.id.to_string());
        } else if source == "backup"
            && let Some(doc) = &m.document
        {
            // The history cursor can advance independently of the pending
            // file. Never downgrade a complete or replaced attachment.
            run!(self,"INSERT INTO media(account_id,id,chat_id,message_id,type,file_size,mime_type,
                downloaded,created_at,telegram_file_id,download_attempts)
                VALUES($1,$2,$3,$4,'document',$5,$6,0,$7,$8,1) ON CONFLICT(account_id,id) DO NOTHING",
                a,format!("{chat}_{}_document",m.id),chat,m.id,i64::try_from(doc.size).map_err(|_| Error::Invalid)?,
                &doc.mime_type,Stamp(now),doc.id.to_string());
        }
        Ok(())
    }

    /// Return false only for a missing parent, so live edits can backfill it.
    pub(super) async fn edit(
        &mut self,
        a: i32,
        chat: i64,
        m: &Message,
        now: Time,
        source: &str,
        live: bool,
    ) -> Result<bool> {
        type StoredText = (Option<String>, Time, Option<Time>, Option<i32>);
        let row: Option<StoredText> = rows!(
            self,
            fetch_optional,
            "SELECT text,date,edit_date,edit_hide FROM messages WHERE account_id=$1 AND chat_id=$2 AND id=$3",
            a,
            chat,
            m.id
        );
        let Some((old, date, edited, hidden)) = row else {
            return Ok(false);
        };
        if old.as_deref() == Some(&m.text) {
            return Ok(true);
        }
        let hydrate = !live && old.as_deref().unwrap_or_default().is_empty() && !m.text.is_empty();
        let apply = hydrate || (m.edit_date >= edited && (live || m.edit_date.is_some()));
        let (text, since) = if apply {
            (
                old.as_deref(),
                if hidden == Some(1) {
                    date
                } else {
                    edited.unwrap_or(date)
                },
            )
        } else if source == "backup" && m.edit_date < edited {
            (Some(m.text.as_str()), m.edit_date.unwrap_or(m.date))
        } else {
            return Ok(true);
        };
        // Hash identity excludes account (the unique key already contains it).
        // Preserve sorted keys even if workspace features enable preserve_order.
        let payload = serde_json::json!({"chat_id":chat,"date":since.format("%FT%T%.6f").to_string(),
            "message_id":m.id,"text":text});
        let hash = hex::encode(Sha256::digest(payload.to_string()));
        run!(self,"INSERT INTO message_versions(account_id,chat_id,message_id,text,date,change_hash,captured_at,source)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT(account_id,change_hash) DO NOTHING",
            a,chat,m.id,text,Stamp(since),hash,Stamp(now),source);
        if apply {
            run!(
                self,
                "UPDATE messages SET text=$4,edit_date=$5,edit_hide=0 WHERE account_id=$1 AND chat_id=$2 AND id=$3",
                a,
                chat,
                m.id,
                &m.text,
                m.edit_date.or(edited).map(Stamp)
            );
        }
        Ok(true)
    }

    // Purges take the same chat lock before deleting children. Lock every
    // chat up front in a stable order, without reordering snapshot delivery.
    // A completed purge can leave no chat to lock. Recheck each message in
    // reconcile before writing even an empty snapshot.
    pub(super) async fn lock_chats(
        &mut self,
        account: i32,
        chats: impl Iterator<Item = i64>,
    ) -> Result<()> {
        if let Self::Pg(c) = self {
            sqlx::query(
                "SELECT id FROM chats WHERE account_id=$1 AND id=ANY($2) ORDER BY id FOR UPDATE",
            )
            .bind(account)
            .bind(chats.collect::<Vec<_>>())
            .execute(&mut **c)
            .await?;
        }
        Ok(())
    }

    pub(super) async fn reconcile(
        &mut self,
        a: i32,
        chat: i64,
        id: i64,
        counts: &[(String, i32)],
        now: Time,
        source: &str,
    ) -> Result<()> {
        // Writers for this account are serialized, but their buffered snapshots
        // can arrive out of order. Compare full receipts, then bind the same
        // whole microsecond to both databases for history and reaction dates.
        let key = format!("{}{id}", crate::reaction_prefix(a, chat));
        let remainder = now.nanosecond() % 1000;
        let at = i128::from(now.and_utc().timestamp_micros()) * 1000 + i128::from(remainder);
        let now = now - chrono::TimeDelta::nanoseconds(i64::from(remainder));
        // Python serializes reaction confirmations on the message row. Take
        // its lock after the chat and before looking at either timestamp.
        // A separate statement gives READ COMMITTED a fresh snapshot after
        // waiting for a Python writer. SQLite already has the write lock.
        if let Self::Pg(c) = self
            && sqlx::query(
                "SELECT id FROM messages WHERE account_id=$1 AND chat_id=$2 AND id=$3 FOR UPDATE",
            )
            .bind(a)
            .bind(chat)
            .bind(id)
            .fetch_optional(&mut **c)
            .await?
            .is_none()
        {
            return Ok(());
        }
        let parent: Option<(Option<String>,)> = rows!(
            self,
            fetch_optional,
            "SELECT (SELECT value FROM metadata WHERE key=$1)
             FROM messages WHERE account_id=$2 AND chat_id=$3 AND id=$4
             AND NOT EXISTS (SELECT 1 FROM reaction_history
                 WHERE account_id=$2 AND chat_id=$3 AND message_id=$4 AND observed_at>$5)",
            &key,
            a,
            chat,
            id,
            Stamp(now)
        );
        let Some((watermark,)) = parent else {
            return Ok(());
        };
        if let Some(value) = &watermark
            && decode_receipt(value)? > at
        {
            return Ok(());
        }
        type Prior = (i32, String, i32, Option<Time>, Option<Time>);
        let prior:Vec<Prior>=rows!(self,fetch_all,
            "SELECT id,emoji,count,removed_at,created_at FROM reactions WHERE account_id=$1 AND chat_id=$2 AND message_id=$3
            ORDER BY created_at,id",a,chat,id);
        let mut desired = BTreeMap::<&str, i32>::new();
        for (emoji, n) in counts {
            if *n > 0 && !emoji.is_empty() {
                let total = desired.entry(emoji).or_default();
                *total = total.checked_add(*n).ok_or(Error::Invalid)?;
            }
        }
        let mut seen = BTreeSet::new();
        for (row, emoji, _, _, _) in &prior {
            if !seen.insert(emoji.as_str()) {
                run!(
                    self,
                    "DELETE FROM reactions WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4",
                    a,
                    chat,
                    id,
                    *row
                );
            }
        }
        let mut changed = false;
        seen.extend(desired.keys().copied());
        for emoji in seen {
            let n = desired.get(emoji).copied().unwrap_or(0);
            if let Some((row, _, _, _, _)) = prior.iter().find(|r| r.1 == emoji) {
                let total = prior
                    .iter()
                    .filter(|r| r.1 == emoji)
                    .try_fold(0i32, |s, r| s.checked_add(r.2))
                    .ok_or(Error::Invalid)?;
                run!(self,"UPDATE reactions SET user_id=NULL,count=$5,removed_at=CASE WHEN $6=0 THEN COALESCE(removed_at,$7) ELSE NULL END
                    WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4",a,chat,id,*row,if n==0{total}else{n},n,Stamp(now));
            } else {
                run!(
                    self,
                    "INSERT INTO reactions(account_id,chat_id,message_id,emoji,count,created_at) VALUES($1,$2,$3,$4,$5,$6)",
                    a,
                    chat,
                    id,
                    emoji,
                    n,
                    Stamp(now)
                );
            }
            let last:Option<(i32,)>=rows!(self,fetch_optional,
                "SELECT count FROM reaction_history WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND emoji=$4
                ORDER BY observed_at DESC,id DESC LIMIT 1",a,chat,id,emoji);
            let mut previous = last.map(|r| r.0);
            if previous.is_none() {
                // Migration 037's baseline for legacy rows, before merging
                // duplicates or recording the first new observation.
                let matching = || prior.iter().filter(|r| r.1 == emoji);
                if let Some(first) = matching().map(|r| r.4.or(r.3).unwrap_or(now)).min() {
                    let live = matching().any(|r| r.3.is_none());
                    let count = matching()
                        .filter(|r| !live || r.3.is_none())
                        .try_fold(0i32, |total, r| {
                            total.checked_add(if live { r.2 } else { r.2.max(1) })
                        })
                        .ok_or(Error::Invalid)?
                        .max(1);
                    run!(self,"INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,previous_count,observed_at,source)
                        VALUES($1,$2,$3,$4,$5,NULL,$6,'baseline')",a,chat,id,emoji,count,Stamp(first));
                    previous = Some(count);
                    if !live && let Some(last_removed) = matching().filter_map(|r| r.3).max() {
                        run!(self,"INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,previous_count,observed_at,source)
                            VALUES($1,$2,$3,$4,0,$5,$6,'baseline')",a,chat,id,emoji,count,Stamp(last_removed));
                        previous = Some(0);
                    }
                }
            }
            if previous != Some(n) {
                changed = true;
                run!(self,"INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,previous_count,observed_at,source)
                    VALUES($1,$2,$3,$4,$5,$6,$7,$8)",a,chat,id,emoji,n,previous,Stamp(now),source);
            }
        }
        // A whole-microsecond change carries its own watermark in history.
        if !changed || remainder != 0 {
            let value = encode_receipt(at);
            // Also guard against a missing parent on the metadata write.
            match self {
                Self::Lite(_) => self.meta(&key, &value).await?,
                Self::Pg(c) => {
                    sqlx::query(
                        "INSERT INTO metadata(key,value)
                         SELECT $1,$2 FROM messages WHERE account_id=$3 AND chat_id=$4 AND id=$5
                         FOR KEY SHARE ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    )
                    .bind(&key)
                    .bind(value)
                    .bind(a)
                    .bind(chat)
                    .bind(id)
                    .execute(&mut **c)
                    .await?;
                }
            }
        } else if watermark.is_some() {
            run!(self, "DELETE FROM metadata WHERE key=$1", &key);
        }
        Ok(())
    }
}

impl Archive {
    pub(super) async fn writer(&self) -> Result<Tx> {
        let mut t = Tx::begin(&self.db).await?;
        if let Tx::Pg(c) = &mut t {
            // Serialize live and sweep decisions for this account. Never hold
            // the lock during a transport request or file transfer.
            sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(self.account)
                .fetch_one(&mut **c)
                .await?;
        }
        Ok(t)
    }

    pub(super) async fn start(&self, now: Time) -> Result<()> {
        let mut t = self.writer().await?;
        t.meta("owner_id", &self.owner.to_string()).await?;
        run!(
            &mut t,
            "UPDATE messages SET is_outgoing=1 WHERE account_id=$1 AND sender_id=$2 AND is_outgoing=0",
            self.account,
            self.owner
        );
        t.meta("last_backup_time", &format!("{}Z", iso(now)))
            .await?;
        t.meta("backup_in_progress", "1").await?;
        t.commit().await
    }
    pub(super) async fn finish(&self) -> Result<()> {
        let mut t = self.writer().await?;
        t.meta("backup_in_progress", "0").await?;
        t.commit().await
    }

    pub(super) async fn delete(&self, chat: i64, id: i64, now: Time) -> Result<()> {
        let mut t = self.writer().await?;
        run!(
            &mut t,
            "UPDATE messages SET is_deleted=1,deleted_at=COALESCE(deleted_at,$4)
            WHERE account_id=$1 AND chat_id=$2 AND id=$3",
            self.account,
            chat,
            id,
            Stamp(now)
        );
        t.commit().await
    }

    pub(super) async fn pins(&self, chat: i64, pins: &[i64]) -> Result<()> {
        let mut t = self.writer().await?;
        run!(
            &mut t,
            "UPDATE messages SET is_pinned=0 WHERE account_id=$1 AND chat_id=$2 AND is_pinned=1",
            self.account,
            chat
        );
        for id in pins {
            run!(
                &mut t,
                "UPDATE messages SET is_pinned=1 WHERE account_id=$1 AND chat_id=$2 AND id=$3",
                self.account,
                chat,
                *id
            );
        }
        t.commit().await
    }

    pub(super) async fn folders(&self, folders: &[Folder], now: Time) -> Result<()> {
        let mut t = self.writer().await?;
        let a = self.account;
        let existing: Vec<(i32,)> = rows!(
            &mut t,
            fetch_all,
            "SELECT id FROM chat_folders WHERE account_id=$1",
            a
        );
        for (id,) in existing {
            if !folders.iter().any(|f| f.id == id) {
                run!(
                    &mut t,
                    "DELETE FROM chat_folders WHERE account_id=$1 AND id=$2",
                    a,
                    id
                );
            }
        }
        for (order, f) in folders.iter().enumerate() {
            run!(&mut t,"INSERT INTO chat_folders(account_id,id,title,sort_order,created_at,updated_at)
                VALUES($1,$2,$3,$4,$5,$5) ON CONFLICT(account_id,id) DO UPDATE SET title=$3,sort_order=$4,updated_at=$5",
                a,f.id,&f.title,order as i32,Stamp(now));
            run!(
                &mut t,
                "DELETE FROM chat_folder_members WHERE account_id=$1 AND folder_id=$2",
                a,
                f.id
            );
            for chat in &f.chat_ids {
                run!(&mut t,"INSERT INTO chat_folder_members(account_id,folder_id,chat_id)
                    SELECT account_id,$2,id FROM chats WHERE account_id=$1 AND id=$3 ON CONFLICT DO NOTHING",a,f.id,*chat);
            }
        }
        t.commit().await
    }

    pub(super) async fn duplicate(&self, digest: &str) -> Result<Option<String>> {
        let mut t = Tx::begin(&self.db).await?;
        let row:Option<(String,)>=rows!(&mut t,fetch_optional,
            "SELECT file_path FROM media WHERE account_id=$1 AND content_hash=$2 AND downloaded=1 AND file_path IS NOT NULL
            ORDER BY id LIMIT 1",self.account,digest);
        t.commit().await?;
        Ok(row.map(|r| r.0))
    }

    pub(super) async fn statistics(&self, now: Time) -> Result<()> {
        let root = self.media.clone();
        let bytes = tokio::task::spawn_blocking(move || crate::media::disk_size(&root))
            .await
            .map_err(|_| Error::Storage)?;
        let mut t = self.writer().await?;
        let (chats,): (i64,) = rows!(&mut t, fetch_one, "SELECT COUNT(*) FROM chats");
        let messages: Vec<(i32, i64, i64)> = rows!(
            &mut t,
            fetch_all,
            "SELECT account_id,chat_id,COUNT(*) FROM messages GROUP BY account_id,chat_id ORDER BY account_id,chat_id"
        );
        let media:Vec<(i32,Option<i64>,i64,i64)>=rows!(&mut t,fetch_all,
            "SELECT account_id,chat_id,COUNT(*),CAST(COALESCE(SUM(file_size),0) AS BIGINT) FROM media WHERE downloaded=1
            GROUP BY account_id,chat_id ORDER BY account_id,chat_id");
        let total: i64 = messages.iter().map(|r| r.2).sum();
        let files: i64 = media.iter().map(|r| r.2).sum();
        let size = if bytes == 0 {
            media.iter().map(|r| r.3).sum::<i64>() as f64
        } else {
            bytes as f64
        };
        let mb = (size * 100.0 / 1048576.0).round_ties_even() / 100.0;
        // The archive stores the JSON as text, including the default spaces.
        let counts = messages
            .iter()
            .map(|(a, c, n)| format!(r#""{a}:{c}": {n}"#))
            .collect::<Vec<_>>()
            .join(", ");
        let grouped = |sizes: bool| {
            media
                .iter()
                .filter_map(|(a, c, n, b)| {
                    c.map(|id| format!(r#""{a}:{id}": {}"#, if sizes { b } else { n }))
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let stats = format!(
            r#"{{"chats": {chats}, "messages": {total}, "media_files": {files}, "total_size_mb": {mb:?}, "per_account_chat_message_counts": {{{counts}}}, "per_account_chat_media_counts": {{{}}}, "per_account_chat_media_bytes": {{{}}}}}"#,
            grouped(false),
            grouped(true)
        );
        t.meta("cached_stats", &stats).await?;
        t.meta("stats_calculated_at", &iso(now)).await?;
        t.commit().await
    }
}
