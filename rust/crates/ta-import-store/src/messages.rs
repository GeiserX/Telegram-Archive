use crate::db::{Sql, Stamp, Tx, civil, execute, from_civil, now, rows};
use chrono::NaiveDateTime;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use ta_db::clean;
use ta_import::{Message, archive_json};

type Object = Map<String, Value>;
type Archived = (
    Option<String>,
    NaiveDateTime,
    Option<NaiveDateTime>,
    Option<i32>,
    Option<i64>,
    Option<String>,
    Option<i64>,
    i32,
    Option<String>,
);

pub(super) async fn upsert(tx: &mut Tx, account: i32, chat: i64, mut m: Message) -> Sql<()> {
    let pg = tx.pg();
    clean::fix(pg, &mut m.text, usize::MAX);
    if let Some(name) = &mut m.sender_name {
        clean::fix(pg, name, usize::MAX);
    }
    let mut raw = Value::Object(std::mem::take(&mut m.raw_data));
    clean::json(pg, &mut raw);
    if let Value::Object(raw) = raw {
        m.raw_data = raw;
    }
    if let Tx::Pg(t) = tx {
        clean::fit(t, &mut m.text).await?;
    }
    let m = &m;
    let sender = m
        .sender_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let sent = from_civil(m.date)?;
    let edited = m.edit_date.map(from_civil).transpose()?;
    let inserted = execute!(
        tx,
        "INSERT INTO messages(account_id,chat_id,id,date,sender_id,sender_name,text,
            reply_to_msg_id,edit_date,raw_data,is_outgoing,is_pinned,created_at)
        VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,0,$12)
        ON CONFLICT(account_id,chat_id,id) DO NOTHING",
        account,
        chat,
        m.id,
        sent,
        m.sender_id,
        sender,
        &m.text,
        m.reply_to_msg_id,
        edited,
        archive_json(&m.raw_data).expect("JSON object"),
        i32::from(m.is_outgoing.unwrap_or(false)),
        now()
    );
    if inserted != 0 {
        return Ok(());
    }

    // SQLite already holds the write reservation. PostgreSQL needs a lock
    // before deciding whether the archived text is still the one to version.
    macro_rules! select_row {
        ($conn:expr, $lock:literal) => {
            sqlx::query_as(concat!(
                "SELECT text,date,edit_date,edit_hide,sender_id,sender_name,reply_to_msg_id,
                 is_outgoing,raw_data FROM messages WHERE account_id=$1 AND chat_id=$2 AND id=$3",
                $lock
            ))
            .bind(account)
            .bind(chat)
            .bind(m.id)
            .fetch_optional(&mut **$conn)
            .await?
        };
    }
    let row: Option<Archived> = match tx {
        Tx::Lite(t) => select_row!(t, ""),
        Tx::Pg(t) => select_row!(t, " FOR UPDATE"),
    };
    let Some((text, date, edit, hide, sender_id, sender_name, reply, outgoing, raw)) = row else {
        return Ok(());
    };
    let mut merged = Message {
        id: m.id,
        date: civil(date)?,
        edit_date: edit.map(civil).transpose()?,
        text: text.clone().unwrap_or_default(),
        sender_id,
        sender_name: sender_name.clone(),
        reply_to_msg_id: reply,
        is_outgoing: Some(outgoing != 0),
        raw_data: Object::new(),
    };
    let mut incoming = m.clone();
    incoming.sender_name = sender.map(str::to_owned);
    // The projection cannot distinguish null text, hidden edits or a malformed
    // JSON blob. Apply the database-specific cases outside merge_into.
    incoming.raw_data.clear();
    incoming.merge_into(&mut merged);
    let changed = merged.text != text.as_deref().unwrap_or_default();
    let new_edit = merged.edit_date.map(from_civil).transpose()?;
    let new_outgoing = i32::from(merged.is_outgoing.unwrap_or(false));
    let old = match raw.as_deref() {
        None | Some("") => Some(Object::new()),
        Some(s) => serde_json::from_str::<Object>(&clean::json_text(pg, s)).ok(),
    };
    let mut fill_poll = false;
    if old.as_ref().is_some_and(|o| !o.contains_key("poll"))
        && m.raw_data
            .get("poll")
            .and_then(|p| p["answers"].as_array())
            .is_some_and(|a| !a.is_empty())
    {
        let snapshots: Vec<(String,)> = rows!(
            tx,
            fetch_all,
            "SELECT payload FROM message_snapshots WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND kind='poll'",
            account,
            chat,
            m.id
        );
        fill_poll = !snapshots
            .iter()
            .any(|(s,)| serde_json::from_str::<Object>(s).is_ok());
    }
    let replacement = extras(old.as_ref(), &m.raw_data, changed, fill_poll);
    if !changed
        && sent.0 == date
        && new_edit.map(|t| t.0) == edit
        && merged.sender_id == sender_id
        && merged.sender_name == sender_name
        && merged.reply_to_msg_id == reply
        && new_outgoing == outgoing
        && replacement.is_none()
    {
        return Ok(());
    }
    if changed {
        let since = if hide.unwrap_or_default() != 0 {
            date
        } else {
            edit.unwrap_or(date)
        };
        let version = Version {
            account,
            chat,
            id: m.id,
            text: text.as_deref(),
            since,
            raw: old.as_ref(),
        };
        version.record(tx).await?;
    }
    let new_hide = if new_edit.map(|t| t.0) == edit {
        hide
    } else {
        None
    };
    let new_text = if changed {
        Some(merged.text.as_str())
    } else {
        text.as_deref()
    };
    execute!(tx, "UPDATE messages SET date=$4,sender_id=$5,sender_name=$6,text=$7,reply_to_msg_id=$8,
        edit_date=$9,edit_hide=$10,raw_data=$11,is_outgoing=$12 WHERE account_id=$1 AND chat_id=$2 AND id=$3",
        account, chat, m.id, sent, merged.sender_id, &merged.sender_name, new_text, merged.reply_to_msg_id,
        new_edit, new_hide, replacement.as_ref().or(raw.as_ref()), new_outgoing);
    Ok(())
}

// Desktop observes only a few fields. Keep unrelated archive metadata,
// captured cards and formatting that still belongs to the current text.
fn extras(
    old: Option<&Object>,
    incoming: &Object,
    changed: bool,
    fill_poll: bool,
) -> Option<String> {
    const PROTECTED: [&str; 14] = [
        "forward_from_name",
        "contact",
        "geo",
        "poll",
        "venue",
        "dice",
        "invoice",
        "story",
        "giveaway",
        "giveaway_results",
        "geo_live",
        "game",
        "unsupported",
        "webpage",
    ];
    let old = old?;
    let mut out = old.clone();
    for (key, value) in incoming {
        match key.as_str() {
            "webpage" => continue,
            "poll" if !fill_poll => continue,
            "entities" | "rich_message" if changed || old.contains_key(key) => continue,
            "entities" if value.as_array().is_some_and(Vec::is_empty) => continue,
            name if PROTECTED.contains(&name) && old.contains_key(key) => continue,
            _ => {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    if changed {
        out.remove("entities");
        out.remove("rich_message");
    }
    (&out != old).then(|| archive_json(&out).expect("JSON object"))
}

struct Version<'a> {
    account: i32,
    chat: i64,
    id: i64,
    text: Option<&'a str>,
    since: NaiveDateTime,
    raw: Option<&'a Object>,
}

impl Version<'_> {
    /// As in 9.x, a version that cannot be stored costs only itself.
    async fn record(&self, tx: &mut Tx) -> Sql<()> {
        execute!(tx, "SAVEPOINT message_version");
        if self.write(tx).await.is_err() {
            execute!(tx, "ROLLBACK TO SAVEPOINT message_version");
            // Driver errors can contain private archive values.
            ta_say::say!(
                Warn,
                "db.adapter",
                "Could not record a message version; message update continues"
            );
        }
        execute!(tx, "RELEASE SAVEPOINT message_version");
        Ok(())
    }

    async fn write(&self, tx: &mut Tx) -> Sql<()> {
        let entities = self
            .raw
            .and_then(|o| o.get("entities"))
            .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()));
        let rich = self
            .raw
            .and_then(|o| o.get("rich_message"))
            .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()));
        let mut identity = json!({"chat_id":self.chat,"message_id":self.id,"text":self.text,
            "date":self.since.format("%FT%T%.6f").to_string()});
        for formatted in [false, true] {
            // Python's frozen identity uses compact, recursively sorted UTF-8.
            identity.sort_all_objects();
            let hash = hex::encode(Sha256::digest(identity.to_string()));
            let added = execute!(tx, "INSERT INTO message_versions(account_id,chat_id,message_id,text,date,change_hash,
                    captured_at,entities,source,rich_message)
                VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT(account_id,change_hash) DO NOTHING",
                self.account, self.chat, self.id, self.text, Stamp(self.since), &hash, now(),
                entities.map(Value::to_string), Message::VERSION_SOURCE, rich.map(Value::to_string));
            if added != 0 {
                break;
            }
            // A suppressed write is safe only when the version exists.
            let (saved, source): (Option<String>, Option<String>) = rows!(
                tx,
                fetch_one,
                "SELECT entities,source FROM message_versions WHERE account_id=$1 AND change_hash=$2",
                self.account,
                &hash
            );
            if formatted || source.is_none() {
                break;
            }
            let saved = saved
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()));
            if saved.as_ref() == entities {
                break;
            }
            identity["entities"] = json!(entities);
        }
        Ok(())
    }
}
