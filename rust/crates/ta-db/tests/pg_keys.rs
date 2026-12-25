//! PostgreSQL legacy key handling on copies of the parity fixtures.
//! Run with the disposable cluster from tests/parity.py, before the
//! differential test upgrades legacy020 and legacy021. Each case works on
//! its own copy. Never read DATABASE_URL or a developer's archive.
use ta_db::{Database, Error, HEAD};

const UNIQUE: &str = "SELECT k.conname::text, string_agg(a.attname::text, ',' ORDER BY n)
    FROM pg_constraint k CROSS JOIN LATERAL generate_subscripts(k.conkey,1) n
    JOIN pg_attribute a ON a.attrelid=k.conrelid AND a.attnum=k.conkey[n]
    WHERE k.contype='u' AND k.conrelid=to_regclass($1)
    GROUP BY k.oid, k.conname ORDER BY 1";

fn url(dir: &str, name: &str) -> String {
    format!("postgresql+asyncpg:///{name}?host={dir}&user=fixture")
}

async fn copy(dir: &str, template: &str, name: &str, rev: &str) -> (Database, sqlx::PgPool) {
    let admin = Database::connect(&url(dir, "postgres")).await.unwrap();
    let Database::Postgres(pool) = &admin else {
        unreachable!()
    };
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"CREATE DATABASE "{name}" TEMPLATE "{template}""#
    )))
    .execute(pool)
    .await
    .unwrap();
    admin.close().await;
    let db = Database::connect(&url(dir, name)).await.unwrap();
    let Database::Postgres(pool) = db.clone() else {
        unreachable!()
    };
    let stamp: String = sqlx::query_scalar("SELECT version_num FROM alembic_version")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        stamp, rev,
        "run before the differential test upgrades {template}"
    );
    (db, pool)
}

async fn count(pool: &sqlx::PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn unique(pool: &sqlx::PgPool, table: &str) -> Vec<(String, String)> {
    sqlx::query_as(UNIQUE)
        .bind(table)
        .fetch_all(pool)
        .await
        .unwrap()
}

const ORPHAN: &str = "INSERT INTO reactions (message_id,chat_id,emoji,count,created_at)
    VALUES (99,-1000000000042,'orphan',1,'2020-01-01 00:00:00')";
const ORPHANS: &str = "SELECT count(*) FROM reactions WHERE message_id=99";

#[tokio::test]
#[ignore = "requires fixtures from tests/parity.py"]
async fn postgres_legacy_keys() {
    let dir = std::env::var("TA_DB_FIXTURES").unwrap();
    assert!(std::path::Path::new(&dir).join("cluster").is_dir());

    assert!(std::path::Path::new(&dir).join("fixture-marker").is_file());
    external_user_table(&dir).await;
    other_schemas_on_search_path(&dir).await;
    beside_other_objects(&dir).await;
    caller_timezone(&dir).await;
    folder_refs_need_the_owner_and_bad_refs_are_repaired(&dir).await;
    // Control: a 020 archive without the reaction FK still drops orphans.
    let name = "pgkeys_020_absent";
    let (db, pool) = copy(&dir, "legacy020", name, "020").await;
    sqlx::raw_sql(ORPHAN).execute(&pool).await.unwrap();
    db.migrate().await.unwrap();
    assert_eq!(count(&pool, ORPHANS).await, 0);
    db.close().await;

    // A NOT VALID key never counts as absent, and nothing is deleted.
    for (name, key) in [
        (
            "pgkeys_020_message",
            "ALTER TABLE reactions ADD CONSTRAINT fk_reaction_message
             FOREIGN KEY(message_id,chat_id) REFERENCES messages(id,chat_id) NOT VALID",
        ),
        (
            "pgkeys_020_user",
            "ALTER TABLE reactions DROP CONSTRAINT fk_reactions_user;
             ALTER TABLE reactions ADD CONSTRAINT fk_reactions_user
             FOREIGN KEY(user_id) REFERENCES users(id) ON DELETE SET NULL NOT VALID",
        ),
    ] {
        let (db, pool) = copy(&dir, "legacy020", name, "020").await;
        sqlx::raw_sql(ORPHAN).execute(&pool).await.unwrap();
        sqlx::raw_sql(key).execute(&pool).await.unwrap();
        let rows = count(&pool, "SELECT count(*) FROM reactions").await;
        assert_eq!(db.migrate().await, Err(Error::Legacy), "{name}");
        let after = db.capabilities().await.unwrap();
        assert_eq!(after.revision.as_deref(), Some("020"), "{name}");
        assert!(!after.has_table("accounts") && !after.has_column("chats", "ref"));
        assert_eq!(count(&pool, ORPHANS).await, 1, "{name}");
        assert_eq!(count(&pool, "SELECT count(*) FROM reactions").await, rows);
        assert_eq!(
            count(
                &pool,
                "SELECT count(*) FROM pg_constraint
                 WHERE conrelid='reactions'::regclass AND contype='f' AND NOT convalidated"
            )
            .await,
            1,
            "{name}"
        );
        db.close().await;
    }

    // 021 unique keys are replaced by shape, whatever their names.
    for (name, rename) in [
        ("pgkeys_021_canonical", ""),
        (
            "pgkeys_021_renamed",
            "ALTER TABLE reactions RENAME CONSTRAINT uq_reaction TO reactions_restored_key;
             ALTER TABLE message_versions RENAME CONSTRAINT uq_message_versions_change_hash
                 TO message_versions_restored_key",
        ),
    ] {
        let (db, pool) = copy(&dir, "legacy021", name, "021").await;
        if !rename.is_empty() {
            sqlx::raw_sql(rename).execute(&pool).await.unwrap();
        }
        let reactions = count(&pool, "SELECT count(*) FROM reactions").await;
        let versions = count(&pool, "SELECT count(*) FROM message_versions").await;
        db.migrate().await.unwrap();
        let after = db.capabilities().await.unwrap();
        assert_eq!(after.revision.as_deref(), Some(HEAD), "{name}");
        assert_eq!(
            unique(&pool, "reactions").await,
            [(
                "uq_reaction".to_owned(),
                "account_id,message_id,chat_id,emoji,user_id".to_owned()
            )],
            "{name}"
        );
        assert_eq!(
            unique(&pool, "message_versions").await,
            [(
                "uq_message_versions_change_hash".to_owned(),
                "account_id,change_hash".to_owned()
            )],
            "{name}"
        );
        assert_eq!(
            count(&pool, "SELECT count(*) FROM reactions").await,
            reactions
        );
        assert_eq!(
            count(&pool, "SELECT count(*) FROM message_versions").await,
            versions
        );
        db.close().await;
    }
}

/// A 9.x archive at the head: v10 adds chat_folders.ref, which only the
/// table's owner may do, and repairs NULL, malformed and repeated refs.
async fn folder_refs_need_the_owner_and_bad_refs_are_repaired(dir: &str) {
    let name = "pgkeys_folder_ref";
    let (owner, pool) = copy(dir, "alembic", name, HEAD).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"INSERT INTO accounts (id,label) VALUES (2,'second') ON CONFLICT (id) DO NOTHING;
           INSERT INTO chat_folders (account_id,id,title) VALUES (1,2,'a'),(1,3,'b'),(1,4,'c'),(2,2,'d');
           CREATE ROLE folder_dml LOGIN;
           GRANT CONNECT ON DATABASE "{name}" TO folder_dml;
           GRANT USAGE ON SCHEMA public TO folder_dml;
           GRANT SELECT,INSERT,UPDATE,DELETE ON ALL TABLES IN SCHEMA public TO folder_dml;
           GRANT USAGE,SELECT,UPDATE ON ALL SEQUENCES IN SCHEMA public TO folder_dml"#
    )))
    .execute(&pool)
    .await
    .unwrap();
    let dml = Database::connect(&format!(
        "postgresql+asyncpg:///{name}?host={dir}&user=folder_dml"
    ))
    .await
    .unwrap();
    let error = dml.migrate().await.unwrap_err();
    assert_eq!(error, Error::FolderRefNotOwner);
    // One round is enough: the text names both tables and the schema right,
    // which PostgreSQL wants first when no superuser runs the commands.
    let text = error.to_string();
    let at = [
        "GRANT CREATE ON SCHEMA",
        "ALTER TABLE chat_folders OWNER TO",
        "ALTER TABLE media_transcripts OWNER TO",
    ]
    .map(|part| text.find(part));
    assert!(at[0].is_some() && at.is_sorted(), "{text}");
    let index = "SELECT count(*) FROM pg_class WHERE relname='ix_media_transcripts_event_at'";
    let step = async |sql: &'static str| {
        sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        let migrated = dml.migrate_report().await.unwrap();
        (migrated.rights.is_some(), migrated.warning())
    };
    let skipped = "skipping 1 optional index; queries on the change feed will be slower (ix_media_transcripts_event_at)";
    let table = "ALTER TABLE media_transcripts OWNER TO <this role>";
    let grant = "GRANT CREATE ON SCHEMA public TO <this role>";
    let (named, warning) = step(
        "REVOKE CREATE ON SCHEMA public FROM PUBLIC; ALTER TABLE chat_folders OWNER TO folder_dml",
    )
    .await;
    let warning = warning.unwrap();
    assert!(named && warning.contains(skipped), "{warning}");
    assert!(
        warning.contains("does not own the table media_transcripts"),
        "{warning}"
    );
    assert!(
        warning.contains(&format!("{grant} and then {table}")),
        "{warning}"
    );
    // A read-only session keeps its own text, whatever the role owns.
    let options = ta_db::postgres_options(&format!(
        "postgresql+asyncpg:///{name}?host={dir}&user=folder_dml"
    ))
    .unwrap()
    .options([("default_transaction_read_only", "on")]);
    let reader = Database::Postgres(sqlx::PgPool::connect_with(options).await.unwrap());
    let report = reader.migrate_report().await.unwrap();
    assert_eq!(
        report.warning(),
        Some(format!("read-only archive: {skipped}"))
    );
    reader.close().await;
    let (_, warning) = step("ALTER TABLE media_transcripts OWNER TO folder_dml").await;
    let warning = warning.unwrap();
    assert!(warning.contains(&format!("Run {grant}")), "{warning}");
    assert!(!warning.contains("ALTER TABLE"), "{warning}");
    assert_eq!(count(&pool, index).await, 0);
    assert_eq!(
        step("GRANT CREATE ON SCHEMA public TO folder_dml").await,
        (false, None)
    );
    assert_eq!(count(&pool, index).await, 1);
    dml.close().await;
    sqlx::raw_sql("ALTER TABLE chat_folders DROP COLUMN ref")
        .execute(&pool)
        .await
        .unwrap();
    let has_ref = "SELECT count(*) FROM information_schema.columns
        WHERE table_name='chat_folders' AND column_name='ref'";
    assert_eq!(count(&pool, has_ref).await, 0);
    owner.migrate().await.unwrap();
    assert_eq!(count(&pool, has_ref).await, 1);
    // Plant a repeated pair, a malformed ref and a good one.
    let good = "g".repeat(22);
    let pair = "p".repeat(22);
    for (account, id, value) in [
        (1, 2, &pair),
        (2, 2, &pair),
        (1, 3, &"bad!".to_string()),
        (1, 4, &good),
    ] {
        sqlx::query("UPDATE chat_folders SET ref=$1 WHERE account_id=$2 AND id=$3")
            .bind(value)
            .bind(account)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    owner.migrate().await.unwrap();
    let refs: Vec<(i32, i32, String)> =
        sqlx::query_as("SELECT account_id,id,ref FROM chat_folders ORDER BY account_id,id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        refs[0],
        (1, 2, pair.clone()),
        "the first of a pair keeps it"
    );
    assert_eq!(refs[2], (1, 4, good), "a good ref stays");
    let distinct: std::collections::HashSet<_> = refs.iter().map(|r| r.2.clone()).collect();
    assert_eq!(distinct.len(), refs.len(), "{refs:?}");
    for (_, _, value) in &refs {
        assert_eq!(value.len(), 22, "{refs:?}");
        assert!(
            value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );
    }
    owner.close().await;
}

async fn external_user_table(dir: &str) {
    let (db, pool) = copy(dir, "legacy021", "pgkeys_external", "021").await;
    db.migrate().await.unwrap();
    sqlx::raw_sql(
        "CREATE SCHEMA restore;
         CREATE TABLE restore.users (id BIGINT PRIMARY KEY);
         INSERT INTO restore.users SELECT DISTINCT user_id FROM reactions WHERE user_id IS NOT NULL;
         ALTER TABLE reactions DROP CONSTRAINT fk_reactions_user;
         ALTER TABLE reactions ADD CONSTRAINT fk_reactions_user
             FOREIGN KEY(user_id) REFERENCES restore.users(id) ON DELETE SET NULL;
         DROP TABLE alembic_version;",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(db.migrate().await, Err(Error::Legacy));
    assert_eq!(count(&pool, "SELECT count(*) FROM pg_constraint WHERE conrelid='reactions'::regclass AND confrelid='restore.users'::regclass").await, 1);
    assert!(
        !db.capabilities()
            .await
            .unwrap()
            .has_table("alembic_version")
    );
    db.close().await;
}

async fn other_schemas_on_search_path(dir: &str) {
    let name = "pgkeys_search_path";
    let (setup, pool) = copy(dir, "legacy021", name, "021").await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"CREATE SCHEMA aux; CREATE TABLE aux.notes (id INT);
           CREATE SCHEMA extra; CREATE TABLE extra.drafts (id INT);
           ALTER DATABASE "{name}" SET search_path = public, aux, extra"#
    )))
    .execute(&pool)
    .await
    .unwrap();
    setup.close().await;
    // A new session sees the database's search_path. The two tables have
    // different names: a table hidden by a same-named one earlier on the
    // search_path is not visible, so it would not be listed.
    let db = Database::connect(&url(dir, name)).await.unwrap();
    let error = db.migrate().await.unwrap_err();
    assert_eq!(error, Error::OtherSchemas("aux, extra".into()));
    assert!(error.to_string().contains("9.14.2"), "{error}");
    let Database::Postgres(pool) = &db else {
        unreachable!()
    };
    let stamp: String = sqlx::query_scalar("SELECT version_num FROM alembic_version")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(stamp, "021");
    db.close().await;
}

/// The tables of an extension never block. A table or view of the user does,
/// and the error names it.
async fn beside_other_objects(dir: &str) {
    const STATS: &str = "CREATE EXTENSION pg_stat_statements;";
    const OWNED: &str = "CREATE TABLE places (id INT PRIMARY KEY);
        ALTER EXTENSION pg_stat_statements ADD TABLE places;";
    const AWAY: &str = "CREATE SCHEMA extensions;
        CREATE EXTENSION pg_stat_statements SCHEMA extensions;";
    const HALF: &str = "CREATE TABLE messages (id INT); CREATE TABLE media (id INT);";
    let stamp = |pool: sqlx::PgPool| async move {
        sqlx::query_scalar::<_, String>("SELECT version_num FROM alembic_version")
            .fetch_optional(&pool)
            .await
            .unwrap_or_default()
    };
    // The template, its revision, what is beside it, and what the error names.
    for (n, (template, rev, setup, named)) in [
        ("template1", None, vec![STATS], None),
        ("template1", None, vec![STATS, OWNED], None),
        ("template1", None, vec![AWAY], None),
        ("legacy021", Some("021"), vec![STATS, OWNED], None),
        ("legacy021", Some("021"), vec![AWAY], None),
        ("early", Some("022"), vec![STATS, OWNED], None),
        ("alembic", Some(HEAD), vec![STATS, OWNED], None),
        (
            "template1",
            None,
            vec![STATS, "CREATE TABLE \"my\nnotes\" (id INT)"],
            Some("table public.\"my notes\""),
        ),
        (
            "template1",
            None,
            vec!["CREATE VIEW totals AS SELECT 1 AS n"],
            Some("view public.totals"),
        ),
        (
            "template1",
            None,
            vec![AWAY, "CREATE TABLE extensions.notes (id INT)"],
            Some("table extensions.notes"),
        ),
        (
            "template1",
            None,
            vec![HALF],
            Some("table public.media, table public.messages"),
        ),
        (
            "legacy021",
            Some("021"),
            vec![STATS, "CREATE TABLE notes (id INT)"],
            Some("table public.notes"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("pgkeys_beside_{n}");
        let admin = Database::connect(&url(dir, "postgres")).await.unwrap();
        let Database::Postgres(pool) = &admin else {
            unreachable!()
        };
        for sql in [
            format!(r#"CREATE DATABASE "{name}" TEMPLATE "{template}""#),
            format!(r#"ALTER DATABASE "{name}" SET search_path = public, extensions"#),
        ] {
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                .execute(pool)
                .await
                .unwrap();
        }
        admin.close().await;
        let db = Database::connect(&url(dir, &name)).await.unwrap();
        let Database::Postgres(pool) = db.clone() else {
            unreachable!()
        };
        assert_eq!(stamp(pool.clone()).await.as_deref(), rev, "{setup:?}");
        for sql in &setup {
            sqlx::raw_sql(*sql).execute(&pool).await.unwrap();
        }
        let result = db.migrate().await;
        if let Some(named) = named {
            assert_eq!(result, Err(Error::Foreign(named.into())), "{setup:?}");
            assert_eq!(stamp(pool).await.as_deref(), rev, "nothing is written");
        } else {
            assert_eq!(result, Ok(()), "{template} {setup:?}");
            // An archive of v10 keeps opening beside the extension.
            assert_eq!(db.migrate().await, Ok(()), "{template} {setup:?}");
            assert_eq!(stamp(pool).await.as_deref(), Some(HEAD), "{setup:?}");
        }
        db.close().await;
    }
}

async fn caller_timezone(dir: &str) {
    let (setup, _) = copy(dir, "legacy021", "pgkeys_timezone", "021").await;
    setup.close().await;
    let options = sqlx::postgres::PgConnectOptions::new()
        .socket(dir)
        .database("pgkeys_timezone")
        .username("fixture");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    sqlx::raw_sql(
        "SET TIME ZONE 'America/New_York';
         BEGIN;
         SET LOCAL session_replication_role = replica;
         INSERT INTO messages (id,chat_id,date,text,is_outgoing,is_pinned)
             VALUES (18,-77,'2020-01-01','missing chat',0,0);
         COMMIT;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let db = Database::Postgres(pool.clone());
    db.migrate().await.unwrap();
    let zone: String = sqlx::query_scalar("SHOW TIME ZONE")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(zone, "America/New_York");
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM chats WHERE id=-77
        AND created_at BETWEEN (CURRENT_TIMESTAMP AT TIME ZONE 'UTC') - INTERVAL '5 minutes'
                           AND (CURRENT_TIMESTAMP AT TIME ZONE 'UTC')"
        )
        .await,
        1
    );
    db.close().await;
}
