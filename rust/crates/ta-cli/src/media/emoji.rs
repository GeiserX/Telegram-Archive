// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Database, Ids, rows};
use futures_util::TryStreamExt;
use serde_json::Value;
use std::{path::Path, time::Duration};
use ta_telegram::{Backup, Retry};

#[derive(Default)]
pub(super) struct Counts {
    pub collected: usize,
    pub saved: usize,
    pub unavailable: usize,
    pub deferred: usize,
    pub flood: Option<u32>,
}

async fn collect(db: &Database, account: i32, chat: Option<i64>) -> Result<Ids, sqlx::Error> {
    let mut ids = Ids::new();
    const SQL: &str = "SELECT 1,emoji FROM reactions WHERE account_id=$1 AND (CAST($2 AS BIGINT) IS NULL OR chat_id=$2)
        UNION ALL SELECT 1,emoji FROM reaction_history WHERE account_id=$1 AND ($2 IS NULL OR chat_id=$2)
        UNION ALL SELECT 2,raw_data FROM messages WHERE account_id=$1 AND ($2 IS NULL OR chat_id=$2) AND raw_data LIKE '%custom_emoji%'
        UNION ALL SELECT 3,entities FROM message_versions WHERE account_id=$1 AND ($2 IS NULL OR chat_id=$2) AND entities LIKE '%custom_emoji%'";
    macro_rules! scan {
        ($pool:expr) => {{
            let mut stream = sqlx::query_as::<_, (i32, String)>(SQL)
                .bind(account)
                .bind(chat)
                .fetch($pool);
            while let Some((kind, data)) = stream.try_next().await? {
                if kind == 1 {
                    ids.extend(ta_messages::custom_emoji_reaction_id(&data));
                } else if let Ok(v) = serde_json::from_str::<Value>(&data) {
                    let entities = if kind == 2 { &v["entities"] } else { &v };
                    ids.extend(ta_messages::custom_emoji_ids_from_entities(entities));
                }
            }
        }};
    }
    match db {
        Database::Sqlite(pool) => scan!(pool),
        Database::Postgres(pool) => scan!(pool),
    }
    Ok(ids)
}

pub(super) async fn prepare(
    db: &Database,
    account: i32,
    chat: Option<i64>,
    apply: bool,
) -> Result<Counts, sqlx::Error> {
    let ids = collect(db, account, chat).await?;
    let mut counts = Counts {
        collected: ids.len(),
        ..Counts::default()
    };
    let mut wanted = 0;
    for id in ids {
        if apply {
            execute!(db,
                "INSERT INTO custom_emoji(document_id) VALUES($1)
                 ON CONFLICT(document_id) DO UPDATE SET attempts=0,skip_reason=NULL
                 WHERE custom_emoji.downloaded=0 AND custom_emoji.skip_reason IN ('failed','unavailable')",id)?;
        } else {
            let row: Option<(i32, Option<String>)> = rows!(
                db,
                fetch_optional,
                "SELECT downloaded,skip_reason FROM custom_emoji WHERE document_id=$1",
                id
            )?;
            if row.is_none_or(|(flag, reason)| {
                flag == 0 && matches!(reason.as_deref(), None | Some("failed" | "unavailable"))
            }) {
                wanted += 1_usize;
            }
        }
    }
    if apply {
        counts.deferred = pending(db).await?;
    } else {
        counts.saved = wanted.min(500);
        counts.deferred = wanted - counts.saved;
    }
    Ok(counts)
}

async fn pending(db: &Database) -> Result<usize, sqlx::Error> {
    let (n,): (i64,) = rows!(
        db,
        fetch_one,
        "SELECT count(*) FROM custom_emoji WHERE downloaded=0 AND skip_reason IS NULL AND attempts<3 AND document_id>0"
    )?;
    Ok(n as usize)
}

pub(super) async fn drain(
    db: &Database,
    root: &Path,
    source: Backup<'_>,
) -> ta_backup::Result<Counts> {
    let source = source.with_retry(Retry {
        retries: 1,
        max_wait: Duration::from_secs(60),
        ..Retry::from_env()
    });
    let r = ta_assets::emoji::drain(db, root, source, ta_assets::emoji::Pass::Backup).await?;
    Ok(Counts {
        saved: r.saved + r.present,
        unavailable: r.unavailable,
        deferred: r.deferred,
        flood: r.flood,
        ..Counts::default()
    })
}
