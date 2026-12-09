//! Database smoke tests: schema creation, timestamps, and portable SQL.

use telegram_archive::db::{Bind, Database};
use telegram_archive::util::{format_naive, now_naive, parse_naive};

#[tokio::test]
async fn creates_schema_and_round_trips_dates() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("archive.db");
    unsafe {
        std::env::set_var("DATABASE_URL", format!("sqlite://{}", db_path.display()));
        std::env::set_var("DB_TYPE", "sqlite");
    }
    let db = Database::connect().await.unwrap();
    db.init_schema().await.unwrap();

    let now = now_naive();
    let inserted = db
        .execute(
            "INSERT INTO accounts (label, telegram_user_id) VALUES (?, ?)",
            &[Bind::text("t"), Bind::I64(42)],
        )
        .await
        .unwrap();
    assert_eq!(inserted, 1);
    let account_id = db.default_account_id().await.unwrap();
    db.execute(
        "INSERT INTO chats (account_id, id, ref, type, title, last_synced_message_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, 0, ?, ?)",
        &[
            Bind::I64(account_id),
            Bind::I64(10),
            Bind::text("ref-10"),
            Bind::text("group"),
            Bind::text("Test"),
            Bind::Date(now),
            Bind::Date(now),
        ],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO messages (account_id, id, chat_id, date, text, created_at, is_outgoing, is_pinned, is_deleted) VALUES (?, ?, ?, ?, ?, ?, 0, 0, 0)",
        &[
            Bind::I64(account_id),
            Bind::I64(1),
            Bind::I64(10),
            Bind::Date(now),
            Bind::text("hello"),
            Bind::Date(now),
        ],
    )
    .await
    .unwrap();

    let rows = db
        .fetch_all(
            "SELECT id, date, created_at, text FROM messages WHERE chat_id = ?",
            &[Bind::I64(10)],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let date = rows[0].get("date").and_then(|v| v.as_str()).unwrap();
    assert_eq!(date, format_naive(&now));
    assert!(parse_naive(date).is_some());

    // Existing Python-created archives decode through the same path.
    if let Ok(backup) = std::env::var("TA_TEST_ARCHIVE") {
        unsafe { std::env::set_var("DATABASE_URL", format!("sqlite://{backup}")) };
        let archive = Database::connect().await.unwrap();
        let rows = archive
            .fetch_all(
                "SELECT id, date, edit_date, created_at FROM messages ORDER BY id LIMIT 5",
                &[],
            )
            .await
            .unwrap();
        assert!(!rows.is_empty());
        for row in rows {
            assert!(row.get("date").and_then(|v| v.as_str()).is_some());
        }
    }
}
