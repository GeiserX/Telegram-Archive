use crate::{Error, Result};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;

// Accumulate all typed failures in declaration order, after chat resolution.
pub struct Params {
    query: HashMap<String, String>,
    message_id: Option<String>,
    errors: Vec<Value>,
}

impl Params {
    pub fn new(query: HashMap<String, String>, message_id: Option<String>) -> Self {
        Self {
            query,
            message_id,
            errors: vec![],
        }
    }
    pub fn finish(&mut self) -> Result<()> {
        if self.errors.is_empty() {
            Ok(())
        } else {
            Err(Error(
                StatusCode::UNPROCESSABLE_ENTITY,
                Value::Array(std::mem::take(&mut self.errors)),
            ))
        }
    }
    pub fn string(&mut self, key: &str) -> Option<String> {
        self.query.remove(key)
    }
    pub fn required(&mut self, key: &str) -> String {
        self.string(key).unwrap_or_else(|| {
            self.errors.push(
                json!({"type":"missing","loc":["query",key],"msg":"Field required","input":null}),
            );
            String::new()
        })
    }
    pub fn search(&mut self, count: bool) -> Option<String> {
        let key = if count { "q" } else { "search" };
        let s = self.string(key)?;
        if count && s.chars().count() > 500 {
            self.errors.push(json!({"type":"string_too_long","loc":["query",key],
                "msg":"String should have at most 500 characters","input":s,"ctx":{"max_length":500}}));
        }
        let s = s.trim();
        (!s.is_empty()).then(|| s.to_owned())
    }
    pub fn flag(&mut self, key: &str) -> bool {
        let Some(raw) = self.string(key) else {
            return false;
        };
        match raw.to_ascii_lowercase().as_str() {
            "true" | "t" | "yes" | "y" | "on" | "1" => true,
            "false" | "f" | "no" | "n" | "off" | "0" => false,
            _ => {
                self.errors.push(json!({"type":"bool_parsing","loc":["query",key],
                    "msg":"Input should be a valid boolean, unable to interpret input","input":raw}));
                false
            }
        }
    }
    pub fn int(&mut self, key: &str) -> Option<i64> {
        let (location, raw) = if key == "message_id" {
            ("path", self.message_id.take()?)
        } else {
            ("query", self.string(key)?)
        };
        let text = raw.trim();
        let integer = text
            .split_once('.')
            .filter(|(_, frac)| !frac.is_empty() && frac.bytes().all(|b| b == b'0'))
            .map_or(text, |(whole, _)| whole);
        let Ok(n) = integer.parse::<i64>() else {
            self.errors.push(json!({"type":"int_parsing","loc":[location,key],
                "msg":"Input should be a valid integer, unable to parse string as an integer","input":raw}));
            return None;
        };
        let minimum = if key == "limit" { 1 } else { 0 };
        if matches!(key, "limit" | "offset") && n < minimum {
            self.errors.push(json!({"type":"greater_than_equal","loc":[location,key],
                "msg":format!("Input should be greater than or equal to {minimum}"),"input":raw,"ctx":{"ge":minimum}}));
        } else if key == "limit" && n > 500 {
            self.errors
                .push(json!({"type":"less_than_equal","loc":[location,key],
                "msg":"Input should be less than or equal to 500","input":raw,"ctx":{"le":500}}));
        }
        Some(n)
    }
}
