// SPDX-License-Identifier: GPL-3.0-or-later
//! One table of people for the tests of every writer of `users`: backup,
//! gap-fill, live listener and import. Synthetic rows only. PostgreSQL runs on
//! a private socket-only cluster, never on a connection URL.
#![allow(dead_code)]
use ta_db::Database;

/// First name, last name, username and phone.
pub type Person = [Option<&'static str>; 4];

#[derive(Clone, Copy)]
pub struct Case {
    pub name: &'static str,
    pub stored: Option<Person>,
    /// The stored row already says since 2001 that the account is deleted.
    pub gone: bool,
    pub sent: Person,
    pub min: bool,
    pub deleted: bool,
    pub kept: Person,
}

const PHONE: Option<&str> = Some("+10000000000");
const OTHER: Person = [
    Some("Short"),
    Some("Other"),
    Some("other"),
    Some("+10000000009"),
];
const FULL: Person = [Some("First"), Some("Last"), Some("handle"), PHONE];
const NOBODY: Person = [None; 4];
const NO_FIRST: Person = [None, Some("Last"), Some("handle"), PHONE];
/// Another phone and no name, and what 9.15.1 keeps of FULL after it.
const ONLY_PHONE: Person = [None, None, None, OTHER[3]];
const NEW_PHONE: Person = [FULL[0], FULL[1], FULL[2], OTHER[3]];
/// Not empty, but blank for the importer and for 9.15.1.
const SPACE: Option<&str> = Some("\u{a0}");
/// A full object without any name, for a row that has everything.
const UNNAMED: Case = Case {
    name: "a full user without any name keeps the last one",
    stored: Some(FULL),
    gone: false,
    sent: NOBODY,
    min: false,
    deleted: false,
    kept: FULL,
};
const PARTIAL: Case = Case {
    min: true,
    ..UNNAMED
};
const DELETED: Case = Case {
    deleted: true,
    ..UNNAMED
};

pub const CASES: [Case; 19] = [
    UNNAMED,
    Case {
        name: "a full user clears a removed username",
        sent: [Some("New"), Some("Last"), None, PHONE],
        kept: [Some("New"), Some("Last"), None, PHONE],
        ..UNNAMED
    },
    // 9.15.1 itself gave the next three results, on both databases (#1041).
    Case {
        name: "a full user without any name brings a phone",
        sent: ONLY_PHONE,
        kept: NEW_PHONE,
        ..UNNAMED
    },
    Case {
        name: "a full user clears a removed first name",
        sent: NO_FIRST,
        kept: NO_FIRST,
        ..UNNAMED
    },
    Case {
        name: "a deleted account brings a phone",
        sent: OTHER,
        kept: NEW_PHONE,
        ..DELETED
    },
    Case {
        name: "a partial user without any name replaces no phone",
        sent: ONLY_PHONE,
        ..PARTIAL
    },
    Case {
        name: "a partial user without a first name clears none",
        sent: NO_FIRST,
        ..PARTIAL
    },
    Case {
        name: "a partial user empties nothing",
        sent: [Some("Short"), None, None, None],
        ..PARTIAL
    },
    Case {
        name: "a partial user replaces nothing",
        sent: OTHER,
        ..PARTIAL
    },
    Case {
        name: "a partial user fills an empty username",
        stored: Some([Some("First"), None, Some(""), None]),
        sent: [Some("Short"), None, Some("handle"), None],
        kept: [Some("First"), None, Some("handle"), None],
        ..PARTIAL
    },
    Case {
        name: "a partial user fills an empty last name and phone",
        stored: Some([Some("First"), None, None, None]),
        sent: [None, Some("Last"), None, PHONE],
        kept: [Some("First"), Some("Last"), None, PHONE],
        ..PARTIAL
    },
    Case {
        name: "a partial user fills a blank field",
        stored: Some([SPACE; 4]),
        sent: FULL,
        ..PARTIAL
    },
    Case {
        name: "a partial user adds a missing row",
        stored: None,
        sent: [Some("Short"), None, None, None],
        kept: [Some("Short"), None, None, None],
        ..PARTIAL
    },
    Case {
        name: "a deleted account keeps its identity",
        ..DELETED
    },
    Case {
        name: "a second deletion keeps the first time",
        gone: true,
        ..DELETED
    },
    Case {
        name: "a deleted account brings no name",
        stored: Some([Some("First"), None, None, None]),
        sent: [Some("Short"), Some("Other"), Some("other"), None],
        kept: [Some("First"), None, None, None],
        ..DELETED
    },
    Case {
        name: "a deleted account adds a row without a name",
        stored: None,
        sent: [Some("Short"), Some("Other"), Some("other"), None],
        kept: NOBODY,
        ..DELETED
    },
    Case {
        name: "a partial deleted account brings no name",
        stored: Some([Some("First"), None, None, None]),
        sent: [Some("Short"), Some("Other"), Some("other"), None],
        kept: [Some("First"), None, None, None],
        min: true,
        ..DELETED
    },
    Case {
        name: "a partial deleted account replaces nothing",
        sent: OTHER,
        min: true,
        ..DELETED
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

const GONE: &str = "'2001-01-01 00:00:00'";

/// Leave exactly this person, with an old clock, and their private chat.
pub async fn seed(db: &Database, id: i64, stored: Option<Person>, gone: bool) {
    for table in ["media", "messages", "sync_status", "chats", "users"] {
        run(db, format!("DELETE FROM {table}")).await;
    }
    let Some(person) = stored else { return };
    let fields = person.map(|f| f.map_or("NULL".into(), |f| format!("'{f}'")));
    let fields = fields.join(",");
    let gone = if gone { GONE } else { "NULL" };
    run(
        db,
        format!(
            "INSERT INTO users(id,first_name,last_name,username,phone,is_bot,updated_at,
             account_deleted_at) VALUES({id},{fields},0,{GONE},{gone});
             INSERT INTO chats(account_id,id,ref,type,last_synced_message_id,
             first_name,last_name,username,phone,account_deleted_at)
             VALUES(1,{id},'r','private',0,{fields},{gone})"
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

pub async fn count(db: &Database, sql: &str) -> i64 {
    let sql = sqlx::AssertSqlSafe(sql.to_owned());
    match db {
        Database::Sqlite(p) => sqlx::query_scalar(sql).fetch_one(p).await,
        Database::Postgres(p) => sqlx::query_scalar(sql).fetch_one(p).await,
    }
    .unwrap()
}

/// The writer saw the person, so the row is as `case` says and its clock moved.
/// The live listener writes no phone to `chats`: name that table "chats, names".
pub async fn check(db: &Database, id: i64, case: &Case, tables: &[&str], wrong: &mut Vec<String>) {
    for wanted in tables {
        let table = wanted.trim_end_matches(", names");
        let mut kept = case.kept;
        if table != *wanted {
            kept[3] = case.stored.and_then(|p| p[3]);
        }
        let (row, deleted) = read(db, table, id).await;
        let row = row.map(|f| f.filter(|f| !f.is_empty()));
        if (row.clone(), deleted) != (kept.map(|f| f.map(str::to_owned)), case.deleted) {
            wrong.push(format!("{} ({table}): {row:?} {deleted}", case.name));
        }
        let first = format!("SELECT count(*) FROM {table} WHERE account_deleted_at={GONE}");
        if (count(db, &first).await == 1) != case.gone {
            wrong.push(format!("{} ({table}): the deletion time moved", case.name));
        }
    }
    let old = format!("SELECT count(*) FROM users WHERE updated_at={GONE}");
    assert_eq!(count(db, &old).await, 0, "{}: updated_at", case.name);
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
