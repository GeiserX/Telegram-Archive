//! PostgreSQL-only paths of the transcription queue: the row and advisory
//! locks, the JSON priority list, and the untyped binds of the shared update.
//! The test needs a new, empty database `jobs_test` on the Unix socket
//! directory in `TA_JOBS_TEST_SOCKET`, owned by the `fixture` role.
use chrono::{DateTime, NaiveDate};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::path::{Path, PathBuf};
use ta_db::Database;
use ta_jobs::{Ask, Runner};
use ta_transcription::{
    CopyCandidate, DrainSettings, Media, OpenStatus, Outcome, Preset, Provider, Queue,
    RequestIdentity, STALE_SECONDS, Store, job_outcome,
};

const NOW: i64 = 1_800_000_000;
const TEXT: &str = "The meeting moved to Thursday at ten.";

// Run the same statement on either driver. Only one arm runs.
macro_rules! exec {
    ($db:expr, $sql:expr $(, $arg:expr)* $(,)?) => {
        match $db {
            Database::Sqlite(pool) => {
                sqlx::query($sql)$(.bind($arg))*.execute(pool).await.unwrap();
            }
            Database::Postgres(pool) => {
                sqlx::query($sql)$(.bind($arg))*.execute(pool).await.unwrap();
            }
        }
    };
}

// Archive times are stored as 9.x writes them: six fractional digits on SQLite.
fn stamp(at: i64) -> ta_db::Stamp {
    ta_db::Stamp(DateTime::from_timestamp(at, 0).unwrap().naive_utc())
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn identity() -> RequestIdentity {
    RequestIdentity {
        source: Provider::Akou,
        engine_name: "akou".into(),
        preset: Preset::Auto,
        diarize: false,
        options_tag: "004f8bdc16fb".into(),
    }
}

fn done() -> Outcome {
    job_outcome(
        &json!({"status":"done","text":TEXT,"language":"eng","duration_s":8.0,
                "engine":{"models":["synthetic-small"]},
                "segments":[{"text":TEXT,"speaker":"A","s":0.0,"e":8.0}]}),
        Some("2"),
    )
    .unwrap()
}

fn media(id: &str, hash: &str) -> Media {
    Media {
        id: id.into(),
        path: PathBuf::new(),
        kind: "voice".into(),
        duration: Some(8.0),
        content_hash: Some(hash.into()),
        last_error: None,
    }
}

/// One downloaded file in a private chat. A MIME type makes it a document.
async fn seed(
    db: &Database,
    account: i64,
    chat: i64,
    id: &str,
    mime: Option<&str>,
    hash: Option<&str>,
    day: u32,
) {
    let date = ta_db::Stamp(
        NaiveDate::from_ymd_opt(2026, 11, day)
            .unwrap()
            .and_hms_opt(9, 30, 0)
            .unwrap(),
    );
    exec!(
        db,
        "INSERT INTO accounts(id) VALUES ($1) ON CONFLICT DO NOTHING",
        account
    );
    exec!(
        db,
        "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
         VALUES ($1,$2,$3,'private',1) ON CONFLICT DO NOTHING",
        account,
        chat,
        format!("c{account}_{chat}")
    );
    exec!(
        db,
        "INSERT INTO messages(account_id,id,chat_id,date,is_outgoing,is_pinned)
         VALUES ($1,1,$2,$3,0,0) ON CONFLICT DO NOTHING",
        account,
        chat,
        date
    );
    let kind = if mime.is_some() { "document" } else { "voice" };
    exec!(
        db,
        "INSERT INTO media(account_id,chat_id,message_id,id,type,mime_type,file_path,file_size,
                           content_hash,downloaded,duration,download_attempts,download_date)
         VALUES ($1,$2,1,$3,$4,$5,$6,4096,$7,1,8,1,$8)",
        account,
        chat,
        id,
        kind,
        mime,
        format!("{account}/{id}.ogg"),
        hash,
        date
    );
}

async fn fail(db: &Database, id: &str, error: &str, hash: &str, at: i64) {
    exec!(
        db,
        "INSERT INTO media_transcripts(account_id,media_id,status,error,idempotency_key,
                                       requested_at,created_at,completed_at)
         VALUES (1,$1,'failed',$2,$3,$4,$4,$4)",
        id,
        error,
        hash,
        stamp(at)
    );
}

/// Account 1 holds every selection category over three chats. Account 2
/// shares a chat ID and must never appear. Returns a full and a short drain.
async fn tiers(db: &Database, root: &Path) -> [Vec<String>; 2] {
    let r = Runner::new(db.clone(), root);
    let hash = "h-new";
    for (chat, id, mime, day) in [
        (30, "asked30", None, 10),
        (20, "a20-old", None, 11),
        (10, "doc10", Some("AUDIO/OGG"), 12),
        (20, "a20-new", None, 13),
        (20, "check20", None, 14),
        (10, "a10", None, 15),
        (10, "check10", None, 16),
        (10, "probe10", None, 17),
        (30, "capped30", None, 18),
        (30, "a30", None, 19),
        (20, "pdf20", Some("application/pdf"), 20),
    ] {
        seed(db, 1, chat, id, mime, Some(hash), day).await;
    }
    seed(db, 2, 20, "other-account", None, Some(hash), 25).await;
    fail(db, "check20", "file_missing", hash, NOW - 200).await;
    fail(db, "check10", "file_unreadable", hash, NOW - 300).await;
    for _ in 0..2 {
        fail(db, "probe10", "expired", hash, NOW - 3600).await;
    }
    for _ in 0..3 {
        fail(db, "capped30", "decode", hash, NOW - 100).await;
    }
    assert!(matches!(
        r.ask(1, 30, "asked30", false, 0).await.unwrap(),
        Ask::Queued(_)
    ));
    let settings = DrainSettings {
        types: vec!["voice".into(), "document".into()],
        priority_chat_ids: vec![20, 10, 20],
        ..Default::default()
    };
    let mut lists = [vec![], vec![]];
    for (list, limit) in lists.iter_mut().zip([10, 3]) {
        *list = r
            .waiting(1, &settings, limit, NOW - STALE_SECONDS)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
    }
    lists
}

/// A global cap of one with two different media must admit exactly one.
/// Only the advisory lock orders the two counts under READ COMMITTED.
async fn asks(db: &Database, pool: &PgPool, r: &Runner) {
    for round in 0..3u32 {
        let (first, second) = (format!("cap{round}a"), format!("cap{round}b"));
        seed(db, 7, 70, &first, None, None, round + 1).await;
        seed(db, 7, 70, &second, None, None, round + 1).await;
        let (x, y) = tokio::join!(
            r.ask(7, 70, &first, false, 1),
            r.ask(7, 70, &second, false, 1)
        );
        let answers = [x.unwrap(), y.unwrap()];
        let queued = answers
            .iter()
            .filter(|a| matches!(a, Ask::Queued(_)))
            .count();
        assert_eq!(queued, 1, "round {round}: {answers:?}");
        assert!(answers.contains(&Ask::Full), "round {round}: {answers:?}");
        let (open,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM media_transcripts
             WHERE account_id=7 AND status='queued' AND preset IS NULL",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(open, 1);
        // A worker reservation sets the preset, which releases the quota.
        sqlx::query("UPDATE media_transcripts SET preset='auto' WHERE account_id=7")
            .execute(pool)
            .await
            .unwrap();
    }

    // Two forced presses of one media share a single open row.
    seed(db, 7, 70, "pressed", None, None, 9).await;
    let (x, y) = tokio::join!(
        r.ask(7, 70, "pressed", true, 0),
        r.ask(7, 70, "pressed", true, 0)
    );
    let answers = [x.unwrap(), y.unwrap()];
    let row = answers
        .iter()
        .find_map(|a| match a {
            Ask::Queued(row) => Some(*row),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no new row: {answers:?}"));
    assert!(answers.contains(&Ask::Existing(row)), "{answers:?}");

    // Two worker pickups of one media lock it and claim the same row.
    let hash = digest(b"synthetic picked voice note");
    seed(db, 7, 70, "picked", None, Some(&hash), 10).await;
    let picked = media("picked", &hash);
    let requested = identity();
    let (x, y) = tokio::join!(
        r.enqueue(7, &picked, &requested),
        r.enqueue(7, &picked, &requested)
    );
    let (x, y) = (x.unwrap().unwrap(), y.unwrap().unwrap());
    assert_eq!(x.row_id, y.row_id);
    assert_eq!((x.earlier_attempts, y.earlier_attempts), (0, 0));
    let (rows,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM media_transcripts WHERE media_id IN ('pressed','picked')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(rows, 2);
}

/// Concurrent deliveries of one job across accounts, a cross-account copy
/// and a synchronous failure, all through the shared conditional update.
async fn completions(db: &Database, pool: &PgPool, r: &Runner) {
    let hash = digest(b"synthetic forwarded voice note");
    let mut rows = vec![];
    for account in 4..=6 {
        seed(db, account, 40, "shared", None, Some(&hash), 21).await;
        let claim = r
            .enqueue(account, &media("shared", &hash), &identity())
            .await
            .unwrap()
            .unwrap();
        rows.push(claim.row_id);
    }
    r.attach(rows[0], "job-pg", OpenStatus::Running)
        .await
        .unwrap();
    assert_eq!(r.open_jobs(4).await.unwrap()[0].job_id, "job-pg");

    let outcome = done();
    let deliver = || r.fill_open(&hash, Some("job-pg"), &outcome);
    let (first, second) = tokio::join!(deliver(), deliver());
    let (first, second) = (first.unwrap(), second.unwrap());
    assert!(
        first.is_empty() || second.is_empty(),
        "{first:?} {second:?}"
    );
    let mut filled = [first, second].concat();
    filled.sort_unstable();
    assert_eq!(filled, rows);
    assert!(deliver().await.unwrap().is_empty());
    assert!(!r.finish(rows[1], Some("job-pg"), &outcome).await.unwrap());
    assert!(r.open_jobs(4).await.unwrap().is_empty());
    type Stored = (
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
        bool,
    );
    let stored: Vec<Stored> = sqlx::query_as(
        "SELECT CAST(id AS BIGINT),status,job_id,text,engine_version,
                job_stored_at IS NOT NULL,completed_at IS NOT NULL
         FROM media_transcripts WHERE media_id='shared' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let expected: Vec<Stored> = rows
        .iter()
        .map(|&id| {
            let job = Some("job-pg".into());
            (
                id,
                "done".into(),
                job,
                Some(TEXT.into()),
                Some("2".into()),
                true,
                true,
            )
        })
        .collect();
    assert_eq!(stored, expected);

    // A third account receives the same file and reuses the newest answer.
    seed(db, 8, 80, "forwarded", None, Some(&hash), 22).await;
    let twin = media("forwarded", &hash);
    let CopyCandidate {
        row_id: from,
        transcript,
        engine_version,
    } = r.find_copy(8, &twin, &identity()).await.unwrap().unwrap();
    assert_eq!(from, rows[2]);
    assert_eq!(transcript.text, TEXT);
    let claim = r.enqueue(8, &twin, &identity()).await.unwrap().unwrap();
    let copied = Outcome::Done {
        source: Provider::Akou,
        engine_name: "akou".into(),
        engine_version,
        transcript,
    };
    r.copy(claim.row_id, from, &copied).await.unwrap();
    let row: (String, Option<i64>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT status,CAST(copied_from_id AS BIGINT),job_id,text FROM media_transcripts WHERE id=$1",
    )
    .bind(claim.row_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(row, ("done".into(), Some(from), None, Some(TEXT.into())));
    assert!(r.find_copy(8, &twin, &identity()).await.unwrap().is_none());

    // A synchronous failure has no job and a NULL copy source.
    let broken = digest(b"synthetic damaged voice note");
    seed(db, 9, 90, "broken", None, Some(&broken), 23).await;
    let claim = r
        .enqueue(9, &media("broken", &broken), &identity())
        .await
        .unwrap()
        .unwrap();
    let failed = Outcome::Failed {
        engine_name: None,
        engine_version: None,
        source: Provider::Akou,
        error: "decode".into(),
    };
    assert!(r.finish(claim.row_id, None, &failed).await.unwrap());
    assert!(!r.finish(claim.row_id, None, &failed).await.unwrap());
    let row: (String, Option<String>, Option<String>, Option<i64>, bool) = sqlx::query_as(
        "SELECT status,error,job_id,CAST(copied_from_id AS BIGINT),completed_at IS NOT NULL
         FROM media_transcripts WHERE id=$1",
    )
    .bind(claim.row_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        ("failed".into(), Some("decode".into()), None, None, true)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an empty disposable PostgreSQL database on a dedicated Unix socket"]
async fn postgres_queue() {
    let socket = std::env::var("TA_JOBS_TEST_SOCKET").unwrap();
    let opts = PgConnectOptions::new()
        .socket(socket)
        .username("fixture")
        .database("jobs_test");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(opts)
        .await
        .unwrap();
    let (tables,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM pg_catalog.pg_tables
         WHERE schemaname NOT IN ('pg_catalog','information_schema')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(tables, 0, "jobs_test must be a new, empty database");
    let pg = Database::Postgres(pool.clone());
    pg.migrate().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let r = Runner::new(pg.clone(), dir.path().join("media"));

    asks(&pg, &pool, &r).await;
    completions(&pg, &pool, &r).await;

    let lite_dir = tempfile::tempdir().unwrap();
    let lite = Database::connect(&format!(
        "sqlite:///{}/archive.db",
        lite_dir.path().display()
    ))
    .await
    .unwrap();
    lite.migrate().await.unwrap();
    let expected = [
        vec![
            "asked30", "a20-new", "a20-old", "check20", "a10", "doc10", "check10", "a30", "probe10",
        ],
        vec!["asked30", "a20-new", "a20-old", "check20", "check10"],
    ];
    let on_sqlite = tiers(&lite, &lite_dir.path().join("media")).await;
    let on_postgres = tiers(&pg, &dir.path().join("media")).await;
    assert_eq!(on_sqlite, expected);
    assert_eq!(on_postgres, on_sqlite);
    lite.close().await;
    pg.close().await;
}
