// SPDX-License-Identifier: GPL-3.0-or-later
//! Only successful, typed observations in the two dialog lists can authorize
//! a purge. A peer cache hit, direct lookup or missing history never can.
use super::{Catalog, Dialog};
use crate::Store;
use std::{collections::HashSet, io, path::Path};
use ta_backup::Result;
use ta_config::{AccountScopedConfig, ExactExclusion};
use ta_db::Database;
use tokio::fs;

impl Catalog {
    pub(super) fn observe_exclusion(
        &mut self,
        config: &AccountScopedConfig<'_>,
        id: i64,
        dialog: &Dialog,
    ) {
        let kind = dialog.kind;
        if !config.whitelist_mode()
            && dialog.peer.id.bot_api_dialog_id() == Some(id)
            && (kind.is_user || kind.is_bot || kind.is_group || kind.is_channel)
            && config.explicitly_excluded(id, kind)
        {
            self.excluded.insert(id);
            if let Some(exact) = config.account.exact_exclusion(id, kind) {
                self.exact_exclusions.insert(exact);
            }
        }
    }

    pub(crate) async fn apply_exclusions(&self, store: &Store, config: &AccountScopedConfig<'_>) {
        if self.excluded.is_empty() || config.whitelist_mode() || store.account <= 0 {
            return;
        }
        if !config.base.exclude_delete_existing {
            ta_say::say!(
                Info,
                "telegram_backup",
                "Keeping archived data for {} explicitly excluded chat(s).",
                self.excluded.len()
            );
            return;
        }
        let kept = self.excluded.len() - self.exact_exclusions.len();
        if kept > 0 {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "WARNING: EXCLUDE_DELETE_EXISTING kept data for {kept} excluded chat(s) with corrected IDs. To delete, write the full ID shown in the archive (-100... for a channel or supergroup, -... for a basic group)."
            );
        }
        if self.exact_exclusions.is_empty() {
            return;
        }
        ta_say::say!(
            Info,
            "telegram_backup",
            "Removing archived data for {} explicitly excluded chat(s).",
            self.exact_exclusions.len()
        );
        for &chat in &self.exact_exclusions {
            // One failed transaction must not abort capture or remove any files.
            match delete_rows(store, chat).await {
                Ok(Some(files)) => {
                    if cleanup(store, &config.base.media_path, chat.id(), &files)
                        .await
                        .is_err()
                    {
                        ta_say::say!(
                            Error,
                            "telegram_backup",
                            "Could not finish excluded chat file cleanup."
                        );
                    }
                }
                Ok(None) => (),
                Err(_) => ta_say::say!(
                    Error,
                    "telegram_backup",
                    "Could not delete an excluded chat."
                ),
            }
        }
    }
}

// The archive account key comes from Archive::open, never from a config index.
// Explicit child deletes also cover SQLite archives with cascades disabled.
// Returns the file paths of the deleted media rows, or None if this account
// does not hold the chat.
async fn delete_rows(store: &Store, chat: ExactExclusion) -> Result<Option<Vec<String>>> {
    let chat = chat.id();
    macro_rules! purge {
        ($begin:expr, $lock:literal) => {{
            let mut tx = $begin;
            // Lock every copy in stable order before the first delete. Two
            // concurrent PostgreSQL deleters must agree on the final copy.
            let owners: Vec<i32> = sqlx::query_scalar(concat!(
                "SELECT account_id FROM chats WHERE id=$1 ORDER BY account_id",
                $lock
            ))
            .bind(chat)
            .fetch_all(&mut *tx)
            .await?;
            if !owners.contains(&store.account) {
                tx.rollback().await?;
                return Ok(None);
            }
            let files: Vec<String> = sqlx::query_scalar(
                "SELECT file_path FROM media WHERE account_id=$1 AND chat_id=$2
                    AND file_path IS NOT NULL
                 UNION SELECT file_path FROM media_versions WHERE account_id=$1
                    AND chat_id=$2 AND file_path IS NOT NULL",
            )
            .bind(store.account)
            .bind(chat)
            .fetch_all(&mut *tx)
            .await?;
            for statement in [
                "DELETE FROM message_versions WHERE account_id=$1 AND chat_id=$2",
                "DELETE FROM message_snapshots WHERE account_id=$1 AND chat_id=$2",
                // Current and historical IDs are unique within each table only.
                // A surviving row can still own an imported transcript key.
                "DELETE FROM media_transcripts WHERE account_id=$1 AND media_id IN (
                    SELECT media_id FROM media_versions WHERE account_id=$1 AND chat_id=$2
                    UNION ALL SELECT id FROM media WHERE account_id=$1 AND chat_id=$2)
                 AND NOT EXISTS (SELECT 1 FROM media WHERE account_id=$1
                    AND id=media_transcripts.media_id AND (chat_id<>$2 OR chat_id IS NULL))
                 AND NOT EXISTS (SELECT 1 FROM media_versions WHERE account_id=$1
                    AND media_id=media_transcripts.media_id AND chat_id<>$2)",
                "DELETE FROM media_versions WHERE account_id=$1 AND chat_id=$2",
                "DELETE FROM media WHERE account_id=$1 AND chat_id=$2",
                "DELETE FROM reaction_history WHERE account_id=$1 AND chat_id=$2",
                "DELETE FROM reactions WHERE account_id=$1 AND chat_id=$2",
                "DELETE FROM messages WHERE account_id=$1 AND chat_id=$2",
                "DELETE FROM sync_status WHERE account_id=$1 AND chat_id=$2",
                "DELETE FROM forum_topics WHERE account_id=$1 AND chat_id=$2",
                "DELETE FROM chat_folder_members WHERE account_id=$1 AND chat_id=$2",
                "DELETE FROM chats WHERE account_id=$1 AND id=$2",
            ] {
                sqlx::query(statement)
                    .bind(store.account)
                    .bind(chat)
                    .execute(&mut *tx)
                    .await?;
            }
            // The listener's pending reaction journal goes too, so an old
            // snapshot cannot attach to a recaptured message.
            for prefix in [
                ta_backup::reaction_prefix(store.account, chat),
                format!(
                    "{}{chat}:",
                    ta_backup::listener_reaction_prefix(store.account)
                ),
            ] {
                sqlx::query(ta_backup::PURGE_REACTION_OBSERVATIONS)
                    .bind(prefix)
                    .execute(&mut *tx)
                    .await?;
            }
            // A chat included again starts a new failure record. Old
            // give-ups must not let its first failure pass.
            sqlx::query("DELETE FROM metadata WHERE key=$1")
                .bind(store.failure_key(chat))
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "DELETE FROM push_subscriptions WHERE chat_id=$1
                 AND NOT EXISTS (SELECT 1 FROM chats WHERE id=$1)",
            )
            .bind(chat)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(Some(files))
        }};
    }
    match &store.db {
        Database::Sqlite(p) => purge!(p.begin_with("BEGIN IMMEDIATE").await?, ""),
        Database::Postgres(p) => purge!(p.begin().await?, " FOR UPDATE"),
    }
}

// Chat directories contain links to shared blobs. Never follow a directory
// symlink or use a database path as a deletion target.
async fn directory(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path).await {
        Ok(meta) => Ok(meta.is_dir()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

// Placement takes no lock and a row commits after its file, so only the
// files of the deleted rows may go. A file another row still names stays,
// and so does the folder while anything is left in it.
async fn cleanup(store: &Store, root: &Path, chat: i64, files: &[String]) -> Result<()> {
    if root.as_os_str().is_empty() || !directory(root).await? {
        return Ok(());
    }
    let folder = root.join(chat.to_string());
    if directory(&folder).await? {
        // Migration 013 rewrote paths without moving files. The viewer
        // can still serve a marked path from the bare folder or vice versa.
        const OFFSET: u64 = 1_000_000_000_000;
        let raw = chat.unsigned_abs();
        let aliases = if chat > 0 {
            vec![
                chat.to_string(),
                format!("-{raw}"),
                format!("-{}", OFFSET + raw),
            ]
        } else {
            // Either negative form, so a group folder also keeps the files its
            // channel form names, and the other way round.
            let bare = if raw > OFFSET { raw - OFFSET } else { raw };
            vec![
                bare.to_string(),
                format!("-{bare}"),
                format!("-{}", OFFSET + bare),
            ]
        };
        // One read per purge, as 9.x counts once per folder: the names that
        // remaining rows still use in this folder under any alias.
        let mut patterns = aliases.iter().map(|a| format!("%/{a}/%"));
        macro_rules! surviving {
            ($pool:expr) => {
                sqlx::query_scalar::<_, String>(
                    "SELECT path FROM (
                        SELECT '/' || replace(file_path, $1, '/') AS path FROM media
                        UNION ALL SELECT '/' || replace(file_path, $1, '/') FROM media_versions
                    ) AS files WHERE path LIKE $2 OR path LIKE $3 OR path LIKE $4",
                )
                .bind("\\")
                .bind(patterns.next())
                .bind(patterns.next())
                .bind(patterns.next())
                .fetch_all($pool)
                .await?
            };
        }
        let surviving = match &store.db {
            Database::Sqlite(p) => surviving!(p),
            Database::Postgres(p) => surviving!(p),
        };
        let used: HashSet<&str> = surviving
            .iter()
            .filter_map(|path| {
                let (dir, name) = path.rsplit_once('/')?;
                let parent = dir.rsplit('/').next()?;
                aliases.iter().any(|a| a == parent).then_some(name)
            })
            .collect();
        for stored in files {
            let normal = stored.replace('\\', "/");
            let Some(name) = Path::new(&normal).file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let path = folder.join(name);
            if !used.contains(name) && fs::symlink_metadata(&path).await.is_ok_and(|m| !m.is_dir())
            {
                fs::remove_file(path).await?;
            }
        }
        match fs::remove_dir(&folder).await {
            Err(e) if e.kind() != io::ErrorKind::DirectoryNotEmpty => return Err(e.into()),
            _ => {}
        }
    }

    let avatars = root.join("avatars");
    if !directory(&avatars).await? {
        return Ok(());
    }
    // Avatars are shared even outside private dialogs: an authorized message
    // may display its sender. Preserve Python's account-local sighting history.
    macro_rules! shared {
        ($pool:expr) => {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(
                    SELECT 1 FROM chats WHERE id=$1
                    UNION ALL SELECT 1 FROM avatar_history WHERE chat_id=$1 AND account_id<>$2
                    UNION ALL SELECT 1 FROM messages WHERE sender_id=$1
                )",
            )
            .bind(chat)
            .bind(store.account)
            .fetch_one($pool)
            .await?
        };
    }
    let shared = match &store.db {
        Database::Sqlite(p) => shared!(p),
        Database::Postgres(p) => shared!(p),
    };
    if !shared {
        remove_avatars(&avatars, chat).await?;
    }
    Ok(())
}

async fn remove_avatars(avatars: &Path, chat: i64) -> io::Result<()> {
    let legacy = format!("{chat}.jpg");
    let prefix = format!("{chat}_");
    for kind in ["chats", "users"] {
        let dir = avatars.join(kind);
        if !directory(&dir).await? {
            continue;
        }
        let mut entries = fs::read_dir(dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            if let Some(name) = name.to_str()
                && (name == legacy || (name.starts_with(&prefix) && name.ends_with(".jpg")))
                && entry.file_type().await?.is_file()
            {
                fs::remove_file(entry.path()).await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../ci/delete_fixture.rs"]
mod delete_fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialogs::DialogPage;
    use ta_config::{Config, Ids};
    use ta_telegram::{
        Folder, PeerId,
        tl::{Deserializable, Serializable, enums as e, types as t},
    };

    fn user(id: i64, bot: bool, min: bool) -> e::User {
        let mut raw = vec![0; 8];
        raw.extend(id.to_bytes());
        let mut u = t::User::from_bytes(&raw).unwrap();
        u.bot = bot;
        u.min = min;
        u.into()
    }

    fn channel(id: i64, group: bool) -> e::Chat {
        let mut raw = vec![0; 8];
        raw.extend(id.to_bytes());
        raw.extend("Room".to_string().to_bytes());
        raw.extend(e::ChatPhoto::Empty.to_bytes());
        raw.extend(1_i32.to_bytes());
        let mut channel = t::Channel::from_bytes(&raw).unwrap();
        channel.megagroup = group;
        channel.into()
    }

    fn page(
        catalog: &mut Catalog,
        tab: Option<(Folder, &AccountScopedConfig<'_>)>,
        ids: &[i64],
        users: &[e::User],
        chats: &[e::Chat],
    ) {
        let dialogs: Vec<_> = ids
            .iter()
            .map(|&id| {
                let peer: e::Peer = PeerId::from_bot_api_dialog_id(id).unwrap().into();
                let mut raw = 0_i32.to_bytes();
                raw.extend(peer.to_bytes());
                raw.extend([0; 7 * 4]);
                raw.extend(
                    e::PeerNotifySettings::Settings(
                        t::PeerNotifySettings::from_bytes(&[0; 4]).unwrap(),
                    )
                    .to_bytes(),
                );
                t::Dialog::from_bytes(&raw).unwrap().into()
            })
            .collect();
        let mut budget = dialogs.len();
        catalog
            .collect(
                DialogPage {
                    dialogs: &dialogs,
                    messages: &[],
                    users,
                    chats,
                },
                tab,
                None,
                &mut budget,
            )
            .unwrap();
    }

    #[test]
    fn only_matching_complete_entities_on_list_pages_are_evidence() {
        let cfg = Config::from_map([
            ("CHAT_TYPES", "channels"),
            ("INCLUDE_FOLDER_IDS", "9"),
            ("GLOBAL_EXCLUDE_CHAT_IDS", "1,4,5,6,7,8"),
            ("PRIVATE_EXCLUDE_CHAT_IDS", "2"),
            ("GROUPS_EXCLUDE_CHAT_IDS", "-1000000000001,-1000000000003"),
            ("CHANNELS_EXCLUDE_CHAT_IDS", "-1000000000002,-1000000000004"),
        ])
        .unwrap();
        let scope = cfg.for_account(1).unwrap();
        let mut catalog = Catalog::default();
        let users = [
            user(1, false, false),
            user(2, true, false),
            user(3, false, false),
            user(4, false, true),
            user(6, false, false),
            user(8, false, true),
        ];
        // 3 is hidden, 4 partial, 5 unresolved, 6 direct-only and 7 absent.
        page(
            &mut catalog,
            Some((Folder::Main, &scope)),
            &[1, 3, 4, 5, 8],
            &users,
            &[],
        );
        page(&mut catalog, None, &[6], &users, &[]);
        let channels = [
            channel(1, true),
            channel(2, false),
            channel(3, false),
            channel(4, true),
        ];
        page(
            &mut catalog,
            Some((Folder::Archived, &scope)),
            &[
                1,
                2,
                -1_000_000_000_001,
                -1_000_000_000_002,
                -1_000_000_000_003,
                -1_000_000_000_004,
            ],
            &users,
            &channels,
        );
        assert_eq!(
            catalog.excluded,
            Ids::from([1, 2, -1_000_000_000_001, -1_000_000_000_002])
        );
        assert!(catalog.list(false, &scope).is_empty());
        assert!(catalog.list(true, &scope).is_empty());

        // A complete archived listing is sufficient even after a partial main one.
        page(
            &mut catalog,
            Some((Folder::Archived, &scope)),
            &[8],
            &[user(8, false, false)],
            &[],
        );
        assert!(catalog.excluded.contains(&8));

        let direct = Config::from_map([
            ("CHAT_IDS", "1"),
            ("EXCLUDE_CHAT_IDS", "1,2"),
            ("EXCLUDE_DELETE_EXISTING", "true"),
        ])
        .unwrap();
        let direct = direct.for_account(1).unwrap();
        let mut catalog = Catalog::default();
        page(
            &mut catalog,
            Some((Folder::Main, &direct)),
            &[1, 2],
            &users,
            &[],
        );
        assert!(catalog.excluded.is_empty());
        assert_eq!(catalog.list(false, &direct)[0].id, 1);
    }

    async fn exact_exclusions(postgres: bool) {
        use delete_fixture::{CHANNEL, check, config, fixture};
        for (id, other, typed) in [
            (-7, "7", "GROUPS_EXCLUDE_CHAT_IDS"),
            (CHANNEL, "7", "CHANNELS_EXCLUDE_CHAT_IDS"),
            (7, "-7", "PRIVATE_EXCLUDE_CHAT_IDS"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let root = root.path();
            let db = fixture(postgres, "exclude_chat", root, id).await;
            let mut peer = crate::dialogs::tests::test_peer(id);
            if id == CHANNEL {
                peer.kind = ta_config::ChatKind {
                    is_channel: true,
                    ..Default::default()
                };
            }
            // Both backup entry points observe fresh dialogs every run.
            for (key, value, extra, excluded) in [
                ("EXCLUDE_CHAT_IDS", "", ("EXCLUDE_FOLDER_IDS", "7"), false),
                (
                    "EXCLUDE_CHAT_IDS",
                    "",
                    ("TG_ACCOUNT_2_INCLUDE_FOLDER_IDS", "7"),
                    false,
                ),
                (
                    "EXCLUDE_CHAT_IDS",
                    other,
                    ("CHAT_TYPES", "private,groups,channels"),
                    true,
                ),
                (
                    "EXCLUDE_CHAT_IDS",
                    other,
                    ("PRIORITY_CHAT_IDS", id.to_string().as_str()),
                    true,
                ),
                (
                    "EXCLUDE_CHAT_IDS",
                    other,
                    ("SKIP_MEDIA_CHAT_IDS", id.to_string().as_str()),
                    true,
                ),
                (
                    typed,
                    other,
                    (
                        if id == 7 {
                            "GROUPS_EXCLUDE_CHAT_IDS"
                        } else {
                            "PRIVATE_EXCLUDE_CHAT_IDS"
                        },
                        id.to_string().as_str(),
                    ),
                    true,
                ),
                (
                    typed,
                    other,
                    ("INCLUDE_CHAT_IDS", id.to_string().as_str()),
                    false,
                ),
                (
                    if id == 7 {
                        "GROUPS_EXCLUDE_CHAT_IDS"
                    } else {
                        "PRIVATE_EXCLUDE_CHAT_IDS"
                    },
                    id.to_string().as_str(),
                    ("CHAT_TYPES", "private,groups,channels"),
                    false,
                ),
                (
                    typed,
                    other,
                    ("CHAT_TYPES", "private,groups,channels"),
                    true,
                ),
            ] {
                let mut cfg = config(root, key, id, value, extra);
                let store = Store {
                    db: db.clone(),
                    account: 2,
                };
                for enabled in [false, true, true] {
                    cfg.exclude_delete_existing = enabled;
                    let mut scope = cfg.for_account(2).unwrap();
                    scope.normalize_filter_ids(&store.chat_ids().await.unwrap());
                    let mut catalog = Catalog::default();
                    catalog.observe_exclusion(&scope, id, &peer);
                    catalog.apply_exclusions(&store, &scope).await;
                    check(&db, root, id, 2, 2).await;
                    assert_eq!(catalog.excluded.contains(&id), excluded, "{key}");
                }
            }
            let cfg = config(
                root,
                typed,
                id,
                other,
                ("CHAT_TYPES", "private,groups,channels"),
            );
            let store = Store {
                db: db.clone(),
                account: 1,
            };
            let scope = cfg.for_account(1).unwrap();
            let mut catalog = Catalog::default();
            catalog.observe_exclusion(&scope, id, &peer);
            catalog.apply_exclusions(&store, &scope).await;
            check(&db, root, id, 1, 1).await;
        }
    }

    #[tokio::test]
    async fn sqlite_exact_exclusions() {
        if !delete_fixture::inspect_warnings(
            "dialogs::exclusions::tests::sqlite_exact_exclusions",
            "EXCLUDE_DELETE_EXISTING",
            30,
        ) {
            exact_exclusions(false).await;
        }
    }
    #[tokio::test]
    #[ignore = "requires the private databases from ci/integration.sh"]
    async fn postgres_exact_exclusions() {
        exact_exclusions(true).await;
    }

    async fn sqlite() -> Database {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        db
    }

    async fn execute(db: &Database, sql: &'static str) {
        match db {
            Database::Sqlite(p) => {
                sqlx::raw_sql(sql).execute(p).await.unwrap();
            }
            Database::Postgres(p) => {
                sqlx::raw_sql(sql).execute(p).await.unwrap();
            }
        }
    }

    async fn count(db: &Database, sql: &'static str) -> i64 {
        match db {
            Database::Sqlite(p) => sqlx::query_scalar(sql).fetch_one(p).await.unwrap(),
            Database::Postgres(p) => sqlx::query_scalar(sql).fetch_one(p).await.unwrap(),
        }
    }

    async fn file(root: &Path, name: &str) {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).await.unwrap();
        fs::write(path, b"fixture").await.unwrap();
    }

    fn catalog(scope: &AccountScopedConfig<'_>) -> Catalog {
        let mut catalog = Catalog::default();
        page(
            &mut catalog,
            Some((Folder::Main, scope)),
            &[1],
            &[user(1, false, false)],
            &[],
        );
        page(
            &mut catalog,
            Some((Folder::Archived, scope)),
            &[2],
            &[user(2, true, false)],
            &[],
        );
        catalog
    }

    async fn exercise(db: Database, root: &Path) {
        execute(&db, "
            INSERT INTO metadata(key,value) VALUES
                ('reaction_observed_us:2:1:7','1'),('reaction_observed_us:1:1:7','1'),
                ('reaction_observed_us:2:10:7','1'),
                ('listener:reaction:2:1:7','{}'),('listener:reaction:1:1:7','{}'),
                ('listener:reaction:2:10:7','{}');
            INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
                (1,1,'first','private',1),(2,1,'second','private',1),(2,2,'bot','private',1),
                (2,3,'absent','private',1);
            INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
                SELECT account_id,id,1,CURRENT_TIMESTAMP,0,0 FROM chats;
            INSERT INTO message_versions(account_id,chat_id,message_id,date,change_hash)
                SELECT account_id,id,1,CURRENT_TIMESTAMP,ref FROM chats;
            INSERT INTO message_snapshots(account_id,chat_id,message_id,kind,payload,observed_at)
                SELECT account_id,id,1,'poll','{}',CURRENT_TIMESTAMP FROM chats;
            INSERT INTO media(account_id,chat_id,message_id,id,downloaded)
                SELECT account_id,id,1,'live',1 FROM chats WHERE id=1;
            INSERT INTO media_versions(account_id,chat_id,message_id,media_id,downloaded,date,captured_at)
                SELECT account_id,id,1,'old',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP FROM chats WHERE id=1;
            INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at)
                SELECT account_id,id,'done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP FROM media
                UNION ALL SELECT account_id,media_id,'done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP FROM media_versions;
            INSERT INTO media(account_id,chat_id,message_id,id,file_path,downloaded) VALUES
                (1,1,1,'d1','1/data',1),(2,1,1,'d1','1/data',1),
                (2,2,1,'d2','2/data',1),(2,2,1,'l2','2/link',1);
            INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,observed_at)
                SELECT account_id,id,1,'x',1,CURRENT_TIMESTAMP FROM chats;
            INSERT INTO reactions(account_id,chat_id,message_id,emoji,count)
                SELECT account_id,id,1,'x',1 FROM chats;
            INSERT INTO sync_status(account_id,chat_id,last_message_id,message_count)
                SELECT account_id,id,1,1 FROM chats;
            INSERT INTO forum_topics(account_id,chat_id,id,title)
                SELECT account_id,id,1,'Topic' FROM chats;
            INSERT INTO chat_folders(account_id,id,title) VALUES (1,1,'A'),(2,1,'B');
            INSERT INTO chat_folder_members(account_id,chat_id,folder_id)
                SELECT account_id,id,1 FROM chats;
            INSERT INTO push_subscriptions(endpoint,p256dh,auth,chat_id)
                VALUES ('one','x','y',1),('two','x','y',2),('all','x','y',NULL);
        ").await;
        for name in [
            "1/data",
            "2/data",
            "3/data",
            "_shared/blob",
            "avatars/users/1_current.jpg",
            "avatars/chats/2.jpg",
            "avatars/users/2_8.jpg",
            "avatars/users/20_8.jpg",
        ] {
            file(root, name).await;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("../_shared/blob", root.join("2/link")).unwrap();

        let mut cfg = Config::from_map([
            ("EXCLUDE_CHAT_IDS", "1,3"),
            ("PRIVATE_EXCLUDE_CHAT_IDS", "2"),
        ])
        .unwrap();
        cfg.media_path = root.into();
        let second = Store {
            db: db.clone(),
            account: 2,
        };
        let scope = cfg.for_account(1).unwrap();
        catalog(&scope).apply_exclusions(&second, &scope).await;
        // The listener's pending reaction journal goes with the chat, so an
        // old snapshot cannot attach to a recaptured message.
        const TARGET: &str = "SELECT COUNT(*) FROM metadata
            WHERE key IN ('reaction_observed_us:2:1:7','listener:reaction:2:1:7')";
        const NEIGHBORS: &str = "SELECT COUNT(*) FROM metadata
            WHERE key IN ('reaction_observed_us:1:1:7','reaction_observed_us:2:10:7',
                'listener:reaction:1:1:7','listener:reaction:2:10:7')";
        assert_eq!(count(&db, TARGET).await, 2);
        assert_eq!(count(&db, NEIGHBORS).await, 4);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM chats").await, 4);
        assert!(root.join("2/data").is_file());

        cfg.exclude_delete_existing = true;
        let scope = cfg.for_account(1).unwrap();
        catalog(&scope).apply_exclusions(&second, &scope).await;
        assert_eq!(count(&db, TARGET).await, 0);
        assert_eq!(count(&db, NEIGHBORS).await, 4);
        const ROWS: &str = "SELECT COUNT(*) FROM (
            SELECT account_id FROM chats UNION ALL SELECT account_id FROM messages
            UNION ALL SELECT account_id FROM message_versions UNION ALL SELECT account_id FROM message_snapshots
            UNION ALL SELECT account_id FROM media UNION ALL SELECT account_id FROM media_versions
            UNION ALL SELECT account_id FROM media_transcripts UNION ALL SELECT account_id FROM reaction_history
            UNION ALL SELECT account_id FROM reactions UNION ALL SELECT account_id FROM sync_status
            UNION ALL SELECT account_id FROM forum_topics UNION ALL SELECT account_id FROM chat_folder_members
        ) AS remaining";
        assert_eq!(count(&db, ROWS).await, 23);
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM chats WHERE account_id=2 AND id=3"
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM media_transcripts WHERE account_id=1"
            )
            .await,
            2
        );
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM push_subscriptions").await,
            2
        );
        for name in [
            "1/data",
            "3/data",
            "_shared/blob",
            "avatars/users/1_current.jpg",
            "avatars/users/20_8.jpg",
        ] {
            assert!(root.join(name).is_file());
        }
        for name in ["2", "avatars/chats/2.jpg", "avatars/users/2_8.jpg"] {
            assert!(!root.join(name).exists());
        }
        let first = Store {
            db: db.clone(),
            account: 1,
        };
        catalog(&scope).apply_exclusions(&first, &scope).await;
        assert_eq!(count(&db, ROWS).await, 9);
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM push_subscriptions WHERE chat_id IS NOT NULL"
            )
            .await,
            0
        );
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM push_subscriptions").await,
            1
        );
        assert!(!root.join("1").exists());
        assert!(!root.join("avatars/users/1_current.jpg").exists());
        assert!(root.join("_shared/blob").is_file());

        legacy_references(&first, root, &scope).await;
    }

    async fn legacy_references(store: &Store, root: &Path, scope: &AccountScopedConfig<'_>) {
        // A migrated archive may only have the bytes under the old folder name.
        // Opaque media keys can also overlap between current and earlier edits.
        execute(&store.db, "
            INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
                (1,1,'drop-user','private',1),(1,2,'drop-bot','private',1),
                (1,-1,'group','group',1),(2,-1000000000002,'channel','channel',1);
            INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
                SELECT account_id,id,1,CURRENT_TIMESTAMP,0,0 FROM chats
                WHERE ref IN ('drop-user','drop-bot','group','channel');
            INSERT INTO media(account_id,chat_id,message_id,id,file_path,downloaded) VALUES
                (1,-1,1,'kept-live','-1/photo',1),(1,2,1,'kept-edit',NULL,0);
            INSERT INTO media_versions(account_id,chat_id,message_id,media_id,file_path,downloaded,date,captured_at) VALUES
                (1,1,1,'kept-live',NULL,0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
                (1,-1,1,'kept-edit',NULL,0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
                (2,-1000000000002,1,'old','-1000000000002/movie',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
            INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at) VALUES
                (1,'kept-live','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
                (1,'kept-edit','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
        ").await;
        file(root, "1/photo").await;
        file(root, "2/movie").await;
        catalog(scope).apply_exclusions(store, scope).await;
        assert_eq!(
            count(&store.db, "SELECT COUNT(*) FROM chats WHERE id IN (1,2)").await,
            0
        );
        assert_eq!(
            count(&store.db, "SELECT COUNT(*) FROM media_transcripts").await,
            2
        );
        assert!(root.join("1/photo").is_file());
        assert!(root.join("2/movie").is_file());
    }

    #[tokio::test]
    async fn sqlite_keeps_shared_files_and_only_removes_the_selected_account() {
        let root = tempfile::tempdir().unwrap();
        exercise(sqlite().await, root.path()).await;
    }

    #[tokio::test]
    async fn rollback_keeps_files_and_does_not_block_the_next_exclusion() {
        let root = tempfile::tempdir().unwrap();
        let db = sqlite().await;
        execute(
            &db,
            "
            INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
                VALUES (1,1,'a','private',1),(1,2,'b','private',1);
            INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
                SELECT account_id,id,1,CURRENT_TIMESTAMP,0,0 FROM chats;
            INSERT INTO media(account_id,chat_id,message_id,id,file_path,downloaded)
                VALUES (1,1,1,'a','1/data',1),(1,2,1,'b','2/data',1);
            CREATE TRIGGER stop_delete BEFORE DELETE ON chats WHEN OLD.id=1
            BEGIN SELECT RAISE(ABORT,'synthetic failure'); END;
        ",
        )
        .await;
        file(root.path(), "1/data").await;
        file(root.path(), "2/data").await;
        let mut cfg = Config::from_map([
            ("EXCLUDE_DELETE_EXISTING", "true"),
            ("EXCLUDE_CHAT_IDS", "1,2"),
        ])
        .unwrap();
        cfg.media_path = root.path().into();
        let scope = cfg.for_account(1).unwrap();
        let store = Store { db, account: 1 };
        catalog(&scope).apply_exclusions(&store, &scope).await;
        assert_eq!(
            count(&store.db, "SELECT COUNT(*) FROM messages WHERE chat_id=1").await,
            1
        );
        assert_eq!(
            count(&store.db, "SELECT COUNT(*) FROM chats WHERE id=2").await,
            0
        );
        assert!(root.path().join("1/data").is_file());
        assert!(!root.path().join("2").exists());
    }

    async fn purge_chat_one(rows: &'static str, files: &[&str]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let db = sqlite().await;
        execute(&db, rows).await;
        for name in files {
            file(root.path(), name).await;
        }
        let mut cfg = Config::from_map([
            ("EXCLUDE_DELETE_EXISTING", "true"),
            ("EXCLUDE_CHAT_IDS", "1"),
        ])
        .unwrap();
        cfg.media_path = root.path().into();
        let scope = cfg.for_account(1).unwrap();
        let store = Store { db, account: 1 };
        catalog(&scope).apply_exclusions(&store, &scope).await;
        root
    }

    #[tokio::test]
    async fn a_file_placed_before_its_row_commits_survives_the_purge() {
        // Another account's download placed 1/fresh and has not committed
        // its row yet. Only the purged row's own file may go.
        let root = purge_chat_one(
            "
            INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
                VALUES (1,1,'a','private',1),(2,1,'b','private',1);
            INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
                SELECT account_id,id,1,CURRENT_TIMESTAMP,0,0 FROM chats;
            INSERT INTO media(account_id,chat_id,message_id,id,file_path,downloaded)
                VALUES (1,1,1,'old','1/old',1);
        ",
            &["1/old", "1/fresh"],
        )
        .await;
        assert!(!root.path().join("1/old").exists());
        assert!(root.path().join("1/fresh").is_file());
    }

    #[tokio::test]
    async fn a_file_another_chat_still_names_survives_the_purge() {
        let root = purge_chat_one(
            "
            INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
                VALUES (1,1,'a','private',1),(1,5,'b','private',1);
            INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
                SELECT account_id,id,1,CURRENT_TIMESTAMP,0,0 FROM chats;
            INSERT INTO media(account_id,chat_id,message_id,id,file_path,downloaded) VALUES
                (1,1,1,'own','1/own',1),(1,1,1,'shared','1/shared',1),
                (1,5,1,'linked','1/shared',1);
        ",
            &["1/own", "1/shared"],
        )
        .await;
        assert!(!root.path().join("1/own").exists());
        assert!(root.path().join("1/shared").is_file());
    }

    #[tokio::test]
    async fn a_purged_chat_starts_a_new_failure_record() {
        let root = tempfile::tempdir().unwrap();
        let db = sqlite().await;
        execute(
            &db,
            r#"
            INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
                VALUES (1,1,'a','private',1),(2,1,'b','private',1),(2,2,'c','private',1);
            INSERT INTO metadata(key,value) VALUES
                ('message_failures_1','{"frozen_id":0,"runs":0,"given_up_total":1,"given_up_ids":[5]}'),
                ('message_failures_1_account_2','{"given_up_total":1,"given_up_ids":[5]}'),
                ('message_failures_2_account_2','{"given_up_total":1,"given_up_ids":[5]}');
        "#,
        )
        .await;
        let mut cfg = Config::from_map([
            ("EXCLUDE_DELETE_EXISTING", "true"),
            ("EXCLUDE_CHAT_IDS", "1"),
        ])
        .unwrap();
        cfg.media_path = root.path().into();
        let scope = cfg.for_account(1).unwrap();
        let store = Store {
            db: db.clone(),
            account: 2,
        };
        catalog(&scope).apply_exclusions(&store, &scope).await;
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM metadata WHERE key='message_failures_1_account_2'"
            )
            .await,
            0
        );
        // The other account's record and this account's other chats stay.
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM metadata WHERE key IN
                    ('message_failures_1','message_failures_2_account_2')"
            )
            .await,
            2
        );
        // Included again, ID 5 only freezes the cursor on its first failure.
        assert!(!store.record_failure(1, 5).await.unwrap());
        assert!(store.record_failure(1, 5).await.unwrap());
    }

    #[tokio::test]
    async fn other_ids_and_old_media_can_still_reference_an_excluded_folder() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("media_%");
        let store = Store {
            db: sqlite().await,
            account: 1,
        };
        execute(&store.db, "
            INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES (2,3,'other','private',1);
            INSERT INTO messages(account_id,chat_id,id,sender_id,date,is_outgoing,is_pinned)
                VALUES (2,3,1,1,CURRENT_TIMESTAMP,0,0);
            INSERT INTO media(account_id,id,chat_id,message_id,file_path,downloaded)
                VALUES (2,'live',3,1,'1/file',1),(2,'legacy',NULL,NULL,'4/file',1);
            INSERT INTO media_versions(account_id,chat_id,message_id,media_id,file_path,downloaded,date,captured_at)
                VALUES (2,3,1,'old','/media_%/2/file',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
        ").await;
        for path in [
            "1/file",
            "2/file",
            "-4/file",
            "-1000000000004/file",
            "avatars/users/1.jpg",
        ] {
            file(&root, path).await;
        }
        for id in [1, 2, -4, -1_000_000_000_004] {
            cleanup(&store, &root, id, &[format!("{id}/file")])
                .await
                .unwrap();
            assert!(root.join(format!("{id}/file")).is_file());
        }
        assert!(root.join("avatars/users/1.jpg").is_file());
        store.db.close().await;
        assert!(cleanup(&store, &root, 1, &["1/file".into()]).await.is_err());
        assert!(root.join("1/file").is_file());
    }

    // A negative chat's folder keeps a file that a row names under the other
    // negative form, as under the bare form.
    #[tokio::test]
    async fn a_negative_chat_folder_keeps_files_named_under_either_negative_form() {
        for (chat, rows) in [
            (
                -7_i64,
                "INSERT INTO media(account_id,id,chat_id,message_id,file_path,downloaded)
                    VALUES (2,'kept',NULL,NULL,'-1000000000007/file',1)",
            ),
            (
                -1_000_000_000_007,
                "INSERT INTO media(account_id,id,chat_id,message_id,file_path,downloaded)
                    VALUES (2,'kept',NULL,NULL,'-7/file',1)",
            ),
            (-7, "SELECT 1"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let store = Store {
                db: sqlite().await,
                account: 1,
            };
            execute(&store.db, rows).await;
            let name = format!("{chat}/file");
            file(temp.path(), &name).await;
            cleanup(&store, temp.path(), chat, std::slice::from_ref(&name))
                .await
                .unwrap();
            // The last case names the file nowhere else, so it goes.
            let kept = rows != "SELECT 1";
            assert_eq!(temp.path().join(&name).is_file(), kept, "{chat}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cleanup_does_not_follow_directory_links() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        file(root, "_shared/1.jpg").await;
        fs::create_dir(root.join("avatars")).await.unwrap();
        for path in ["1", "avatars/chats"] {
            std::os::unix::fs::symlink(root.join("_shared"), root.join(path)).unwrap();
        }
        let store = Store {
            db: sqlite().await,
            account: 1,
        };
        cleanup(&store, root, 1, &["1.jpg".into()]).await.unwrap();
        assert!(root.join("_shared/1.jpg").is_file());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires local initdb and pg_ctl"]
    async fn postgres_keeps_shared_files_and_only_removes_the_selected_account() {
        use std::process::Command;
        struct Cluster(tempfile::TempDir);
        impl Drop for Cluster {
            fn drop(&mut self) {
                let _ = Command::new("pg_ctl")
                    .arg("-D")
                    .arg(self.0.path().join("data"))
                    .args(["-m", "immediate", "-w", "stop"])
                    .status();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let data = root.join("data");
        assert!(
            Command::new("initdb")
                .arg("-D")
                .arg(&data)
                .args([
                    "--no-locale",
                    "-E",
                    "UTF8",
                    "-U",
                    "synthetic",
                    "-A",
                    "trust"
                ])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(
            Command::new("pg_ctl")
                .arg("-D")
                .arg(&data)
                .arg("-l")
                .arg(root.join("server.log"))
                .arg("-o")
                .arg(format!("-c listen_addresses='' -k '{}'", root.display()))
                .args(["-w", "start"])
                .status()
                .unwrap()
                .success()
        );
        let _cluster = Cluster(dir);
        let db = Database::connect(&format!(
            "postgresql://synthetic@localhost/postgres?host={}&sslmode=disable",
            root.display()
        ))
        .await
        .unwrap();
        for ddl in [
            include_str!("../../ta-db/sql/postgresql_core.sql"),
            include_str!("../../ta-db/sql/postgresql_history.sql"),
            include_str!("../../ta-db/sql/indexes.sql"),
        ] {
            execute(&db, ddl).await;
        }
        exercise(db, &root.join("media")).await;
    }
}
