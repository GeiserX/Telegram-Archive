// SPDX-License-Identifier: GPL-3.0-or-later
//! PostgreSQL id counters that stayed behind their table, as the 9.x mover
//! from SQLite leaves them. ta-db's own PostgreSQL tests need Python, so
//! these run here, on the private cluster of the merge tests.
use sqlx::{Connection, PgConnection, Row};
use std::{env, path::Path, sync::Mutex};
use ta_db::Database;

/// An empty archive in a database of its own, and its URL for one role.
async fn archive(database: &str) -> (PgConnection, impl Fn(&str) -> String) {
    let socket = env::var("TA_MERGE_TEST_SOCKET").unwrap();
    assert!(Path::new(&socket).join("merge-fixture").is_file());
    let at = |role: &str, name: &str| format!("postgresql://{role}@localhost/{name}?host={socket}");
    let admin = at("fixture", "postgres");
    let own = at("fixture", database);
    let url = {
        let own = own.clone();
        move |role: &str| own.replacen("fixture", role, 1)
    };
    let mut admin = PgConnection::connect(&admin).await.unwrap();
    for sql in [
        format!("DROP DATABASE IF EXISTS {database}"),
        format!("CREATE DATABASE {database}"),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut admin)
            .await
            .unwrap();
    }
    start(&own).await;
    (PgConnection::connect(&own).await.unwrap(), url)
}

/// What every start of the archive program does to its database.
async fn start(url: &str) {
    let db = Database::connect(url).await.unwrap();
    db.migrate_report().await.unwrap();
    db.close().await;
}

async fn run(pg: &mut PgConnection, sql: &'static str) {
    sqlx::raw_sql(sql).execute(pg).await.unwrap();
}

async fn counter(pg: &mut PgConnection, table: &str) -> (i64, bool) {
    let sql = format!("SELECT last_value,is_called FROM {table}_id_seq");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_one(pg)
        .await
        .unwrap();
    (row.get(0), row.get(1))
}

/// Rows with their ids, as the mover copies them.
const COPIED: &str = "
    INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES(1,7,'aaaaaaaaaaaaaaaaaaaaaa','private',0);
    INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
        VALUES(1,7,1,CURRENT_TIMESTAMP,0,0);
    INSERT INTO reactions(id,account_id,chat_id,message_id,emoji,count)
        SELECT i,1,7,1,'e'||i,1 FROM generate_series(1,8) i;
    INSERT INTO message_versions(id,account_id,chat_id,message_id,date,change_hash)
        SELECT i,1,7,1,CURRENT_TIMESTAMP,'h'||i FROM generate_series(1,6) i;
    INSERT INTO message_versions(id,account_id,chat_id,message_id,date,change_hash)
        VALUES(2147483647,1,7,1,CURRENT_TIMESTAMP,'last');
    INSERT INTO viewer_tokens(id,token_hash,token_salt,created_by,allowed_chat_ids)
        SELECT i,'h'||i,'s','m','[]' FROM generate_series(1,5) i;
    INSERT INTO viewer_audit_log(id,username,role,action) VALUES(3,'u','viewer','a');
    INSERT INTO viewer_accounts(id,username,password_hash,salt) VALUES(4,'u','h','s');";

const NEW: &str = "
    INSERT INTO reactions(account_id,chat_id,message_id,emoji,count) VALUES(1,7,1,'new',1);
    INSERT INTO message_versions(account_id,chat_id,message_id,date,change_hash)
        VALUES(1,7,1,CURRENT_TIMESTAMP,'new');
    INSERT INTO viewer_tokens(token_hash,token_salt,created_by,allowed_chat_ids)
        VALUES('new','s','m','[]');";

#[tokio::test]
#[ignore = "requires the private cluster from rust/ci/integration.sh"]
async fn a_start_moves_only_the_counters_that_are_behind() {
    let (mut pg, url) = archive("counters_start").await;
    run(&mut pg, COPIED).await;
    // One counter far ahead of its rows, one exactly right.
    run(
        &mut pg,
        "SELECT setval('viewer_accounts_id_seq',500,false); SELECT setval('viewer_audit_log_id_seq',3)",
    )
    .await;
    start(&url("fixture")).await;
    for (table, expected) in [
        ("reactions", (8, true)),
        // One of its ids is the last of the range. It does not count.
        ("message_versions", (6, true)),
        ("viewer_tokens", (5, true)),
        ("viewer_accounts", (500, false)),
        ("viewer_audit_log", (3, true)),
        // No rows: the counter keeps its first value.
        ("media_versions", (1, false)),
    ] {
        assert_eq!(counter(&mut pg, table).await, expected, "{table}");
    }
    run(&mut pg, NEW).await;
    start(&url("fixture")).await;
    assert_eq!(counter(&mut pg, "reactions").await, (9, true));
}

const REACTION: &str = "INSERT INTO reactions(account_id,chat_id,message_id,emoji,count)
    VALUES(1,7,1,gen_random_uuid()::text,1) RETURNING id";

#[tokio::test]
#[ignore = "requires the private cluster from rust/ci/integration.sh"]
async fn a_start_waits_for_a_writer_and_counts_its_rows() {
    let (mut pg, url) = archive("counters_wait").await;
    run(&mut pg, COPIED).await;
    let own = url("fixture");
    let mut writer = PgConnection::connect(&own).await.unwrap();
    let mut open = writer.begin().await.unwrap();
    // The writer has a higher id than any row that the start can see.
    sqlx::query("INSERT INTO reactions(id,account_id,chat_id,message_id,emoji,count) VALUES(9,1,7,1,'open',1)")
        .execute(&mut *open)
        .await
        .unwrap();
    let release = async {
        let mut waiting = false;
        for _ in 0..200 {
            waiting = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE NOT granted AND relation='reactions'::regclass)",
            )
            .fetch_one(&mut pg)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        open.commit().await.unwrap();
        waiting
    };
    let ((), waited) = tokio::join!(start(&own), release);
    assert!(waited, "the start did not wait for the open insert");
    assert_eq!(counter(&mut pg, "reactions").await, (9, true));
}

#[tokio::test]
#[ignore = "requires the private cluster from rust/ci/integration.sh"]
async fn no_id_is_given_twice_while_two_programs_start_and_one_writes() {
    let (mut pg, url) = archive("counters_race").await;
    run(&mut pg, COPIED).await;
    let own = url("fixture");
    let mut writer = PgConnection::connect(&own).await.unwrap();
    // The copied ids are out of the way, so an insert fails only if the
    // counter went back. The size of the gap must not cost time.
    run(&mut pg, "SELECT setval('reactions_id_seq',100)").await;
    for last in [1_000_100_i64, 1_999_999_999] {
        sqlx::query("UPDATE reactions SET id=$1 WHERE id=(SELECT min(id) FROM reactions)")
            .bind(last)
            .execute(&mut pg)
            .await
            .unwrap();
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        let writes = async {
            let mut taken: Vec<i64> = Vec::new();
            while stopped.try_recv().is_err() {
                let id: i32 = sqlx::query_scalar(REACTION)
                    .fetch_one(&mut writer)
                    .await
                    .unwrap();
                taken.push(id.into());
            }
            taken
        };
        let starts = async {
            let began = std::time::Instant::now();
            tokio::join!(start(&own), start(&own));
            stop.send(()).unwrap();
            began.elapsed()
        };
        let (taken, took) = tokio::join!(writes, starts);
        println!("gap up to {last}: {took:?}, {} rows written", taken.len());
        assert!(taken.is_sorted_by(|a, b| a < b), "the counter went back");
        assert!(took.as_secs() < 10, "{took:?}");
        let next: i32 = sqlx::query_scalar(REACTION)
            .fetch_one(&mut pg)
            .await
            .unwrap();
        assert!(i64::from(next) > last, "{next}");
        // Control: rows were written before the counter moved.
        assert!(taken.iter().any(|&id| id < last), "no overlap");
    }
}

static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());
struct Capture;
impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target() == "telegram_archive.db.adapter"
    }
    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let line = format!("{} {}", record.level(), record.args());
            WARNINGS.lock().unwrap().push(line);
        }
    }
    fn flush(&self) {}
}

#[tokio::test]
#[ignore = "requires the private cluster from rust/ci/integration.sh"]
async fn a_user_that_may_not_move_a_counter_gets_a_warning_and_a_start() {
    log::set_logger(&Capture).unwrap();
    log::set_max_level(log::LevelFilter::Info);
    let (mut pg, url) = archive("counters_denied").await;
    run(&mut pg, COPIED).await;
    run(
        &mut pg,
        "DROP ROLE IF EXISTS counters_reader; CREATE ROLE counters_reader LOGIN;
         GRANT SELECT,INSERT,UPDATE,DELETE ON ALL TABLES IN SCHEMA public TO counters_reader;
         GRANT SELECT ON ALL SEQUENCES IN SCHEMA public TO counters_reader;
         GRANT UPDATE ON SEQUENCE message_versions_id_seq TO counters_reader",
    )
    .await;
    start(&url("counters_reader")).await;
    let warnings = std::mem::take(&mut *WARNINGS.lock().unwrap());
    // The copied id 2147483647 has its own warning, for its table only.
    let [above, line] = &warnings[..] else {
        panic!("{warnings:?}");
    };
    assert!(
        above.starts_with("WARN message_versions has an id above "),
        "{above}"
    );
    assert!(line.starts_with("WARN "), "{line}");
    assert!(
        line.contains("reactions") && line.contains("viewer_tokens"),
        "{line}"
    );
    assert!(!line.contains("message_versions"), "{line}");
    assert!(
        line.contains("SELECT and UPDATE on the id sequences"),
        "{line}"
    );
    assert_eq!(counter(&mut pg, "reactions").await, (1, false));
    // One refused counter does not keep the others back.
    assert_eq!(counter(&mut pg, "message_versions").await, (6, true));

    // Now one table is in use for the whole start, and one may not be locked.
    run(
        &mut pg,
        "GRANT UPDATE ON ALL SEQUENCES IN SCHEMA public TO counters_reader;
         REVOKE UPDATE,DELETE,TRUNCATE ON viewer_tokens FROM counters_reader",
    )
    .await;
    let mut writer = PgConnection::connect(&url("fixture")).await.unwrap();
    let mut open = writer.begin().await.unwrap();
    // The second lock already keeps back the reading of the highest id.
    sqlx::raw_sql(
        "LOCK TABLE reactions IN ROW EXCLUSIVE MODE;
         LOCK TABLE media_versions IN ACCESS EXCLUSIVE MODE",
    )
    .execute(&mut *open)
    .await
    .unwrap();
    let limit = std::time::Duration::from_secs(60);
    tokio::time::timeout(limit, start(&url("counters_reader")))
        .await
        .expect("a locked table holds up the start");
    open.rollback().await.unwrap();
    let warnings = std::mem::take(&mut *WARNINGS.lock().unwrap());
    let [_, used, right] = &warnings[..] else {
        panic!("{warnings:?}");
    };
    for (line, table, cause) in [
        (
            used,
            "of media_versions (55P03), reactions (55P03).",
            "Another program used",
        ),
        (right, "of viewer_tokens (42501).", "UPDATE on these tables"),
    ] {
        assert!(line.contains(table) && line.contains(cause), "{line}");
        assert!(!line.contains("sequences"), "{line}");
    }

    start(&url("fixture")).await;
    assert_eq!(counter(&mut pg, "reactions").await, (8, true));
    assert_eq!(*WARNINGS.lock().unwrap(), std::slice::from_ref(above));
}
