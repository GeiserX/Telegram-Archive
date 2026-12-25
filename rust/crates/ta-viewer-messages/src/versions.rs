use crate::{
    Chat, Result,
    db::{Args, number},
    media::{decode, document_ids},
};
use axum::Json;
use serde_json::{Value, json};

pub async fn versions(mut chat: Chat) -> Result<Json<Vec<Value>>> {
    let message = chat.params.int("message_id");
    let limit = chat.params.int("limit").unwrap_or(100);
    chat.params.finish()?;
    let message = message.ok_or_else(crate::Error::internal)?;
    let args = || {
        let mut args = Args::scoped(&chat);
        args.id(message);
        args.id(limit);
        args
    };
    let mut versions = args()
        .rows(
            chat.db(),
            "SELECT chat_id,message_id,text,date,captured_at,source,entities,rich_message
        FROM message_versions WHERE account_id=$1 AND chat_id=$2 AND message_id=$3
        ORDER BY date DESC,id DESC LIMIT $4",
        )
        .await?;
    for v in &mut versions {
        let mut entities = decode(&v["entities"]);
        document_ids(&mut entities);
        v["entities"] = if entities.as_array().is_some_and(|a| !a.is_empty()) {
            entities
        } else {
            Value::Null
        };
        let rich = decode(&v["rich_message"]);
        v["rich_message"] = if rich.as_object().is_some_and(|o| !o.is_empty()) {
            rich
        } else {
            Value::Null
        };
    }
    // Assign stable URL numbers in capture order before applying the limit.
    let earlier=args().rows(chat.db(),"SELECT ROW_NUMBER() OVER (ORDER BY id) AS num,type,file_name,file_path,
        file_size,mime_type,width,height,duration,downloaded,skip_reason,first_seen,date,captured_at,source
        FROM media_versions WHERE account_id=$1 AND chat_id=$2 AND message_id=$3
        ORDER BY date DESC,id DESC LIMIT $4").await?;
    for mut media in earlier {
        let index = number(&media, "num")?;
        let fields = media.as_object_mut().unwrap();
        fields.remove("num");
        let path = fields.remove("file_path").unwrap_or_default();
        let downloaded =
            !chat.principal.no_download && media["downloaded"].as_i64().is_some_and(|n| n != 0);
        media["downloaded"] = json!(downloaded);
        if chat.principal.no_download {
            media["no_download"] = json!(true);
        }
        media["url"] = if downloaded && path.as_str().is_some_and(|s| !s.is_empty()) {
            json!(format!("/media/{}/{message}_v{index}", chat.reference))
        } else {
            Value::Null
        };
        let i = versions
            .iter()
            .position(|v| v["date"] == media["date"])
            .unwrap_or_else(|| {
                versions.push(json!({"chat_id":chat.id,"message_id":message,"text":null,
                "date":media["date"],"captured_at":media["captured_at"],"source":media["source"],
                "entities":null,"rich_message":null,"media_only":true}));
                versions.len() - 1
            });
        let version = &mut versions[i];
        if version["media"].is_null() {
            version["media"] = json!([]);
        }
        version["media"].as_array_mut().unwrap().push(media);
    }
    versions.sort_by(|a, b| b["date"].as_str().cmp(&a["date"].as_str()));
    versions.truncate(limit as usize);
    Ok(Json(versions))
}
