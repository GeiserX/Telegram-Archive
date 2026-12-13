// SPDX-License-Identifier: GPL-3.0-or-later
//! Exercise both directions and both PostgreSQL roles against the real tables.
use sqlx::{
    ConnectOptions, Connection, PgConnection, SqliteConnection, sqlite::SqliteConnectOptions,
};
use std::{env, fs, path::Path};
use ta_merge::{MergeOptions, merge_archives};

const REVISION: &str = "CREATE TABLE alembic_version(version_num VARCHAR(32) PRIMARY KEY);
 INSERT INTO alembic_version VALUES ('044');";
const EXISTING: &str = "INSERT INTO accounts(id,label,telegram_user_id) VALUES(1,'existing',42);";
const SOURCE: &str = "
INSERT INTO accounts(id,label,telegram_user_id) VALUES(1,'incoming',43);
INSERT INTO chats(id,ref,type,last_synced_message_id) VALUES(-77,'AAAAAAAAAAAAAAAAAAAAAA','group',1);
INSERT INTO messages(id,chat_id,date,text,is_outgoing,is_pinned)
 VALUES (1,-77,'2024-02-29 12:34:56.123456','Ocean 🌊',1,0);
INSERT INTO media(id,chat_id,message_id,type,downloaded,file_path,file_size)
 VALUES ('file',-77,1,'document',1,'-77/file',4);
INSERT INTO media_transcripts(id,account_id,media_id,status,diarize,confidence,requested_at,created_at,text)
 VALUES (17,1,'file','completed',TRUE,0.875,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'Speech');
INSERT INTO avatar_history(account_id,chat_id,photo_id,seen_at)
 VALUES(1,-77,113,CURRENT_TIMESTAMP);";

async fn sqlite(path: &Path, seed: &'static str) -> SqliteConnection {
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    for sql in [
        include_str!("../../ta-db/sql/sqlite_core.sql"),
        include_str!("../../ta-db/sql/sqlite_history.sql"),
        REVISION,
        seed,
    ] {
        sqlx::raw_sql(sql).execute(&mut conn).await.unwrap();
    }
    conn
}

async fn copy(source: &str, target: &str, media: &Path, dest: &Path) {
    let mut options = MergeOptions {
        source: source.into(),
        target_url: target.into(),
        account: Some("incoming".into()),
        dry_run: true,
        source_media: Some(media.to_owned()),
        target_media: dest.to_owned(),
        ..Default::default()
    };
    let plan = merge_archives(&options).await.unwrap();
    assert!(!options.target_media.exists());
    options.dry_run = false;
    let report = merge_archives(&options).await.unwrap();
    assert_eq!(report.rows, plan.rows);
    for table in ["messages", "avatar_history", "media", "media_transcripts"] {
        assert_eq!(report.rows[table], 1, "{table}");
    }
    assert_eq!(
        fs::read(options.target_media.join("-77/file")).unwrap(),
        b"data"
    );
    let error = merge_archives(&options).await.unwrap_err();
    assert!(
        error.to_string().contains("same Telegram account"),
        "{error}"
    );
}

#[tokio::test]
#[ignore = "requires the private cluster from rust/ci/integration.sh"]
async fn sqlite_to_postgres_to_postgres_to_sqlite() {
    let socket = env::var("TA_MERGE_TEST_SOCKET").unwrap();
    assert!(Path::new(&socket).join("merge-fixture").is_file());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("original/-77")).unwrap();
    fs::write(root.join("original/-77/file"), b"data").unwrap();
    let src = root.join("source.db");
    let dst = root.join("out.db");
    sqlite(&src, SOURCE).await.close().await.unwrap();
    let mut result = sqlite(&dst, EXISTING).await;
    let mut source = src.to_str().unwrap().to_owned();
    let mut media = root.join("original");
    for name in ["merge_first", "merge_second"] {
        let url = format!("postgresql://fixture@localhost/{name}?host={socket}");
        let mut pg = PgConnection::connect(&url).await.unwrap();
        for sql in [
            include_str!("../../ta-db/sql/postgresql_core.sql"),
            include_str!("../../ta-db/sql/postgresql_history.sql"),
            include_str!("../../ta-db/sql/postgresql_fts.sql"),
            REVISION,
            EXISTING,
        ] {
            sqlx::raw_sql(sql).execute(&mut pg).await.unwrap();
        }
        // An explicit ID from a previous import can leave the sequence behind.
        sqlx::raw_sql(
            "INSERT INTO media_transcripts(id,account_id,media_id,status,requested_at,created_at)
            VALUES (1,1,'prior','completed',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP)",
        )
        .execute(&mut pg)
        .await
        .unwrap();
        copy(&source, &url, &media, &root.join(name)).await;
        let id: i32 =
            sqlx::query_scalar("SELECT id::integer FROM media_transcripts WHERE account_id=2")
                .fetch_one(&mut pg)
                .await
                .unwrap();
        assert!(id > 1);
        media = root.join(name);
        let row: (i32, String, bool, f64) = sqlx::query_as(
            "SELECT m.account_id,m.text,t.diarize,t.confidence FROM messages m JOIN media_transcripts t USING(account_id)
          WHERE m.text_search @@ to_tsquery('simple','ocean') AND t.text_search @@ to_tsquery('simple','speech')")
           .fetch_one(&mut pg).await.unwrap();
        assert_eq!(row, (2, "Ocean 🌊".into(), true, 0.875));
        let next: i32 = sqlx::query_scalar(
            "INSERT INTO accounts(label,telegram_user_id) VALUES('later',44) RETURNING id",
        )
        .fetch_one(&mut pg)
        .await
        .unwrap();
        assert_eq!(next, 3);
        if name == "merge_first" {
            orphan_recovery(root, &url, &mut pg).await;
        }
        pg.close().await.unwrap();
        source = url;
    }
    copy(&source, dst.to_str().unwrap(), &media, &root.join("final")).await;
    let row: (String, String, i64, i64, f64, i64) = sqlx::query_as(
        "SELECT m.date,m.text,m.is_outgoing,t.diarize,t.confidence,a.photo_id FROM messages m
        JOIN media_transcripts t USING(account_id) JOIN avatar_history a USING(account_id,chat_id) WHERE m.account_id=2")
        .fetch_one(&mut result).await.unwrap();
    assert_eq!(
        row,
        (
            "2024-02-29 12:34:56.123456".into(),
            "Ocean 🌊".into(),
            1,
            1,
            0.875,
            113
        )
    );
}

async fn orphan_recovery(root: &Path, url: &str, pg: &mut PgConnection) {
    let path = root.join("orphan.db");
    let mut db = sqlite(
        &path,
        "INSERT INTO accounts(id,label,telegram_user_id) VALUES(1,'orphan',55)",
    )
    .await;
    sqlx::raw_sql(
        "PRAGMA foreign_keys=OFF;
        INSERT INTO reactions(message_id,chat_id,emoji,user_id,count) VALUES(88,-90,'x',77,1)",
    )
    .execute(&mut db)
    .await
    .unwrap();
    db.close().await.unwrap();
    let mut options = MergeOptions {
        source: path.to_str().unwrap().into(),
        target_url: url.into(),
        target_media: root.join("orphan-media"),
        ..Default::default()
    };
    let error = merge_archives(&options).await.unwrap_err();
    assert!(
        error.to_string().contains("--add-missing-parents"),
        "{error}"
    );
    let absent: bool =
        sqlx::query_scalar("SELECT NOT EXISTS(SELECT FROM accounts WHERE label='orphan')")
            .fetch_one(&mut *pg)
            .await
            .unwrap();
    assert!(absent);
    options.add_missing_parents = true;
    options.dry_run = true;
    let plan = merge_archives(&options).await.unwrap();
    options.dry_run = false;
    let report = merge_archives(&options).await.unwrap();
    assert_eq!(report.placeholders, plan.placeholders);
    for key in ["users", "chats", "messages"] {
        assert_eq!(report.placeholders[key], 1);
    }
    let present: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM reactions r
        JOIN messages m ON (m.account_id,m.chat_id,m.id)=(r.account_id,r.chat_id,r.message_id)
        JOIN chats c ON (c.account_id,c.id)=(m.account_id,m.chat_id)
        JOIN users u ON u.id=r.user_id JOIN accounts a ON a.id=r.account_id
        WHERE a.label='orphan' AND u.id=77 AND c.id=-90 AND m.id=88)",
    )
    .fetch_one(pg)
    .await
    .unwrap();
    assert!(present);
}

/// A private PostgreSQL cluster on a Unix socket, stopped on drop.
struct Cluster(tempfile::TempDir);

impl Cluster {
    fn start() -> Self {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let init = Command::new("initdb")
            .arg("-D")
            .arg(&data)
            .args([
                "--no-locale",
                "-E",
                "UTF8",
                "-U",
                "synthetic",
                "-A",
                "trust",
            ])
            .output()
            .unwrap();
        assert!(init.status.success());
        let socket = dir.path().canonicalize().unwrap();
        assert!(
            Command::new("pg_ctl")
                .arg("-D")
                .arg(&data)
                .arg("-l")
                .arg(dir.path().join("server.log"))
                .arg("-o")
                .arg(format!("-c listen_addresses='' -k '{}'", socket.display()))
                .args(["-w", "start"])
                .status()
                .unwrap()
                .success()
        );
        Self(dir)
    }

    fn url(&self, database: &str) -> String {
        format!(
            "postgresql://synthetic@localhost/{database}?host={}&sslmode=disable",
            self.0.path().canonicalize().unwrap().display()
        )
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        let _ = std::process::Command::new("pg_ctl")
            .arg("-D")
            .arg(self.0.path().join("data"))
            .args(["-m", "immediate", "-w", "stop"])
            .status();
    }
}

#[tokio::test]
#[ignore = "needs initdb and pg_ctl on PATH"]
async fn postgres_target_without_tables_gets_the_revision_refusal() {
    let cluster = Cluster::start();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source.db");
    sqlite(&src, SOURCE).await.close().await.unwrap();
    let error = merge_archives(&MergeOptions {
        source: src.to_str().unwrap().into(),
        target_url: cluster.url("postgres"),
        target_media: dir.path().join("media"),
        dry_run: true,
        ..Default::default()
    })
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("schema revision 044"), "{error}");
}

#[tokio::test]
#[ignore = "needs initdb and pg_ctl on PATH"]
async fn postgres_target_locks_accounts_before_reading_owners() {
    let cluster = Cluster::start();
    let url = cluster.url("postgres");
    let mut pg = PgConnection::connect(&url).await.unwrap();
    for sql in [
        include_str!("../../ta-db/sql/postgresql_core.sql"),
        include_str!("../../ta-db/sql/postgresql_history.sql"),
        include_str!("../../ta-db/sql/postgresql_fts.sql"),
        REVISION,
        EXISTING,
    ] {
        sqlx::raw_sql(sql).execute(&mut pg).await.unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source.db");
    sqlite(&src, SOURCE).await.close().await.unwrap();
    // Another writer claims the source's owner and has not committed yet.
    sqlx::raw_sql("BEGIN; INSERT INTO accounts(id,label,telegram_user_id) VALUES(5,'claim',43)")
        .execute(&mut pg)
        .await
        .unwrap();
    let options = MergeOptions {
        source: src.to_str().unwrap().into(),
        target_url: url.clone(),
        target_media: dir.path().join("media"),
        ..Default::default()
    };
    let merge = tokio::spawn(async move { merge_archives(&options).await.map(|_| ()) });
    let mut watcher = PgConnection::connect(&url).await.unwrap();
    let mut waiting = 0;
    for _ in 0..200 {
        waiting = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_stat_activity
            WHERE wait_event_type='Lock' AND query LIKE 'LOCK TABLE accounts%'",
        )
        .fetch_one(&mut watcher)
        .await
        .unwrap();
        if waiting == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(waiting, 1, "the merge never waited for the accounts lock");
    sqlx::raw_sql("COMMIT").execute(&mut pg).await.unwrap();
    // The merge reads owners only after the claim committed, so it refuses.
    let error = merge.await.unwrap().unwrap_err().to_string();
    assert!(error.contains("same Telegram account"), "{error}");
    let owners: i64 = sqlx::query_scalar("SELECT count(*) FROM accounts WHERE telegram_user_id=43")
        .fetch_one(&mut pg)
        .await
        .unwrap();
    assert_eq!(owners, 1);
}
