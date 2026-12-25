// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use ta_telegram::tl::types as t;

type Stored = (
    Option<String>,
    Time,
    Option<Time>,
    Option<i32>,
    Option<String>,
);

impl Tx {
    pub(super) async fn edit(
        &mut self,
        key: Key,
        m: &t::Message,
        expanded: Option<Value>,
        emoji: &mut BTreeSet<i64>,
    ) -> Result<bool> {
        let Key {
            account: a,
            chat: c,
            id: i,
        } = key;
        let edit_date = wire::edit_date(m);
        if edit_date.is_none()
            && !matches!(
                m.media,
                Some(e::MessageMedia::Poll(_) | e::MessageMedia::WebPage(_))
            )
        {
            return Ok(false);
        }
        let row: Option<Stored> = rows!(
            self,
            fetch_optional,
            "SELECT text,date,edit_date,edit_hide,raw_data FROM messages
             WHERE account_id=$1 AND chat_id=$2 AND id=$3 AND is_deleted=0",
            a,
            c,
            i
        );
        let Some((old, date, edited, hidden, stored)) = row else {
            return Ok(false);
        };
        let mut raw = match stored.as_deref() {
            None | Some("") => json!({}),
            Some(s) => clean::read_json(s).map_err(|_| Error::Invalid)?,
        };
        if !raw.is_object() {
            return Err(Error::Invalid);
        }
        let pg = self.pg();
        clean::json(pg, &mut raw);
        let mut dirty = false;
        let mut applied = false;
        let mut snapshot = wire::snapshot(m, expanded);
        clean::json(pg, &mut snapshot);
        let incoming = &snapshot["raw_data"];
        // Read everything stored before the first write. The caller then leaves
        // out a damaged row (Error::Invalid) without undoing a half-made edit.
        let observed = ta_messages::observed_snapshot_states(incoming);
        let mut newest = json!({});
        for (kind, _) in ta_messages::SNAPSHOT_RAW_KEYS {
            if observed.get(kind).is_none() {
                continue;
            }
            let latest: Option<(String,)> = rows!(self,fetch_optional,
                "SELECT payload FROM message_snapshots WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND kind=$4
                 ORDER BY observed_at DESC,id DESC LIMIT 1",a,c,i,kind);
            if let Some((payload,)) = latest {
                newest[kind] = clean::read_json(&payload).map_err(|_| Error::Invalid)?;
                clean::json(pg, &mut newest[kind]);
            }
        }
        if let Some(remote) = edit_date {
            if Some(remote) == edited {
                if hidden.is_none() {
                    run!(
                        self,
                        "UPDATE messages SET edit_hide=$4 WHERE account_id=$1 AND chat_id=$2 AND id=$3 AND edit_hide IS NULL",
                        a,
                        c,
                        i,
                        i32::from(m.edit_hide)
                    );
                }
            } else if edited.is_none_or(|t| remote > t) {
                let since = if hidden == Some(1) {
                    date
                } else {
                    edited.unwrap_or(date)
                };
                let replaced = self.replace_media(key, m, since).await?;
                // A truncated prefix cannot displace the full caption or its
                // formatting. A different prefix is evidence of a real rewrite.
                let rendered = snapshot["text"].as_str().ok_or(Error::Invalid)?;
                let truncated = snapshot["text_may_be_truncated"] == true
                    && old.as_deref().unwrap_or_default().starts_with(rendered);
                let text = if truncated {
                    old.as_deref()
                } else {
                    Some(rendered)
                };
                let formatting = !truncated
                    && !m.edit_hide
                    && ["entities", "rich_message"]
                        .iter()
                        .any(|&k| raw.get(k).is_some_and(|v| v != &incoming[k]));
                if replaced || text != old.as_deref() || formatting {
                    self.version(key, old.as_deref(), since, &raw).await?;
                    run!(
                        self,
                        "UPDATE messages SET text=$4,edit_date=$5,edit_hide=$6
                        WHERE account_id=$1 AND chat_id=$2 AND id=$3",
                        a,
                        c,
                        i,
                        text,
                        Stamp(remote),
                        i32::from(m.edit_hide)
                    );
                    applied = true;
                }
                if !truncated {
                    for k in ["entities", "rich_message"] {
                        if applied || raw.get(k).is_none() {
                            if let Some(value) = incoming.get(k) {
                                raw[k] = value.clone();
                                dirty = true;
                            } else if raw.as_object_mut().unwrap().remove(k).is_some() {
                                dirty = true;
                            }
                        }
                    }
                }
            }
        }
        let plan = ta_messages::snapshot_plan(&raw, &newest, &observed);
        for (kind, payload) in plan.rows {
            run!(self,"INSERT INTO message_snapshots(account_id,chat_id,message_id,kind,payload,observed_at,source)
                VALUES($1,$2,$3,$4,$5,$6,'sync')",a,c,i,kind,payload.to_string(),Stamp(now()));
        }
        for (k, v) in plan.fills.as_object().unwrap() {
            raw[k] = v.clone();
            dirty = true;
        }
        if dirty {
            emoji.extend(ta_messages::custom_emoji_ids_from_entities(
                &raw["entities"],
            ));
            run!(
                self,
                "UPDATE messages SET raw_data=$4 WHERE account_id=$1 AND chat_id=$2 AND id=$3",
                a,
                c,
                i,
                raw.to_string()
            );
        }
        Ok(applied)
    }

    async fn version(
        &mut self,
        key: Key,
        text: Option<&str>,
        since: Time,
        raw: &Value,
    ) -> Result<()> {
        // As in 9.x, a version that cannot be stored costs only itself.
        run!(self, "SAVEPOINT message_version");
        if let Err(e) = self.write_version(key, text, since, raw).await {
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

    async fn write_version(
        &mut self,
        Key {
            account: a,
            chat: c,
            id: i,
        }: Key,
        text: Option<&str>,
        since: Time,
        raw: &Value,
    ) -> Result<()> {
        let entities = raw
            .get("entities")
            .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()));
        let tree = raw.get("rich_message").filter(|v| v.is_object());
        let mut payload = json!({"chat_id":c,"date":since.format("%FT%T%.6f").to_string(),"message_id":i,"text":text});
        // Python's frozen hash excludes formatting except on a same-text collision.
        for salted in [false, true] {
            if salted {
                payload["entities"] = json!(entities);
            }
            payload.sort_all_objects();
            let hash = hex::encode(Sha256::digest(payload.to_string()));
            let added = run!(
                self,
                "INSERT INTO message_versions(account_id,chat_id,message_id,text,date,change_hash,
                captured_at,source,entities,rich_message) VALUES($1,$2,$3,$4,$5,$6,$7,'sync',$8,$9)
                ON CONFLICT(account_id,change_hash) DO NOTHING",
                a,
                c,
                i,
                text,
                Stamp(since),
                &hash,
                Stamp(now()),
                entities.map(Value::to_string),
                tree.map(Value::to_string)
            );
            if added > 0 || salted {
                break;
            }
            let (prior, source): (Option<String>, Option<String>) = rows!(
                self,
                fetch_one,
                "SELECT entities,source FROM message_versions WHERE account_id=$1 AND change_hash=$2",
                a,
                hash
            );
            let prior = prior.and_then(|s| serde_json::from_str::<Value>(&s).ok());
            if source.is_none() || prior.as_ref() == entities {
                break;
            }
        }
        Ok(())
    }

    // Keep the previous file and any transcript reachable at the old ID.
    // A new identity starts as pending. No file I/O under the account lock.
    async fn replace_media(
        &mut self,
        Key {
            account: a,
            chat: c,
            id: i,
        }: Key,
        m: &t::Message,
        since: Time,
    ) -> Result<bool> {
        let (kind, file) = match &m.media {
            Some(e::MessageMedia::Photo(p)) => {
                let Some(e::Photo::Photo(p)) = &p.photo else {
                    return Ok(false);
                };
                ("photo", p.id)
            }
            Some(e::MessageMedia::Document(d)) => {
                let Some(e::Document::Document(d)) = &d.document else {
                    return Ok(false);
                };
                (category(&d.attributes), d.id)
            }
            Some(e::MessageMedia::WebPage(w)) => {
                let e::WebPage::Page(page) = &w.webpage else {
                    return Ok(false);
                };
                match (&page.photo, &page.document) {
                    (Some(e::Photo::Photo(p)), _) => ("webpage", p.id),
                    (_, Some(e::Document::Document(d))) => ("webpage", d.id),
                    _ => return Ok(false),
                }
            }
            _ => return Ok(false),
        };
        type Current = (String, Option<String>, Option<String>, Option<String>);
        let row: Option<Current> = rows!(self,fetch_optional,
            "SELECT id,type,telegram_file_id,file_name FROM media WHERE account_id=$1 AND chat_id=$2 AND message_id=$3
             ORDER BY downloaded DESC,id LIMIT 1",a,c,i);
        let Some((old, old_kind, recorded, name)) = row else {
            return Ok(false);
        };
        // Telegram can refresh a link's preview without a media edit.
        if file == 0 || (kind == "webpage" && old_kind.as_deref() == Some(kind)) {
            return Ok(false);
        }
        let Some(previous) =
            ta_messages::stored_media_file_id(recorded.as_deref(), name.as_deref())
        else {
            return Ok(false);
        };
        // The shared filename parser accepts up to 20 digits. Keep the
        // exact identity for comparisons and history, including leading zeros.
        let file = file.to_string();
        let digits = previous.strip_prefix('-').unwrap_or(previous);
        if !digits.bytes().all(|b| b.is_ascii_digit()) || digits.bytes().all(|b| b == b'0') {
            return Ok(false);
        }
        if previous == file {
            // Classification can change independently of file identity. Keep
            // the row key and any pending retry state for the same file.
            if old_kind.as_deref() != Some(kind) {
                run!(
                    self,
                    "UPDATE media SET type=$5 WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4",
                    a,
                    c,
                    i,
                    old,
                    kind
                );
            }
            return Ok(false);
        }
        let prefix = format!("{c}_{i}_{kind}_v");
        let versions:Vec<(String,)> = rows!(self,fetch_all,
            "SELECT id FROM media WHERE account_id=$1 AND id LIKE $2
             UNION ALL SELECT media_id FROM media_versions WHERE account_id=$1 AND media_id LIKE $2",
             a,format!("{prefix}%"));
        let n = versions
            .iter()
            .filter_map(|(v,)| v.strip_prefix(&prefix)?.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(Error::Invalid)?;
        let stamp = now();
        run!(self,"INSERT INTO media_versions(account_id,chat_id,message_id,media_id,type,telegram_file_id,
            file_path,file_name,file_size,mime_type,width,height,duration,content_hash,downloaded,download_date,
            skip_reason,first_seen,date,captured_at,source)
            SELECT account_id,chat_id,message_id,id,type,$7,file_path,file_name,file_size,mime_type,
            width,height,duration,content_hash,downloaded,download_date,skip_reason,created_at,$5,$6,'sync' FROM media
            WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4",a,c,i,&old,Stamp(since),Stamp(stamp),previous);
        run!(self,"UPDATE media SET id=$5,type=$6,telegram_file_id=$7,file_path=NULL,file_name=NULL,
            file_size=NULL,mime_type=NULL,width=NULL,height=NULL,duration=NULL,content_hash=NULL,downloaded=0,
            download_attempts=0,download_date=NULL,skip_reason=NULL,created_at=$8
            WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND id=$4",
            a,c,i,old,format!("{prefix}{n}"),kind,file,Stamp(stamp));
        Ok(true)
    }
}
fn category(attrs: &[e::DocumentAttribute]) -> &'static str {
    use e::DocumentAttribute as A;
    if attrs.iter().any(|a| matches!(a, A::Sticker(_))) {
        return "sticker";
    }
    let mut animated = false;
    for attr in attrs {
        match attr {
            A::Animated => animated = true,
            A::Video(v) if v.round_message => return "video_note",
            A::Video(_) if animated => return "animation",
            A::Video(_) => return "video",
            A::Audio(a) => return if a.voice { "voice" } else { "audio" },
            _ => {}
        }
    }
    if animated { "animation" } else { "document" }
}
