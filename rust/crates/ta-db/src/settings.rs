//! Translate Python-style archive settings for either binary.
use crate::{Database, Error, Result};
use std::path::Path;
use url::Url;

impl Database {
    /// DATABASE_URL takes priority over DB_TYPE. The config parser has already
    /// resolved DATABASE_PATH, DATABASE_DIR, DB_PATH and BACKUP_PATH in order.
    pub async fn from_env(sqlite_file: &Path) -> Result<Self> {
        let url = archive_url(sqlite_file, |key| std::env::var(key).ok())?;
        Self::connect(&url).await
    }
}

fn archive_url(file: &Path, get: impl Fn(&str) -> Option<String>) -> Result<String> {
    if let Some(url) = get("DATABASE_URL").filter(|value| !value.is_empty()) {
        return Ok(url);
    }
    let setting = |key, default: &str| get(key).unwrap_or_else(|| default.to_owned());
    if matches!(
        setting("DB_TYPE", "").to_ascii_lowercase().as_str(),
        "postgres" | "postgresql"
    ) {
        let mut url = Url::parse("postgresql://localhost").map_err(|_| Error::InvalidUrl)?;
        let host = setting("POSTGRES_HOST", "localhost");
        if host.starts_with('/') {
            url.query_pairs_mut().append_pair("host", &host);
        } else {
            url.set_host(Some(&host)).map_err(|_| Error::InvalidUrl)?;
        }
        let port = setting("POSTGRES_PORT", "5432")
            .parse()
            .map_err(|_| Error::InvalidUrl)?;
        url.set_port(Some(port)).map_err(|_| Error::InvalidUrl)?;
        url.set_username(&setting("POSTGRES_USER", "telegram"))
            .map_err(|_| Error::InvalidUrl)?;
        url.set_password(Some(&setting("POSTGRES_PASSWORD", "")))
            .map_err(|_| Error::InvalidUrl)?;
        url.path_segments_mut()
            .map_err(|_| Error::InvalidUrl)?
            .push(&setting("POSTGRES_DB", "telegram_backup"));
        return Ok(url.to_string());
    }
    let path = std::path::absolute(file).map_err(|_| Error::InvalidUrl)?;
    let url = Url::from_file_path(path).map_err(|_| Error::InvalidUrl)?;
    Ok(format!("sqlite:///{}", url.path()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_url_wins_even_if_other_options_are_invalid() {
        let original = "sqlite+aiosqlite:///relative.db";
        let result = archive_url(Path::new("unused"), |key| {
            Some(
                if key == "DATABASE_URL" {
                    original
                } else {
                    "invalid"
                }
                .into(),
            )
        })
        .unwrap();
        assert_eq!(result, original);
    }

    #[test]
    fn fields_cannot_change_url_structure() {
        let url = archive_url(Path::new("unused"), |key| {
            Some(
                match key {
                    "DB_TYPE" => "PostgreSQL",
                    "POSTGRES_USER" => "a@b",
                    "POSTGRES_PASSWORD" => "a/b#c?",
                    "POSTGRES_DB" => "notes/2020",
                    _ => return None,
                }
                .to_owned(),
            )
        })
        .unwrap();
        let parsed = Url::parse(&url).unwrap();
        assert_eq!(parsed.host_str(), Some("localhost"));
        assert_eq!(parsed.path(), "/notes%2F2020");
        assert_eq!(parsed.username(), "a%40b");
        assert_eq!(parsed.password(), Some("a%2Fb%23c%3F"));
    }

    #[tokio::test]
    async fn sqlite_filename_is_not_a_query() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data %3F?.db");
        let url = archive_url(&path, |_| None).unwrap();
        Database::connect(&url).await.unwrap().close().await;
        assert!(path.is_file());
    }
}
