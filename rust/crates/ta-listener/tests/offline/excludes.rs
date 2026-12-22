// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[path = "../../../../ci/capture_exclusions.rs"]
mod capture_exclusions;

async fn count(db: &Database, sql: &'static str) -> i64 {
    match db {
        Database::Sqlite(p) => sqlx::query_scalar(sql).fetch_one(p).await.unwrap(),
        Database::Postgres(p) => sqlx::query_scalar(sql).fetch_one(p).await.unwrap(),
    }
}

pub(super) async fn stored_exclusions(db: Database) {
    let base = config(&[]);
    Listener::open(db.clone(), base.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    capture_exclusions::seed(&db).await;
    let mut mismatches = Vec::new();
    for (i, (cfg, chat, expected, label)) in capture_exclusions::cases().into_iter().enumerate() {
        let mut listener = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
            .await
            .unwrap();
        listener
            .apply(
                &mut Offline,
                &batch(vec![new(msg(chat, 100 + i as i32, "live"))]),
            )
            .await
            .unwrap();
        if (listener.stats().new_messages_saved == 1) != expected {
            mismatches.push(label);
        }
    }
    assert!(
        mismatches.is_empty(),
        "listener differs from backup for {} cases: {:?}",
        mismatches.len(),
        mismatches.first()
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM messages WHERE text='original'").await,
        8
    );

    // A channel update with no peer info and even an exact include must
    // respect the archived type. An edit must not backfill a missing row.
    let channel = -1_000_000_000_009;
    let cfg = config(&[
        ("CHANNELS_EXCLUDE_CHAT_IDS", "-1000000000009"),
        ("GLOBAL_INCLUDE_CHAT_IDS", "-1000000000009"),
        ("LISTEN_DELETIONS", "true"),
        ("DELETION_MODE", "hard"),
        ("EXCLUDE_DELETE_EXISTING", "true"),
    ]);
    let mut listener = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    let deletion = t::UpdateDeleteChannelMessages {
        channel_id: 9,
        messages: vec![5],
        pts: 4,
        pts_count: 1,
    };
    listener
        .apply(
            &mut Offline,
            &batch(vec![
                edit(msg(channel, 1, "changed"), 100),
                edit(msg(channel, 3, "missing"), 100),
                deletion.into(),
            ]),
        )
        .await
        .unwrap();
    assert_eq!(listener.stats().edits_received, 0);
    assert_eq!(listener.stats().deletions_applied, 0);
    assert_eq!(
        count(&db, "SELECT count(*) FROM messages WHERE text='original'").await,
        8
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM messages WHERE id=3").await,
        0
    );
}

#[tokio::test]
async fn stored_exclusions_sqlite() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    stored_exclusions(db).await;
}

#[tokio::test]
async fn stored_exclusions_reload_from_original_lists_and_keep_other_stored_chats() {
    let cfg = config(&[
        ("CHAT_TYPES", "channels"),
        ("GROUPS_INCLUDE_CHAT_IDS", "-12"),
        ("GLOBAL_EXCLUDE_CHAT_IDS", "7"),
    ]);
    let (mut listener, pool) = setup(&cfg).await;
    sqlx::query("INSERT INTO chats(account_id,id,type,ref,last_synced_message_id) VALUES(1,-7,'group','a',0),(1,-8,'group','b',0),(1,8,'private','c',0)").execute(&pool).await.unwrap();
    listener.reload_scope().await.unwrap();
    listener
        .apply(
            &mut Offline,
            &batch(vec![
                new(msg(-7, 1, "excluded")),
                new(msg(-8, 2, "other group")),
                new(msg(8, 3, "private")),
            ]),
        )
        .await
        .unwrap();
    assert_eq!(
        scalar(&pool, "SELECT COUNT(*) FROM messages WHERE chat_id=-7").await,
        0
    );
    assert_eq!(scalar(&pool, "SELECT COUNT(*) FROM messages").await, 2);

    // The exact id now exists. The formerly unique alias must be released.
    sqlx::query("INSERT INTO chats(account_id,id,type,ref,last_synced_message_id) VALUES(1,7,'private','d',0)").execute(&pool).await.unwrap();
    listener.reload_scope().await.unwrap();
    listener
        .apply(
            &mut Offline,
            &batch(vec![new(msg(-7, 4, "allowed")), new(msg(7, 5, "excluded"))]),
        )
        .await
        .unwrap();
    assert_eq!(
        scalar(&pool, "SELECT COUNT(*) FROM messages WHERE chat_id=-7").await,
        1
    );
    assert_eq!(
        scalar(&pool, "SELECT COUNT(*) FROM messages WHERE chat_id=7").await,
        0
    );
}

#[tokio::test]
async fn first_contact_keeps_the_written_include_after_reload() {
    for list in ["GLOBAL_INCLUDE_CHAT_IDS", "PRIVATE_INCLUDE_CHAT_IDS"] {
        let cfg = config(&[(list, "7")]);
        let (mut listener, pool) = setup(&cfg).await;
        sqlx::query("INSERT INTO chats(account_id,id,type,ref,last_synced_message_id) VALUES(1,-7,'group','existing',0)").execute(&pool).await.unwrap();
        listener.reload_scope().await.unwrap();
        listener
            .apply(&mut Offline, &batch(vec![new(msg(7, 1, "first contact"))]))
            .await
            .unwrap();
        assert_eq!(
            scalar(&pool, "SELECT count(*) FROM messages WHERE chat_id=7").await,
            1,
            "{list} must still admit user 7"
        );
    }
}

#[tokio::test]
async fn first_contact_service_cannot_create_an_excluded_chat_from_a_folder() {
    let cfg = config(&[
        ("GLOBAL_INCLUDE_FOLDER_IDS", "1"),
        ("GLOBAL_EXCLUDE_CHAT_IDS", "-11"),
    ]);
    cfg.for_account(1)
        .unwrap()
        .update_folder_resolved_chat_ids(ta_config::FolderIncludeSnapshot {
            global_ids: [-11].into(),
            ..Default::default()
        });
    let (mut listener, pool) = setup(&cfg).await;
    let mut service = rename_and_pin();
    service.0.truncate(1);
    listener.apply(&mut Offline, &service).await.unwrap();
    assert_eq!(
        (
            scalar(&pool, "SELECT count(*) FROM chats").await,
            scalar(&pool, "SELECT count(*) FROM messages").await
        ),
        (0, 0)
    );
}
