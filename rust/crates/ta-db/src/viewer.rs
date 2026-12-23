use crate::{Database, Result};
use std::collections::{HashMap, HashSet};

impl Database {
    /// Match the Python viewer fallback. Only the backup process owns
    /// migrations. Even a single existing table rules out bootstrapping.
    pub async fn initialize_viewer(&self) -> Result<()> {
        let Database::Sqlite(pool) = self else {
            return Ok(());
        };
        const ANY: &str = "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table')";
        if sqlx::query_scalar::<_, bool>(ANY).fetch_one(pool).await? {
            return Ok(());
        }
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let created = !sqlx::query_scalar::<_, bool>(ANY)
            .fetch_one(&mut *tx)
            .await?;
        if created {
            for sql in [
                include_str!("../sql/sqlite_core.sql"),
                include_str!("../sql/sqlite_history.sql"),
                include_str!("../sql/indexes.sql"),
            ] {
                sqlx::raw_sql(sql).execute(&mut *tx).await?;
            }
            if sqlx::query_scalar::<_, bool>("SELECT sqlite_compileoption_used('ENABLE_FTS5')")
                .fetch_one(&mut *tx)
                .await?
            {
                for sql in [
                    include_str!("../sql/sqlite_messages_fts.sql"),
                    include_str!("../sql/sqlite_transcripts_fts.sql"),
                ] {
                    sqlx::raw_sql(sql).execute(&mut *tx).await?;
                }
            }
        }
        tx.commit().await?;
        if created {
            // Python builds the schema on connections it closes at once, and
            // the last close copies the WAL into the main file. Copy it here
            // too, so the file holds the schema while this pool stays open
            // and `status` reports the same size. Like that close, this is
            // best effort: a busy reader only leaves the copy for later.
            let _ = sqlx::query("PRAGMA wal_checkpoint(PASSIVE)")
                .execute(pool)
                .await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fresh_viewer_schema_is_unstamped() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.initialize_viewer().await.unwrap();
        db.initialize_viewer().await.unwrap();
        let schema = db.capabilities().await.unwrap();
        assert!(schema.has_table("avatar_history"));
        assert!(schema.has_table("messages"));
        assert!(schema.messages_fts && schema.transcripts_fts);
        assert!(!schema.has_table("alembic_version"));
    }

    // Python builds this schema on connections it closes at once, so the
    // last close moves the WAL into the main file before status measures it.
    #[tokio::test]
    async fn a_fresh_viewer_schema_is_in_the_main_file_while_the_pool_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        let db = Database::connect(&crate::sqlite_url(&path).unwrap())
            .await
            .unwrap();
        db.initialize_viewer().await.unwrap();
        let open = std::fs::metadata(&path).unwrap().len();
        db.close().await;
        assert_eq!(open, std::fs::metadata(&path).unwrap().len());
        assert!(open > 4096);
    }

    #[tokio::test]
    async fn viewer_never_changes_existing_or_incomplete_schema() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("CREATE TABLE partial (v INT)")
            .execute(pool)
            .await
            .unwrap();
        db.initialize_viewer().await.unwrap();
        assert!(!db.capabilities().await.unwrap().has_table("messages"));
    }

    // Only a certain single-account archive lets a limited login read the
    // shared row; an unrestricted login always does.
    #[tokio::test]
    async fn a_limited_login_reads_the_shared_row_only_in_a_single_account_archive() {
        use ta_scope::{ChatScope, Limited};
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let every = ChatScope::from_columns([7], None, None, false).limited();
        let own = async |limited| db.sender_source(limited).await.own();
        let grants = [
            ChatScope::from_columns([], Some("[1]"), None, false).limited(),
            ChatScope::from_columns([], None, Some(r#"["room"]"#), false).limited(),
            ChatScope::from_columns([], Some("not json"), None, false).limited(),
            ChatScope::from_columns([], None, None, true).limited(),
            Limited::of([]),
        ];
        // `None` runs before the tables exist: the count cannot be read.
        for (sql, expected) in [
            (None, true),
            (
                Some(
                    "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES (1,7,'a','private',0)",
                ),
                false,
            ),
            // An account that only its chats show, on either side of the row.
            (
                Some(
                    "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES (2,7,'b','private',0)",
                ),
                true,
            ),
            (Some("UPDATE chats SET account_id=0 WHERE ref='b'"), true),
            (Some("DELETE FROM chats WHERE ref='b'"), false),
            (
                Some("INSERT INTO accounts(id,label) VALUES (2,'second')"),
                true,
            ),
            (Some("DELETE FROM accounts"), true),
        ] {
            if let Some(sql) = sql {
                sqlx::query(sql).execute(pool).await.unwrap();
            }
            for limited in grants {
                assert_eq!(own(limited).await, expected, "{sql:?}");
            }
            assert!(!own(every).await);
            if sql.is_none() {
                db.migrate().await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn a_failed_avatar_read_allows_no_file() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let every = ta_scope::ChatScope::from_columns([], None, None, false);
        let source = db.sender_source(every.limited()).await;
        // The chat has no recorded photo, so a successful empty history means
        // `Any`; the missing avatar_history table makes that read fail.
        sqlx::raw_sql(
            "CREATE TABLE chats (account_id INT, id INT, avatar_photo_id INT);
             INSERT INTO chats VALUES (1, 7, NULL);",
        )
        .execute(pool)
        .await
        .unwrap();
        let rules = db.avatar_photos(&[(1, 7)], source).await;
        assert!(!rules[&(1, 7)].allows("7.jpg", 7));
        assert!(!rules[&(1, 7)].allows("7_5.jpg", 7));
        sqlx::raw_sql(
            "CREATE TABLE avatar_history (id INT, account_id INT, chat_id INT, photo_id INT, seen_at TEXT)",
        )
        .execute(pool)
        .await
        .unwrap();
        let rules = db.avatar_photos(&[(1, 7)], source).await;
        assert!(rules[&(1, 7)].allows("7.jpg", 7));
        // The other way round: the history reads as empty and the `chats`
        // read fails. That photo may have been recorded, so nothing is served.
        sqlx::raw_sql("ALTER TABLE chats RENAME TO chats_away")
            .execute(pool)
            .await
            .unwrap();
        let rules = db.avatar_photos(&[(1, 7)], source).await;
        assert!(!rules[&(1, 7)].allows("7.jpg", 7));
        assert!(!rules[&(1, 7)].allows("7_5.jpg", 7));
    }
}

/// Which stored row describes a message's sender, beside the name the message
/// itself stores. `users` holds one row per Telegram user for the whole
/// archive. A limited grant on an archive with several accounts reads the
/// private chat that the message's own account stored instead. Only
/// [Database::sender_source] makes one, so no reader can skip the decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SenderSource {
    own: bool,
}

impl SenderSource {
    /// Whether only what the message's own account stored may be shown.
    pub fn own(self) -> bool {
        self.own
    }

    /// The join that adds the sender's row as `u` to the messages row
    /// `message`: `first_name`, `last_name`, `username`, `account_deleted_at`.
    pub fn join(self, message: &str) -> String {
        if self.own {
            format!(
                "LEFT JOIN chats u ON u.account_id={message}.account_id AND u.id={message}.sender_id AND u.id>0"
            )
        } else {
            format!("LEFT JOIN users u ON u.id={message}.sender_id")
        }
    }

    /// The same row for a scalar subquery: what follows `SELECT column FROM`
    /// for the messages row `m`.
    pub fn lookup(self) -> &'static str {
        if self.own {
            "chats own WHERE own.account_id=m.account_id AND own.id=m.sender_id AND own.id>0"
        } else {
            "users WHERE id=m.sender_id"
        }
    }
}

impl Database {
    /// Where a request with this grant reads sender details. An archive
    /// counts as single-account only when that is certain: one account row,
    /// and no chat of another account. A failed read is not certain.
    pub async fn sender_source(&self, limited: ta_scope::Limited) -> SenderSource {
        const SINGLE: &str = "SELECT COUNT(*)=1 AND MIN(a.id)=(SELECT MIN(account_id) FROM chats)
            AND MIN(a.id)=(SELECT MAX(account_id) FROM chats) FROM accounts a";
        if !limited.get() {
            return SenderSource { own: false };
        }
        let single: std::result::Result<Option<bool>, _> = match self {
            Database::Sqlite(pool) => sqlx::query_scalar(SINGLE).fetch_one(pool).await,
            Database::Postgres(pool) => sqlx::query_scalar(SINGLE).fetch_one(pool).await,
        };
        SenderSource {
            own: !matches!(single, Ok(Some(true))),
        }
    }
}

/// Which cached avatar files the avatar route may serve for one account's
/// chat or user. The folder is shared by every account, so once the account
/// recorded a photo (`chats.avatar_photo_id`) or has any `avatar_history`
/// sighting for the id, only photos this account saw count, and the bare
/// legacy `{id}.jpg` does not. An id with no record and no sighting keeps the
/// newest-file fallback over `{id}.jpg` and `{id}_*.jpg`, unless the request
/// may show only what the account stored. `Only` with an empty set serves
/// nothing: a removed avatar, or an id without a rule (the default).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AvatarPhotos {
    Any,
    Only(HashSet<i64>),
}

impl Default for AvatarPhotos {
    fn default() -> Self {
        Self::Only(HashSet::new())
    }
}

impl AvatarPhotos {
    /// The rule for one id, from the photo its account's chat row records and
    /// the photos of that account's sightings, newest first.
    pub fn of(
        source: SenderSource,
        recorded: Option<i64>,
        seen: impl IntoIterator<Item = Option<i64>>,
    ) -> Self {
        let mut seen = seen.into_iter().peekable();
        match (recorded, seen.peek()) {
            (None, None) if !source.own => Self::Any,
            // Nothing recorded, or removed since.
            (None, None | Some(None)) => Self::default(),
            _ => Self::Only(seen.flatten().chain(recorded).collect()),
        }
    }

    /// Whether the file `file_name` in the avatar folder may stand for `id`.
    pub fn allows(&self, file_name: &str, id: i64) -> bool {
        let Some(stem) = file_name.strip_suffix(".jpg") else {
            return false;
        };
        match self {
            Self::Any => stem.split('_').next() == Some(id.to_string().as_str()),
            // The route opens `{id}_{photo}.jpg` with the id as written, so
            // another spelling of the number (`7_007.jpg`) is not served.
            Self::Only(photos) => stem
                .strip_prefix(&format!("{id}_"))
                .and_then(|photo| photo.parse::<i64>().ok().filter(|p| p.to_string() == photo))
                .is_some_and(|photo| photos.contains(&photo)),
        }
    }
}

// Rows for a list of (account, id) pairs; values are bound, never formatted.
macro_rules! for_pairs {
    ($db:expr, $pairs:expr, $head:expr, $tail:expr) => {
        match $db {
            Database::Sqlite(pool) => {
                let mut q = sqlx::QueryBuilder::new($head);
                q.push_values($pairs, |mut row, &(account, id)| {
                    row.push_bind(account).push_bind(id);
                });
                q.push($tail).build_query_as().fetch_all(pool).await
            }
            Database::Postgres(pool) => {
                let mut q = sqlx::QueryBuilder::new($head);
                q.push_values($pairs, |mut row, &(account, id)| {
                    row.push_bind(account).push_bind(id);
                });
                q.push($tail).build_query_as().fetch_all(pool).await
            }
        }
    };
}

impl Database {
    /// The avatar route's rule for each (account, chat or user id), read from
    /// `chats.avatar_photo_id` and `avatar_history`. An id whose account has
    /// no recorded photo and whose newest sighting has no photo was removed,
    /// so nothing is served. Archives without these rows keep `Any`. When
    /// either read fails, no id may use any file: a failure is not an empty
    /// history.
    pub async fn avatar_photos(
        &self,
        pairs: &[(i32, i64)],
        source: SenderSource,
    ) -> HashMap<(i32, i64), AvatarPhotos> {
        let mut rules = HashMap::new();
        if pairs.is_empty() {
            return rules;
        }
        let recorded: std::result::Result<Vec<(i32, i64, Option<i64>)>, _> = for_pairs!(
            self,
            pairs,
            "SELECT account_id,id,avatar_photo_id FROM chats WHERE (account_id,id) IN (",
            ")"
        );
        let sightings: std::result::Result<Vec<(i32, i64, Option<i64>)>, _> = for_pairs!(
            self,
            pairs,
            "SELECT account_id,chat_id,photo_id FROM avatar_history WHERE (account_id,chat_id) IN (",
            ") ORDER BY account_id, chat_id, seen_at DESC, id DESC"
        );
        let (Ok(recorded), Ok(sightings)) = (recorded, sightings) else {
            return pairs
                .iter()
                .map(|&key| (key, AvatarPhotos::default()))
                .collect();
        };
        let recorded: HashMap<_, _> = recorded
            .into_iter()
            .filter_map(|(account, id, photo)| Some(((account, id), photo?)))
            .collect();
        let mut seen = HashMap::<(i32, i64), Vec<Option<i64>>>::new();
        for (account, id, photo) in sightings {
            seen.entry((account, id)).or_default().push(photo);
        }
        for &key in pairs {
            let sighted = seen.get(&key).into_iter().flatten().copied();
            let rule = AvatarPhotos::of(source, recorded.get(&key).copied(), sighted);
            rules.insert(key, rule);
        }
        rules
    }
}

#[cfg(test)]
mod avatar_tests {
    use super::AvatarPhotos;
    use std::collections::HashSet;

    #[test]
    fn avatar_rule_matches_the_served_files() {
        let any = AvatarPhotos::Any;
        assert!(any.allows("8.jpg", 8) && any.allows("8_45.jpg", 8));
        assert!(!any.allows("80_1.jpg", 8) && !any.allows("8_45.png", 8));
        let only = AvatarPhotos::Only(HashSet::from([45]));
        assert!(only.allows("8_45.jpg", 8));
        assert!(!only.allows("8.jpg", 8) && !only.allows("8_46.jpg", 8));
        assert!(!only.allows("8_045.jpg", 8) && !only.allows("8_+45.jpg", 8));
        assert!(!AvatarPhotos::Only(HashSet::new()).allows("8_45.jpg", 8));
    }
}

/// Normalize `DISPLAY_CHAT_IDS` against the archive's `chats` table.
///
/// A bare positive id `raw` is rewritten only when no other form of the same
/// number (neither `-raw` nor `-1_000_000_000_000 - raw`) is already in `ids`,
/// `raw` itself is absent from `chats`, and exactly one other form (`-raw` or
/// `-1_000_000_000_000 - raw`) is archived in `chats`. When both other forms
/// are archived (or neither is), `raw` is kept as written.
pub async fn normalize_display_chat_ids(db: &Database, ids: &[i64]) -> sqlx::Result<Vec<i64>> {
    let mut normalized = ids.to_vec();
    for id in &mut normalized {
        let raw = *id;
        let listed = |marked: &i64| ids.contains(&-raw) || ids.contains(marked);
        let Some(marked) = marked(raw).filter(|marked| !listed(marked)) else {
            continue;
        };
        let sql = "SELECT id FROM chats WHERE id IN ($1, $2, $3)";
        let rows: Vec<i64> = match db {
            Database::Sqlite(pool) => {
                let query = sqlx::query_scalar(sql).bind(raw).bind(-raw).bind(marked);
                query.fetch_all(pool).await?
            }
            Database::Postgres(pool) => {
                let query = sqlx::query_scalar(sql).bind(raw).bind(-raw).bind(marked);
                query.fetch_all(pool).await?
            }
        };
        *id = archived_form(raw, ids, |id| rows.contains(&id));
    }
    Ok(normalized)
}

/// The form of a channel's bare positive ID in the archive.
fn marked(raw: i64) -> Option<i64> {
    (-1_000_000_000_000i64).checked_sub(raw).filter(|_| raw > 0)
}

fn archived_form(raw: i64, ids: &[i64], archived: impl Fn(i64) -> bool) -> i64 {
    let Some(marked) = marked(raw) else {
        return raw;
    };
    if archived(raw) || ids.contains(&-raw) || ids.contains(&marked) {
        return raw;
    }
    match (archived(-raw), archived(marked)) {
        (true, false) => -raw,
        (false, true) => marked,
        _ => raw,
    }
}

/// How many `DISPLAY_CHAT_IDS` entries stand for a channel, how many for a
/// basic group, and how many the archive does not hold.
pub async fn check_display_chat_ids(db: &Database, ids: &[i64]) -> sqlx::Result<[usize; 3]> {
    if ids.is_empty() {
        return Ok([0; 3]);
    }
    let sql = "SELECT DISTINCT id FROM chats";
    let archived: HashSet<i64> = match db {
        Database::Sqlite(pool) => sqlx::query_scalar(sql).fetch_all(pool).await?,
        Database::Postgres(pool) => sqlx::query_scalar(sql).fetch_all(pool).await?,
    }
    .into_iter()
    .collect();
    let mut counts = [0; 3];
    for &raw in ids {
        let id = archived_form(raw, ids, |id| archived.contains(&id));
        if !archived.contains(&id) {
            counts[2] += 1;
        } else if id != raw {
            counts[usize::from(id > -1_000_000_000_000)] += 1;
        }
    }
    Ok(counts)
}

#[cfg(test)]
mod display_chat_id_tests {
    use super::normalize_display_chat_ids;
    use crate::Database;

    async fn check_cases(db: &Database) {
        // Seed both -911 (basic group) and -1000000000911 (channel), plus unique-match chats:
        // -912 (group only), -1000000000913 (channel only), 914 (bare user only).
        let seed = "
            INSERT INTO chats(id, type, title, ref, last_synced_message_id) VALUES
              (-911, 'group', 'Group 911', 'g911', 0),
              (-1000000000911, 'channel', 'Chan 911', 'c911', 0),
              (-912, 'group', 'Group 912', 'g912', 0),
              (-1000000000913, 'channel', 'Chan 913', 'c913', 0),
              (914, 'private', 'User 914', 'u914', 0);
        ";
        match db {
            Database::Sqlite(pool) => {
                sqlx::raw_sql(seed).execute(pool).await.unwrap();
            }
            Database::Postgres(pool) => {
                sqlx::raw_sql(seed).execute(pool).await.unwrap();
            }
        }

        // 1. Both -911 and -1000000000911 archived: bare 911 is ambiguous and must stay 911.
        assert_eq!(
            normalize_display_chat_ids(db, &[911]).await.unwrap(),
            vec![911],
            "bare 911 with both -911 and -1000000000911 archived must stay 911"
        );
        // 2. Only -912 archived: bare 912 uniquely resolves to -912.
        assert_eq!(
            normalize_display_chat_ids(db, &[912]).await.unwrap(),
            vec![-912],
            "bare 912 with only -912 archived must resolve to -912"
        );
        // 3. Only -1000000000913 archived: bare 913 uniquely resolves to -1000000000913.
        assert_eq!(
            normalize_display_chat_ids(db, &[913]).await.unwrap(),
            vec![-1_000_000_000_913],
            "bare 913 with only -1000000000913 archived must resolve to -1000000000913"
        );
        // 4. Bare 914 exists: kept as 914.
        assert_eq!(
            normalize_display_chat_ids(db, &[914]).await.unwrap(),
            vec![914]
        );
        // 5. Multiple ids in both orders: each entry follows the unique-match rule independently.
        assert_eq!(
            normalize_display_chat_ids(db, &[911, 912, 913, 914])
                .await
                .unwrap(),
            vec![911, -912, -1_000_000_000_913, 914]
        );
        assert_eq!(
            normalize_display_chat_ids(db, &[914, 913, 912, 911])
                .await
                .unwrap(),
            vec![914, -1_000_000_000_913, -912, 911]
        );
        // 6. Another form present in the list blocks rewriting regardless of order.
        for pair in [
            vec![912, -912],
            vec![-912, 912],
            vec![913, -913],
            vec![-913, 913],
            vec![913, -1_000_000_000_913],
            vec![-1_000_000_000_913, 913],
        ] {
            assert_eq!(
                normalize_display_chat_ids(db, &pair).await.unwrap(),
                pair,
                "other form in list must block rewrite for {pair:?}"
            );
        }
    }

    #[tokio::test]
    async fn normalize_display_chat_ids_requires_unique_other_form_sqlite() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        check_cases(&db).await;
        // With another form in the list there is nothing to look up.
        db.close().await;
        for pair in [[912, -912], [913, -1_000_000_000_913]] {
            let kept = normalize_display_chat_ids(&db, &pair).await;
            assert_eq!(kept.unwrap(), pair);
        }
        assert!(normalize_display_chat_ids(&db, &[912]).await.is_err());
    }

    #[tokio::test]
    #[ignore = "requires an empty disposable PostgreSQL database on TA_DB_TEST_SOCKET"]
    async fn normalize_display_chat_ids_requires_unique_other_form_postgres() {
        let socket = std::env::var("TA_DB_TEST_SOCKET").unwrap();
        let opts = sqlx::postgres::PgConnectOptions::new()
            .socket(&socket)
            .username("fixture")
            .database("display_test");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_with(opts)
            .await
            .unwrap();
        let db = Database::Postgres(pool);
        db.migrate().await.unwrap();
        check_cases(&db).await;
    }
}
