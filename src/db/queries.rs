//! Convenience wrappers built on `Database`.

use anyhow::Result;
use serde_json::Value;

use super::{Bind, Database};

impl Database {
    pub async fn fetch_json(&self, sql: &str) -> Result<Vec<Value>> {
        self.fetch_all(sql, &[]).await
    }

    pub async fn fetch_json_binds(&self, sql: &str, binds: &[Bind]) -> Result<Vec<Value>> {
        self.fetch_all(sql, binds).await
    }
}
