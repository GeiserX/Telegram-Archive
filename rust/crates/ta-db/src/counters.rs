// SPDX-License-Identifier: GPL-3.0-or-later
//! PostgreSQL id counters that stayed behind the rows of their table. The 9.x
//! mover from SQLite copies rows with their ids and leaves several counters at
//! the start, so every new row collides with a copied one.
use sqlx::{AssertSqlSafe, Connection, PgConnection};

/// Every counter is a 4-byte integer that ends at 2,147,483,647. A higher id
/// than this does not move it, so that new rows always have ids left.
const LIMIT: i64 = 2_000_000_000;

/// Move the counter of `table` to its highest id if it is behind. Returns
/// whether the table has ids above [LIMIT]. An insert takes its id under a
/// table lock that conflicts with this one, so no id is taken between the
/// reading and the move, and the counter never goes back.
async fn advance(conn: &mut PgConnection, table: &str) -> sqlx::Result<bool> {
    let sequence: Option<String> = sqlx::query_scalar("SELECT pg_get_serial_sequence($1,'id')")
        .bind(table)
        .fetch_one(&mut *conn)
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
    .fetch_one(&mut *conn)
    .await?;
    if move_it {
        let name = sequence.replace('\'', "''");
        let mut tx = conn.begin().await?;
        sqlx::raw_sql(AssertSqlSafe(format!(
            "SET LOCAL lock_timeout='10s'; LOCK TABLE {table} IN SHARE ROW EXCLUSIVE MODE;
             SELECT setval('{name}',top) {behind}"
        )))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(above)
}

/// [advance] for every table of the archive. A failure is one warning,
/// because an archive without new rows still works.
pub(crate) async fn advance_id_counters(conn: &mut PgConnection) {
    // The name of the 9.x module that repaired the counter of reactions.
    const TARGET: &str = "telegram_archive.db.adapter";
    let mut failed = Vec::new();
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
                failed.push(format!(
                    "{table} ({})",
                    code.as_deref().unwrap_or("no answer")
                ));
            }
        }
    }
    if !failed.is_empty() {
        log::warn!(
            target: TARGET,
            "Could not check the id counters of {}. If new rows fail with a duplicate key, give the database user SELECT and UPDATE on these sequences and start again.",
            failed.join(", ")
        );
    }
}
