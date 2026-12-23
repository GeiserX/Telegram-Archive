// SPDX-License-Identifier: GPL-3.0-or-later
//! PostgreSQL id counters that stayed behind the rows of their table. The 9.x
//! mover from SQLite copies rows with their ids and leaves several counters at
//! the start, so every new row collides with a copied one.
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use std::collections::BTreeMap;

/// Every counter is a 4-byte integer that ends at 2,147,483,647. A higher id
/// than this does not move it, so that new rows always have ids left.
const LIMIT: i64 = 2_000_000_000;

/// Move the counter of `table` to its highest id if it is behind. Returns
/// whether the table has ids above [LIMIT]. An insert takes its id under a
/// table lock that conflicts with this one, so no id is taken between the
/// reading and the move, and the counter never goes back.
async fn advance(conn: &mut PgConnection, table: &str) -> sqlx::Result<bool> {
    // Another program can lock the whole table, so the reads have a limit too.
    // Their transaction ends before the move, which then sees all new rows.
    const WAIT: &str = "SET LOCAL lock_timeout='10s'";
    let mut tx = conn.begin().await?;
    sqlx::raw_sql(WAIT).execute(&mut *tx).await?;
    let sequence: Option<String> = sqlx::query_scalar("SELECT pg_get_serial_sequence($1,'id')")
        .bind(table)
        .fetch_one(&mut *tx)
        .await?;
    // PostgreSQL returns the name qualified and quoted.
    let Some(sequence) = sequence else {
        return Ok(false);
    };
    let behind = format!(
        "FROM {sequence}, (SELECT max(id) AS top FROM {table} WHERE id<={LIMIT}) ids
         WHERE top>=last_value+is_called::int"
    );
    // Most starts find nothing to move and take no lock.
    let (move_it, above): (bool, bool) = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT EXISTS(SELECT 1 {behind}), EXISTS(SELECT 1 FROM {table} WHERE id>{LIMIT})"
    )))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    if move_it {
        let name = sequence.replace('\'', "''");
        let mut tx = conn.begin().await?;
        sqlx::raw_sql(AssertSqlSafe(format!(
            "{WAIT}; LOCK TABLE {table} IN SHARE ROW EXCLUSIVE MODE;
             SELECT setval('{name}',top) {behind}"
        )))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(above)
}

/// What the user can do about a failed [advance].
async fn cause(conn: &mut PgConnection, table: &str, code: &str) -> &'static str {
    match code {
        "55P03" => "Another program used these tables for more than 10 seconds.",
        "42501" => {
            // Each of these rights allows the table lock.
            let lock =
                sqlx::query_scalar("SELECT has_table_privilege($1,'UPDATE,DELETE,TRUNCATE')")
                    .bind(table)
                    .fetch_one(conn)
                    .await;
            if matches!(lock, Ok(false)) {
                "The database user needs UPDATE on these tables."
            } else {
                "The database user needs SELECT and UPDATE on the id sequences of these tables."
            }
        }
        _ => "The database refused the check.",
    }
}

/// [advance] for every table of the archive. A failure is only a warning, one
/// for each cause, because an archive without new rows still works.
pub(crate) async fn advance_id_counters(conn: &mut PgConnection) {
    // The name of the 9.x module that repaired the counter of reactions.
    const TARGET: &str = "telegram_archive.db.adapter";
    let mut failed = BTreeMap::<_, Vec<_>>::new();
    for line in include_str!("../sql/columns.txt").lines() {
        let mut fields = line.split_ascii_whitespace();
        // The ids of users come from Telegram, not from a counter.
        let (Some(table), Some("id")) = (fields.next(), fields.next()) else {
            continue;
        };
        if table == "users" {
            continue;
        }
        match advance(conn, table).await {
            Ok(false) => {}
            Ok(true) => log::warn!(
                target: TARGET,
                "{table} has an id above {LIMIT}. Its id counter ignores that id, so that new rows still get an id."
            ),
            Err(error) => {
                let code = error.as_database_error().and_then(|e| e.code());
                let code = code.as_deref().unwrap_or("no answer");
                let cause = cause(conn, table, code).await;
                failed
                    .entry(cause)
                    .or_default()
                    .push(format!("{table} ({code})"));
            }
        }
    }
    for (cause, tables) in failed {
        log::warn!(
            target: TARGET,
            "Could not check the id counters of {}. {cause} If new rows fail with a duplicate key, solve this and start again.",
            tables.join(", ")
        );
    }
}
