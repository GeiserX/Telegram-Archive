// SPDX-License-Identifier: GPL-3.0-or-later
//! A pending file whose message changed to values that PostgreSQL refuses.
use super::*;
use crate::gaps::refused::cluster::{Cluster, list, run, sqlite};

async fn each_value(db: Database) {
    let pg = db.is_postgres();
    run(
        &db,
        r#"UPDATE accounts SET telegram_user_id=22 WHERE id=1;
        INSERT INTO chats(id,ref,type,last_synced_message_id) VALUES(7,'a','private',0);
        INSERT INTO messages(chat_id,id,date,text,is_outgoing,is_pinned,raw_data)
          VALUES(7,1,CURRENT_TIMESTAMP,'old',0,0,'{"poll":{"question":"q\u0000"}}');
        INSERT INTO media(chat_id,message_id,id,type,downloaded,telegram_file_id)
          VALUES(7,1,'v','document',0,'41')"#,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&dir);
    let mut m = document(42, 3);
    m.edit_date = Some(1_800_000_000);
    m.message = "a\0b".into();
    if let Some(e::MessageMedia::Document(media)) = &mut m.media
        && let Some(e::Document::Document(d)) = &mut media.document
    {
        d.mime_type = format!("video/m\0{}", "x".repeat(200));
        let mut video = t::DocumentAttributeVideo::from_bytes(&[0; 20]).unwrap();
        video.duration = 1e12;
        d.attributes = vec![
            video.into(),
            t::DocumentAttributeFilename {
                file_name: "n\0n.bin".into(),
            }
            .into(),
        ];
    }
    let report = pass(&db, &cfg)
        .drain(&Fake(m, Action::Save), 1)
        .await
        .unwrap();
    assert_eq!(report.downloaded, 1);
    let mark = if pg { '\u{fffd}' } else { '\0' };
    let mime = format!("video/m{mark}{}", "x".repeat(if pg { 92 } else { 200 }));
    for (sql, value) in [
        ("SELECT text FROM messages", format!("a{mark}b")),
        ("SELECT mime_type FROM media", mime),
        (
            "SELECT COALESCE(CAST(duration AS TEXT),'none') FROM media",
            "none".into(),
        ),
        ("SELECT CAST(downloaded AS TEXT) FROM media", "1".into()),
    ] {
        assert_eq!(list(&db, sql).await, value, "{sql}");
    }
    let raw = list(&db, "SELECT raw_data FROM messages")
        .await
        .replace(r"\ufffd", "\u{fffd}");
    assert_eq!(
        (raw.contains("q\u{fffd}"), raw.contains(r"q\u0000")),
        (pg, !pg),
        "{raw}"
    );
}

#[tokio::test]
async fn sqlite_takes_each_value_as_it_is() {
    each_value(sqlite().await).await;
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn postgres_takes_each_value_as_9x_does() {
    let cluster = Cluster::new();
    each_value(cluster.database("pending").await).await;
}
