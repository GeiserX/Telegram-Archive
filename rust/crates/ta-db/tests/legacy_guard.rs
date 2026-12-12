//! The SQLite rebuild must refuse definitions it would silently drop, and
//! keep accepting every index shape the historical migrations created.
use ta_db::{Database, Error};

const SEED: &str = "INSERT INTO users(id,username,is_bot) VALUES (81,'Alice',0);
    INSERT INTO viewer_accounts(username,password_hash,salt) VALUES ('Alice','x','y');";

// Every secondary index 001-021 creates on SQLite, as those migrations wrote
// it. idx_messages_chat_id and the two-column topic index are historical.
const HISTORICAL: &str = "
    CREATE INDEX idx_messages_chat_id ON messages (chat_id);
    CREATE INDEX idx_messages_date ON messages (date);
    CREATE INDEX idx_messages_sender_id ON messages (sender_id);
    CREATE INDEX idx_messages_chat_date_desc ON messages (chat_id, date DESC);
    CREATE INDEX idx_messages_chat_pinned ON messages (chat_id, is_pinned);
    CREATE INDEX idx_messages_reply_to ON messages (chat_id, reply_to_msg_id);
    CREATE INDEX idx_messages_topic ON messages (chat_id, reply_to_top_id);
    CREATE INDEX idx_messages_chat_id_id ON messages (chat_id, id);
    CREATE INDEX idx_media_message ON media (message_id, chat_id);
    CREATE INDEX idx_media_downloaded ON media (chat_id, downloaded);
    CREATE INDEX idx_media_type ON media (type);
    CREATE INDEX idx_media_content_hash ON media (content_hash);
    CREATE INDEX idx_media_chat_type ON media (chat_id, type);
    CREATE INDEX idx_reactions_message ON reactions (message_id, chat_id);
    CREATE INDEX idx_reactions_user ON reactions (user_id);
    CREATE INDEX idx_reactions_chat_message ON reactions (chat_id, message_id);
    CREATE INDEX idx_chats_username ON chats (username);
    CREATE INDEX idx_users_username ON users (username);
    CREATE INDEX idx_push_sub_chat ON push_subscriptions (chat_id);
    CREATE INDEX idx_push_sub_username ON push_subscriptions (username);
    CREATE INDEX idx_forum_topics_chat ON forum_topics (chat_id);
    CREATE INDEX idx_folder_members_chat ON chat_folder_members (chat_id);
    CREATE INDEX idx_folder_members_folder ON chat_folder_members (folder_id);
    CREATE INDEX idx_audit_log_username ON viewer_audit_log (username);
    CREATE INDEX idx_audit_log_created ON viewer_audit_log (created_at);
    CREATE INDEX idx_viewer_sessions_username ON viewer_sessions (username);
    CREATE INDEX idx_viewer_sessions_created_at ON viewer_sessions (created_at);
    CREATE INDEX idx_viewer_sessions_source_token ON viewer_sessions (source_token_id);
    CREATE INDEX idx_viewer_tokens_created_by ON viewer_tokens (created_by);
    CREATE INDEX idx_viewer_tokens_is_revoked ON viewer_tokens (is_revoked);
    CREATE INDEX idx_message_versions_message_date ON message_versions (chat_id, message_id, date);
    CREATE INDEX idx_message_versions_message_captured ON message_versions (chat_id, message_id, captured_at);";

async fn open(ddl: &str) -> (Database, sqlx::SqlitePool) {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let Database::Sqlite(pool) = db.clone() else {
        unreachable!()
    };
    sqlx::raw_sql(sqlx::AssertSqlSafe(ddl.to_owned()))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(SEED).execute(&pool).await.unwrap();
    (db, pool)
}

fn schema(table: &str, from: &str, to: &str) -> String {
    let ddl = include_str!("021.sql");
    let head = format!("CREATE TABLE \"{table}\" (");
    let (prefix, rest) = ddl.split_once(&head).unwrap();
    assert!(rest.contains(from), "{from}");
    format!("{prefix}{head}{}", rest.replacen(from, to, 1))
}

async fn rejected(ddl: &str, extra: &str) {
    let (db, pool) = open(ddl).await;
    if !extra.is_empty() {
        sqlx::raw_sql(sqlx::AssertSqlSafe(extra.to_owned()))
            .execute(&pool)
            .await
            .unwrap();
    }
    let before: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT name, sql FROM main.sqlite_schema ORDER BY name")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(db.migrate().await, Err(Error::Legacy), "{extra}");
    let after: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT name, sql FROM main.sqlite_schema ORDER BY name")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(before, after);
    assert_eq!(
        db.capabilities().await.unwrap().revision.as_deref(),
        Some("021")
    );
}

#[tokio::test]
async fn historical_index_shapes_still_upgrade() {
    let (db, pool) = open(include_str!("021.sql")).await;
    sqlx::raw_sql(HISTORICAL).execute(&pool).await.unwrap();
    db.migrate().await.unwrap();
    let cols: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_index_info('idx_media_type','main')")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(cols, ["type"]);
}

#[tokio::test]
async fn reject_check_constraint_the_rebuild_drops() {
    let ddl = schema(
        "users",
        "is_bot INTEGER NOT NULL,",
        "is_bot INTEGER NOT NULL CHECK (is_bot IN (0,1)),",
    );
    rejected(&ddl, "").await;
    let ddl = schema(
        "viewer_tokens",
        "UNIQUE (token_hash)",
        "UNIQUE (token_hash),\n\tCONSTRAINT positive CHECK (use_count >= 0)",
    );
    rejected(&ddl, "").await;
}

#[tokio::test]
async fn reject_index_whose_definition_differs_from_its_name() {
    let ddl = include_str!("021.sql");
    for extra in [
        "CREATE INDEX idx_media_type ON media(file_path)",
        "CREATE INDEX idx_media_type ON media(type, file_path)",
        "CREATE INDEX idx_media_type ON media(lower(type))",
        "CREATE INDEX idx_users_username ON users(username COLLATE NOCASE)",
        "CREATE INDEX idx_users_username ON chats(username)",
        "CREATE INDEX idx_messages_chat_id ON messages(chat_id, date)",
        "CREATE INDEX idx_messages_topic ON messages(reply_to_top_id)",
    ] {
        rejected(ddl, extra).await;
    }
}

#[tokio::test]
async fn reject_unique_key_with_a_different_collation() {
    for ddl in [
        schema(
            "viewer_accounts",
            "UNIQUE (username)",
            "UNIQUE (username COLLATE NOCASE)",
        ),
        schema(
            "viewer_accounts",
            "username VARCHAR(255) NOT NULL,",
            "username VARCHAR(255) COLLATE NOCASE NOT NULL,",
        ),
        schema(
            "users",
            "username VARCHAR(255),",
            "username VARCHAR(255) COLLATE NOCASE,",
        ),
    ] {
        rejected(&ddl, "").await;
    }
}

#[tokio::test]
async fn explicit_binary_collation_still_upgrades() {
    let ddl = schema(
        "viewer_accounts",
        "UNIQUE (username)",
        "UNIQUE (username COLLATE BINARY)",
    );
    let (db, pool) = open(&ddl).await;
    db.migrate().await.unwrap();
    sqlx::query(
        "INSERT INTO viewer_accounts(username,password_hash,salt) VALUES ('alice','x','y')",
    )
    .execute(&pool)
    .await
    .unwrap();
}
