use crate::db::{Sql, Tx, checked, civil, execute, from_civil, rows};
use chrono::NaiveDateTime;
use ta_db::clean;
use ta_import::{ChatKey, media::Media};

// Pending backup rows can have no path, filename, type or size. They must
// still participate in the other-id guard and in gallery selection.
type Row = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<i32>,
    Option<i32>,
    Option<i32>,
    i32,
    Option<NaiveDateTime>,
    Option<String>,
);

pub(super) async fn load(tx: &mut Tx, key: ChatKey, message_id: i64) -> Sql<Vec<Media>> {
    let found: Vec<Row> = rows!(tx, fetch_all,
        "SELECT id,type,file_name,file_path,file_size,mime_type,width,height,duration,downloaded,download_date,
            content_hash
         FROM media WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 ORDER BY downloaded DESC,id",
         checked::<_, i32>(key.account_id)?, key.chat_id, message_id);
    found
        .into_iter()
        .map(
            |(
                id,
                kind,
                name,
                path,
                size,
                mime_type,
                width,
                height,
                duration,
                downloaded,
                date,
                hash,
            )| {
                Ok(Media {
                    id,
                    message_id,
                    kind: kind.unwrap_or_default(),
                    file_name: name.unwrap_or_default(),
                    file_path: path.unwrap_or_default(),
                    file_size: checked(size.unwrap_or_default())?,
                    mime_type,
                    width: width.map(checked).transpose()?,
                    height: height.map(checked).transpose()?,
                    duration: duration.map(checked).transpose()?,
                    downloaded: downloaded != 0,
                    download_date: date.map(civil).transpose()?,
                    content_hash: hash,
                })
            },
        )
        .collect()
}

/// `seen` is the row as the import read it, for a refresh or for new bytes
/// over a file that was reusable then. It must still be the archived row.
pub(super) async fn publish(
    tx: &mut Tx,
    key: ChatKey,
    row: &Media,
    mode: Write,
    seen: Option<&Media>,
) -> Sql<bool> {
    let account: i32 = checked(key.account_id)?;
    // SQLite holds BEGIN IMMEDIATE. On PostgreSQL backup's foreign key
    // takes a key-share lock on this message when inserting its media.
    // Wait for that writer, then recheck in a fresh READ COMMITTED query.
    if let Tx::Pg(t) = tx {
        sqlx::query(
            "SELECT id FROM messages WHERE account_id=$1 AND chat_id=$2 AND id=$3 FOR UPDATE",
        )
        .bind(account)
        .bind(key.chat_id)
        .bind(row.message_id)
        .fetch_one(&mut **t)
        .await?;
    }
    let (occupied,): (bool,) = rows!(
        tx,
        fetch_one,
        "SELECT EXISTS (SELECT 1 FROM media WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id<>$4)",
        account,
        key.chat_id,
        row.message_id,
        &row.id
    );
    if occupied {
        return Ok(false);
    }
    // A refresh writes back the type and path the import verified, and a
    // replacement writes new bytes there. Backup may have changed either
    // since, a repair may have requeued or replaced the file (new size or
    // hash), or cleanup may have removed the row; keep what they wrote.
    // Lock the row on PostgreSQL, since those updates need not touch the
    // message lock.
    if let Some(seen) = seen {
        if let Tx::Pg(t) = tx {
            sqlx::query("SELECT 1 FROM media WHERE account_id=$1 AND id=$2 FOR UPDATE")
                .bind(account)
                .bind(&seen.id)
                .fetch_optional(&mut **t)
                .await?;
        }
        let changed: Option<(bool,)> = rows!(
            tx,
            fetch_optional,
            "SELECT type IS DISTINCT FROM $3 OR file_path IS DISTINCT FROM $4 OR downloaded<>1
                OR COALESCE(file_size,0)<>$5 OR content_hash IS DISTINCT FROM $6
             FROM media WHERE account_id=$1 AND id=$2",
            account,
            &seen.id,
            &seen.kind,
            &seen.file_path,
            checked::<_, i64>(seen.file_size)?,
            &seen.content_hash
        );
        // A row removed since verification stays removed.
        if changed.is_none_or(|(changed,)| changed) {
            return Ok(false);
        }
    }
    save(tx, key, row, mode).await?;
    Ok(true)
}

pub(super) enum Write {
    Metadata,
    Replacement,
}

pub(super) async fn save(tx: &mut Tx, key: ChatKey, row: &Media, mode: Write) -> Sql<()> {
    let size: Option<i64> = (row.file_size != 0 || row.downloaded)
        .then(|| checked(row.file_size))
        .transpose()?;
    // Unknown, as in 9.x, rather than a false number.
    let number = |n: Option<u64>| n.and_then(|n| i32::try_from(n).ok());
    let text = |s, limit| clean::text(tx.pg(), s, limit);
    let mime = row.mime_type.as_deref().map(|s| text(s, 100));
    let name = text(&row.file_name, 255);
    execute!(
        tx,
        "INSERT INTO media(account_id,id,chat_id,message_id,type,file_name,file_path,file_size,
            mime_type,width,height,duration,downloaded,download_date)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)
        ON CONFLICT(account_id,id) DO UPDATE SET
            chat_id=excluded.chat_id,message_id=excluded.message_id,type=excluded.type,
            file_name=COALESCE(excluded.file_name,media.file_name),
            file_path=COALESCE(excluded.file_path,media.file_path),
            file_size=COALESCE(excluded.file_size,media.file_size),
            content_hash=CASE WHEN NOT $15
                AND (excluded.file_path IS NULL OR excluded.file_path=media.file_path)
                THEN media.content_hash END,
            mime_type=CASE WHEN NOT $15
                AND (excluded.file_path IS NULL OR excluded.file_path=media.file_path)
                THEN COALESCE(excluded.mime_type,media.mime_type) ELSE excluded.mime_type END,
            width=CASE WHEN NOT $15
                AND (excluded.file_path IS NULL OR excluded.file_path=media.file_path)
                THEN COALESCE(excluded.width,media.width) ELSE excluded.width END,
            height=CASE WHEN NOT $15
                AND (excluded.file_path IS NULL OR excluded.file_path=media.file_path)
                THEN COALESCE(excluded.height,media.height) ELSE excluded.height END,
            duration=CASE WHEN NOT $15
                AND (excluded.file_path IS NULL OR excluded.file_path=media.file_path)
                THEN COALESCE(excluded.duration,media.duration) ELSE excluded.duration END,
            downloaded=excluded.downloaded,
            download_date=COALESCE(excluded.download_date,media.download_date),
            skip_reason=CASE WHEN excluded.downloaded=1 THEN NULL ELSE media.skip_reason END",
        checked::<_, i32>(key.account_id)?,
        &row.id,
        key.chat_id,
        row.message_id,
        &row.kind,
        (!name.is_empty()).then_some(&*name),
        (!row.file_path.is_empty()).then_some(&row.file_path),
        size,
        mime.as_deref(),
        number(row.width),
        number(row.height),
        number(row.duration),
        i32::from(row.downloaded),
        row.download_date.map(from_civil).transpose()?,
        matches!(mode, Write::Replacement)
    );
    Ok(())
}
