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
            Err(Error::new(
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
        if key == "message_id" {
            let raw = self.message_id.take()?;
            let Some(n) = ta_scope::query::integer(&raw) else {
                self.errors.push(json!({"type":"int_parsing","loc":["path",key],
                    "msg":"Input should be a valid integer, unable to parse string as an integer","input":raw}));
                return None;
            };
            return Some(n);
        }
        let (min, max) = match key {
            "limit" => (Some(1), Some(500)),
            "offset" => (Some(0), None),
            _ => (None, None),
        };
        let value = ta_scope::query::number(&self.query, key, min, max, &mut self.errors);
        self.query.remove(key);
        value
    }
}
