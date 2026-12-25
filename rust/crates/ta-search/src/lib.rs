//! Search expressions shared by message and transcript queries.
//!
//! Match the word boundaries of `telegram_archive/db/fts.py`. Callers bind
//! the returned text as a parameter. Without an index, or with no searchable
//! words, per-chat search falls back to a substring match. Global search
//! declines unindexed searches and returns no matches for punctuation.

pub mod display;

use unicode_general_category::{GeneralCategory as Category, get_general_category};

fn word_character(c: char) -> bool {
    // Python's [^\W_] accepts letters and numbers. Rust's is_alphanumeric
    // also accepts some combining marks, which would join distinct terms.
    matches!(
        get_general_category(c),
        Category::UppercaseLetter
            | Category::LowercaseLetter
            | Category::TitlecaseLetter
            | Category::ModifierLetter
            | Category::OtherLetter
            | Category::DecimalNumber
            | Category::LetterNumber
            | Category::OtherNumber
    )
}

/// Whether the archive should try indexed search on either database.
pub fn search_has_words(search: &str) -> bool {
    search.chars().any(word_character)
}

/// Format a SQLite FTS5 MATCH parameter. Require every prefix, in any order.
pub fn fts_match_query(search: &str) -> Option<String> {
    let mut query = String::new();
    for word in search
        .split(|c| !word_character(c))
        .filter(|s| !s.is_empty())
    {
        if !query.is_empty() {
            query.push(' ');
        }
        query.push('"');
        query.push_str(word);
        query.push_str("\"*");
    }
    (!query.is_empty()).then_some(query)
}

/// Bind the original search as $1. PostgreSQL indexes addresses and signed
/// numbers as lexemes that cannot be reconstructed from SQLite tokens.
pub const PG_TSQUERY_FROM_SEARCH: &str = "(SELECT to_tsquery('simple', string_agg(quote_literal(lexeme) || ':*', ' & ')) \
     FROM unnest(to_tsvector('simple', $1)))";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_are_required_and_operators_are_words() {
        for (search, expected) in [
            ("hola mundo", r#""hola"* "mundo"*"#),
            ("covid-19", r#""covid"* "19"*"#),
            ("foo_bar", r#""foo"* "bar"*"#),
            (r#"a "b" OR (c)"#, r#""a"* "b"* "OR"* "c"*"#),
            ("Café中文 Ⅳ ²", r#""Café中文"* "Ⅳ"* "²"*"#),
            ("a\u{345}b", r#""a"* "b"*"#),
        ] {
            assert!(search_has_words(search));
            assert_eq!(fts_match_query(search).as_deref(), Some(expected));
        }
    }

    #[test]
    fn inputs_without_words_need_the_fallback() {
        for search in ["", "___", "!!!", "$$$", "😀", "\u{345}", "\n\0"] {
            assert!(!search_has_words(search));
            assert_eq!(fts_match_query(search), None);
        }
    }
}
