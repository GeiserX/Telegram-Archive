// SPDX-License-Identifier: GPL-3.0-or-later
//! One table of people for the tests of every writer of `users`: backup,
//! gap-fill, live listener and import. Synthetic rows only. PostgreSQL runs on
//! a private socket-only cluster, never on a connection URL.
#![allow(dead_code)]
use ta_db::Database;

/// First name, last name, username and phone.
pub type Person = [Option<&'static str>; 4];

pub struct Case {
    pub name: &'static str,
    pub stored: Option<Person>,
    pub sent: Person,
    pub min: bool,
    pub deleted: bool,
    pub kept: Person,
}

const PHONE: Option<&str> = Some("+10000000000");
const FULL: Person = [Some("First"), Some("Last"), Some("handle"), PHONE];
const NOBODY: Person = [None; 4];

pub const CASES: [Case; 7] = [
    Case {
        name: "a partial user empties and replaces nothing",
        stored: Some(FULL),
        sent: [Some("Short"), None, None, None],
        min: true,
        deleted: false,
        kept: FULL,
    },
    Case {
        name: "a partial user fills an empty field",
        stored: Some([Some("First"), None, Some(""), None]),
        sent: [Some("Short"), None, Some("handle"), None],
        min: true,
        deleted: false,
        kept: [Some("First"), None, Some("handle"), None],
    },
    Case {
        name: "a partial user adds a missing row",
        stored: None,
        sent: [Some("Short"), None, None, None],
        min: true,
        deleted: false,
        kept: [Some("Short"), None, None, None],
    },
    Case {
        name: "a full user clears a removed username",
        stored: Some(FULL),
        sent: [Some("New"), Some("Last"), None, PHONE],
        min: false,
        deleted: false,
        kept: [Some("New"), Some("Last"), None, PHONE],
    },
    Case {
        name: "a full user without any name keeps the last one",
        stored: Some(FULL),
        sent: NOBODY,
        min: false,
        deleted: false,
        kept: FULL,
    },
    Case {
        name: "a deleted account keeps its identity",
        stored: Some(FULL),
        sent: NOBODY,
        min: false,
        deleted: true,
        kept: FULL,
    },
    Case {
        name: "a partial deleted account keeps its identity",
        stored: Some(FULL),
        sent: NOBODY,
        min: true,
        deleted: true,
        kept: FULL,
    },
];

pub async fn run(db: &Database, sql: String) {
    let sql = sqlx::AssertSqlSafe(sql);
    match db {
        Database::Sqlite(p) => sqlx::raw_sql(sql).execute(p).await.map(|_| ()),
        Database::Postgres(p) => sqlx::raw_sql(sql).execute(p).await.map(|_| ()),
    }
    .unwrap();
}

/// Leave exactly this person, with an old clock, and their private chat.
pub async fn seed(db: &Database, id: i64, stored: Option<Person>) {
    for table in ["media", "messages", "sync_status", "chats", "users"] {
        run(db, format!("DELETE FROM {table}")).await;
    }
    let Some(person) = stored else { return };
    let fields = person.map(|f| f.map_or("NULL".into(), |f| format!("'{f}'")));
    let fields = fields.join(",");
    run(
        db,
        format!(
            "INSERT INTO users(id,first_name,last_name,username,phone,is_bot,updated_at)
             VALUES({id},{fields},0,'2001-01-01 00:00:00');
             INSERT INTO chats(account_id,id,ref,type,last_synced_message_id,
             first_name,last_name,username,phone) VALUES(1,{id},'r','private',0,{fields})"
        ),
    )
    .await;
}

/// The names in `table` ("users" or "chats"), and whether the row says deleted.
pub async fn read(db: &Database, table: &str, id: i64) -> ([Option<String>; 4], bool) {
    let sql = sqlx::AssertSqlSafe(format!(
        "SELECT first_name,last_name,username,phone,
         CASE WHEN account_deleted_at IS NULL THEN 0 ELSE 1 END FROM {table} WHERE id={id}"
    ));
    type Field = Option<String>;
    let row: (Field, Field, Field, Field, i32) = match db {
        Database::Sqlite(p) => sqlx::query_as(sql).fetch_one(p).await,
        Database::Postgres(p) => sqlx::query_as(sql).fetch_one(p).await,
    }
    .unwrap();
    ([row.0, row.1, row.2, row.3], row.4 == 1)
}

/// The writer saw the person, so the row is as `case` says and its clock moved.
pub async fn check(db: &Database, id: i64, case: &Case, tables: &[&str], wrong: &mut Vec<String>) {
    let kept = (case.kept.map(|f| f.map(str::to_owned)), case.deleted);
    for table in tables {
        let row = read(db, table, id).await;
        if row != kept {
            wrong.push(format!("{} ({table}): {row:?}", case.name));
        }
    }
    let sql = "SELECT count(*) FROM users WHERE updated_at='2001-01-01 00:00:00'";
    let old: i64 = match db {
        Database::Sqlite(p) => sqlx::query_scalar(sql).fetch_one(p).await,
        Database::Postgres(p) => sqlx::query_scalar(sql).fetch_one(p).await,
    }
    .unwrap();
    assert_eq!(old, 0, "{}: updated_at", case.name);
}

pub async fn sqlite() -> Database {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    db
}

#[cfg(unix)]
pub struct Cluster(tempfile::TempDir);

#[cfg(unix)]
impl Cluster {
    fn tool(&self, name: &str, args: &[&str]) {
        let done = std::process::Command::new(name)
            .env("LC_ALL", "C")
            .arg("-D")
            .arg(self.0.path().join("data"))
            .args(args)
            .stdout(std::process::Stdio::null())
            .status();
        assert!(done.unwrap().success(), "{name}");
    }
}

#[cfg(unix)]
impl Drop for Cluster {
    fn drop(&mut self) {
        self.tool("pg_ctl", &["-m", "immediate", "-w", "stop"]);
    }
}

#[cfg(unix)]
pub async fn postgres() -> (Cluster, Database) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().canonicalize().unwrap().display().to_string();
    let cluster = Cluster(dir);
    cluster.tool(
        "initdb",
        &[
            "--no-locale",
            "-E",
            "UTF8",
            "-U",
            "synthetic",
            "-A",
            "trust",
        ],
    );
    let options = format!("-c listen_addresses='' -k '{socket}'");
    let log = format!("{socket}/server.log");
    cluster.tool("pg_ctl", &["-l", &log, "-o", &options, "-w", "start"]);
    let url = format!("postgresql://synthetic@localhost/postgres?host={socket}&sslmode=disable");
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    (cluster, db)
}
