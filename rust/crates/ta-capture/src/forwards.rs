// SPDX-License-Identifier: GPL-3.0-or-later
//! The name of a forward's origin that a history page does not carry.
//!
//! Only this account's own sources count: its chat with the origin, then its
//! own session. As 9.16.1, a name that only another account of the archive
//! stored is not used, so the shared `users` table is never read. Unlike 9.x,
//! nothing is requested from Telegram: the forward then keeps the id alone.
use crate::mapping::{Names, marked};
use serde_json::json;
use std::collections::HashMap;
use ta_db::Database;
use ta_telegram::{Backup, tl::enums as e};

fn origin(message: &e::Message, names: &Names) -> Option<i64> {
    let e::Message::Message(m) = message else {
        return None;
    };
    let Some(e::MessageFwdHeader::Header(f)) = &m.fwd_from else {
        return None;
    };
    let id = marked(f.from_id.as_ref()?).ok()?;
    let mut known = [f.from_name.as_ref(), names.get(&id)].into_iter().flatten();
    known.all(|name| name.trim().is_empty()).then_some(id)
}

/// The origins that neither their message nor its page names.
pub fn unnamed_forwards(messages: &[e::Message], names: &Names) -> Vec<i64> {
    let mut ids: Vec<_> = messages.iter().filter_map(|m| origin(m, names)).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// What the account's own session knows these ids as.
pub async fn session_names(source: &Backup<'_>, ids: &[i64]) -> Names {
    let mut names = Names::new();
    for &id in ids {
        if let Ok(Some(name)) = source.known_name(id).await {
            names.insert(id, name);
        }
    }
    names
}

/// Give each unnamed forward the name that `account` knows for its origin.
pub async fn name_forwards(
    db: &Database,
    account: i32,
    messages: &mut [e::Message],
    names: &Names,
    session: &Names,
) {
    let mut known = HashMap::new();
    for id in unnamed_forwards(messages, names) {
        let name = chat_name(db, account, id).await.ok().flatten();
        if let Some(name) = name.or_else(|| session.get(&id).cloned()) {
            known.insert(id, name);
        }
    }
    for message in messages {
        if let Some(name) = origin(message, names).and_then(|id| known.get(&id))
            && let e::Message::Message(m) = message
            && let Some(e::MessageFwdHeader::Header(f)) = &mut m.fwd_from
        {
            f.from_name = Some(name.clone());
        }
    }
}

async fn chat_name(db: &Database, account: i32, id: i64) -> sqlx::Result<Option<String>> {
    type Row = [Option<String>; 4];
    type Columns = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Columns> = with_pool!(
        db,
        p,
        sqlx::query_as(
            "SELECT title,first_name,last_name,username FROM chats WHERE account_id=$1 AND id=$2"
        )
        .bind(account)
        .bind(id)
        .fetch_optional(p)
        .await?
    );
    Ok(row
        .map(Row::from)
        .and_then(|[title, first, last, username]| {
            ta_messages::sender_display_name(&if id > 0 {
                json!({"first_name":first,"last_name":last,"username":username})
            } else {
                json!({"title":title})
            })
        }))
}
