// SPDX-License-Identifier: GPL-3.0-or-later
//! What a value from Telegram becomes before PostgreSQL takes it.
//!
//! PostgreSQL refuses a U+0000 and a value wider than its column. SQLite stores
//! both, so with `pg` false nothing changes. Clean before comparing, hashing
//! or merging: the next read is compared with the stored value. An ID is never
//! cleaned: a wrong ID is worse than a row left out.
use serde_json::Value;
use sqlx::PgConnection;
use std::borrow::Cow;

/// PostgreSQL limits the search data of one message, not its text. A text it
/// refuses for that always fits when cut here: a character has at most four
/// bytes, and the search data holds it at most twice.
const SEARCHABLE: usize = 100_000;

/// `value` for a text column of `limit` characters. PostgreSQL counts code points.
pub fn text(pg: bool, value: &str, limit: usize) -> Cow<'_, str> {
    if !pg || (value.len() <= limit && !value.contains('\0')) {
        return value.into();
    }
    let swap = |c| if c == '\0' { '\u{fffd}' } else { c };
    value.chars().take(limit).map(swap).collect()
}

/// [text], in place.
pub fn fix(pg: bool, value: &mut String, limit: usize) {
    if let Cow::Owned(clean) = text(pg, value, limit) {
        *value = clean;
    }
}

/// Cut a text that PostgreSQL would refuse as too big, before it is written.
/// For writers whose rows share one transaction.
pub async fn fit(conn: &mut PgConnection, value: &mut String) -> sqlx::Result<()> {
    if value.len() <= SEARCHABLE {
        return Ok(());
    }
    sqlx::raw_sql("SAVEPOINT fit").execute(&mut *conn).await?;
    let tried = sqlx::query("SELECT length(to_tsvector('simple',$1))")
        .bind(&*value)
        .execute(&mut *conn)
        .await;
    sqlx::raw_sql("ROLLBACK TO SAVEPOINT fit; RELEASE SAVEPOINT fit")
        .execute(conn)
        .await?;
    match tried {
        Err(e) if refusal(&e).as_deref() == Some(TOO_BIG) => {
            fix(true, value, SEARCHABLE);
            ta_say::say!(
                Warn,
                "db.adapter",
                "A text is too big for the search index; its first {SEARCHABLE} characters are stored"
            );
            Ok(())
        }
        tried => tried.map(drop),
    }
}

/// Serialized JSON without the escapes that PostgreSQL's jsonb refuses: U+0000
/// and half a surrogate pair. A valid pair and a typed `\\u0000` stay.
pub fn json_text(pg: bool, json: &str) -> Cow<'_, str> {
    if !pg
        || !["\0", "\\u0000", "\\ud", "\\uD"]
            .iter()
            .any(|bad| json.contains(bad))
    {
        return json.into();
    }
    let json = json.replace('\0', "\u{fffd}");
    let unit = |at: usize| {
        let digits = json.get(at..at + 6)?.strip_prefix("\\u")?;
        u16::from_str_radix(digits, 16).ok()
    };
    let (mut clean, mut at) = (String::with_capacity(json.len()), 0);
    while let Some(c) = json[at..].chars().next() {
        let (bad, len) = match (unit(at), unit(at + 6)) {
            (Some(0xd800..=0xdbff), Some(0xdc00..=0xdfff)) => (false, 12),
            (Some(0 | 0xd800..=0xdfff), _) => (true, 6),
            // The character after a backslash belongs to it.
            _ if c == '\\' => (
                false,
                1 + json[at + 1..].chars().next().map_or(0, char::len_utf8),
            ),
            _ => (false, c.len_utf8()),
        };
        clean.push_str(if bad { "\\ufffd" } else { &json[at..at + len] });
        at += len;
    }
    clean.into()
}

/// Clean the keys and strings of `value`.
pub fn json(pg: bool, value: &mut Value) {
    if pg
        && let Cow::Owned(clean) = json_text(pg, &value.to_string())
        && let Ok(clean) = serde_json::from_str(&clean)
    {
        *value = clean;
    }
}

/// A stored JSON value. One with half a surrogate pair, which 9.x could store,
/// is read as if it had been cleaned.
pub fn read_json(json: &str) -> serde_json::Result<Value> {
    serde_json::from_str(json).or_else(|_| serde_json::from_str(&json_text(true, json)))
}

/// Reaction counts by the emoji the archive stores. Two that become equal are
/// one reaction with their counts added.
pub fn reactions(pg: bool, counts: &[(String, i32)]) -> Vec<(String, i32)> {
    let mut clean: Vec<(String, i32)> = Vec::with_capacity(counts.len());
    for (emoji, n) in counts {
        let emoji = text(pg, emoji, 50);
        match clean.iter_mut().find(|(known, _)| pg && *known == emoji) {
            Some((_, total)) => *total = total.saturating_add(*n),
            None => clean.push((emoji.into_owned(), *n)),
        }
    }
    clean
}

/// The code of an error that refuses a VALUE, so that other rows can still be
/// written: PostgreSQL's class 22, and 54000 for a text too big to search.
/// None for any other error, also an unknown one.
pub fn refusal(error: &sqlx::Error) -> Option<String> {
    match error {
        sqlx::Error::Encode(_) => Some("value".into()),
        sqlx::Error::Database(e) => {
            e.try_downcast_ref::<sqlx::postgres::PgDatabaseError>()?;
            let code = e.code()?;
            // 2200H: no number is left for a new row. No value is to blame.
            let value = code.starts_with("22") && code != "2200H";
            (value || code == TOO_BIG).then(|| code.into_owned())
        }
        _ => None,
    }
}

/// PostgreSQL's program_limit_exceeded.
const TOO_BIG: &str = "54000";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_text_is_cut_after_whole_characters_and_only_for_postgresql() {
        assert_eq!(text(true, "a\0ñ🌱b", 4), "a\u{fffd}ñ🌱");
        assert_eq!(text(true, "ñññ", 3), "ñññ");
        assert_eq!(text(false, "a\0ñ🌱b", 1), "a\0ñ🌱b");
    }

    #[test]
    fn only_escapes_that_postgresql_refuses_change() {
        for (stored, clean) in [
            (r#"{"a\u0000":["\u0000b"]}"#, r#"{"a\ufffd":["\ufffdb"]}"#),
            (
                r#""\ud83c\udf31 \uD83C x \udf31""#,
                r#""\ud83c\udf31 \ufffd x \ufffd""#,
            ),
            (
                r#""\\u0000 \\\u0000 \\ud83c""#,
                r#""\\u0000 \\\ufffd \\ud83c""#,
            ),
            (r#""\ud83c\u0000""#, r#""\ufffd\ufffd""#),
            (r#""\ud83c"#, r#""\ufffd"#),
        ] {
            assert_eq!(json_text(true, stored), clean);
            assert_eq!(json_text(false, stored), stored);
        }
        assert_eq!(read_json(r#""\ud83c""#).unwrap(), "\u{fffd}");
        let mut value = json!({"a\0": [{"b": "\0"}]});
        let before = value.clone();
        json(false, &mut value);
        assert_eq!(value, before);
        json(true, &mut value);
        assert_eq!(value, json!({"a\u{fffd}": [{"b": "\u{fffd}"}]}));
    }

    #[test]
    fn equal_reactions_add_up_to_the_limit() {
        let long = |end| format!("{}{end}", "x".repeat(50));
        let counts = [(long("a"), i32::MAX), ("b".into(), 1), (long("b"), 2)];
        let clean = [("x".repeat(50), i32::MAX), ("b".into(), 1)];
        assert_eq!(reactions(true, &counts), clean);
        assert_eq!(reactions(false, &counts), counts);
    }
}
