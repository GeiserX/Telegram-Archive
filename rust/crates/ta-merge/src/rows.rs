use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use futures_util::StreamExt;
use serde_json::Value;

use crate::{
    AccountMap, Counts, MergeError, Result,
    db::{BATCH, Db, Record, ids, int},
    media,
    parents::Missing,
    refused,
};

// Ordered by foreign keys. A single-column id here is always regenerated.
const SCOPED: &[(&str, &str)] = &[
    ("chats", "account_id,id"),
    ("chat_folders", "account_id,id"),
    ("messages", "account_id,chat_id,id"),
    ("forum_topics", "account_id,chat_id,id"),
    ("sync_status", "account_id,chat_id"),
    ("chat_folder_members", "account_id,folder_id,chat_id"),
    ("media", "account_id,id"),
    ("message_versions", "id"),
    ("media_versions", "id"),
    ("message_snapshots", "id"),
    ("reactions", "id"),
    ("reaction_history", "id"),
    ("avatar_history", "id"),
    ("media_transcripts", "id"),
];

pub(crate) async fn accounts(
    source: &mut Db,
    target: &mut Db,
    selector: Option<&str>,
) -> Result<(Vec<Record>, AccountMap)> {
    let mut rows = source
        .rows("SELECT id,label,telegram_user_id FROM accounts ORDER BY id")
        .await?;
    if let Some(label) = selector {
        if rows.iter().any(|r| r["label"].as_str() == Some(label)) {
            rows.retain(|r| r["label"].as_str() == Some(label));
        } else {
            rows.retain(|r| {
                label.bytes().all(|c| c.is_ascii_digit())
                    && label.parse::<i64>().ok() == r["id"].as_i64()
            });
        }
        if rows.is_empty() {
            return Err(refused(
                "the source archive has no account matching --account",
            ));
        }
        if rows.len() > 1 {
            return Err(refused(
                "more than one source account has that label; pass the account id instead",
            ));
        }
    }
    if rows.is_empty() {
        return Err(refused("no accounts"));
    }
    // The schema allows duplicate owners, but login can resolve only one row.
    let mut selected_owners = HashSet::new();
    for row in &rows {
        if row["telegram_user_id"].is_null() {
            return Err(refused(format!(
                "source account {} has never logged in. Start the source install once, then try again",
                int(row, "id")?
            )));
        }
        if !selected_owners.insert(int(row, "telegram_user_id")?) {
            return Err(refused(
                "multiple selected source accounts belong to the same Telegram account. Pass --account to select one",
            ));
        }
    }
    let mut owners = HashMap::new();
    for row in target
        .rows("SELECT id,telegram_user_id FROM accounts")
        .await?
    {
        let owner = int(&row,"telegram_user_id").map_err(|_| refused("the target has an account that has never logged in. Start the target install once so every account claims its row"))?;
        owners.insert(owner, int(&row, "id")?);
    }
    let mut highest = reserved_account_ceiling(target).await?;
    let mut map = AccountMap::new();
    for row in &mut rows {
        let old = int(row, "id")?;
        if let Some(existing) = owners.get(&int(row, "telegram_user_id")?) {
            return Err(refused(format!(
                "source account {old} is the same Telegram account as target account {existing}. Two archives of one account are not merged"
            )));
        }
        highest = highest
            .checked_add(1)
            .ok_or_else(|| refused("no free account ids"))?;
        map.insert(old, highest);
        row["id"] = highest.into();
    }
    Ok((rows, map))
}

// Grant columns hold a JSON array of account ids. NULL means unrestricted.
const GRANTS: &[&str] = &[
    "viewer_accounts",
    "viewer_sessions",
    "viewer_tokens",
    "push_subscriptions",
];

/// The highest account id the target names anywhere. A new account must be
/// above it: leftover capture state or a viewer grant for a free-looking id
/// would otherwise attach to the merged account. Grants are never rewritten.
pub(crate) async fn reserved_account_ceiling(target: &mut Db) -> Result<i64> {
    let mut highest = target
        .number("SELECT COALESCE(MAX(id),0) FROM accounts")
        .await?;
    for &(table, _) in SCOPED {
        highest = highest.max(
            target
                .number(format!("SELECT COALESCE(MAX(account_id),0) FROM {table}"))
                .await?,
        );
    }
    let keys = target
        .strings("SELECT key FROM metadata".into(), &[])
        .await?;
    for key in keys.iter().flatten() {
        if let Some((_, account)) = metadata_key_account(key) {
            highest = highest.max(account);
        }
    }
    for table in GRANTS {
        let sql =
            format!("SELECT allowed_accounts FROM {table} WHERE allowed_accounts IS NOT NULL");
        for grant in target.strings(sql, &[]).await?.iter().flatten() {
            highest = highest.max(granted_ceiling(grant));
        }
    }
    Ok(highest)
}

// Every account id a grant names is a run of ASCII digits in its text.
// Python's json reads integers of any size, so `[2, <400 digits>]` still
// grants account 2; serde_json rejects the whole array. Reading the digit runs
// keeps every id an i64 can hold. A larger one cannot collide with a new id.
// Runs inside grants the viewer cannot read only reserve extra ids, which is
// harmless.
fn granted_ceiling(grant: &str) -> i64 {
    grant
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|run| run.parse::<i64>().ok())
        .max()
        .unwrap_or(0)
}

/// The base and account id of a per-account metadata key. A key without a
/// suffix belongs to account 1.
fn metadata_key_account(key: &str) -> Option<(&str, i64)> {
    let (base, account) = match key.rsplit_once("_account_") {
        Some((base, id)) if id.bytes().all(|c| c.is_ascii_digit()) => (base, id.parse().ok()?),
        _ => (key, 1),
    };
    match base {
        "followed_migrations"
        | "whitelist_unresolved_ids"
        | "reaction_resweep_cycle_done"
        | "import_progress"
        | "import_progress_v10" => (),
        _ => {
            let id = base.strip_prefix("message_failures_")?;
            let digits = id.strip_prefix('-').unwrap_or(id);
            if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
        }
    }
    Some((base, account))
}

pub fn remap_metadata_key(key: &str, map: &AccountMap) -> Option<String> {
    let (base, account) = metadata_key_account(key)?;
    Some(match map.get(&account)? {
        1 => base.to_owned(),
        target => format!("{base}_account_{target}"),
    })
}

async fn clashes(target: &mut Db, table: &str, field: &str, rows: &[Record]) -> Result<usize> {
    // PostgreSQL has no value with a zero to compare, and refuses the row itself.
    let pg = matches!(target, Db::Postgres(_));
    let args = rows.iter().filter_map(|r| r[field].as_str());
    let args: Vec<_> = args.filter(|s| !(pg && s.contains('\0'))).collect();
    if args.is_empty() {
        return Ok(0);
    }
    let params = (1..=args.len())
        .map(|i| format!("${i}"))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("SELECT {field} FROM {table} WHERE {field} IN ({params})");
    Ok(target.strings(sql, &args).await?.len())
}

pub(crate) async fn preflight(
    source: &mut Db,
    target: &mut Db,
    map: &AccountMap,
    selected: &str,
) -> Result<Vec<Record>> {
    let sql =
        format!("SELECT ref FROM chats WHERE account_id IN ({selected}) ORDER BY account_id,id");
    let mut batches = source.stream(sql).chunks(BATCH);
    while let Some(batch) = batches.next().await {
        let refs = batch.into_iter().collect::<Result<Vec<_>>>()?;
        let count = clashes(target, "chats", "ref", &refs).await?;
        if count != 0 {
            return Err(refused(format!(
                "{count} chat ref(s) in the source already exist in the target"
            )));
        }
    }
    drop(batches);
    let mut metadata = Vec::new();
    let mut mapped_keys = HashSet::new();
    for mut row in source.rows("SELECT key,value FROM metadata").await? {
        if let Some(key) = row["key"]
            .as_str()
            .and_then(|key| remap_metadata_key(key, map))
        {
            // Bare keys and explicit account 1 suffixes can map to one key.
            if !mapped_keys.insert(key.clone()) {
                return Err(refused(
                    "multiple source metadata keys map to the same target key",
                ));
            }
            row["key"] = key.into();
            metadata.push(row);
        }
    }
    for batch in metadata.chunks(BATCH) {
        let count = clashes(target, "metadata", "key", batch).await?;
        if count != 0 {
            return Err(refused(format!(
                "{count} per-account metadata key(s) for the new account ids already exist in the target"
            )));
        }
    }
    Ok(metadata)
}

pub(crate) async fn shared(
    source: &mut Db,
    target: &mut Db,
    filter: Option<&str>,
    root: Option<&Path>,
    write: bool,
) -> Result<Counts> {
    let mut counts = Counts::new();
    for (table, key) in [("users", "id"), ("custom_emoji", "document_id")] {
        let condition = match (table, filter) {
            ("users", Some(ids)) => format!(
                "WHERE id IN (
                SELECT sender_id FROM messages WHERE account_id IN ({ids})
                UNION SELECT user_id FROM reactions WHERE account_id IN ({ids})
                UNION SELECT id FROM chats WHERE account_id IN ({ids}))"
            ),
            _ => String::new(),
        };
        let cols = if write { "*" } else { key };
        let sql = format!("SELECT {cols} FROM {table} {condition} ORDER BY {key}");
        let mut batches = source.stream(sql).chunks(BATCH);
        let mut count = 0;
        while let Some(batch) = batches.next().await {
            let mut rows = batch.into_iter().collect::<Result<Vec<_>>>()?;
            let keys = ids(rows
                .iter()
                .map(|r| int(r, key))
                .collect::<Result<Vec<_>>>()?);
            let known = target
                .rows(format!("SELECT {key} FROM {table} WHERE {key} IN ({keys})"))
                .await?
                .iter()
                .map(|r| int(r, key))
                .collect::<Result<HashSet<_>>>()?;
            rows.retain(|row| row[key].as_i64().is_some_and(|id| !known.contains(&id)));
            count += rows.len() as u64;
            if write {
                if table == "custom_emoji" {
                    for row in &mut rows {
                        let file = root
                            .zip(row.get("file_name").and_then(Value::as_str))
                            .and_then(|(dir, name)| media::emoji_file(dir, name));
                        if row["downloaded"] == 1 && file.is_none() {
                            row["downloaded"] = 0.into();
                            row["download_date"] = Value::Null;
                            row["attempts"] = 0.into();
                        }
                    }
                }
                target.insert(table, &rows).await?;
            }
        }
        counts.insert(table, count);
    }
    Ok(counts)
}

pub(crate) async fn global_counts(db: &mut Db) -> Result<Counts> {
    let mut counts = Counts::new();
    for table in ["accounts", "users", "custom_emoji", "metadata"] {
        let n = db.number(format!("SELECT count(*) FROM {table}")).await?;
        counts.insert(table, n as u64);
    }
    Ok(counts)
}

pub(crate) async fn scoped_counts(db: &mut Db, selected: &str) -> Result<Counts> {
    let mut counts = Counts::new();
    for &(table, _) in SCOPED {
        let n = db
            .number(format!(
                "SELECT count(*) FROM {table} WHERE account_id IN ({selected})"
            ))
            .await?;
        counts.insert(table, n as u64);
    }
    Ok(counts)
}

pub(crate) async fn copy_scoped(
    source: &mut Db,
    target: &mut Db,
    selected: &str,
    map: &AccountMap,
    missing: &Missing,
    pending: &media::Pending,
) -> Result<u64> {
    let mut transcripts = HashMap::new();
    let mut links = Vec::new();
    let mut dropped = 0;
    for &(table, order) in SCOPED {
        if order == "id" {
            target.resync(table).await?;
        }
        let sql =
            format!("SELECT * FROM {table} WHERE account_id IN ({selected}) ORDER BY {order}");
        let mut batches = source.stream(sql).chunks(BATCH);
        while let Some(batch) = batches.next().await {
            let mut rows = batch.into_iter().collect::<Result<Vec<_>>>()?;
            for row in &mut rows {
                let account = int(row, "account_id")?;
                if matches!(table, "media" | "media_versions")
                    && pending.contains(&(table, account, media::row_id(row)))
                {
                    // Python's `mark_media_for_redownload`: a row that ran
                    // out of attempts in the source must be retried here.
                    row["file_path"] = Value::Null;
                    row["downloaded"] = 0.into();
                    if let Some(date) = row.get_mut("download_date") {
                        *date = Value::Null;
                    }
                    if let Some(attempts) = row.get_mut("download_attempts") {
                        *attempts = 0.into();
                    }
                }
                row["account_id"] = (*map.get(&account).ok_or(MergeError::Database)?).into();
                if matches!(table, "media" | "media_versions")
                    && let Some(path) = row
                        .get("file_path")
                        .and_then(Value::as_str)
                        .and_then(media::media_relative_path)
                {
                    row["file_path"] = path.into();
                }
                if order == "id" {
                    let old_id = int(row, "id")?;
                    row.remove("id");
                    if table == "media_transcripts" {
                        let parent = row
                            .get_mut("copied_from_id")
                            .map(Value::take)
                            .and_then(|old| old.as_i64());
                        let id = target
                            .insert(table, std::slice::from_ref(row))
                            .await?
                            .ok_or(MergeError::Database)?;
                        transcripts.insert(old_id, id);
                        links.extend(parent.map(|old| (id, old)));
                    }
                }
            }
            if table != "media_transcripts" {
                target.insert(table, &rows).await?;
            }
        }
        missing.insert(target, table, map).await?;
    }
    // An older queued transcript can reuse a newer one. Link only after every
    // selected transcript has its new id; a parent outside the merge is dropped.
    for (id, old) in links {
        match transcripts.get(&old) {
            Some(new) => {
                target
                    .execute(format!(
                        "UPDATE media_transcripts SET copied_from_id={new} WHERE id={id}"
                    ))
                    .await?
            }
            None => dropped += 1,
        }
    }
    Ok(dropped)
}

#[cfg(test)]
mod tests {
    use super::granted_ceiling;

    #[test]
    fn an_oversized_number_keeps_the_readable_grant_ids() {
        let huge = "9".repeat(400);
        assert_eq!(granted_ceiling(&format!("[2, {huge}]")), 2);
        assert_eq!(granted_ceiling(&format!("[{huge}, 3]")), 3);
        assert_eq!(granted_ceiling("[2,7]"), 7);
        assert_eq!(granted_ceiling("[]"), 0);
        assert_eq!(granted_ceiling("not json"), 0);
    }
}
