//! Embedded schema definitions, generated from the Python ORM and migration
//! chain so a Rust-created archive and a Python-created archive agree.

pub const SQLITE_SCHEMA: &str = include_str!("sql/schema.sqlite.sql");
pub const POSTGRES_SCHEMA: &str = include_str!("sql/schema.postgres.sql");
