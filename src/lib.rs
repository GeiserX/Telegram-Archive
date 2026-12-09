#![allow(clippy::too_many_arguments)]
#![allow(clippy::type_complexity)]

//! Telegram Archive, ported to Rust.
//!
//! The Python implementation under `../telegram_archive` remains the behavioral
//! reference: this crate writes to the same SQLite/PostgreSQL schema, serves the
//! same viewer HTML/JS, and exposes the same CLI commands.

pub mod cli;
pub mod config;
pub mod db;
pub mod error;
pub mod export;
pub mod import;
pub mod media;
pub mod media_requests;
pub mod message_utils;
pub mod scheduler;
pub mod status;
pub mod telegram;
pub mod transcribe;
pub mod util;
pub mod web;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
