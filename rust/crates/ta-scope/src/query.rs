// SPDX-License-Identifier: GPL-3.0-or-later
//! FastAPI-compatible query parameter parsing and validation errors.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::num::IntErrorKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedInt {
    Value(i64),
    PositiveOverflow,
    NegativeOverflow,
}

fn parse_int(raw: &str) -> Option<ParsedInt> {
    // FastAPI also accepts integral decimals and underscores between digits.
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let whole = match raw.split_once('.') {
        Some((left, right)) if !right.is_empty() && right.bytes().all(|b| b == b'0') => left,
        _ => raw,
    };
    let bytes = whole.as_bytes();
    for (i, &byte) in bytes.iter().enumerate() {
        if byte == b'_'
            && (i == 0
                || !bytes[i - 1].is_ascii_digit()
                || !bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            return None;
        }
    }
    let cleaned = whole.replace('_', "");
    let digits = cleaned.strip_prefix(['+', '-']).unwrap_or(&cleaned);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match cleaned.parse::<i64>() {
        Ok(v) => Some(ParsedInt::Value(v)),
        Err(err) => match err.kind() {
            IntErrorKind::PosOverflow => Some(ParsedInt::PositiveOverflow),
            IntErrorKind::NegOverflow => Some(ParsedInt::NegativeOverflow),
            _ => None,
        },
    }
}

/// Parse one integer parameter the way the Python API does.
pub fn integer(raw: &str) -> Option<i64> {
    match parse_int(raw) {
        Some(ParsedInt::Value(v)) => Some(v),
        _ => None,
    }
}

pub fn invalid(name: &str, value: &str, kind: &str, message: &str) -> Value {
    json!({"type":kind, "loc":["query",name], "msg":message, "input":value})
}

/// Record a parameter failure and continue validating the remaining fields.
pub fn number(
    query: &HashMap<String, String>,
    key: &str,
    min: Option<i64>,
    max: Option<i64>,
    errors: &mut Vec<Value>,
) -> Option<i64> {
    let input = query.get(key)?;
    let parsed = match parse_int(input) {
        Some(v) => v,
        None => {
            errors.push(invalid(
                key,
                input,
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
            ));
            return None;
        }
    };
    match parsed {
        ParsedInt::Value(value) => {
            if let Some(low) = min.filter(|&low| value < low) {
                let mut err = invalid(
                    key,
                    input,
                    "greater_than_equal",
                    &format!("Input should be greater than or equal to {low}"),
                );
                err["ctx"] = json!({"ge": low});
                errors.push(err);
            }
            if let Some(high) = max.filter(|&high| value > high) {
                let mut err = invalid(
                    key,
                    input,
                    "less_than_equal",
                    &format!("Input should be less than or equal to {high}"),
                );
                err["ctx"] = json!({"le": high});
                errors.push(err);
            }
            Some(value)
        }
        ParsedInt::PositiveOverflow => {
            if let Some(high) = max {
                let mut err = invalid(
                    key,
                    input,
                    "less_than_equal",
                    &format!("Input should be less than or equal to {high}"),
                );
                err["ctx"] = json!({"le": high});
                errors.push(err);
            } else {
                errors.push(invalid(
                    key,
                    input,
                    "int_parsing",
                    "Input should be a valid integer, unable to parse string as an integer",
                ));
            }
            None
        }
        ParsedInt::NegativeOverflow => {
            if let Some(low) = min {
                let mut err = invalid(
                    key,
                    input,
                    "greater_than_equal",
                    &format!("Input should be greater than or equal to {low}"),
                );
                err["ctx"] = json!({"ge": low});
                errors.push(err);
            } else {
                errors.push(invalid(
                    key,
                    input,
                    "int_parsing",
                    "Input should be a valid integer, unable to parse string as an integer",
                ));
            }
            None
        }
    }
}

/// Parse one boolean query parameter the way FastAPI / Pydantic v2 does,
/// recording a `bool_parsing` error on invalid input and continuing.
pub fn boolean(
    query: &HashMap<String, String>,
    key: &str,
    default: bool,
    errors: &mut Vec<Value>,
) -> bool {
    let Some(input) = query.get(key) else {
        return default;
    };
    match input.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "y" | "on" | "t" => true,
        "false" | "0" | "no" | "n" | "off" | "f" => false,
        _ => {
            errors.push(invalid(
                key,
                input,
                "bool_parsing",
                "Input should be a valid boolean, unable to interpret input",
            ));
            default
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boolean_does_not_trim_whitespace() {
        for raw in [" true ", " false", "1 ", "	true"] {
            let mut query = HashMap::new();
            query.insert("flag".to_owned(), raw.to_owned());
            let mut errors = Vec::new();
            let _ = boolean(&query, "flag", false, &mut errors);
            assert_eq!(
                errors.len(),
                1,
                "whitespace-padded boolean {raw:?} must fail with bool_parsing"
            );
            assert_eq!(errors[0]["type"], "bool_parsing");
        }
    }

    #[test]
    fn overflow_prefix_with_trailing_non_digits_stays_int_parsing() {
        for raw in [
            "99999999999999999999x",
            "-99999999999999999999x",
            "+99999999999999999999x",
        ] {
            let mut query = HashMap::new();
            query.insert("limit".to_owned(), raw.to_owned());
            let mut errors = Vec::new();
            assert_eq!(
                number(&query, "limit", Some(1), Some(200), &mut errors),
                None
            );
            assert_eq!(errors.len(), 1, "raw={raw:?}");
            assert_eq!(
                errors[0]["type"], "int_parsing",
                "non-numeric overflow-prefixed token {raw:?} must stay int_parsing, got {}",
                errors[0]
            );
        }
        for (raw, want) in [
            ("99999999999999999999", "less_than_equal"),
            ("-99999999999999999999", "greater_than_equal"),
        ] {
            let mut query = HashMap::new();
            query.insert("limit".to_owned(), raw.to_owned());
            let mut errors = Vec::new();
            assert_eq!(
                number(&query, "limit", Some(1), Some(200), &mut errors),
                None
            );
            assert_eq!(errors.len(), 1, "raw={raw:?}");
            assert_eq!(errors[0]["type"], want, "raw={raw:?}");
        }
    }
}
