// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

type Row = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<i32>,
    Option<i32>,
    Option<i32>,
    Option<String>,
);

impl Previews {
    /// The message is already durable. Match both its payload and the previous
    /// media pointer again at publication, without holding a writer over RPC.
    pub async fn capture(
        &mut self,
        db: &Database,
        account: i32,
        config: &AccountScopedConfig<'_>,
        source: Option<&impl Source>,
        loc: Location,
    ) -> Result<Option<Value>, sqlx::Error> {
        let listener = matches!(self.mode, Mode::Listener { .. });
        let (chat, id, kind) = (loc.chat, loc.id, loc.kind);
        if !config.should_download_media_for_chat(chat)
            || (listener && !config.base.listener.listen_new_messages_media)
        {
            return Ok(None);
        }
        let row: Option<Row> = with_pool!(db,p,sqlx::query_as(
            "SELECT m.raw_data,f.id,f.type,f.file_name,f.file_path,f.file_size,f.mime_type,f.width,f.height,f.downloaded,f.telegram_file_id
             FROM messages m LEFT JOIN media f ON f.account_id=m.account_id AND f.chat_id=m.chat_id AND f.message_id=m.id
             WHERE m.account_id=$1 AND m.chat_id=$2 AND m.id=$3 AND m.raw_data IS NOT NULL
             ORDER BY f.downloaded DESC,f.id LIMIT 1")
            .bind(account).bind(chat).bind(id).fetch_optional(p).await?);
        let Some((raw, storage, prior, name, path, size, mime, width, height, downloaded, file_id)) =
            row
        else {
            return Ok(None);
        };
        if prior.as_deref().is_some_and(|k| k != kind)
            || file_id.as_deref().is_some_and(|s| !s.is_empty())
            || (storage.is_none() && !listener)
        {
            return Ok(None);
        }
        let preview = name
            .as_deref()
            .filter(|n| ta_messages::is_map_preview_name(n));
        if let Some(filename) = preview {
            if listener {
                return Ok(Some(
                    json!({"id":storage,"type":kind,"file_name":name,"file_path":path,"file_size":size,"mime_type":mime,
                    "width":width,"height":height,"downloaded":downloaded==Some(1)}),
                ));
            }
            if kind != "geo_live"
                || loc
                    .point
                    .as_ref()
                    .is_none_or(|point| filename.starts_with(&stem(point)))
            {
                return Ok(None);
            }
        } else if downloaded == Some(1) {
            return Ok(None);
        }
        let Ok(payload) = serde_json::from_str::<Value>(&raw) else {
            return Ok(None);
        };
        let Some(card) = payload.get(kind) else {
            return Ok(None);
        };
        if let Some(p) = &loc.point
            && (!same(&card["lat"], p.lat) || !same(&card["long"], p.long))
        {
            return Ok(None);
        }
        let image = match self
            .picture(
                source,
                &config.base.media_path,
                &loc,
                config.base.media.media_flood_sleep_threshold,
            )
            .await
        {
            Outcome::Saved(image) => image,
            Outcome::Unavailable if !listener && preview.is_none() => {
                with_pool!(db,live false,tx,sqlx::query("UPDATE media SET skip_reason=$6
                    WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4 AND type=$5 AND downloaded=0
                    AND EXISTS (SELECT 1 FROM messages WHERE account_id=$1 AND chat_id=$2 AND id=$3 AND raw_data=$7)")
                    .bind(account).bind(chat).bind(id).bind(&storage).bind(kind).bind(ta_messages::MAP_NOT_SERVED_REASON)
                    .bind(&raw).execute(&mut *tx).await?.rows_affected());
                return Ok(None);
            }
            _ => return Ok(None),
        };
        let key = storage
            .clone()
            .unwrap_or_else(|| format!("{chat}_{id}_{kind}"));
        let Some(path) = image.path.to_str() else {
            return Ok(None);
        };
        let now = ta_db::Stamp(ta_clock::now().naive_utc());
        // PostgreSQL checks the payload against the statement's snapshot.
        // Lock the message so an edit committed meanwhile is seen first.
        macro_rules! publish {
            ($lock:literal) => {
                concat!("INSERT INTO media(account_id,chat_id,message_id,id,type,file_name,file_path,file_size,mime_type,width,height,downloaded,download_date,created_at)
             SELECT $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,1,$12,$12
             FROM messages m WHERE account_id=$1 AND chat_id=$2 AND id=$3 AND raw_data=$13
             AND (EXISTS (SELECT 1 FROM media WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$14)
                  OR ($14 IS NULL AND NOT EXISTS (SELECT 1 FROM media WHERE account_id=$1 AND chat_id=$2 AND message_id=$3)))",
             $lock, "
             ON CONFLICT(account_id,id) DO UPDATE SET file_name=$6,file_path=$7,file_size=$8,mime_type=$9,width=$10,height=$11,
                downloaded=1,download_date=$12,skip_reason=NULL,content_hash=NULL
             WHERE media.chat_id=$2 AND media.message_id=$3 AND media.type=$5 AND media.id=$14
               AND NULLIF(media.telegram_file_id,'') IS NULL AND COALESCE(media.file_name,'')=COALESCE($15,'')")
            };
        }
        let sql = match db {
            Database::Sqlite(_) => publish!(""),
            Database::Postgres(_) => publish!(" FOR UPDATE OF m"),
        };
        let written = with_pool!(
            db,
            live listener,
            tx,
            sqlx::query(sql)
                .bind(account)
                .bind(chat)
                .bind(id)
                .bind(&key)
                .bind(kind)
                .bind(&image.name)
                .bind(path)
                .bind(image.size)
                .bind(image.mime)
                .bind(WIDTH * SCALE)
                .bind(HEIGHT * SCALE)
                .bind(now)
                .bind(&raw)
                .bind(&storage)
                .bind(&name)
                .execute(&mut *tx)
                .await?
                .rows_affected()
        );
        Ok((written==1).then(||json!({"id":key,"type":kind,"file_name":image.name,"file_path":path,"file_size":image.size,
            "mime_type":image.mime,"width":WIDTH*SCALE,"height":HEIGHT*SCALE,"downloaded":true})))
    }
}

// JSON decoding can differ by an ulp from the original TL double.
fn same(value: &Value, expected: f64) -> bool {
    value.as_f64().is_some_and(|n| (n - expected).abs() < 1e-12)
}
