// SPDX-License-Identifier: GPL-3.0-or-later
//! Parse viewer query parameters with the error layout of the Python API.
use serde_json::{Value, json};
use std::collections::HashMap;

/// Parse one integer parameter the way the Python API does.
pub fn integer(raw: &str) -> Option<i64> {
    // FastAPI also accepts integral decimals and underscores between digits.
    let raw = raw.trim();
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
    whole.replace('_', "").parse().ok()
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
    let Some(value) = integer(input) else {
        errors.push(invalid(
            key,
            input,
            "int_parsing",
            "Input should be a valid integer, unable to parse string as an integer",
        ));
        return None;
    };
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
