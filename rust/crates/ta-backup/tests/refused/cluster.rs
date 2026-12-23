// SPDX-License-Identifier: GPL-3.0-or-later
//! An isolated socket-only PostgreSQL with one database per case. Never read a
//! connection URL or reuse a server.
#![allow(dead_code)]
use std::process::Command;
use ta_db::Database;

pub struct Cluster(tempfile::TempDir);

impl Drop for Cluster {
    fn drop(&mut self) {
        self.ctl(&["-m", "immediate", "stop"]);
    }
}

impl Cluster {
    pub fn new() -> Self {
        let cluster = Self(tempfile::tempdir().unwrap());
        let init = Command::new("initdb")
            .arg("-D")
            .arg(cluster.0.path().join("data"))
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
        cluster.start();
        cluster
    }

    fn ctl(&self, args: &[&str]) -> bool {
        let mut ctl = Command::new("pg_ctl");
        ctl.env("LC_ALL", "C")
            .arg("-D")
            .arg(self.0.path().join("data"));
        ctl.args(["-w", "-l"]).arg(self.0.path().join("server.log"));
        ctl.stdout(std::process::Stdio::null());
        ctl.args(args).status().unwrap().success()
    }

    pub fn start(&self) {
        let options = format!(
            "-c listen_addresses='' -c fsync=off -c log_statement=all -k '{}'",
            self.0.path().display()
        );
        assert!(self.ctl(&["-o", &options, "start"]));
    }

    pub fn stop(&self) {
        assert!(self.ctl(&["-m", "immediate", "stop"]));
    }

    /// Every statement the server ran so far, with its values.
    pub fn log(&self) -> String {
        let log = std::fs::read(self.0.path().join("server.log")).unwrap();
        String::from_utf8_lossy(&log).into_owned()
    }

    pub fn url(&self, name: &str) -> String {
        let host = self.0.path().display();
        format!("postgresql://synthetic@localhost/{name}?host={host}&sslmode=disable")
    }

    async fn open(&self, name: &str) -> Database {
        Database::connect(&self.url(name)).await.unwrap()
    }

    pub async fn database(&self, name: &'static str) -> Database {
        let db = self.open("postgres").await;
        let sql = sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\""));
        let Database::Postgres(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql(sql).execute(pool).await.unwrap();
        db.close().await;
        let db = self.open(name).await;
        db.migrate().await.unwrap();
        db
    }
}

pub async fn sqlite() -> Database {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    db
}

pub async fn run(db: &Database, sql: &str) {
    let sql = sqlx::AssertSqlSafe(sql.to_owned());
    match db {
        Database::Sqlite(p) => sqlx::raw_sql(sql).execute(p).await.map(drop),
        Database::Postgres(p) => sqlx::raw_sql(sql).execute(p).await.map(drop),
    }
    .unwrap();
}

/// The first column of every row, which must be text.
pub async fn texts(db: &Database, sql: &str) -> Vec<Option<String>> {
    let sql = sqlx::AssertSqlSafe(sql.to_owned());
    match db {
        Database::Sqlite(p) => sqlx::query_scalar(sql).fetch_all(p).await,
        Database::Postgres(p) => sqlx::query_scalar(sql).fetch_all(p).await,
    }
    .unwrap()
}

/// All values of one text or number column, joined.
pub async fn list(db: &Database, sql: &str) -> String {
    let rows = texts(db, sql).await.into_iter();
    let rows: Vec<_> = rows.map(|v| v.unwrap_or("NULL".into())).collect();
    rows.join(",")
}

/// Refuse a row with this SQLSTATE, whatever its values are.
pub async fn refuse(db: &Database, table: &str, when: &str, code: &str) {
    run(
        db,
        &format!(
            "CREATE OR REPLACE FUNCTION refuse_{table}() RETURNS trigger LANGUAGE plpgsql AS
             $$BEGIN RAISE EXCEPTION 'synthetic' USING ERRCODE='{code}'; END$$;
             CREATE OR REPLACE TRIGGER refuse_{table} BEFORE INSERT OR UPDATE ON {table}
             FOR EACH ROW WHEN ({when}) EXECUTE FUNCTION refuse_{table}()"
        ),
    )
    .await;
}

pub async fn accept(db: &Database, table: &str) {
    run(db, &format!("DROP TRIGGER refuse_{table} ON {table}")).await;
}

/// About 1.4 million characters of different words: too big for the search column.
pub fn huge() -> String {
    (1..=42_000_u128)
        .map(|i| format!("{:032x} ", i * 0x9e37_79b9_7f4a_7c15_f39c_0c1b))
        .collect()
}

/// Runs this test again in a process of its own, true there, and checks the
/// lines it logs about refused rows and files it could not record.
pub fn logged_again(test: &str, expected: &[&str]) -> bool {
    if std::env::var_os("LOGGED_AGAIN").is_some() {
        return true;
    }
    let run = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--include-ignored", "--nocapture"])
        .env("LOGGED_AGAIN", "1")
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "{log}");
    let lines: Vec<_> = log
        .lines()
        .filter(|l| l.contains("refused") || l.contains("Could not confirm"))
        .collect();
    assert_eq!(lines, expected);
    false
}
