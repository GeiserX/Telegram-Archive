// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use ta_config::Ids;

const OTHER: i64 = -1_000_000_000_008;

fn group(id: i64, target: Option<i64>) -> Dialog {
    let chat = t::Chat {
        creator: false,
        left: false,
        deactivated: target.is_some(),
        call_active: false,
        call_not_empty: false,
        noforwards: false,
        id,
        title: "Basic group".into(),
        photo: e::ChatPhoto::Empty,
        participants_count: 2,
        date: 1,
        version: 1,
        migrated_to: target.map(|channel_id| {
            t::InputChannel {
                channel_id,
                access_hash: 0,
            }
            .into()
        }),
        admin_rights: None,
        default_banned_rights: None,
    };
    Dialog::entity(&PeerId::chat(id).unwrap().into(), &[], &[chat.into()]).unwrap()
}

fn service(channel_id: i64) -> e::Message {
    let action: e::MessageAction = t::MessageActionChatMigrateTo { channel_id }.into();
    let mut bytes = 0_i32.to_bytes();
    bytes.extend(1_i32.to_bytes());
    bytes.extend(e::Peer::from(PeerId::chat(3).unwrap()).to_bytes());
    bytes.extend(10_i32.to_bytes());
    bytes.extend(action.to_bytes());
    let mut msg = t::MessageService::from_bytes(&bytes).unwrap();
    msg.from_id = Some(PeerId::user(8).unwrap().into());
    msg.into()
}

#[tokio::test]
async fn migration_reads_the_last_batch_and_retries_only_for_its_account() {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let first = Archive::open(db.clone(), temp.path().join("a"), OWNER + 1, 1, "A")
        .await
        .unwrap();
    let archive = Archive::open(db.clone(), temp.path().join("b"), OWNER, 2, "B")
        .await
        .unwrap();
    let other = Store {
        db: db.clone(),
        account: first.account_id(),
    };
    other.save_followed(&Ids::from([OTHER])).await.unwrap();

    let cfg = Config::from_map([("CHAT_IDS", "-3"), ("FOLLOW_CHAT_MIGRATIONS", "true")]).unwrap();
    let mut source = scripted(vec![message(9)]);
    source.migration_row = Some(service(7));
    let mut sweep = client(source, &db, archive.account_id(), &cfg);
    sweep.catalog = Catalog::default();
    sweep.catalog.insert(-3, group(3, None));
    // Unselected entities must not contribute live migrations.
    sweep.catalog.insert(-4, group(4, Some(8)));
    let report = sweep.run(&archive).await.unwrap();
    assert_eq!(report.completed, [-3, CHAT]);
    assert_eq!((report.dialogs, report.messages), (2, 2));
    assert_eq!(*sweep.source.lookups.lock().unwrap(), [(peer().id, None)]);
    assert_eq!(sweep.store.migration_markers().await.unwrap(), [(-3, CHAT)]);
    assert!(other.migration_markers().await.unwrap().is_empty());
    assert_eq!(other.followed(true).await.unwrap(), Ids::from([OTHER]));
    assert_eq!(sweep.store.followed(true).await.unwrap(), Ids::from([CHAT]));
    assert!(sweep.store.followed(false).await.unwrap().is_empty());

    // Reload into a new whitelist sweep without the old group. A known
    // successor gets an exact lookup and resumes from its own durable cursor.
    let mut retry = client(scripted(vec![]), &db, archive.account_id(), &cfg);
    retry.catalog = Catalog::default();
    retry.catalog.followed = retry.store.followed(true).await.unwrap();
    let report = retry.run(&archive).await.unwrap();
    assert_eq!(report.completed, [CHAT]);
    assert_eq!(*retry.source.starts.lock().unwrap(), [9]);
    assert_eq!(*retry.source.lookups.lock().unwrap(), [(peer().id, None)]);
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let archived: i32 =
        sqlx::query_scalar("SELECT is_archived FROM chats WHERE account_id=$1 AND id=$2")
            .bind(archive.account_id())
            .bind(CHAT)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(archived, 1);
    // Merge another writer's decision without losing the earlier one.
    retry
        .store
        .save_followed(&Ids::from([OTHER]))
        .await
        .unwrap();
    let raw: String =
        sqlx::query_scalar("SELECT value FROM metadata WHERE key='followed_migrations_account_2'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(raw, format!("[{OTHER},{CHAT}]"));
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT key FROM metadata WHERE key LIKE 'followed_migrations%' ORDER BY key",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        keys,
        ["followed_migrations", "followed_migrations_account_2"]
    );
}

#[tokio::test]
async fn migration_live_pointer_wins_and_inaccessible_target_stays_durable() {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), temp.path().join("a"), OWNER, 1, "A")
        .await
        .unwrap();
    let disabled = Config::from_map([("GROUPS_INCLUDE_CHAT_IDS", "-3")]).unwrap();
    let mut source = scripted(vec![]);
    source.migration_row = Some(service(7));
    let mut off = client(source, &db, archive.account_id(), &disabled);
    off.catalog.insert(-3, group(3, Some(8)));
    assert_eq!(off.run(&archive).await.unwrap().completed, [-3]);
    assert!(off.source.lookups.lock().unwrap().is_empty());
    assert!(off.store.followed(true).await.unwrap().is_empty());

    let enabled = Config::from_map([
        ("GROUPS_INCLUDE_CHAT_IDS", "-3"),
        ("FOLLOW_CHAT_MIGRATIONS", "yes"),
    ])
    .unwrap();
    // Historical markers alone must not expand an empty primary selection.
    let mut empty = client(scripted(vec![]), &db, archive.account_id(), &enabled);
    assert_eq!(empty.run(&archive).await.unwrap().dialogs, 0);
    assert!(empty.store.followed(true).await.unwrap().is_empty());

    let mut on = client(scripted(vec![]), &db, archive.account_id(), &enabled);
    let old = group(3, Some(8));
    let hint = old.migrated_to.unwrap();
    on.catalog.insert(-3, old);
    let report = on.run(&archive).await.unwrap();
    assert_eq!(report.completed, [-3]);
    assert_eq!(report.unresolved, 1);
    assert_eq!(*on.source.lookups.lock().unwrap(), [(hint.id, Some(hint))]);
    assert_eq!(on.store.followed(true).await.unwrap(), Ids::from([OTHER]));

    // A scoped exclusion on a follow addition never removes its durable decision.
    let excluded = Config::from_map([
        ("CHAT_IDS", "-3"),
        ("FOLLOW_CHAT_MIGRATIONS", "1"),
        ("CHANNELS_EXCLUDE_CHAT_IDS", "-1000000000008"),
    ])
    .unwrap();
    let mut next = client(scripted(vec![]), &db, archive.account_id(), &excluded);
    next.catalog.insert(-3, group(3, Some(8)));
    next.catalog.followed = next.store.followed(true).await.unwrap();
    assert_eq!(next.run(&archive).await.unwrap().completed, [-3]);
    assert!(next.source.lookups.lock().unwrap().is_empty());
    assert_eq!(next.store.followed(true).await.unwrap(), Ids::from([OTHER]));
}

#[tokio::test]
async fn an_archived_only_selection_still_follows_its_migration() {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), temp.path().join("a"), OWNER, 1, "A")
        .await
        .unwrap();
    let cfg = Config::from_map([
        ("GROUPS_INCLUDE_CHAT_IDS", "-3"),
        ("FOLLOW_CHAT_MIGRATIONS", "true"),
    ])
    .unwrap();
    let mut sweep = client(scripted(vec![]), &db, archive.account_id(), &cfg);
    let mut old = group(3, Some(8));
    old.archived = true;
    let hint = old.migrated_to.unwrap();
    sweep.catalog.insert(-3, old);
    let report = sweep.run(&archive).await.unwrap();
    assert_eq!(report.completed, [-3]);
    assert_eq!(
        *sweep.source.lookups.lock().unwrap(),
        [(hint.id, Some(hint))]
    );
    assert_eq!(
        sweep.store.followed(true).await.unwrap(),
        Ids::from([OTHER])
    );
}

#[tokio::test]
async fn migration_type_and_whitelist_admissions_respect_existing_policy() {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), temp.path().join("a"), OWNER, 1, "A")
        .await
        .unwrap();
    for (explicit, excluded, selected) in [
        ("", "", true),
        ("", "-1000000000007", false),
        ("-3", "-1000000000007", false),
        ("-1000000000007", "-1000000000007", true),
    ] {
        let cfg = Config::from_map([
            ("CHAT_TYPES", "private"),
            ("FOLLOW_CHAT_MIGRATIONS", "true"),
            ("CHAT_IDS", explicit),
            ("GROUPS_EXCLUDE_CHAT_IDS", excluded),
        ])
        .unwrap();
        let mut sweep = client(scripted(vec![]), &db, archive.account_id(), &cfg);
        sweep.catalog.followed.insert(CHAT);
        let report = sweep.run(&archive).await.unwrap();
        assert_eq!(report.completed.contains(&CHAT), selected);
        assert!(sweep.source.lookups.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn one_failed_follow_lookup_does_not_block_the_others() {
    let wanted = Ids::from([OTHER, CHAT]);
    let down = Some(PeerId::channel(8).unwrap());
    let source = Fake {
        down,
        ..Default::default()
    };
    let mut catalog = Catalog::default();
    let admitted = catalog.admit_followed(&source, &wanted).await.unwrap();
    assert_eq!(admitted, Ids::from([CHAT]));
    assert!(!catalog.peers.contains_key(&OTHER));
}

// A long FloodWait for a supergroup followed earlier costs only that one. The
// chats of the account are still backed up.
#[tokio::test]
async fn a_long_wait_for_a_followed_supergroup_costs_only_itself() {
    let cfg = Config::from_map([("FOLLOW_CHAT_MIGRATIONS", "true")]).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), temp.path().into(), OWNER, 1, "A")
        .await
        .unwrap();
    let source = Fake {
        down: Some(PeerId::channel(8).unwrap()),
        flood: true,
        ..scripted(vec![message(9)])
    };
    let mut sweep = client(source, &db, archive.account_id(), &cfg);
    sweep.catalog.followed.insert(OTHER);
    let report = sweep.run(&archive).await.unwrap();
    assert_eq!((report.completed, report.unresolved), (vec![CHAT], 1));
    assert_eq!(sweep.source.lookups.lock().unwrap().len(), 1);
}

/// A sweep of one group that turns out to have moved to CHAT.
fn moved<'a>(
    source: Fake,
    db: &Database,
    archive: &Archive,
    cfg: &'a Config,
) -> TelegramClient<'a, Fake> {
    let source = Fake {
        migration_row: Some(service(7)),
        script: Some(vec![message(9)]),
        ..source
    };
    let mut sweep = client(source, db, archive.account_id(), cfg);
    sweep.catalog = Catalog::default();
    sweep.catalog.insert(-3, group(3, None));
    sweep
}

// As in 9.x (telegram_backup.py:1183), the backup goes on without the new
// supergroup, and the next one captures it.
#[tokio::test]
async fn a_new_supergroup_that_fails_costs_only_itself() {
    let cfg = Config::from_map([("CHAT_IDS", "-3"), ("FOLLOW_CHAT_MIGRATIONS", "true")]).unwrap();
    for (error, ends) in [
        (
            (|| RpcError::Flood {
                seconds: 4000,
                premium: false,
            }) as fn() -> RpcError,
            false,
        ),
        (|| RpcError::Stopped, true),
        (|| RpcError::Unauthorized, true),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let archive = Archive::open(db.clone(), temp.path().into(), OWNER, 1, "A")
            .await
            .unwrap();
        let source = Fake {
            down: Some(peer().id),
            refresh_error: Some(error),
            ..Default::default()
        };
        let mut sweep = moved(source, &db, &archive, &cfg);
        let result = sweep.run(&archive).await;
        assert_eq!(result.is_err(), ends, "{:?}: {result:?}", error());
        // Kept for the next run in either case.
        assert_eq!(sweep.store.followed(true).await.unwrap(), Ids::from([CHAT]));
        if let Ok(report) = result {
            assert_eq!((report.completed, report.unresolved), (vec![-3], 1));
            assert!(report.running.is_some());
        }
    }
}

// One failed chat costs only itself here too. A lost database ends the run.
#[tokio::test]
async fn a_lost_database_ends_the_replay_of_a_migration() {
    let cfg = Config::from_map([("CHAT_IDS", "-3"), ("FOLLOW_CHAT_MIGRATIONS", "true")]).unwrap();
    const REFUSED: &str = "CREATE TRIGGER refused BEFORE INSERT ON messages
        BEGIN SELECT RAISE(ABORT,'synthetic'); END;";
    const UNREADABLE: &str = "CREATE TRIGGER refused BEFORE INSERT ON messages
        BEGIN SELECT RAISE(ABORT,'synthetic'); END;
        ALTER TABLE accounts RENAME TO gone";
    for (sql, expected) in [
        (REFUSED, None),
        (UNREADABLE, Some(Error::Database)),
        ("", Some(Error::Disconnected)),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let archive = Archive::open(db.clone(), temp.path().into(), OWNER, 1, "A")
            .await
            .unwrap();
        let source = Fake {
            breaks: Some((db.clone(), sql)),
            ..Default::default()
        };
        let result = moved(source, &db, &archive, &cfg).run(&archive).await;
        match (result, expected) {
            (Ok(report), None) => {
                assert_eq!(
                    (report.completed, report.unfinished),
                    (vec![-3], vec![CHAT])
                )
            }
            (Err(CaptureError::Archive(e)), Some(expected)) => {
                assert_eq!(e.to_string(), expected.to_string())
            }
            (result, _) => panic!("{sql:?}: {result:?}"),
        }
    }
}

#[tokio::test]
async fn the_second_pass_belongs_to_the_same_backup() {
    let cfg = Config::from_map([("CHAT_IDS", "-3"), ("FOLLOW_CHAT_MIGRATIONS", "true")]).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), temp.path().into(), OWNER, 1, "A")
        .await
        .unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "CREATE TRIGGER no_start BEFORE UPDATE ON metadata
         WHEN NEW.key='backup_in_progress' AND NEW.value='1' AND EXISTS (SELECT 1 FROM messages)
         BEGIN SELECT RAISE(ABORT,'synthetic'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut sweep = moved(Fake::default(), &db, &archive, &cfg);
    let report = sweep.run(&archive).await.unwrap();
    assert_eq!((report.completed, report.messages), (vec![-3, CHAT], 2));
    assert!(report.running.is_some());
}

// As in 9.x, whose `finally` covers the listing too.
#[tokio::test]
async fn a_failed_chat_list_clears_the_mark_of_a_killed_backup() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), "unused".into(), OWNER, 1, "A")
        .await
        .unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::query("INSERT INTO metadata(key,value) VALUES('backup_in_progress','1')")
        .execute(pool)
        .await
        .unwrap();
    let running = archive.begin(Utc::now().naive_utc()).await.unwrap();
    let mark = || {
        sqlx::query_scalar::<_, String>("SELECT value FROM metadata WHERE key='backup_in_progress'")
            .fetch_one(pool)
    };
    assert_eq!(mark().await.unwrap(), "1");
    let result = listed(
        running,
        std::future::ready(Err(CaptureError::Telegram("synthetic".into()))),
    )
    .await;
    assert!(matches!(result, Err(CaptureError::Telegram(_))));
    assert_eq!(mark().await.unwrap(), "0");
}
