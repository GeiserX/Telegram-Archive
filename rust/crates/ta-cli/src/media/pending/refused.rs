// SPDX-License-Identifier: GPL-3.0-or-later
//! A pending file whose message changed to values that PostgreSQL refuses.
use super::*;
use crate::gaps::refused::cluster::{Cluster, list, refuse, run, sqlite};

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

/// Message 1 of chat 7 has a new file since its row was stored.
struct Chats;
impl Source for Chats {
    async fn lookup(&self, chat: i64, ids: &[i32]) -> ta_telegram::Result<Replies> {
        let reply = |&id: &i32| {
            let edited = (chat, id) == (7, 1);
            let mut m = document(if edited { 42 } else { 41 }, 3);
            m.id = id;
            m.peer_id = PeerId::user(chat).unwrap().into();
            m.edit_date = edited.then_some(1_800_000_000);
            (id, Some(m))
        };
        Ok(ids.iter().map(reply).collect())
    }
}
impl Transfer for Chats {
    async fn save(
        &self,
        _: &Download,
        path: &Path,
        _: &DownloadOptions<'_>,
    ) -> ta_telegram::Result<FileOutcome> {
        std::fs::write(path, b"abc")?;
        Ok(FileOutcome::Saved { bytes: 3 })
    }
}

/// As 9.16.2 (telegram_backup.py:3098-3105): the row costs one attempt. When
/// that cannot be written either, it costs its chat.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_pending_file_costs_only_itself_on_postgres() {
    let cluster = Cluster::new();
    let first = "NEW.chat_id=7 AND NEW.message_id=1";
    let saved = format!("{first} AND NEW.downloaded=1");
    // The new text, the finished row, and every write to the row.
    for (name, table, when, count, rows) in [
        (
            "text",
            "messages",
            "NEW.chat_id=7 AND NEW.id=1",
            (2, 1),
            "7:1:0:1,7:2:1:0,8:1:1:0",
        ),
        (
            "saved",
            "media",
            saved.as_str(),
            (2, 1),
            "7:1:0:1,7:2:1:0,8:1:1:0",
        ),
        ("row", "media", first, (1, 2), "7:1:0:0,7:2:0:0,8:1:1:0"),
    ] {
        let db = cluster.database(name).await;
        run(
            &db,
            "UPDATE accounts SET telegram_user_id=22 WHERE id=1;
            INSERT INTO chats(id,ref,type,last_synced_message_id)
              VALUES(7,'a','private',0),(8,'b','private',0);
            INSERT INTO messages(chat_id,id,date,text,is_outgoing,is_pinned)
              VALUES(7,1,CURRENT_TIMESTAMP,'old',0,0),(7,2,CURRENT_TIMESTAMP,'old',0,0),
                (8,1,CURRENT_TIMESTAMP,'old',0,0);
            INSERT INTO media(chat_id,message_id,id,type,downloaded,telegram_file_id)
              VALUES(7,1,'a','document',0,'41'),(7,2,'b','document',0,'41'),
                (8,1,'c','document',0,'41')",
        )
        .await;
        refuse(&db, table, when, "54000").await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(&dir);
        let log = ta_say::capture();
        let report = pass(&db, &cfg).drain(&Chats, 1).await.unwrap();
        assert_eq!((report.downloaded, report.failed), count, "{name}");
        let left = "SELECT CONCAT_WS(':',chat_id,message_id,downloaded,download_attempts)
            FROM media ORDER BY chat_id,message_id";
        assert_eq!(list(&db, left).await, rows, "{name}");
        let line = "WARNING - telegram_archive.telegram_backup - \
            The database refused a pending file, set aside: message 1, 54000";
        let said = log.take();
        assert_eq!(said.iter().filter(|l| *l == line).count(), 1, "{said:?}");
        db.close().await;
    }
}
