use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use sha2::{Digest, Sha256};
use sqlx::{ConnectOptions, Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use ta_merge::{
    MergeOptions, MergeReport, format_report, media_relative_path, merge_archives,
    remap_metadata_key,
};
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    src: PathBuf,
    dst: PathBuf,
    media: PathBuf,
    options: MergeOptions,
}

async fn connect(path: &Path) -> SqliteConnection {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .foreign_keys(false)
        .connect()
        .await
        .unwrap()
}

async fn exec(path: &Path, sql: &'static str) {
    let mut conn = connect(path).await;
    sqlx::raw_sql(sql).execute(&mut conn).await.unwrap();
    conn.close().await.unwrap();
}

fn write(path: PathBuf, data: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source/source.db");
        let dst = dir.path().join("target/telegram_backup.db");
        let media = src.parent().unwrap().join("media");
        for (path, seed) in [
            (&src, include_str!("source.sql")),
            (&dst, include_str!("target.sql")),
        ] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            exec(path, include_str!("schema.sql")).await;
            exec(path, seed).await;
        }
        let options = MergeOptions {
            source: src.to_str().unwrap().into(),
            target_url: format!("sqlite+aiosqlite:///{}", dst.display()),
            target_media: dst.parent().unwrap().join("media"),
            ..Default::default()
        };
        Self {
            _dir: dir,
            src,
            dst,
            media,
            options,
        }
    }

    async fn run(&self) -> MergeReport {
        merge_archives(&self.options).await.unwrap()
    }

    async fn refused(&self, pattern: &str) {
        let before = fs::read(&self.dst).unwrap();
        let error = merge_archives(&self.options).await.unwrap_err().to_string();
        assert!(error.contains(pattern), "{error}");
        assert_eq!(before, fs::read(&self.dst).unwrap());
    }

    async fn dry_then_real(&mut self) -> MergeReport {
        let before = fs::read(&self.dst).unwrap();
        let source = fs::read(&self.src).unwrap();
        self.options.dry_run = true;
        let dry = self.run().await;
        assert!(format_report(&dry)[0].contains("DRY RUN"));
        assert_eq!(before, fs::read(&self.dst).unwrap());
        self.options.dry_run = false;
        let real = self.run().await;
        assert_eq!(source, fs::read(&self.src).unwrap());
        assert_eq!(real.account_ids, dry.account_ids);
        assert_eq!(real.rows, dry.rows);
        assert_eq!(real.media, dry.media);
        assert_eq!(real.placeholders, dry.placeholders);
        real
    }

    async fn number(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&mut connect(&self.dst).await)
            .await
            .unwrap()
    }

    async fn text(&self, sql: &'static str) -> String {
        sqlx::query_scalar(sql)
            .fetch_one(&mut connect(&self.dst).await)
            .await
            .unwrap()
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ta-merge"));
        cmd.env_clear()
            .env("PYTHON_DOTENV_DISABLED", "1")
            .env("BACKUP_PATH", self.dst.parent().unwrap())
            .args(["merge", "--source"])
            .arg(&self.src);
        cmd
    }
}

#[tokio::test]
async fn all_tables_existing_rows_and_progress() {
    let mut f = Fixture::new().await;
    let report = f.dry_then_real().await;
    assert_eq!(report.account_ids, [(1, 2), (2, 3)].into());
    assert_eq!(report.rows.len(), 18);
    assert_eq!(
        report.rows.values().copied().collect::<Vec<_>>(),
        [2, 4, 0, 2, 1, 2, 1, 1, 1, 2, 1, 1, 1, 1, 1, 1, 2, 4]
    );
    assert!(report.media.is_none());
    assert_eq!(
        f.text("SELECT first_name FROM users WHERE id=11").await,
        "target"
    );
    assert_eq!(
        f.text("SELECT ref FROM chats WHERE account_id=2").await,
        "ref-one"
    );
    assert_eq!(
        f.text("SELECT text FROM message_versions WHERE id=1").await,
        "original"
    );
    assert_eq!(
        f.text("SELECT text FROM message_versions WHERE id=2 AND account_id=2")
            .await,
        "earlier"
    );
    assert_eq!(
        f.number("SELECT copied_from_id FROM media_transcripts WHERE account_id=3")
            .await,
        43
    );
    assert_eq!(
        f.number(
            "SELECT count(*) FROM media_transcripts WHERE id=43 AND diarize=1 AND confidence=0.875"
        )
        .await,
        1
    );
    assert_eq!(
        f.number("SELECT full_sync_cursor FROM sync_status WHERE account_id=2")
            .await,
        27
    );
    assert_eq!(
        f.text("SELECT full_sync_completed_at FROM sync_status")
            .await,
        "2026-02-03 04:05:06.123456"
    );
    assert_eq!(
        f.text("SELECT value FROM metadata WHERE key='followed_migrations'")
            .await,
        "[9]"
    );
    assert_eq!(
        f.text("SELECT value FROM metadata WHERE key='import_progress_account_3'")
            .await,
        "cursor"
    );
    assert_eq!(
        f.text("SELECT value FROM metadata WHERE key='message_failures_-7_account_2'")
            .await,
        "{}"
    );
    assert_eq!(
        f.text("SELECT value FROM metadata WHERE key='owner_id'")
            .await,
        "keep"
    );
    assert_eq!(
        f.number("SELECT count(*) FROM metadata WHERE key LIKE 'listener%'")
            .await,
        0
    );
    assert_eq!(f.number("SELECT count(*) FROM viewer_accounts").await, 0);
    assert_eq!(f.number("SELECT count(*) FROM app_settings").await, 0);
    assert_eq!(
        f.text("SELECT file_path FROM media_versions").await,
        "-7/earlier"
    );
    f.refused("same Telegram account").await;
}

#[tokio::test]
async fn numeric_label_wins_and_excluded_account_data_stays_out() {
    let mut f = Fixture::new().await;
    exec(&f.src, "UPDATE accounts SET label='1' WHERE id=2").await;
    exec(&f.dst, "UPDATE media_transcripts SET account_id=8").await;
    f.options.account = Some("1".into());
    write(f.media.join("-7/photo"), b"excluded");
    write(f.media.join("avatars/users/11.jpg"), b"excluded");
    write(f.media.join("14/voice"), b"voice");
    let report = f.dry_then_real().await;
    assert_eq!(report.account_ids, [(2, 9)].into());
    assert_eq!(report.rows["users"], 3);
    assert_eq!(report.rows["metadata"], 2);
    assert_eq!(report.transcript_links_dropped, 1);
    assert_eq!(
        f.number(
            "SELECT count(*) FROM media_transcripts WHERE account_id=9 AND copied_from_id IS NULL"
        )
        .await,
        1
    );
    assert_eq!(f.number("SELECT count(*) FROM users WHERE id=15").await, 0);
    assert!(!f.options.target_media.join("-7").exists());
    assert!(!f.options.target_media.join("avatars").exists());
    assert!(f.options.target_media.join("14/voice").is_file());
}

#[tokio::test]
async fn a_transcript_link_to_a_later_row_survives() {
    let mut f = Fixture::new().await;
    exec(
        &f.src,
        "UPDATE media_transcripts SET copied_from_id=9 WHERE id=7;
        UPDATE media_transcripts SET copied_from_id=NULL WHERE id=9",
    )
    .await;
    let report = f.dry_then_real().await;
    assert_eq!(report.transcript_links_dropped, 0);
    assert_eq!(
        f.number(
            "SELECT count(*) FROM media_transcripts a JOIN media_transcripts b ON a.copied_from_id=b.id
            WHERE a.account_id=2 AND a.media_id='photo' AND b.account_id=3 AND b.media_id='voice'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn account_and_metadata_conflicts_precede_writes() {
    let mut f = Fixture::new().await;
    f.options.account = Some("absent".into());
    f.refused("no account matching").await;
    exec(&f.src, "UPDATE accounts SET label='absent'").await;
    f.refused("more than one").await;
    f.options.account = None;
    exec(&f.dst, "UPDATE accounts SET telegram_user_id=NULL").await;
    f.refused("target has an account that has never logged in")
        .await;
    exec(&f.dst, "UPDATE accounts SET telegram_user_id=102").await;
    f.refused("source account 2 is the same").await;
    exec(
        &f.src,
        "UPDATE accounts SET telegram_user_id=NULL WHERE id=2",
    )
    .await;
    f.refused("source account 2 has never").await;
    f.options.account = Some("1".into());
    exec(&f.dst, "UPDATE chats SET ref='ref-one'").await;
    f.refused("1 chat ref").await;
    exec(
        &f.dst,
        "DELETE FROM chats; INSERT INTO metadata VALUES('followed_migrations_account_2','keep')",
    )
    .await;
    // The leftover key reserves id 2 instead of blocking the merge.
    f.options.dry_run = true;
    assert_eq!(f.run().await.account_ids, [(1, 3)].into());
    f.options.dry_run = false;
    f.options.account = None;
    exec(&f.src, "DELETE FROM accounts").await;
    f.refused("no accounts").await;
}

#[tokio::test]
async fn ids_named_by_target_metadata_and_grants_stay_reserved() {
    let mut f = Fixture::new().await;
    exec(
        &f.dst,
        "INSERT INTO metadata VALUES('followed_migrations_account_4','[5]'),('owner_id_account_90','x')",
    )
    .await;
    f.options.dry_run = true;
    assert_eq!(f.run().await.account_ids, [(1, 5), (2, 6)].into());
    exec(
        &f.dst,
        "INSERT INTO viewer_accounts VALUES(1,NULL),(2,'not json');
        INSERT INTO viewer_sessions VALUES('s','[2,7]');
        INSERT INTO viewer_tokens VALUES(1,'[3]');
        INSERT INTO push_subscriptions VALUES(1,'[8]')",
    )
    .await;
    let report = f.dry_then_real().await;
    assert_eq!(report.account_ids, [(1, 9), (2, 10)].into());
    assert_eq!(
        f.text("SELECT allowed_accounts FROM viewer_sessions").await,
        "[2,7]"
    );
}

#[tokio::test]
async fn duplicate_source_owners_are_checked_after_selection() {
    let mut f = Fixture::new().await;
    exec(&f.src, "UPDATE accounts SET telegram_user_id=101").await;
    f.options.dry_run = true;
    f.refused("multiple selected source accounts").await;
    f.options.dry_run = false;
    f.refused("multiple selected source accounts").await;
    f.options.account = Some("second".into());
    assert_eq!(f.dry_then_real().await.account_ids, [(2, 2)].into());
}

#[tokio::test]
async fn metadata_aliases_conflict_before_copying() {
    let mut f = Fixture::new().await;
    exec(
        &f.src,
        "INSERT INTO metadata VALUES('followed_migrations_account_1','other')",
    )
    .await;
    for dry in [true, false] {
        f.options.dry_run = dry;
        f.refused("multiple source metadata keys").await;
    }
    f.options.account = Some("second".into());
    assert_eq!(f.dry_then_real().await.rows["metadata"], 2);
}

#[cfg(unix)]
#[tokio::test]
async fn a_hard_link_to_the_source_is_not_a_second_database() {
    let mut f = Fixture::new().await;
    let alias = f.dst.with_extension("alias");
    fs::hard_link(&f.src, &alias).unwrap();
    f.options.target_url = alias.to_string_lossy().into_owned();
    let before = fs::read(&f.src).unwrap();
    f.refused("same database").await;
    assert_eq!(fs::read(&alias).unwrap(), before);
}

#[tokio::test]
async fn revision_backup_and_location_checks() {
    let mut f = Fixture::new().await;
    exec(
        &f.dst,
        "UPDATE metadata SET value='1' WHERE key='backup_in_progress'",
    )
    .await;
    f.refused("a backup is running").await;
    exec(&f.src, "UPDATE alembic_version SET version_num='032'").await;
    f.refused("source is at 032").await;
    exec(&f.src, "INSERT INTO alembic_version VALUES('044')").await;
    f.refused("source is at none").await;
    exec(&f.dst, "DROP TABLE alembic_version").await;
    f.refused("target at none").await;
    f.options.source_media = Some(f.media.clone());
    f.refused("--source-media folder does not exist").await;
    f.options.source_media = None;
    f.options.source = f.options.target_url.clone();
    f.refused("same database").await;
    f.options.source = f.media.to_string_lossy().into();
    f.refused("source database file does not exist").await;
    assert!(!f.media.exists());
    f.options.source = "postgresql+asyncpg://a@localhost/archive".into();
    f.options.target_url = "postgres://b@localhost:5432/archive".into();
    f.refused("same database").await;
    f.options.source = "mysql://localhost/archive".into();
    f.refused("only SQLite and PostgreSQL").await;
}

#[tokio::test]
async fn an_old_target_is_refused_and_keeps_its_revision() {
    // Nothing migrates a merge target first: merge refuses it before any
    // write, and the operator runs `migrate`.
    let f = Fixture::new().await;
    exec(&f.dst, "UPDATE alembic_version SET version_num='032'").await;
    let accounts = f.number("SELECT count(*) FROM accounts").await;
    f.refused("target at 032. Upgrade both installs and run migrations first")
        .await;
    assert_eq!(
        f.number("SELECT count(*) FROM alembic_version WHERE version_num='032'")
            .await,
        1
    );
    assert_eq!(f.number("SELECT count(*) FROM accounts").await, accounts);
}

#[tokio::test]
async fn failed_insert_and_failed_recount_roll_back() {
    let f = Fixture::new().await;
    write(f.media.join("-7/photo"), b"photo");
    exec(&f.dst,"CREATE TRIGGER reject BEFORE INSERT ON reactions BEGIN SELECT RAISE(ABORT,'private detail'); END").await;
    f.refused("rejected a reactions row").await;
    exec(&f.dst,"DROP TRIGGER reject; CREATE TRIGGER lose BEFORE INSERT ON reactions BEGIN SELECT RAISE(IGNORE); END").await;
    f.refused("do not match the source for: reactions").await;
    exec(&f.dst,"DROP TRIGGER lose; CREATE TRIGGER ignore_user BEFORE INSERT ON users BEGIN SELECT RAISE(IGNORE); END").await;
    f.refused("do not match the source for: users").await;
    assert!(!f.options.target_media.exists());
    assert_eq!(f.number("SELECT count(*) FROM accounts").await, 1);
}

#[tokio::test]
async fn placeholders_cover_composite_keys_and_target_only_users() {
    let mut f = Fixture::new().await;
    exec(
        &f.src,
        "INSERT INTO reactions VALUES(2,1,99,-7,17,'y'),(3,1,99,-7,18,'z');
        INSERT INTO media VALUES(1,'orphan',33,-1000000000001,NULL,NULL,NULL,0);
        INSERT INTO chat_folder_members VALUES(2,3,-7)",
    )
    .await;
    exec(&f.dst, "INSERT INTO users(id) VALUES(18)").await;
    assert!(
        merge_archives(&MergeOptions {
            dry_run: true,
            source: f.options.source.clone(),
            target_url: f.options.target_url.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .placeholders
        .is_empty()
    );
    f.options.add_missing_parents = true;
    let r = f.dry_then_real().await;
    assert_eq!(
        r.placeholders,
        [
            ("chats", 2),
            ("chat_folders", 1),
            ("users", 1),
            ("messages", 2)
        ]
        .into()
    );
    assert_eq!(r.rows["messages"], 2);
    assert_eq!(
        f.number("SELECT count(*) FROM pragma_foreign_key_check")
            .await,
        0
    );
    assert_eq!(
        f.text("SELECT type FROM chats WHERE id=-1000000000001")
            .await,
        "supergroup"
    );
    assert_eq!(
        f.number("SELECT length(ref) FROM chats WHERE id=-1000000000001")
            .await,
        22
    );
    assert_eq!(
        f.text("SELECT date FROM messages WHERE id=99").await,
        "1970-01-01 00:00:00.000000"
    );
}

#[tokio::test]
async fn reads_live_wal_and_streams_multiple_batches() {
    let f = Fixture::new().await;
    let mut writer = connect(&f.src).await;
    sqlx::raw_sql("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        INSERT INTO metadata VALUES('import_progress','pending');
        INSERT INTO metadata VALUES('import_progress_v10','pending copies');
        WITH RECURSIVE seq(i) AS (SELECT 2 UNION ALL SELECT i+1 FROM seq WHERE i<1010)
        INSERT INTO messages(account_id,chat_id,id,date,text) SELECT 1,-7,i,'2026-01-01','bulk' FROM seq;")
        .execute(&mut writer).await.unwrap();
    assert!(f.src.with_extension("db-wal").metadata().unwrap().len() > 0);
    assert_eq!(f.run().await.rows["messages"], 1011);
    assert_eq!(
        f.text("SELECT value FROM metadata WHERE key='import_progress_account_2'")
            .await,
        "pending"
    );
    // A pending 10.x checkpoint moves with its account, like 9.x's.
    assert_eq!(
        f.text("SELECT value FROM metadata WHERE key='import_progress_v10_account_2'")
            .await,
        "pending copies"
    );
    writer.close().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn shared_blob_reuse_deduplication_and_avatars() {
    use std::os::unix::fs::symlink;
    let mut f = Fixture::new().await;
    let dst = f.options.target_media.clone();
    let digest = format!("{:x}", Sha256::digest(b"photo"));
    let existing = dst.join("_shared").join(&digest[..2]).join("existing");
    write(existing.clone(), b"photo");
    let mut db = connect(&f.dst).await;
    sqlx::query("INSERT INTO media VALUES (1,'photo',1,-7,NULL,'existing',$1,1)")
        .bind(digest)
        .execute(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    for (name, blob, bytes) in [
        ("-7/photo", "pic", b"photo"),
        ("14/voice", "a", b"voice"),
        ("14/copy", "b", b"voice"),
    ] {
        write(f.media.join("_shared").join(blob), bytes);
        let path = f.media.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(format!("../_shared/{blob}"), path).unwrap();
    }
    exec(
        &f.src,
        "INSERT INTO media VALUES(2,'copy',1,14,'14/copy','copy',NULL,1)",
    )
    .await;
    write(f.media.join("-7/earlier"), b"old");
    write(f.media.join("avatars/chats/-7_22.jpg"), b"chat");
    write(f.media.join("avatars/users/11.jpg"), b"excluded");
    write(f.media.join("avatars/users/12.jpg"), b"same");
    write(f.media.join("avatars/users/99.jpg"), b"unrelated");
    write(dst.join("avatars/users/11.jpg"), b"keep");
    write(dst.join("avatars/users/12.jpg"), b"same");
    let m = f.dry_then_real().await.media.unwrap();
    assert_eq!((m.files, m.blobs, m.links, m.bytes), (1, 1, 3, 12));
    assert_eq!((m.avatars, m.avatars_present, m.avatars_kept), (1, 1, 1));
    assert_eq!(fs::read(dst.join("avatars/users/11.jpg")).unwrap(), b"keep");
    assert!(!dst.join("avatars/users/99.jpg").exists());
    assert_eq!(
        dst.join("-7/photo").canonicalize().unwrap(),
        existing.canonicalize().unwrap()
    );
    assert_eq!(
        dst.join("14/voice").canonicalize().unwrap(),
        dst.join("14/copy").canonicalize().unwrap()
    );
    assert!(fs::read_link(dst.join("14/voice")).unwrap().is_relative());
    assert_eq!(fs::read(dst.join("-7/earlier")).unwrap(), b"old");
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_through_an_aliased_chat_folder_reaches_its_blob() {
    use std::os::unix::fs::symlink;
    let mut f = Fixture::new().await;
    let dst = f.options.target_media.clone();
    fs::create_dir_all(dst.join("nested/real")).unwrap();
    symlink("nested/real", dst.join("-7")).unwrap();
    write(f.media.join("_shared/pic"), b"photo");
    fs::create_dir_all(f.media.join("-7")).unwrap();
    symlink("../_shared/pic", f.media.join("-7/photo")).unwrap();
    let m = f.dry_then_real().await.media.unwrap();
    assert_eq!((m.blobs, m.links), (1, 1));
    assert_eq!(fs::read(dst.join("-7/photo")).unwrap(), b"photo");
    assert_eq!(
        fs::read_link(dst.join("nested/real/photo")).unwrap(),
        Path::new("../../_shared/pic")
    );
}

#[tokio::test]
async fn plain_file_conflict_and_unusable_paths() {
    let mut f = Fixture::new().await;
    let dst = f.options.target_media.clone();
    write(f.media.join("-7/photo"), b"new");
    write(dst.join("-7/photo"), b"old");
    f.refused("same name as a different source file").await;
    assert_eq!(fs::read(dst.join("-7/photo")).unwrap(), b"old");
    write(dst.join("-7/photo"), b"new");
    exec(
        &f.src,
        "UPDATE media SET file_path='../outside' WHERE account_id=2;
        INSERT INTO media VALUES(1,'waiting',1,-7,'missing',NULL,NULL,0)",
    )
    .await;
    let m = f.dry_then_real().await.media.unwrap();
    assert_eq!((m.files, m.present, m.missing), (0, 1, 2));
    assert_eq!(
        f.text("SELECT file_path FROM media WHERE account_id=3")
            .await,
        "../outside"
    );
}

#[tokio::test]
async fn a_missing_source_file_never_adopts_another_target_file() {
    let mut f = Fixture::new().await;
    let dst = f.options.target_media.clone();
    // Account 1's photo is missing in the source; the target holds another
    // account's file at that path. Account 2's voice has no source file either,
    // but the target file there has the stored hash.
    write(f.media.join("other"), b"unrelated");
    write(dst.join("-7/photo"), b"another account");
    write(dst.join("14/voice"), b"voice");
    write(dst.join("-7/5123456789012345678.jpg"), b"telegram file");
    let mut db = connect(&f.src).await;
    sqlx::query("UPDATE media SET content_hash=$1 WHERE id='voice'")
        .bind(format!("{:x}", Sha256::digest(b"voice")))
        .execute(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    exec(
        &f.src,
        "UPDATE media_versions SET file_path='-7/5123456789012345678.jpg'",
    )
    .await;
    let report = f.dry_then_real().await;
    assert_eq!(report.media_pending, 1);
    assert!(format_report(&report).iter().any(|l| {
        l.ends_with("queued for download (another file holds their path in the target): 1")
    }));
    assert_eq!(
        f.number(
            "SELECT count(*) FROM media WHERE id='photo' AND file_path IS NULL AND downloaded=0"
        )
        .await,
        1
    );
    assert_eq!(
        f.text("SELECT file_path FROM media WHERE id='voice'").await,
        "14/voice"
    );
    assert_eq!(
        f.text("SELECT file_path FROM media_versions WHERE account_id=2")
            .await,
        "-7/5123456789012345678.jpg"
    );
    assert_eq!(fs::read(dst.join("-7/photo")).unwrap(), b"another account");
    // Without a source media folder every file is missing; the rule still holds.
    let mut f = Fixture::new().await;
    write(f.options.target_media.join("-7/photo"), b"another account");
    f.options.source_media = None;
    assert_eq!(f.dry_then_real().await.media_pending, 1);
}

#[tokio::test]
async fn a_numeric_name_proves_identity_only_as_a_file_id_without_a_hash() {
    let mut f = Fixture::new().await;
    let dst = f.options.target_media.clone();
    for (name, bytes) in [
        ("5123456789012345678.jpg", b"stale".as_slice()),
        ("5123456789012345679.jpg", b"same"),
        ("1704067200000.jpg", b"timestamp"),
        ("-5123456789012345678_clip.mp4", b"signed id"),
    ] {
        write(dst.join("-7").join(name), bytes);
    }
    let mut db = connect(&f.src).await;
    // A file-id name with a stored hash: the hash decides, both ways.
    for (id, name, bytes) in [
        (2, "5123456789012345678.jpg", b"fresh".as_slice()),
        (3, "5123456789012345679.jpg", b"same"),
    ] {
        sqlx::query("INSERT INTO media_versions VALUES($1,1,1,-7,$2,$3,1)")
            .bind(id)
            .bind(format!("-7/{name}"))
            .bind(format!("{:x}", Sha256::digest(bytes)))
            .execute(&mut db)
            .await
            .unwrap();
    }
    db.close().await.unwrap();
    // Without a hash, a 13-digit timestamp is no Telegram file id; a signed
    // 19-digit id is.
    exec(
        &f.src,
        "INSERT INTO media_versions VALUES(4,1,1,-7,'-7/1704067200000.jpg',NULL,1),
        (5,1,1,-7,'-7/-5123456789012345678_clip.mp4',NULL,1)",
    )
    .await;
    assert_eq!(f.dry_then_real().await.media_pending, 2);
    assert_eq!(
        f.text(
            "SELECT group_concat(file_path,' ') FROM (SELECT file_path FROM media_versions
            WHERE account_id=2 AND downloaded=1 ORDER BY file_path)"
        )
        .await,
        "-7/-5123456789012345678_clip.mp4 -7/5123456789012345679.jpg -7/earlier"
    );
    assert_eq!(
        f.number(
            "SELECT count(*) FROM media_versions
            WHERE account_id=2 AND file_path IS NULL AND downloaded=0"
        )
        .await,
        2
    );
    assert_eq!(
        fs::read(dst.join("-7/5123456789012345678.jpg")).unwrap(),
        b"stale"
    );
}

#[tokio::test]
async fn a_requeued_media_row_gets_fresh_download_attempts() {
    let mut f = Fixture::new().await;
    for path in [&f.src, &f.dst] {
        exec(
            path,
            "ALTER TABLE media ADD COLUMN download_attempts INTEGER;
            ALTER TABLE media ADD COLUMN download_date DATETIME",
        )
        .await;
    }
    exec(
        &f.src,
        "UPDATE media SET download_attempts=5,download_date='2026-01-01'",
    )
    .await;
    write(f.options.target_media.join("-7/photo"), b"another account");
    assert_eq!(f.dry_then_real().await.media_pending, 1);
    assert_eq!(
        f.number(
            "SELECT count(*) FROM media WHERE id='photo' AND file_path IS NULL
            AND downloaded=0 AND download_attempts=0 AND download_date IS NULL"
        )
        .await,
        1
    );
    // A row that keeps its file keeps its history.
    assert_eq!(
        f.number("SELECT download_attempts FROM media WHERE id='voice'")
            .await,
        5
    );
}

#[tokio::test]
async fn retry_does_not_reuse_old_bytes_when_the_source_hash_is_stale() {
    let mut f = Fixture::new().await;
    let copied = f.options.target_media.join("-7/photo");
    write(copied.clone(), b"old");
    write(f.media.join("-7/photo"), b"new");
    let mut db = connect(&f.src).await;
    sqlx::query("UPDATE media SET content_hash=$1 WHERE id='photo'")
        .bind(format!("{:x}", Sha256::digest(b"old")))
        .execute(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    for dry in [true, false] {
        f.options.dry_run = dry;
        f.refused("no longer matches its stored hash").await;
    }
    assert_eq!(fs::read(copied).unwrap(), b"old");
    assert_eq!(fs::read(f.media.join("-7/photo")).unwrap(), b"new");
}

#[cfg(unix)]
#[tokio::test]
async fn different_source_blobs_cannot_share_a_stale_digest() {
    let mut f = Fixture::new().await;
    for (chat, name) in [("-7", "photo"), ("14", "voice")] {
        write(f.media.join("_shared").join(name), name.as_bytes());
        fs::create_dir_all(f.media.join(chat)).unwrap();
        std::os::unix::fs::symlink(format!("../_shared/{name}"), f.media.join(chat).join(name))
            .unwrap();
    }
    let mut db = connect(&f.src).await;
    sqlx::query("UPDATE media SET content_hash=$1")
        .bind(format!("{:x}", Sha256::digest(b"voice")))
        .execute(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
    for dry in [true, false] {
        f.options.dry_run = dry;
        f.refused("inconsistent content").await;
    }
    assert!(!f.options.target_media.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn broken_target_link_is_never_replaced() {
    let f = Fixture::new().await;
    write(f.media.join("-7/photo"), b"new");
    let file = f.options.target_media.join("-7/photo");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("gone", &file).unwrap();
    f.refused("same name as a different source file").await;
    assert_eq!(fs::read_link(file).unwrap(), Path::new("gone"));
}

#[tokio::test]
async fn custom_emoji_preserve_target_and_queue_missing_downloads() {
    let mut f = Fixture::new().await;
    exec(
        &f.src,
        "INSERT INTO custom_emoji VALUES
        (1,'1.webp','first',1,1,'2026-01-01'),(2,'2.tgs','missing',1,5,'2026-01-02'),
        (3,'3.webm','other',1,0,NULL),(4,'4.webp','empty',1,1,NULL),(5,'5.webp','link',1,1,NULL)",
    )
    .await;
    exec(
        &f.dst,
        "INSERT INTO custom_emoji VALUES(3,NULL,'keep',0,0,NULL)",
    )
    .await;
    write(f.media.join("_emoji/1.webp"), b"picture");
    write(f.media.join("_emoji/3.webm"), b"other");
    write(f.media.join("_emoji/4.webp"), b"");
    write(f.media.join("_emoji/notes.txt"), b"ignored");
    #[cfg(unix)]
    std::os::unix::fs::symlink("1.webp", f.media.join("_emoji/5.webp")).unwrap();
    write(f.options.target_media.join("_emoji/3.webm"), b"keep");
    let report = f.dry_then_real().await;
    assert_eq!(report.rows["custom_emoji"], 4);
    let m = report.media.unwrap();
    assert_eq!((m.emoji, m.emoji_present, m.bytes), (1, 1, 7));
    assert_eq!(f.number("SELECT count(*) FROM custom_emoji WHERE downloaded=0 AND attempts=0 AND download_date IS NULL").await,4);
    assert_eq!(
        f.text("SELECT alt FROM custom_emoji WHERE document_id=3")
            .await,
        "keep"
    );
    assert_eq!(
        fs::read(f.options.target_media.join("_emoji/3.webm")).unwrap(),
        b"keep"
    );
}

#[tokio::test]
async fn cli_prints_only_counts_and_safe_failures() {
    let f = Fixture::new().await;
    let out = f
        .cli()
        .args(["--account", "second", "--dry-run", "--add-missing-parents"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with(
        "[DRY RUN] Merge plan, nothing written:\n  Source account 2 -> target account 2"
    ));
    assert!(text.contains("    messages: 1"));
    assert!(!text.contains("second"));
    assert_eq!(f.number("SELECT count(*) FROM accounts").await, 1);
    let out = f
        .cli()
        .args(["--account", "sensitive-label"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        "Merge refused: the source archive has no account matching --account\n"
    );
    exec(&f.src, "DROP TABLE chats").await;
    let out = f.cli().output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        "Merge failed: DatabaseError. Nothing was committed to the target database.\n"
    );
}

#[tokio::test]
async fn cli_reads_the_install_dotenv_and_exported_values_win() {
    let f = Fixture::new().await;
    // An install whose module folder sits beside the binary, so the lookup
    // stops at this synthetic .env before it can reach the checkout's own.
    // Under target/, on the binary's file system, so a hard link works.
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let module = root.path().join("telegram_archive");
    fs::create_dir(&module).unwrap();
    fs::write(module.join("config.py"), "").unwrap();
    fs::write(
        module.join(".env"),
        format!("BACKUP_PATH={}\n", f.dst.parent().unwrap().display()),
    )
    .unwrap();
    let exe = root.path().join("ta-merge");
    // Link, never copy: a copy holds a write descriptor that a concurrent
    // test's fork can inherit until its exec, and Linux refuses to run a file
    // open for writing (ETXTBSY). A link never opens the binary for writing.
    fs::hard_link(env!("CARGO_BIN_EXE_ta-merge"), &exe).unwrap();
    let run = |database: Option<PathBuf>| {
        let mut cmd = Command::new(&exe);
        cmd.env_clear()
            .current_dir(root.path())
            .args(["merge", "--dry-run", "--source"])
            .arg(&f.src);
        if let Some(path) = database {
            cmd.env("DATABASE_PATH", path);
        }
        cmd.output().unwrap()
    };
    let out = run(None);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("-> target account 2")
    );
    let out = run(Some(root.path().join("absent.db")));
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        "Merge refused: the target database file does not exist\n"
    );
}

#[test]
fn paths_and_metadata_follow_the_allowlist() {
    for path in [
        "",
        "../a",
        "/other/a",
        "x/../b",
        "C:\\outside",
        "/data/media/",
    ] {
        assert_eq!(media_relative_path(path), None);
    }
    assert_eq!(
        media_relative_path("C:\\data\\media\\x\\a").as_deref(),
        Some("x/a")
    );
    assert_eq!(
        media_relative_path("/a/media/b/media/c").as_deref(),
        Some("c")
    );
    let map = [(1, 4), (2, 1)].into();
    assert_eq!(
        remap_metadata_key("reaction_resweep_cycle_done_account_2", &map).as_deref(),
        Some("reaction_resweep_cycle_done")
    );
    assert_eq!(
        remap_metadata_key("whitelist_unresolved_ids", &map).as_deref(),
        Some("whitelist_unresolved_ids_account_4")
    );
    assert_eq!(
        remap_metadata_key("import_progress_v10_account_2", &map).as_deref(),
        Some("import_progress_v10")
    );
    for key in [
        "listener_active_since",
        "message_failures_-",
        "import_progress_account_3",
        "cached_stats",
        // The viewer's clean-stop record belongs to its own archive.
        "viewer_clean_stop",
    ] {
        assert_eq!(remap_metadata_key(key, &map), None);
    }
}

#[tokio::test]
async fn file_copy_failure_rolls_back_rows_and_retry_reuses_new_files() {
    let f = Fixture::new().await;
    write(f.media.join("-7/photo"), b"photo");
    write(f.media.join("14/voice"), b"voice");
    let obstacle = f.options.target_media.join("14");
    write(obstacle.clone(), b"existing");
    f.refused("IOError").await;
    assert_eq!(fs::read(&obstacle).unwrap(), b"existing");
    assert_eq!(
        fs::read(f.options.target_media.join("-7/photo")).unwrap(),
        b"photo"
    );
    fs::remove_file(obstacle).unwrap();
    let m = f.run().await.media.unwrap();
    assert_eq!((m.files, m.present), (1, 1));
}
