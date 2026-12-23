// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use serde_json::{Value, json};

async fn sync(store: &Store<'_>, source: &Synthetic, m: t::Message) -> usize {
    source.reply(vec![m.into()]);
    let report = run(store, source, &config(), vec![42], false)
        .await
        .unwrap();
    // A rejected write must fail the test, never read as "no edit".
    assert_eq!(report.failed_batches, 0, "a write batch failed");
    report.edited
}

#[tokio::test]
#[should_panic(expected = "a write batch failed")]
async fn the_sync_helper_fails_on_a_rejected_write() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    sqlx::raw_sql(
        "CREATE TRIGGER reject BEFORE UPDATE OF text ON messages WHEN NEW.id=1
            BEGIN SELECT RAISE(ABORT,'constraint'); END;",
    )
    .execute(&p)
    .await
    .unwrap();
    sync(&store, &s, message(1, "rejected")).await;
}

async fn current(pool: &SqlitePool) -> (String, Value) {
    let (text, raw): (String, String) = sqlx::query_as(
        "SELECT text,raw_data FROM messages WHERE account_id=1 AND chat_id=42 AND id=1",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    (text, serde_json::from_str(&raw).unwrap())
}

fn rich(text: &str, part: bool) -> t::Message {
    let mut m = message(1, "");
    m.rich_message = Some(
        t::RichMessage {
            rtl: true,
            part,
            photos: vec![],
            documents: vec![],
            blocks: vec![
                t::PageBlockParagraph {
                    text: t::TextPlain { text: text.into() }.into(),
                }
                .into(),
            ],
        }
        .into(),
    );
    m
}

fn document(id: i64) -> e::MessageMedia {
    t::MessageMediaDocument {
        nopremium: false,
        spoiler: false,
        video: false,
        round: false,
        voice: false,
        document: Some(
            t::Document {
                id,
                access_hash: 0,
                file_reference: vec![],
                date: 1,
                mime_type: "application/pdf".into(),
                size: 3,
                thumbs: None,
                video_thumbs: None,
                dc_id: 1,
                attributes: vec![],
            }
            .into(),
        ),
        alt_documents: None,
        video_cover: None,
        video_timestamp: None,
        ttl_seconds: None,
    }
    .into()
}

fn preview(id: i64) -> e::MessageMedia {
    let mut bytes = vec![0; 12];
    for _ in 0..2 {
        bytes.extend("https://example.invalid/".to_string().to_bytes());
    }
    bytes.extend(0_i32.to_bytes());
    let mut page = t::WebPage::from_bytes(&bytes).unwrap();
    let e::MessageMedia::Document(d) = document(id) else {
        unreachable!()
    };
    page.document = d.document;
    t::MessageMediaWebPage {
        force_large_media: false,
        force_small_media: false,
        manual: false,
        safe: false,
        webpage: page.into(),
    }
    .into()
}

#[tokio::test]
async fn expansion_keeps_only_the_verified_tree_and_versions_it_on_a_plain_edit() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let partial = rich("🚲", true);
    let mut whole = rich("🚲", false);
    let Some(e::RichMessage::Message(tree)) = &mut whole.rich_message else {
        unreachable!()
    };
    tree.blocks.push(
        t::PageBlockPreformatted {
            text: t::TextPlain {
                text: "code".into(),
            }
            .into(),
            language: "rust".into(),
        }
        .into(),
    );
    // Metadata from the supplemental reply must never replace the primary observation.
    whole.edit_hide = true;
    whole.reactions = Some(reactions(false, &[99]));
    s.rich.borrow_mut().push_back(Ok(page(vec![whole.into()])));
    assert_eq!(sync(&store, &s, partial.clone()).await, 1);
    assert_eq!(sync(&store, &s, partial).await, 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM reaction_history WHERE count=99")
            .fetch_one(&p)
            .await
            .unwrap(),
        0
    );
    let (text, raw) = current(&p).await;
    assert_eq!(text, "🚲\ncode");
    assert_eq!(
        raw["entities"],
        json!([{"type":"pre","offset":3,"length":4,"language":"rust"}])
    );
    let tree = &raw["rich_message"];
    assert_eq!(tree["blocks"][1]["language"], "rust");
    assert_eq!(tree["rtl"], true);
    assert!(tree.get("part").is_none());
    assert_eq!(raw["keep"], 1);
    let mut plain = message(1, "plain");
    plain.edit_date = Some(1_700_000_001);
    assert_eq!(sync(&store, &s, plain).await, 1);
    let prior: (String, String, String) = sqlx::query_as(
        "SELECT date,entities,rich_message FROM message_versions WHERE text='🚲\ncode'",
    )
    .fetch_one(&p)
    .await
    .unwrap();
    assert_eq!(prior.0, "2023-11-14 22:13:20.000000");
    assert_eq!(
        serde_json::from_str::<Value>(&prior.1).unwrap(),
        raw["entities"]
    );
    assert_eq!(&serde_json::from_str::<Value>(&prior.2).unwrap(), tree);
    assert!(current(&p).await.1.get("rich_message").is_none());
}

#[tokio::test]
async fn unverified_expansions_never_displace_a_full_caption() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let original = current(&p).await;
    let mut peer = rich("before wrong peer", false);
    peer.peer_id = PeerId::user(43).unwrap().into();
    let mut date = rich("before later", false);
    date.edit_date = Some(1_700_000_001);
    let mut id = rich("before wrong id", false);
    id.id = 2;
    for bad in [
        peer,
        date,
        id,
        rich("before partial", true),
        rich("unrelated", false),
    ] {
        s.rich.borrow_mut().push_back(Ok(page(vec![bad.into()])));
        assert_eq!(sync(&store, &s, rich("bef", true)).await, 0);
        assert_eq!(current(&p).await, original);
    }
    assert!(s.rich.borrow().is_empty());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM message_versions")
            .fetch_one(&p)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn expansion_flood_leaves_a_rewrite_partial_and_protects_an_existing_prefix() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let original = current(&p).await;
    sqlx::query("UPDATE messages SET date='2020-01-01 00:00:00.000000' WHERE id=2")
        .execute(&p)
        .await
        .unwrap();
    let mut changed = rich("rewritten", true);
    changed.id = 2;
    s.rich.borrow_mut().push_back(Err(flood()));
    s.reply(vec![changed.into(), rich("bef", true).into()]);
    let report = run(&store, &s, &config(), vec![42], false).await.unwrap();
    assert_eq!((report.edited, report.failed_batches), (1, 0));
    // The expansion was asked for, and its flood was the answer.
    assert!(s.rich.borrow().is_empty());
    assert_eq!(current(&p).await, original);
    let row: (String, String) = sqlx::query_as(
        "SELECT text,raw_data FROM messages WHERE account_id=1 AND chat_id=42 AND id=2",
    )
    .fetch_one(&p)
    .await
    .unwrap();
    assert_eq!(row.0, "rewritten");
    assert_eq!(
        serde_json::from_str::<Value>(&row.1).unwrap()["rich_message"]["part"],
        true
    );
}

#[tokio::test]
async fn pending_replacements_keep_exact_legacy_ids_and_reserve_account_wide_keys() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    sqlx::raw_sql("UPDATE messages SET edit_date='2023-11-14 22:13:19.500000',edit_hide=1
            WHERE id=1 AND account_id=1 AND chat_id=42;
        INSERT INTO media(account_id,id,chat_id,message_id,type,file_name,downloaded,download_attempts,skip_reason,file_size)
            VALUES(1,'old',42,1,'document','18446744073709551615_report.pdf',0,5,'oversize',600);
        INSERT INTO media(account_id,id,chat_id,message_id,downloaded) VALUES
            (1,'42_1_document_v3',43,2,0),(2,'42_1_document_v99',42,1,0);
        INSERT INTO media_versions(account_id,media_id,chat_id,message_id,downloaded,date,captured_at)
            VALUES(1,'42_1_document_v7',43,2,0,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);")
        .execute(&p).await.unwrap();
    let original = current(&p).await;
    let mut m = rich("bef", true);
    m.media = Some(document(-101));
    s.rich.borrow_mut().push_back(Err(ReadError::Disconnected));
    assert_eq!(sync(&store, &s, m.clone()).await, 1);
    assert_eq!(current(&p).await, original);
    let old: (String, String, i32, String, i64) = sqlx::query_as(
        "SELECT v.telegram_file_id,v.date,v.downloaded,v.skip_reason,v.file_size
         FROM media_versions v JOIN message_versions t USING(account_id,chat_id,message_id,date)
         WHERE v.media_id='old' AND v.source='sync' AND t.source='sync'",
    )
    .fetch_one(&p)
    .await
    .unwrap();
    assert_eq!(
        old,
        (
            "18446744073709551615".into(),
            "2020-01-01 00:00:00.000000".into(),
            0,
            "oversize".into(),
            600
        )
    );
    let pending: (String, String) = sqlx::query_as(
        "SELECT id,telegram_file_id FROM media WHERE account_id=1 AND chat_id=42 AND message_id=1
         AND downloaded=0 AND download_attempts=0 AND skip_reason IS NULL AND file_name IS NULL AND file_size IS NULL"
    ).fetch_one(&p).await.unwrap();
    assert_eq!(pending, ("42_1_document_v8".into(), "-101".into()));
    m.media = Some(document(-102));
    // Both stale and equal timestamps must leave this pending identity alone.
    for stamp in [1_699_999_999, 1_700_000_000] {
        m.edit_date = Some(stamp);
        assert_eq!(sync(&store, &s, m.clone()).await, 0);
    }
    m.edit_date = Some(1_700_000_001);
    m.edit_hide = true;
    s.rich.borrow_mut().push_back(Err(ReadError::Disconnected));
    assert_eq!(sync(&store, &s, m.clone()).await, 1);
    assert_eq!(sync(&store, &s, m).await, 0);
    let kept: (String, String, String, String) = sqlx::query_as(
        "SELECT v.telegram_file_id,v.date,f.id,f.telegram_file_id
         FROM media_versions v JOIN media f USING(account_id,chat_id,message_id)
         WHERE v.media_id='42_1_document_v8' AND v.downloaded=0 AND f.downloaded=0",
    )
    .fetch_one(&p)
    .await
    .unwrap();
    assert_eq!(
        kept,
        (
            "-101".into(),
            "2023-11-14 22:13:20.000000".into(),
            "42_1_document_v9".into(),
            "-102".into()
        )
    );
}

#[tokio::test]
async fn only_an_edit_with_a_different_known_file_can_replace_media() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    sqlx::raw_sql(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,file_name,downloaded,download_attempts)
        VALUES(1,'old',42,1,'video','20240101123045_scan.jpg',0,3);",
    )
    .execute(&p)
    .await
    .unwrap();
    let mut m = message(1, "before");
    m.edit_hide = true;
    m.media = Some(document(201));
    assert_eq!(sync(&store, &s, m.clone()).await, 0);
    sqlx::raw_sql("UPDATE media SET telegram_file_id='201',file_name='9007199254740993.jpg'")
        .execute(&p)
        .await
        .unwrap();
    assert_eq!(sync(&store, &s, m.clone()).await, 0);
    let same: (String, String, i32) = sqlx::query_as("SELECT id,type,download_attempts FROM media")
        .fetch_one(&p)
        .await
        .unwrap();
    assert_eq!(same, ("old".into(), "document".into(), 3));
    m.media = Some(preview(202));
    for date in [None, Some(0)] {
        m.edit_date = date;
        assert_eq!(sync(&store, &s, m.clone()).await, 0);
    }
    m.edit_date = Some(1_700_000_000);
    assert_eq!(sync(&store, &s, m.clone()).await, 1);
    m.media = Some(preview(203));
    m.edit_date = Some(1_700_000_001);
    assert_eq!(sync(&store, &s, m).await, 0);
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT v.media_id,v.telegram_file_id,f.type,f.telegram_file_id
         FROM media_versions v JOIN media f USING(account_id,chat_id,message_id)",
    )
    .fetch_all(&p)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [("old".into(), "201".into(), "webpage".into(), "202".into())]
    );
}

// The shared `users` row names the origin of a forward. An edit re-check
// renders the text again without it, and keeps the origin an account stored.
pub(super) async fn an_edit_recheck_adds_no_name(db: Database) {
    const SEED: &str = "INSERT INTO users(id,first_name,is_bot) VALUES(7,'Shared',0);
        UPDATE messages SET raw_data='{\"forward_from_name\":\"Own\"}' WHERE account_id=2;
        UPDATE messages SET raw_data='{}' WHERE account_id=1;";
    const ROWS: &str =
        "SELECT text,raw_data FROM messages WHERE account_id=$1 AND chat_id=42 AND id=1";
    match &db {
        Database::Sqlite(p) => sqlx::raw_sql(SEED).execute(p).await.map(drop),
        Database::Postgres(p) => sqlx::raw_sql(SEED).execute(p).await.map(drop),
    }
    .unwrap();
    for (account, owner, name) in [(1, 10, None), (2, 20, Some("Own"))] {
        let store = Store::new(&db, account, owner).await.unwrap();
        let mut m = message(1, "passed on again");
        let mut header = t::MessageFwdHeader::from_bytes(&[0; 8]).unwrap();
        header.from_id = Some(PeerId::user(7).unwrap().into());
        m.fwd_from = Some(header.into());
        assert_eq!(sync(&store, &Synthetic::default(), m).await, 1);
        let (text, raw): (String, String) = match &db {
            Database::Sqlite(p) => sqlx::query_as(ROWS).bind(account).fetch_one(p).await,
            Database::Postgres(p) => sqlx::query_as(ROWS).bind(account).fetch_one(p).await,
        }
        .unwrap();
        let raw: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(text, "passed on again");
        assert_eq!(raw["forward_from_name"].as_str(), name);
    }
}

#[tokio::test]
async fn sqlite_edit_recheck_adds_no_name() {
    an_edit_recheck_adds_no_name(fixture().await.0).await;
}
