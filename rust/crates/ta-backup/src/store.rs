// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    Archive, Database, Document, Error, Folder, ForumTopic, Prepared, Result, SenderProfile,
    SharedDialog, SharedKind, User,
};
use crate::{formatting::archive_json, media::Download};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{NaiveDateTime as Time, Timelike};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Sqlite, Transaction};
use std::collections::{BTreeMap, BTreeSet};
use ta_db::{Stamp, begin_write, clean};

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

struct CurrentMedia {
    id: String,
    path: Option<String>,
    recorded: bool,
    downloaded: bool,
    kind: Option<String>,
    file_id: Option<String>,
}
impl CurrentMedia {
    fn conflicts(&self, kind: &str, file: &str) -> bool {
        !(kind == "webpage" && self.kind.as_deref() == Some(kind))
            && self.file_id.as_deref().is_some_and(|id| id != file)
    }
}

fn chat_kind(shared: Option<SharedDialog<'_>>) -> &'static str {
    match shared.map(|d| d.kind) {
        None => "private",
        Some(SharedKind::Group) => "group",
        Some(SharedKind::Channel) => "channel",
    }
}

pub(super) enum Origin {
    Live,
    New,
    Backup,
}

pub(super) enum Edit {
    Missing,
    Existing,
    Attachment,
}

struct Version<'a> {
    account: i32,
    chat: i64,
    message: i64,
    text: Option<&'a str>,
    since: Time,
    raw: &'a Value,
    now: Time,
    source: &'a str,
}

impl Tx {
    async fn begin(db: &Database) -> Result<Self> {
        Ok(match db {
            Database::Sqlite(p) => Self::Lite(begin_write(p).await?),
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
    fn pg(&self) -> bool {
        matches!(self, Self::Pg(_))
    }
    pub(super) async fn enrich<'e>(
        &mut self,
        account: i32,
        chat: i64,
        rows: impl Iterator<Item = &'e crate::Extra>,
    ) -> Result<()> {
        let pg = self.pg();
        for r in rows {
            if r.top.is_some() || r.quote.is_some() || r.hidden {
                run!(
                    self,
                    "UPDATE messages SET reply_to_top_id=COALESCE(reply_to_top_id,$4),
                     reply_to_text=COALESCE(reply_to_text,$5),
                     edit_hide=CASE WHEN $6=1 THEN 1 ELSE edit_hide END
                     WHERE account_id=$1 AND chat_id=$2 AND id=$3",
                    account,
                    chat,
                    r.id,
                    r.top,
                    r.quote.as_deref().map(|q| clean::text(pg, q, usize::MAX)),
                    i32::from(r.hidden)
                );
            }
            if let Some((kind, file)) = r.media {
                run!(
                    self,
                    "UPDATE media SET type=$4 WHERE account_id=$1 AND chat_id=$2 AND message_id=$3
                     AND telegram_file_id=$5 AND type='document' AND id=$6",
                    account,
                    chat,
                    r.id,
                    kind,
                    file.to_string(),
                    format!("{chat}_{}_document", r.id)
                );
            }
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
        shared: Option<SharedDialog<'_>>,
        archived: Option<bool>,
        now: Time,
    ) -> Result<()> {
        let token = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>());
        let pg = self.pg();
        let name = |s| clean::text(pg, s, 255);
        let kind = chat_kind(shared);
        if let Some(d) = shared {
            // Listener observations only carry basic identity. Leave sweep
            // fields and the stable opaque reference untouched on conflict.
            run!(self,"INSERT INTO chats(account_id,id,ref,type,title,username,participants_count,is_forum,
                is_archived,last_synced_message_id,created_at,updated_at)
                VALUES($1,$2,$3,$4,$5,$6,$7,COALESCE($8,0),COALESCE($9,0),0,$10,$10)
                ON CONFLICT(account_id,id) DO UPDATE SET type=excluded.type,title=excluded.title,
                username=excluded.username,first_name=NULL,last_name=NULL,
                participants_count=COALESCE(excluded.participants_count,chats.participants_count),
                is_forum=COALESCE($8,chats.is_forum),is_archived=COALESCE($9,chats.is_archived),
                updated_at=excluded.updated_at",
                a,peer.id,token,kind,name(d.title),d.username.map(name),archived.and(d.participants),
                archived.map(|_| i32::from(d.forum)),archived.map(i32::from),Stamp(now));
            return Ok(());
        }
        run!(self,"INSERT INTO chats(account_id,id,ref,type,first_name,is_archived,last_synced_message_id,created_at,updated_at)
            VALUES($1,$2,$3,'private',$4,COALESCE($5,0),0,$6,$6)
            ON CONFLICT(account_id,id) DO UPDATE SET first_name=COALESCE(NULLIF(excluded.first_name,''),chats.first_name),
            updated_at=excluded.updated_at,is_archived=COALESCE($5,chats.is_archived)",
            a,peer.id,token,name(&peer.first_name),archived.map(i32::from),Stamp(now));
        Ok(())
    }
    /// The chat with its ID and type alone. A stored row keeps its details.
    pub(super) async fn bare_chat(
        &mut self,
        a: i32,
        chat: i64,
        shared: Option<SharedDialog<'_>>,
        now: Time,
    ) -> Result<()> {
        let token = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>());
        run!(self,"INSERT INTO chats(account_id,id,ref,type,last_synced_message_id,created_at,updated_at)
            VALUES($1,$2,$3,$4,0,$5,$5) ON CONFLICT(account_id,id) DO UPDATE SET type=$4,updated_at=$5",
            a,chat,token,chat_kind(shared),Stamp(now));
        Ok(())
    }
    pub(super) async fn topic(
        &mut self,
        a: i32,
        chat: i64,
        t: &ForumTopic,
        now: Time,
    ) -> Result<()> {
        let pg = self.pg();
        run!(self,"INSERT INTO forum_topics(account_id,chat_id,id,title,icon_color,icon_emoji_id,
            is_closed,is_pinned,is_hidden,date,icon_emoji,created_at,updated_at)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$12)
            ON CONFLICT(account_id,chat_id,id) DO UPDATE SET title=excluded.title,
            icon_color=excluded.icon_color,icon_emoji=CASE WHEN excluded.icon_emoji_id=forum_topics.icon_emoji_id
            THEN COALESCE(excluded.icon_emoji,forum_topics.icon_emoji) ELSE excluded.icon_emoji END,
            icon_emoji_id=excluded.icon_emoji_id,is_closed=excluded.is_closed,
            is_pinned=excluded.is_pinned,is_hidden=excluded.is_hidden,date=excluded.date,updated_at=excluded.updated_at",
            a,chat,t.id,clean::text(pg,&t.title,500),t.icon_color,t.icon_emoji_id,i32::from(t.closed),i32::from(t.pinned),
            i32::from(t.hidden),Stamp(t.date),t.icon_emoji.as_deref().map(|s|clean::text(pg,s,32)),Stamp(now));
        Ok(())
    }
    pub(super) async fn sender(&mut self, user: &User, now: Time) -> Result<()> {
        let pg = self.pg();
        run!(self,"INSERT INTO users(id,first_name,is_bot,created_at,updated_at) VALUES($1,$2,0,$3,$3)
            ON CONFLICT(id) DO UPDATE SET first_name=excluded.first_name,updated_at=excluded.updated_at",
            user.id,clean::text(pg,&user.first_name,255),Stamp(now));
        Ok(())
    }
    pub(super) async fn profile(&mut self, id: i64, p: &SenderProfile, now: Time) -> Result<()> {
        if id <= 0 {
            return Err(Error::Invalid);
        }
        let now = Stamp(now);
        match self {
            Self::Lite(t) => p.save(&mut **t, id, now).await?,
            Self::Pg(t) => p.save(&mut **t, id, now).await?,
        }
        Ok(())
    }

    pub(super) async fn has_reactions(&mut self, a: i32, chat: i64, id: i64) -> Result<bool> {
        let row: Option<(i32,)> = rows!(
            self,
            fetch_optional,
            "SELECT id FROM reactions WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 LIMIT 1",
            a,
            chat,
            id
        );
        Ok(row.is_some())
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
    ) -> Result<bool> {
        let m = &item.message;
        let fields = item.metadata.as_ref();
        let inserted=run!(self,"INSERT INTO messages(account_id,chat_id,id,sender_id,sender_name,date,text,reply_to_msg_id,
            edit_date,edit_hide,raw_data,created_at,is_outgoing,is_pinned,reply_to_top_id,reply_to_text,forward_from_id)
            VALUES($1,$2,$3,$4,NULLIF($5,''),$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17)
            ON CONFLICT(account_id,chat_id,id) DO NOTHING",
            a,chat,m.id,(m.sender.id!=0).then_some(m.sender.id),&m.sender.first_name,Stamp(m.date),&m.text,m.reply_to,m.edit_date.map(Stamp),
            i32::from(fields.is_some_and(|f| f.hidden)),archive_json(&item.raw),Stamp(now),
            i32::from(fields.map_or(m.sender.id==owner,|f|f.outgoing)),i32::from(fields.is_some_and(|f| f.pinned)),
            fields.and_then(|f| f.top),fields.and_then(|f| f.quote.as_deref()),fields.and_then(|f| f.forward_from));
        if inserted == 0 {
            let origin = if source == "backup" {
                Origin::Backup
            } else {
                Origin::New
            };
            self.edit(a, chat, item, now, origin).await?;
            if let Some(f) = fields {
                run!(self,"UPDATE messages SET sender_name=COALESCE(NULLIF(sender_name,''),NULLIF($4,'')),
                    sender_id=COALESCE(sender_id,$5), reply_to_msg_id=COALESCE(reply_to_msg_id,$6),
                    reply_to_top_id=COALESCE(reply_to_top_id,$7),reply_to_text=COALESCE(reply_to_text,$8),
                    forward_from_id=COALESCE(forward_from_id,$9)
                    WHERE account_id=$1 AND chat_id=$2 AND id=$3",
                    a,chat,m.id,&m.sender.first_name,(m.sender.id!=0).then_some(m.sender.id),m.reply_to,f.top,&f.quote,f.forward_from);
            }
        }
        if fields.is_some() {
            let mut emoji = ta_messages::custom_emoji_ids_from_entities(&item.raw["entities"]);
            emoji.extend(
                m.reactions
                    .iter()
                    .flatten()
                    .filter_map(|(key, _)| ta_messages::custom_emoji_reaction_id(key)),
            );
            for id in emoji {
                run!(
                    self,
                    "INSERT INTO custom_emoji(document_id,first_seen) VALUES($1,$2)
                    ON CONFLICT(document_id) DO NOTHING",
                    id,
                    Stamp(now)
                );
            }
        }
        Ok(inserted != 0)
    }

    async fn current_media(
        &mut self,
        a: i32,
        chat: i64,
        message: i64,
    ) -> Result<Option<CurrentMedia>> {
        type Row = (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            i32,
            Option<String>,
        );
        let row:Option<Row> = rows!(self,fetch_optional,
            "SELECT id,type,telegram_file_id,file_name,COALESCE(downloaded,0),file_path FROM media WHERE account_id=$1 AND chat_id=$2 AND message_id=$3
            ORDER BY downloaded DESC,id LIMIT 1",a,chat,message);
        Ok(
            row.map(|(id, kind, file, name, downloaded, path)| CurrentMedia {
                id,
                path,
                kind,
                downloaded: downloaded != 0,
                recorded: file.as_ref().is_some_and(|f| !f.is_empty()),
                file_id: ta_messages::stored_media_file_id(file.as_deref(), name.as_deref())
                    .map(str::to_owned),
            }),
        )
    }

    pub(super) async fn save_media(
        &mut self,
        a: i32,
        chat: i64,
        item: &Prepared,
        now: Time,
    ) -> Result<()> {
        let Some(media) = &item.media else {
            return Ok(());
        };
        let message = item.message.id;
        let current = self.current_media(a, chat, message).await?;
        let (file, missing, observed, kept) = match &item.download {
            Download::Stored(file) => (Some(file), None, 1_i32, false),
            // A kept file stays as its row names it only while that row
            // still names, as downloaded, the path this sweep inspected. A
            // message deleted meanwhile is written again with the kept
            // path. A row that changed meanwhile, by an edit or by the
            // verifier clearing a lost file, keeps its newer state: nothing
            // is certified over it.
            Download::Kept(file, stored) => match &current {
                None => (Some(file), None, 1, false),
                Some(row) if row.downloaded && row.path.as_deref() == Some(stored) => {
                    (Some(file), None, 1, true)
                }
                Some(_) => (None, None, 1, false),
            },
            Download::Pending(path) => (
                None,
                path.as_ref().and_then(|p| p.still_missing()),
                1,
                false,
            ),
            Download::Deferred => (None, None, 0, false),
            // The row stays exactly as it is.
            Download::Untouched => return Ok(()),
        };
        let file_id = media.file_id.map(|id| id.to_string());
        let kind = media.kind;
        let id = match current {
            Some(row)
                if row.recorded && file_id.as_ref().is_none_or(|id| row.conflicts(kind, id)) =>
            {
                // Never replace the winner of a concurrent edit. A filename
                // guess alone cannot veto a freshly downloaded document.
                if let (Some(file), Some(fid)) = (file, file_id.as_deref()) {
                    let path = file.path.to_str().ok_or(Error::Storage)?;
                    let prior: Option<(i64, i32)> = rows!(self,fetch_optional,
                        "SELECT CAST(id AS BIGINT),downloaded FROM media_versions
                         WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND telegram_file_id=$4
                         ORDER BY downloaded DESC,id LIMIT 1",a,chat,message,fid);
                    if let Some((id, downloaded)) = prior {
                        if downloaded == 0 {
                            run!(self,"UPDATE media_versions SET file_path=$3,file_name=$4,file_size=$5,
                                content_hash=$6,downloaded=1,skip_reason=NULL,download_date=$7,mime_type=COALESCE($8,mime_type),
                                width=COALESCE($9,width),height=COALESCE($10,height),duration=COALESCE($11,duration)
                                WHERE account_id=$1 AND id=$2 AND downloaded=0",
                                a,id,path,&file.name,file.size,&file.hash,Stamp(now),&media.mime,
                                media.width,media.height,media.duration);
                        }
                    } else {
                        let next = self
                            .next_media_id(a, &format!("{chat}_{message}_{kind}"))
                            .await?;
                        run!(self,"INSERT INTO media_versions(account_id,chat_id,message_id,media_id,type,
                            telegram_file_id,file_path,file_name,file_size,mime_type,width,height,duration,
                            content_hash,downloaded,download_date,first_seen,date,captured_at,source)
                            SELECT account_id,chat_id,id,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,1,$15,$15,date,$15,'backup'
                            FROM messages WHERE account_id=$1 AND chat_id=$2 AND id=$3",
                            a,chat,message,next,kind,fid,path,&file.name,file.size,&media.mime,media.width,
                            media.height,media.duration,&file.hash,Stamp(now));
                    }
                }
                return Ok(());
            }
            Some(row) => row.id,
            None => {
                let base = format!("{chat}_{message}_{kind}");
                let used: Option<(String,)> = rows!(
                    self,
                    fetch_optional,
                    "SELECT media_id FROM media_versions WHERE account_id=$1 AND media_id=$2
                    UNION ALL SELECT id FROM media WHERE account_id=$1 AND id=$2 LIMIT 1",
                    a,
                    &base
                );
                if used.is_some() {
                    self.next_media_id(a, &base).await?
                } else {
                    base
                }
            }
        };
        // A kept file stays as its row names it: path, name and the
        // download date are not rewritten. Its hash is the one just verified,
        // so a hash recorded for a shorter file is corrected.
        let written = file.filter(|_| !kept);
        let path = written
            .map(|f| f.path.to_str().ok_or(Error::Storage))
            .transpose()?;
        // Initial capture does not spend a pending-pass attempt. A failed
        // read may demote only the missing path it actually inspected.
        let affected=run!(self,"INSERT INTO media(account_id,id,chat_id,message_id,type,file_path,file_name,file_size,mime_type,
            content_hash,downloaded,download_date,created_at,telegram_file_id,width,height,duration,skip_reason)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18)
            ON CONFLICT(account_id,id) DO UPDATE SET type=excluded.type,
            file_path=COALESCE(excluded.file_path,media.file_path),
            file_name=CASE WHEN media.file_path IS NOT NULL AND excluded.downloaded=0 THEN media.file_name
                ELSE COALESCE(excluded.file_name,media.file_name) END,
            file_size=CASE WHEN media.downloaded=1 AND excluded.downloaded=0 THEN media.file_size
                ELSE COALESCE(excluded.file_size,media.file_size) END,
            mime_type=COALESCE(excluded.mime_type,media.mime_type),
            width=COALESCE(excluded.width,media.width),height=COALESCE(excluded.height,media.height),
            duration=COALESCE(excluded.duration,media.duration),
            content_hash=COALESCE(excluded.content_hash,media.content_hash),
            downloaded=CASE WHEN excluded.downloaded=1 THEN 1 WHEN media.file_path=$19 THEN 0 ELSE media.downloaded END,
            download_date=CASE WHEN media.downloaded=1 AND media.content_hash=excluded.content_hash
                AND media.file_path=excluded.file_path THEN COALESCE(media.download_date,excluded.download_date)
                ELSE COALESCE(excluded.download_date,media.download_date) END,
            skip_reason=CASE WHEN $20=1 OR media.downloaded=1 THEN NULL
                ELSE COALESCE(excluded.skip_reason,media.skip_reason) END,
            telegram_file_id=CASE WHEN media.downloaded=1 AND excluded.downloaded=0
                THEN COALESCE(NULLIF(media.telegram_file_id,''),excluded.telegram_file_id)
                ELSE COALESCE(excluded.telegram_file_id,media.telegram_file_id) END
            WHERE media.chat_id=excluded.chat_id AND media.message_id=excluded.message_id
            AND (media.telegram_file_id=excluded.telegram_file_id OR NULLIF(media.telegram_file_id,'') IS NULL
                 OR (media.type='webpage' AND excluded.type='webpage'))",
            a,id,chat,message,kind,path,written.map(|f|f.name.as_str()).or(media.name.as_deref().filter(|_|!kept)),
            file.map(|f|f.size).or(media.size),&media.mime,file.map(|f|&f.hash),i32::from(file.is_some()),
            written.map(|_|Stamp(now)),Stamp(now),file_id,media.width,media.height,media.duration,media.skip_reason,missing,observed);
        if affected != 1 {
            return Err(Error::Database);
        }
        Ok(())
    }

    async fn next_media_id(&mut self, account: i32, base: &str) -> Result<String> {
        let prefix = format!("{base}_v");
        // Check both tables. Cleanup may have left holes in the sequence.
        let ids: Vec<(String,)> = rows!(self,fetch_all,
            "SELECT id FROM media WHERE account_id=$1 AND id LIKE $2
             UNION ALL SELECT media_id FROM media_versions WHERE account_id=$1 AND media_id LIKE $2",
            account,format!("{prefix}%"));
        let highest = ids
            .iter()
            .filter_map(|(id,)| id.strip_prefix(&prefix)?.parse::<u64>().ok())
            .max()
            .unwrap_or_default();
        Ok(format!(
            "{prefix}{}",
            highest.checked_add(1).ok_or(Error::Invalid)?
        ))
    }

    async fn replace_document(
        &mut self,
        v: &Version<'_>,
        row: CurrentMedia,
        file_id: i64,
        kind: &str,
    ) -> Result<()> {
        let id = row.id;
        let next = self
            .next_media_id(v.account, &format!("{}_{}_{kind}", v.chat, v.message))
            .await?;
        self.keep_version(v).await?;
        run!(self,"INSERT INTO media_versions(account_id,chat_id,message_id,media_id,type,telegram_file_id,
            file_path,file_name,file_size,mime_type,width,height,duration,content_hash,downloaded,download_date,
            skip_reason,first_seen,date,captured_at,source)
            SELECT account_id,chat_id,message_id,id,type,$8,file_path,file_name,file_size,mime_type,
            width,height,duration,content_hash,downloaded,download_date,skip_reason,created_at,$5,$6,$7 FROM media
            WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4",
            v.account,v.chat,v.message,&id,Stamp(v.since),Stamp(v.now),v.source,row.file_id);
        run!(self,"UPDATE media SET id=$5,type=$8,telegram_file_id=$6,file_path=NULL,file_name=NULL,
            file_size=NULL,mime_type=NULL,width=NULL,height=NULL,duration=NULL,content_hash=NULL,downloaded=0,
            download_attempts=0,download_date=NULL,skip_reason=NULL,created_at=$7
            WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4",
            v.account,v.chat,v.message,id,next,file_id.to_string(),Stamp(v.now),kind);
        Ok(())
    }

    /// As in 9.x, a version that cannot be stored costs only itself. The
    /// message, its batch and the cursor are still written. On a lost
    /// connection the rollback fails too and ends the transaction.
    async fn keep_version(&mut self, v: &Version<'_>) -> Result<()> {
        run!(self, "SAVEPOINT message_version");
        if let Err(e) = self.write_version(v).await {
            run!(self, "ROLLBACK TO SAVEPOINT message_version");
            ta_say::say!(
                Warn,
                "db.adapter",
                "Could not record a message version ({e}); message update continues"
            );
        }
        run!(self, "RELEASE SAVEPOINT message_version");
        Ok(())
    }

    async fn write_version(&mut self, v: &Version<'_>) -> Result<()> {
        let entities = v
            .raw
            .get("entities")
            .filter(|e| e.as_array().is_some_and(|a| !a.is_empty()));
        let rich = v.raw.get("rich_message").filter(|tree| tree.is_object());
        let mut payload = json!({"chat_id":v.chat,"date":v.since.format("%FT%T%.6f").to_string(),
            "message_id":v.message,"text":v.text});
        // Try the frozen hash first. Same-second edits can retain identical
        // text and date with different formatting. Salt only that collision:
        // first with the entities, as before, then with the block tree too.
        for level in 0..3 {
            if level > 0 {
                payload["entities"] = json!(entities);
                if level == 2 {
                    payload["rich_message"] = json!(rich);
                }
                payload.sort_all_objects();
            }
            let hash = hex::encode(Sha256::digest(payload.to_string()));
            let inserted = run!(self,"INSERT INTO message_versions(account_id,chat_id,message_id,text,date,change_hash,
                captured_at,source,entities,rich_message)
                VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT(account_id,change_hash) DO NOTHING",
                v.account,v.chat,v.message,v.text,Stamp(v.since),&hash,Stamp(v.now),v.source,
                entities.map(archive_json),rich.map(archive_json));
            if inserted > 0 || level == 2 {
                break;
            }
            type Stored = (Option<String>, Option<String>, Option<String>);
            let (prior, tree, source): Stored = rows!(
                self,
                fetch_one,
                "SELECT entities,rich_message,source FROM message_versions WHERE account_id=$1 AND change_hash=$2",
                v.account,
                hash
            );
            let parse = |s: Option<String>| s.and_then(|s| serde_json::from_str::<Value>(&s).ok());
            if source.is_none()
                || (parse(prior).as_ref() == entities && parse(tree).as_ref() == rich)
            {
                break;
            }
        }
        Ok(())
    }

    async fn merge_payloads(
        &mut self,
        a: i32,
        chat: i64,
        message: i64,
        receipt: Time,
        previous: &mut Value,
        raw: &Value,
    ) -> Result<()> {
        let pg = self.pg();
        let mut observed = ta_messages::observed_snapshot_states(raw);
        let mut newest = json!({});
        for (kind, _) in ta_messages::SNAPSHOT_RAW_KEYS {
            if observed.get(kind).is_none() {
                continue;
            }
            let prior:Option<(String,Time)>=rows!(self,fetch_optional,
                "SELECT payload,observed_at FROM message_snapshots WHERE account_id=$1 AND chat_id=$2 AND message_id=$3
                AND kind=$4 ORDER BY observed_at DESC,id DESC LIMIT 1",a,chat,message,kind);
            if let Some((value, at)) = prior {
                // A buffered page received before the stored state is not a
                // change. It must not become the newest row the viewer reads.
                if at > receipt {
                    observed
                        .as_object_mut()
                        .ok_or(Error::Invalid)?
                        .shift_remove(kind);
                    continue;
                }
                newest[kind] = clean::read_json(&value).map_err(|_| Error::Invalid)?;
                clean::json(pg, &mut newest[kind]);
            }
        }
        let plan = ta_messages::snapshot_plan(previous, &newest, &observed);
        for (kind, payload) in plan.rows {
            run!(self,"INSERT INTO message_snapshots(account_id,chat_id,message_id,kind,payload,observed_at,source)
                VALUES($1,$2,$3,$4,$5,$6,'backup')",a,chat,message,kind,archive_json(&payload),Stamp(receipt));
        }
        let values = previous.as_object_mut().ok_or(Error::Invalid)?;
        for (key, value) in plan.fills.as_object().ok_or(Error::Invalid)? {
            values.insert(key.clone(), value.clone());
        }
        for (key, value) in raw.as_object().ok_or(Error::Invalid)? {
            match key.as_str() {
                "entities" | "rich_message" | "poll" | "webpage" => continue,
                "geo_live" => {
                    let merged =
                        ta_messages::merge_geo_live(values.get(key).unwrap_or(&Value::Null), value);
                    values.insert(key.clone(), merged);
                }
                _ => {
                    values.insert(key.clone(), value.clone());
                }
            }
        }
        Ok(())
    }

    pub(super) async fn edit(
        &mut self,
        a: i32,
        chat: i64,
        item: &Prepared,
        now: Time,
        origin: Origin,
    ) -> Result<Edit> {
        let m = &item.message;
        let raw = &item.raw;
        type StoredText = (
            Option<String>,
            Time,
            Option<Time>,
            Option<i32>,
            Option<String>,
        );
        let row: Option<StoredText> = rows!(
            self,
            fetch_optional,
            "SELECT text,date,edit_date,edit_hide,raw_data FROM messages WHERE account_id=$1 AND chat_id=$2 AND id=$3",
            a,
            chat,
            m.id
        );
        let Some((old, date, edited, hidden, stored)) = row else {
            return Ok(Edit::Missing);
        };
        // An empty raw_data holds nothing. A stored value that is not an
        // object is kept as it is: the edit merges nothing into it.
        let mut previous: Value = match stored.as_deref() {
            None | Some("") => json!({}),
            Some(s) => clean::read_json(s).map_err(|_| Error::Invalid)?,
        };
        clean::json(self.pg(), &mut previous);
        let mergeable = previous.is_object();
        let live = matches!(origin, Origin::Live);
        let backup = matches!(origin, Origin::Backup);
        let fields = item.metadata.as_ref();
        let receipt = item.observed_at;
        let edit_hide = item.metadata.as_ref().is_some_and(|f| f.hidden);
        let partial = raw["rich_message"]["part"] == true;
        let v = Version {
            account: a,
            chat,
            message: m.id,
            text: old.as_deref(),
            now,
            since: if hidden == Some(1) {
                date
            } else {
                edited.unwrap_or(date)
            },
            raw: &previous,
            source: if backup { "backup" } else { "listener" },
        };
        let media = item.media.as_ref();
        let replaced = if let Some(id) = media.and_then(|f| f.file_id)
            && m.edit_date.is_some()
            && (m.edit_date > edited || (!edit_hide && m.edit_date == edited))
            && let Some(row) = self.current_media(a, chat, m.id).await?
            && row.conflicts(media.map_or("document", |f| f.kind), &id.to_string())
        {
            self.replace_document(&v, row, id, media.map_or("document", |f| f.kind))
                .await?;
            true
        } else {
            false
        };
        let outcome = if replaced
            || (live
                && m.edit_date >= edited
                && media.is_some()
                && self.current_media(a, chat, m.id).await?.is_none_or(|row| {
                    !row.downloaded
                        && (!row.recorded
                            || row.file_id
                                == media.and_then(|f| f.file_id).map(|id| id.to_string()))
                })) {
            Edit::Attachment
        } else {
            Edit::Existing
        };
        let same_text = old.as_deref() == Some(&m.text);
        let spans = previous
            .get("entities")
            .is_some_and(|e| e != &raw["entities"]);
        let tree = previous
            .get("rich_message")
            .is_some_and(|t| t != &raw["rich_message"]);
        let hydrate = !live && old.as_deref().unwrap_or_default().is_empty() && !m.text.is_empty();
        let truncated = partial && old.as_deref().is_some_and(|s| s.starts_with(&m.text));
        let apply = if truncated {
            false
        } else if same_text {
            ((replaced || (!edit_hide && (spans || tree))) && m.edit_date > edited)
                || (live && spans && m.edit_date.is_some() && m.edit_date == edited)
        } else {
            hydrate || (m.edit_date >= edited && (live || m.edit_date.is_some()))
        };
        // Both the media replacement and the message edit record the prior
        // state. The unique hash collapses duplicate rows, but PostgreSQL
        // consumes a sequence value on each insert attempt, as in Python.
        if apply {
            self.keep_version(&v).await?;
        } else if backup && !truncated && !same_text && m.edit_date < edited {
            self.keep_version(&Version {
                text: Some(&m.text),
                since: if edit_hide {
                    m.date
                } else {
                    m.edit_date.unwrap_or(m.date)
                },
                raw,
                ..v
            })
            .await?;
        }
        let before = previous.clone();
        if fields.is_some() && mergeable {
            self.merge_payloads(a, chat, m.id, receipt, &mut previous, raw)
                .await?;
        }
        let mut unmerged = serde_json::Map::new();
        let values = previous.as_object_mut().unwrap_or(&mut unmerged);
        if apply {
            values.insert("entities".into(), raw["entities"].clone());
            if let Some(tree) = raw.get("rich_message") {
                values.insert("rich_message".into(), tree.clone());
            } else {
                values.shift_remove("rich_message");
            }
            run!(
                self,
                "UPDATE messages SET text=$4,edit_date=$5,edit_hide=$6,raw_data=$7
                WHERE account_id=$1 AND chat_id=$2 AND id=$3",
                a,
                chat,
                m.id,
                &m.text,
                m.edit_date.or(edited).map(Stamp),
                i32::from(edit_hide),
                archive_json(&previous)
            );
        } else if fields.is_some() {
            if same_text && !truncated && m.edit_date >= edited {
                values
                    .entry("entities")
                    .or_insert_with(|| raw["entities"].clone());
                if let Some(tree) = raw.get("rich_message")
                    && (values
                        .get("rich_message")
                        .is_none_or(|old| old["part"] == true))
                {
                    values.insert("rich_message".into(), tree.clone());
                }
            }
            if truncated && replaced && m.edit_date > edited {
                run!(
                    self,
                    "UPDATE messages SET raw_data=$4,edit_date=$5,edit_hide=$6 WHERE account_id=$1 AND chat_id=$2 AND id=$3",
                    a,
                    chat,
                    m.id,
                    archive_json(&previous),
                    m.edit_date.map(Stamp),
                    i32::from(edit_hide)
                );
            } else if previous != before || (hidden.is_none() && edited == m.edit_date) {
                run!(
                    self,
                    "UPDATE messages SET raw_data=$4,edit_hide=COALESCE(edit_hide,$5)
                    WHERE account_id=$1 AND chat_id=$2 AND id=$3",
                    a,
                    chat,
                    m.id,
                    archive_json(&previous),
                    (edited == m.edit_date).then_some(i32::from(edit_hide))
                );
            }
        }
        Ok(outcome)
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

    /// True when the write changed the stored aggregate.
    pub(super) async fn reconcile(
        &mut self,
        a: i32,
        chat: i64,
        id: i64,
        counts: &[(String, i32)],
        now: Time,
        source: &str,
    ) -> Result<bool> {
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
            return Ok(false);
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
            return Ok(false);
        };
        if let Some(value) = &watermark
            && decode_receipt(value)? > at
        {
            return Ok(false);
        }
        type Prior = (i32, String, i32, Option<Time>, Option<Time>);
        let prior:Vec<Prior>=rows!(self,fetch_all,
            "SELECT id,emoji,count,removed_at,created_at FROM reactions WHERE account_id=$1 AND chat_id=$2 AND message_id=$3
            ORDER BY created_at,id",a,chat,id);
        let counts = clean::reactions(self.pg(), counts);
        let mut desired = BTreeMap::<&str, i32>::new();
        for (emoji, n) in &counts {
            if *n > 0 && !emoji.is_empty() {
                let total = desired.entry(emoji).or_default();
                *total = total.saturating_add(*n);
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
                    .fold(0i32, |s, r| s.saturating_add(r.2));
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
                        .fold(0i32, |total, r| {
                            total.saturating_add(if live { r.2 } else { r.2.max(1) })
                        })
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
        // Live snapshots reach here without the message insert. Register
        // custom reactions on this shared path, as the Python writer does.
        let custom: BTreeSet<i64> = desired
            .keys()
            .filter_map(|emoji| ta_messages::custom_emoji_reaction_id(emoji))
            .collect();
        for document in custom {
            run!(
                self,
                "INSERT INTO custom_emoji(document_id,first_seen) VALUES($1,$2)
                ON CONFLICT(document_id) DO NOTHING",
                document,
                Stamp(now)
            );
        }
        // A whole-microsecond change carries its own watermark in history.
        // A backup page sees an empty snapshot for most messages. As in 9.x,
        // it adds no stamp unless the message has reactions or one already.
        let stamp =
            watermark.is_some() || source == "listener" || !prior.is_empty() || !desired.is_empty();
        if stamp && (!changed || remainder != 0) {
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
        Ok(changed)
    }
}

impl Archive {
    pub(super) async fn writer(&self) -> Result<Tx> {
        Self::lock(&self.db, self.account).await
    }

    async fn lock(db: &Database, account: i32) -> Result<Tx> {
        let mut t = Tx::begin(db).await?;
        if let Tx::Pg(c) = &mut t {
            // Serialize live and sweep decisions for this account. Never hold
            // the lock during a transport request or file transfer.
            sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
                .bind(account)
                .fetch_one(&mut **c)
                .await?;
        }
        Ok(t)
    }

    /// Mark a sweep as running. `stamp` receives the start time written with
    /// the flag before the commit, so a reset can tell this sweep's flag from
    /// a newer one's. Each stamp is later than the stored one, so no two
    /// sweeps ever share one.
    pub(super) async fn start(&self, now: Time, stamp: &mut Option<String>) -> Result<()> {
        let mut t = self.writer().await?;
        let stored: Option<(String,)> = match &mut t {
            // Two accounts lock different rows, so lock the stamp too. With
            // no stored stamp FOR UPDATE locks nothing, so make the row
            // first. Its empty value never parses as a stamp, and this
            // transaction replaces it before the commit.
            Tx::Pg(c) => {
                sqlx::query(
                    "INSERT INTO metadata(key,value) VALUES('last_backup_time','')
                     ON CONFLICT(key) DO NOTHING",
                )
                .execute(&mut **c)
                .await?;
                sqlx::query_as("SELECT value FROM metadata WHERE key='last_backup_time' FOR UPDATE")
                    .fetch_optional(&mut **c)
                    .await?
            }
            // BEGIN IMMEDIATE already serializes every SQLite writer.
            Tx::Lite(c) => {
                sqlx::query_as("SELECT value FROM metadata WHERE key='last_backup_time'")
                    .fetch_optional(&mut **c)
                    .await?
            }
        };
        // Until the commit, a failure clears the mark of the backup before this.
        *stamp = stored.as_ref().map(|(v,)| v.clone());
        let mut started = now;
        if let Some((v,)) = &stored
            && let Ok(last) = Time::parse_from_str(v.trim_end_matches('Z'), "%FT%T%.f")
        {
            started = started.max(last + chrono::TimeDelta::microseconds(1));
        }
        // A stored value that does not parse is still never reused.
        while stored
            .as_ref()
            .is_some_and(|(v,)| *v == format!("{}Z", iso(started)))
        {
            started += chrono::TimeDelta::microseconds(1);
        }
        let started = format!("{}Z", iso(started));
        t.meta("owner_id", &self.owner.to_string()).await?;
        run!(
            &mut t,
            "UPDATE messages SET is_outgoing=1 WHERE account_id=$1 AND sender_id=$2 AND is_outgoing=0",
            self.account,
            self.owner
        );
        t.meta("last_backup_time", &started).await?;
        t.meta("backup_in_progress", "1").await?;
        *stamp = Some(started);
        t.commit().await
    }
    /// One read, to tell a lost database from an error in one chat.
    pub(super) async fn reachable(&self) -> Result<()> {
        const READ: &str = "SELECT id FROM accounts LIMIT 1";
        match &self.db {
            Database::Sqlite(pool) => sqlx::query(READ).execute(pool).await.map(|_| ())?,
            Database::Postgres(pool) => sqlx::query(READ).execute(pool).await.map(|_| ())?,
        }
        Ok(())
    }
    /// Clear the flag only while the sweep that wrote `stamp` owns it. A
    /// newer sweep writes its own stamp with its flag.
    pub(super) async fn clear_own(db: &Database, account: i32, stamp: &str) -> Result<()> {
        let mut t = Self::lock(db, account).await?;
        run!(
            &mut t,
            "UPDATE metadata SET value='0' WHERE key='backup_in_progress'
            AND EXISTS(SELECT 1 FROM metadata WHERE key='last_backup_time' AND value=$1)",
            stamp
        );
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
        let pg = t.pg();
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
            let reference = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>());
            // The column holds 50 characters; PostgreSQL refuses a longer value.
            let emoticon = f.emoticon.as_deref().map(|s| clean::text(pg, s, 50));
            run!(&mut t,"INSERT INTO chat_folders(account_id,id,ref,title,sort_order,created_at,updated_at,emoticon)
                VALUES($1,$2,$3,$4,$5,$6,$6,$7) ON CONFLICT(account_id,id) DO UPDATE SET ref=COALESCE(chat_folders.ref,$3),title=$4,sort_order=$5,updated_at=$6,emoticon=$7",
                a,f.id,&reference,clean::text(pg,&f.title,255),order as i32,Stamp(now),emoticon);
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

    // Only restore the path of the same confirmed file. A replacement
    // must never put its bytes behind the previous version's links.
    // An older release recorded cut downloads as complete, with the short
    // file's size and hash. That hash cannot judge the whole file, so it is
    // dropped when the recorded size differs from Telegram's. The link step
    // then completes the old file only if it is a prefix of the new one.
    pub(super) async fn prior_file(
        &self,
        chat: i64,
        message: i64,
        doc: &Document,
    ) -> Result<Option<Prior>> {
        type Row = (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
            i32,
        );
        let mut tx = Tx::begin(&self.db).await?;
        let row: Option<Row> = rows!(&mut tx, fetch_optional,
            "SELECT telegram_file_id,CASE WHEN type='webpage' THEN COALESCE(mime_type,'') END,
             file_name,file_path,content_hash,file_size,COALESCE(downloaded,0) FROM media
             WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 ORDER BY downloaded DESC,id LIMIT 1",
            self.account,chat,message);
        tx.commit().await?;
        let Some((id, preview, name, Some(path), hash, recorded, downloaded)) = row else {
            return Ok(None);
        };
        if downloaded != 0 {
            self.note_broken_link(chat, message, &path);
        }
        let whole = recorded.and_then(|r| u64::try_from(r).ok()) == Some(doc.size);
        let hash = hash.filter(|_| whole);
        let file = doc.id.to_string();
        // A link preview's cover photo, stored before the preview had a video
        // or by an earlier 10.0 build. The video has the photo's ID. As in
        // 9.x, the stored file stays while it is there, whatever its size.
        let cover = preview.as_deref() == Some("")
            && !doc.mime_type.is_empty()
            && name.as_deref() == Some(&format!("{file}.jpg"));
        Ok(match id.filter(|id| !id.is_empty()) {
            Some(id) if id == file && cover && downloaded != 0 => Some(Prior::Unproven(path, 0)),
            Some(id) if id == file => Some(Prior::Recorded(path, hash)),
            // A row from before file IDs were recorded holds this file only
            // when the ID in its file name says so. As in 9.x, that guess
            // never certifies a row otherwise (db/adapter.py:6138-6142).
            None if downloaded != 0 => Some(
                if ta_messages::stored_media_file_id(None, name.as_deref()) == Some(file.as_str()) {
                    Prior::Legacy(path, hash)
                } else {
                    Prior::Unproven(path, doc.size)
                },
            ),
            _ => None,
        })
    }

    pub(super) async fn duplicate(&self, digest: &str) -> Result<Option<String>> {
        let mut t = Tx::begin(&self.db).await?;
        let row:Option<(String,)>=rows!(&mut t,fetch_optional,
            "SELECT file_path FROM media WHERE account_id=$1 AND content_hash=$2 AND downloaded=1 AND file_path IS NOT NULL
            ORDER BY id LIMIT 1",self.account,digest);
        t.commit().await?;
        Ok(row.map(|r| r.0))
    }

    pub(super) async fn statistics(
        db: &Database,
        account: i32,
        storage: &std::path::Path,
        media: &std::path::Path,
        clock: impl FnOnce() -> Time,
    ) -> Result<()> {
        let (root, media) = (storage.to_owned(), media.to_owned());
        let file = crate::DatabaseFile::of(db).await?;
        let bytes = tokio::task::spawn_blocking(move || {
            crate::media::disk_size(&root, &media, file.as_ref())
        })
        .await
        .map_err(|_| Error::Storage)?;
        // The count of a large archive takes long. Read without the write
        // lock, so that the other writers do not wait for it.
        let mut t = match db {
            Database::Sqlite(p) => Tx::Lite(p.begin().await?),
            Database::Postgres(p) => Tx::Pg(p.begin().await?),
        };
        let (chats,): (i64,) = rows!(&mut t, fetch_one, "SELECT COUNT(*) FROM chats");
        let messages: Vec<(i32, i64, i64)> = rows!(
            &mut t,
            fetch_all,
            "SELECT account_id,chat_id,COUNT(*) FROM messages GROUP BY account_id,chat_id ORDER BY account_id,chat_id"
        );
        let media:Vec<(i32,Option<i64>,i64,i64)>=rows!(&mut t,fetch_all,
            "SELECT account_id,chat_id,COUNT(*),CAST(COALESCE(SUM(file_size),0) AS BIGINT) FROM media WHERE downloaded=1
            GROUP BY account_id,chat_id ORDER BY account_id,chat_id");
        t.commit().await?;
        let counted = iso(clock());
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
        let mut t = Self::lock(db, account).await?;
        t.meta("cached_stats", &stats).await?;
        t.meta("stats_calculated_at", &counted).await?;
        t.commit().await
    }
}

/// What a message's stored media row says about the current file.
pub(super) enum Prior {
    /// The row records this file's ID.
    Recorded(String, Option<String>),
    /// A row from before file IDs were recorded, named for this file.
    Legacy(String, Option<String>),
    /// A downloaded row from before file IDs, not proven to be this file,
    /// with its stored path and the size below which it counts as cut.
    Unproven(String, u64),
}
