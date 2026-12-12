//! SQLite checks that run before the 022 rebuild. The rebuild replaces each
//! core table and its indexes with the canonical definitions, so anything a
//! legacy archive declares beyond them would be dropped without notice.
use crate::{Error, Result};

// Index shapes older releases created that the canonical script no longer
// declares. 001 created the single-column chat index that 025 later dropped,
// and 006 created the topic index before 022 and 027 widened it.
const HISTORICAL: [(&str, &str, &str); 2] = [
    ("idx_messages_chat_id", "messages", "chat_id"),
    ("idx_messages_topic", "messages", "chat_id,reply_to_top_id"),
];

/// Accept an explicit index only if its table and key columns match a
/// definition the upgrade recreates or a historical one it replaces.
/// Expression keys and non-binary collations are never recreated.
/// Sort order is ignored: it changes no result, and the rebuild restores
/// the canonical order. Unique and partial indexes are rejected by the caller.
pub(super) async fn indexes(c: &mut sqlx::SqliteConnection) -> Result<()> {
    type IndexColumn = (String, String, i64, Option<String>, Option<String>);
    let rows: Vec<IndexColumn> = sqlx::query_as(
        "SELECT s.name, s.tbl_name, x.cid, x.name, x.coll
         FROM main.sqlite_schema s JOIN pragma_index_xinfo(s.name,'main') x
         WHERE s.type='index' AND s.sql IS NOT NULL AND x.key
         ORDER BY s.name, x.seqno",
    )
    .fetch_all(&mut *c)
    .await?;
    let mut actual: Vec<(String, String, Vec<String>)> = Vec::new();
    for (index, table, cid, column, coll) in rows {
        let binary = coll.is_some_and(|x| x.eq_ignore_ascii_case("BINARY"));
        let (Some(column), true, true) = (column, cid >= 0, binary) else {
            return Err(Error::Legacy);
        };
        match actual.last_mut() {
            Some((name, _, cols)) if *name == index => cols.push(column),
            _ => actual.push((index, table, vec![column])),
        }
    }
    let expected = expected();
    for (name, table, cols) in &actual {
        if !expected.iter().any(|(n, t, keys)| {
            *n == name.as_str()
                && *t == table.as_str()
                && keys.len() == cols.len()
                && keys
                    .iter()
                    .zip(cols)
                    .all(|(a, b)| a.eq_ignore_ascii_case(b))
        }) {
            return Err(Error::Legacy);
        }
    }
    Ok(())
}

// Non-unique, non-partial definitions from the canonical index script.
fn expected() -> Vec<(&'static str, &'static str, Vec<&'static str>)> {
    let mut defs: Vec<_> = HISTORICAL
        .iter()
        .map(|&(n, t, c)| (n, t, c.split(',').collect()))
        .collect();
    for line in include_str!("../../sql/indexes.sql").lines() {
        let Some(rest) = line.strip_prefix("CREATE INDEX IF NOT EXISTS ") else {
            continue;
        };
        if rest.contains(" WHERE ") {
            continue;
        }
        let mut words = rest.split_ascii_whitespace();
        let (Some(name), Some("ON"), Some(table)) = (words.next(), words.next(), words.next())
        else {
            continue;
        };
        let (Some(open), Some(close)) = (rest.find('('), rest.rfind(')')) else {
            continue;
        };
        let cols = rest[open + 1..close]
            .split(',')
            .filter_map(|c| c.split_ascii_whitespace().next())
            .collect();
        defs.push((name, table, cols));
    }
    defs
}

/// Reject CHECK constraints and collations on tables the rebuild replaces.
/// The canonical definitions declare neither, so either would be lost and
/// rows the archive refused, or values it treated as equal, would change.
pub(super) async fn table_rules(
    c: &mut sqlx::SqliteConnection,
    rebuilt: impl Fn(&str) -> bool,
) -> Result<()> {
    let tables: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, sql FROM main.sqlite_schema WHERE type='table' AND sql IS NOT NULL",
    )
    .fetch_all(&mut *c)
    .await?;
    if tables
        .iter()
        .any(|(name, sql)| rebuilt(name) && declares_rule(sql))
    {
        return Err(Error::Legacy);
    }
    Ok(())
}

// SQLite stores the DDL as written. CHECK and COLLATE are reserved words, so
// outside literals, quoted identifiers and comments they can only be the
// constraint and the collation clause. An explicit BINARY collation is the
// default the replacement keeps, so it alone is allowed.
fn declares_rule(sql: &str) -> bool {
    let b = sql.as_bytes();
    let mut i = 0;
    let mut collate = false;
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`' | b'[') => {
                if collate {
                    return true;
                }
                let close = if q == b'[' { b']' } else { q };
                i += 1;
                while i < b.len() {
                    if b[i] == close {
                        if q != b'[' && b.get(i + 1) == Some(&close) {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    i += 1;
                }
                i += 1;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                    i += 1;
                }
                i += 2;
            }
            ch if ch.is_ascii_alphanumeric() || ch == b'_' || ch >= 0x80 => {
                let start = i;
                while i < b.len()
                    && (b[i].is_ascii_alphanumeric()
                        || b[i] == b'_'
                        || b[i] == b'$'
                        || b[i] >= 0x80)
                {
                    i += 1;
                }
                let word = &sql[start..i];
                if collate {
                    if !word.eq_ignore_ascii_case("BINARY") {
                        return true;
                    }
                    collate = false;
                } else if word.eq_ignore_ascii_case("CHECK") {
                    return true;
                } else if word.eq_ignore_ascii_case("COLLATE") {
                    collate = true;
                }
            }
            ch => {
                if collate && !ch.is_ascii_whitespace() {
                    return true;
                }
                i += 1;
            }
        }
    }
    collate
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_rules_only_outside_quotes_and_comments() {
        for sql in [
            "CREATE TABLE users(id INTEGER, is_bot INTEGER CHECK (is_bot IN (0,1)))",
            "CREATE TABLE users(id INTEGER, CONSTRAINT b check(id>0))",
            "CREATE TABLE users(username TEXT, UNIQUE(username COLLATE NOCASE))",
            "CREATE TABLE users(username TEXT collate nocase)",
            "CREATE TABLE \"users\"(\"a\"\"b\" TEXT,/*x*/CHECK(1))",
            "CREATE TABLE users(username TEXT COLLATE \"NOCASE\")",
            "CREATE TABLE users(username TEXT COLLATE /* c */ rtrim)",
            "CREATE TABLE users(username TEXT COLLATE",
        ] {
            assert!(declares_rule(sql), "{sql}");
        }
        for sql in [
            "CREATE TABLE users(\"check\" TEXT, [collate] TEXT, `CHECK` INT)",
            "CREATE TABLE users(note TEXT DEFAULT 'CHECK (x) COLLATE y')",
            "CREATE TABLE users(id INTEGER -- CHECK later\n)",
            "CREATE TABLE users(id INTEGER /* COLLATE */)",
            "CREATE TABLE users(username TEXT COLLATE binary, UNIQUE(username COLLATE BINARY))",
            "CREATE TABLE checks(checked INTEGER, recheck_at DATETIME, collated TEXT)",
        ] {
            assert!(!declares_rule(sql), "{sql}");
        }
    }

    #[test]
    fn canonical_and_historical_shapes_are_known() {
        let defs = expected();
        let has = |n: &str, t: &str, c: &[&str]| {
            defs.iter()
                .any(|(dn, dt, dc)| *dn == n && *dt == t && dc.as_slice() == c)
        };
        assert!(has("idx_media_type", "media", &["type"]));
        assert!(has(
            "idx_messages_chat_date_desc",
            "messages",
            &["chat_id", "date"]
        ));
        assert!(has("idx_messages_chat_id", "messages", &["chat_id"]));
        assert!(has(
            "idx_messages_topic",
            "messages",
            &["chat_id", "reply_to_top_id"]
        ));
        assert!(has(
            "idx_messages_topic",
            "messages",
            &["chat_id", "account_id", "reply_to_top_id", "date"]
        ));
        assert!(!has("idx_media_type", "media", &["file_path"]));
        assert!(!defs.iter().any(|(n, _, _)| n.starts_with("uq_")));
        assert!(
            !defs
                .iter()
                .any(|(n, _, _)| *n == "ix_reaction_history_taken_back")
        );
    }
}
