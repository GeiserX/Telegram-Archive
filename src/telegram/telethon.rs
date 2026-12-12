//! One-way, non-destructive import of a Telethon SQLite session.
//!
//! The Python build stores its login in `SESSION_NAME.session`, a SQLite
//! database whose `sessions` table holds the permanent MTProto authorization
//! keys:
//!
//! ```text
//! sessions(dc_id INTEGER PRIMARY KEY, server_address TEXT, port INTEGER,
//!          auth_key BLOB, takeout_id INTEGER)
//! ```
//!
//! grammers only needs the home DC id plus one `DcOption` (address, port and
//! 256-byte key) per data center, which is exactly what [`JsonSession`] stores.
//! [`convert_file`] reads those rows read-only and writes the grammers JSON
//! session in a *separate* file, so the Telethon database is never modified or
//! deleted and the Python app can still use it.
//!
//! [`JsonSession`]: crate::telegram::session::JsonSession

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
use std::path::Path;

use grammers_session::SessionData;
use grammers_session::types::DcOption;
use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

use crate::telegram::session as json_session;

/// A permanent MTProto authorization key is exactly 256 bytes.
const AUTH_KEY_LEN: usize = 256;
/// Every SQLite database starts with this 16-byte header.
const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";

/// One usable `sessions` row from a Telethon database.
#[derive(Debug, Clone)]
struct TelethonDc {
    dc_id: i32,
    address: String,
    port: u16,
    auth_key: [u8; AUTH_KEY_LEN],
}

/// True when `bytes` looks like a SQLite database (and therefore possibly a
/// Telethon session) rather than a grammers JSON session.
pub(crate) fn looks_like_sqlite(bytes: &[u8]) -> bool {
    bytes.starts_with(SQLITE_MAGIC)
}

/// Read every usable data-center row from a Telethon session database.
///
/// Rows without a 256-byte `auth_key` are skipped with a warning; they cannot
/// authorize a connection and are common for data centers the account has only
/// partially visited.
async fn read_sessions(path: &Path) -> Result<Vec<TelethonDc>, String> {
    let options = SqliteConnectOptions::new().filename(path).read_only(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|error| format!("opening Telethon session {}: {error}", path.display()))?;

    let rows = sqlx::query("SELECT dc_id, server_address, port, auth_key FROM sessions")
        .fetch_all(&pool)
        .await
        .map_err(|error| format!("reading Telethon sessions table: {error}"));
    pool.close().await;
    let rows = rows?;

    let mut result: HashMap<i32, TelethonDc> = HashMap::new();
    for row in rows {
        let dc_id = match row.try_get::<i64, _>("dc_id") {
            Ok(value) => match i32::try_from(value) {
                Ok(value) => value,
                Err(_) => {
                    tracing::warn!("Telethon session has an out-of-range dc_id {value}; skipping");
                    continue;
                }
            },
            Err(error) => return Err(format!("reading Telethon dc_id: {error}")),
        };
        let address = match row.try_get::<Option<String>, _>("server_address") {
            Ok(Some(value)) if !value.trim().is_empty() => value,
            Ok(_) => {
                tracing::warn!("Telethon session DC {dc_id} has no server address; skipping");
                continue;
            }
            Err(error) => return Err(format!("reading Telethon server_address: {error}")),
        };
        let port = match row.try_get::<i64, _>("port") {
            Ok(value) => match u16::try_from(value) {
                Ok(value) if value != 0 => value,
                _ => {
                    tracing::warn!(
                        "Telethon session DC {dc_id} has an invalid port {value}; skipping"
                    );
                    continue;
                }
            },
            Err(error) => return Err(format!("reading Telethon port: {error}")),
        };
        let auth_key = match row.try_get::<Option<Vec<u8>>, _>("auth_key") {
            Ok(Some(value)) => value,
            Ok(None) => {
                tracing::warn!("Telethon session DC {dc_id} has no auth key; skipping");
                continue;
            }
            Err(error) => return Err(format!("reading Telethon auth_key: {error}")),
        };
        let auth_key: [u8; AUTH_KEY_LEN] = match auth_key.try_into() {
            Ok(value) => value,
            Err(value) => {
                tracing::warn!(
                    "Telethon session DC {dc_id} has a {}-byte auth key (expected {AUTH_KEY_LEN}); skipping",
                    value.len()
                );
                continue;
            }
        };
        result.entry(dc_id).or_insert(TelethonDc {
            dc_id,
            address,
            port,
            auth_key,
        });
    }

    if result.is_empty() {
        return Err("Telethon session has no usable authorization key".into());
    }

    let mut sessions: Vec<TelethonDc> = result.into_values().collect();
    sessions.sort_by_key(|dc| dc.dc_id);
    Ok(sessions)
}

/// Build grammers [`SessionData`] from the Telethon rows.
///
/// The home DC is the lowest `dc_id` (the only row when a session has just
/// one). Known data centers 1-5 keep grammers' hard-coded IPv6 endpoints; the
/// Telethon address/port overrides the IPv4 socket and the auth key is copied
/// verbatim.
fn build_session(sessions: &[TelethonDc]) -> Result<SessionData, String> {
    let home_dc = sessions
        .iter()
        .map(|dc| dc.dc_id)
        .min()
        .ok_or_else(|| "Telethon session has no data centers".to_string())?;

    let defaults = SessionData::default();
    let mut dc_options = defaults.dc_options;
    for dc in sessions {
        let base = dc_options.get(&dc.dc_id).cloned();
        match build_option(dc, base) {
            Some(option) => {
                dc_options.insert(dc.dc_id, option);
            }
            None => {
                return Err(format!(
                    "Telethon session DC {} has an unparseable server address {:?}",
                    dc.dc_id, dc.address
                ));
            }
        }
    }

    Ok(SessionData {
        home_dc,
        dc_options,
        ..SessionData::default()
    })
}

fn build_option(dc: &TelethonDc, base: Option<DcOption>) -> Option<DcOption> {
    let ipv4 = dc.address.parse::<Ipv4Addr>().ok();
    let ipv6 = dc.address.parse::<Ipv6Addr>().ok();
    let port = dc.port;

    match base {
        Some(mut option) => {
            if let Some(ipv4) = ipv4 {
                option.ipv4 = SocketAddrV4::new(ipv4, port);
                // Keep the IPv6 endpoint usable even when Telethon only stored
                // an IPv4 literal.
                option.ipv6 = SocketAddrV6::new(ipv4.to_ipv6_mapped(), port, 0, 0);
            }
            if let Some(ipv6) = ipv6 {
                option.ipv6 = SocketAddrV6::new(ipv6, port, 0, 0);
            }
            option.auth_key = Some(dc.auth_key);
            Some(option)
        }
        None => {
            // A data center grammers has no static endpoint for: derive both
            // sockets from the address Telethon recorded.
            let ipv4 = ipv4?;
            let ipv6 = ipv6.unwrap_or_else(|| ipv4.to_ipv6_mapped());
            Some(DcOption {
                id: dc.dc_id,
                ipv4: SocketAddrV4::new(ipv4, port),
                ipv6: SocketAddrV6::new(ipv6, port, 0, 0),
                auth_key: Some(dc.auth_key),
            })
        }
    }
}

/// Convert the Telethon session at `source` into a grammers JSON session at
/// `destination`.
///
/// The source database is opened read-only and never written. When
/// `destination` already exists the conversion is a no-op, so an existing Rust
/// login is never overwritten by an older Telethon file. Errors name the step
/// that failed and never include the auth key.
pub(crate) async fn convert_file(source: &Path, destination: &Path) -> Result<(), String> {
    if destination.exists() {
        return Ok(());
    }
    let sessions = read_sessions(source).await?;
    let data = build_session(&sessions)?;
    json_session::write_session_data(destination, &data).map_err(|error| {
        format!(
            "writing grammers JSON session {}: {error}",
            destination.display()
        )
    })?;
    tracing::info!(
        "Imported {} Telegram data-center key(s) from Telethon session {} (source left untouched)",
        sessions.len(),
        source.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telegram::session::JsonSession;
    use grammers_session::Session;

    fn fake_key() -> [u8; AUTH_KEY_LEN] {
        let mut key = [0u8; AUTH_KEY_LEN];
        for (index, byte) in key.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        key
    }

    async fn write_telethon_session(path: &Path, dc_id: i64, key: &[u8]) {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("create synthetic Telethon session");
        sqlx::query(
            "CREATE TABLE sessions (\
                dc_id INTEGER PRIMARY KEY, server_address TEXT, port INTEGER, \
                auth_key BLOB, takeout_id INTEGER\
             )",
        )
        .execute(&pool)
        .await
        .expect("create sessions table");
        sqlx::query(
            "INSERT INTO sessions (dc_id, server_address, port, auth_key) VALUES (?, ?, ?, ?)",
        )
        .bind(dc_id)
        .bind("149.154.167.41")
        .bind(443i64)
        .bind(key.to_vec())
        .execute(&pool)
        .await
        .expect("insert synthetic session row");
        pool.close().await;
    }

    #[tokio::test]
    async fn converts_telethon_session_to_json() {
        let directory = tempfile::tempdir().expect("tempdir");
        let source = directory.path().join("telegram_backup.session");
        let destination = directory.path().join("telegram_backup.json");
        let key = fake_key();
        write_telethon_session(&source, 2, &key).await;
        let source_before = std::fs::read(&source).expect("read source");

        convert_file(&source, &destination)
            .await
            .expect("convert session");

        let session = JsonSession::open(&destination).expect("open converted session");
        assert_eq!(session.home_dc_id().expect("home dc"), 2);
        let option = session
            .dc_option(2)
            .expect("dc option")
            .expect("dc 2 present");
        assert_eq!(option.auth_key, Some(key));
        assert_eq!(option.ipv4.ip(), &Ipv4Addr::new(149, 154, 167, 41));
        assert_eq!(option.ipv4.port(), 443);

        assert_eq!(
            std::fs::read(&source).expect("reread source"),
            source_before,
            "the Telethon database must not be modified"
        );
    }

    #[tokio::test]
    async fn existing_json_session_is_not_overwritten() {
        let directory = tempfile::tempdir().expect("tempdir");
        let source = directory.path().join("telegram_backup.session");
        let destination = directory.path().join("telegram_backup.json");
        write_telethon_session(&source, 2, &fake_key()).await;
        let source_before = std::fs::read(&source).expect("read source");

        // Simulate a session already created by a previous Rust login.
        let existing = JsonSession::open(&destination).expect("fresh session");
        existing.set_home_dc_id(5).await.expect("set home dc");
        drop(existing);

        convert_file(&source, &destination)
            .await
            .expect("conversion is idempotent");

        let session = JsonSession::open(&destination).expect("reopen session");
        assert_eq!(
            session.home_dc_id().expect("home dc"),
            5,
            "an existing JSON session must win over the Telethon file"
        );
        assert_eq!(
            std::fs::read(&source).expect("reread source"),
            source_before,
            "the Telethon database must not be modified"
        );
    }

    #[tokio::test]
    async fn rejects_short_auth_key() {
        let directory = tempfile::tempdir().expect("tempdir");
        let source = directory.path().join("telegram_backup.session");
        write_telethon_session(&source, 2, &[0xab; 32]).await;
        let error = read_sessions(&source)
            .await
            .expect_err("short key rejected");
        assert!(error.contains("no usable"), "unexpected error: {error}");
    }
}
