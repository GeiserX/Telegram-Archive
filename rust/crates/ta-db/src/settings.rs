//! Translate Python-style archive settings for either binary.
use crate::{Database, Error, Result};
use std::path::Path;
use url::Url;

impl Database {
    /// DATABASE_URL takes priority over DB_TYPE. The config parser has already
    /// resolved DATABASE_PATH, DATABASE_DIR, DB_PATH and BACKUP_PATH in order.
    pub async fn from_config(config: &ta_config::Config) -> Result<Self> {
        let url = archive_url(&config.database_path, |key| {
            config.database_option(key).map(str::to_owned)
        })?;
        crate::connect::with_timeout(&url, config.database_timeout).await
    }
}

pub(crate) fn archive_url(file: &Path, get: impl Fn(&str) -> Option<String>) -> Result<String> {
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
        // A blank port means unset, as everywhere else in the configuration.
        let port = get("POSTGRES_PORT")
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "5432".to_owned())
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
    sqlite_url(file)
}

/// Name a SQLite file as a URL that [`crate::connect`] opens as that exact
/// file on every OS. SQLx splits off the query, then percent-decodes the
/// filename, so only `%`, `?` and `#` are escaped. Drive letters, backslashes
/// and UNC prefixes stay native: a `file:` URL path would turn `C:\a` into
/// `/C:/a`, which Windows resolves as `C:\C:\a`, and drop a UNC server name.
pub fn sqlite_url(file: &Path) -> Result<String> {
    let path = std::path::absolute(file).map_err(|_| Error::InvalidUrl)?;
    let path = path.to_str().ok_or(Error::InvalidUrl)?;
    let mut url = String::from("sqlite:///");
    for c in path.chars() {
        match c {
            '%' => url.push_str("%25"),
            '?' => url.push_str("%3F"),
            '#' => url.push_str("%23"),
            c => url.push(c),
        }
    }
    Ok(url)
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

    #[test]
    fn a_blank_postgres_port_means_the_default() {
        for blank in ["", " "] {
            let url = archive_url(Path::new("unused"), |key| match key {
                "DB_TYPE" => Some("postgresql".to_owned()),
                "POSTGRES_PORT" => Some(blank.to_owned()),
                _ => None,
            })
            .unwrap();
            assert_eq!(Url::parse(&url).unwrap().port(), Some(5432), "{blank:?}");
        }
    }

    /// Windows paths only mean what they say on Windows; elsewhere they are
    /// relative names. Either way the URL must name the same absolute file.
    const WINDOWS_SHAPES: [&str; 8] = [
        r"C:\Users\RUNNER~1\AppData\Local\Temp\tmp1\work\data\backups\telegram_backup.db",
        r"C:\Users\José\Archivo Ünïcode\телеграм ✓.db",
        r"C:\data\literal%3F not a query.db",
        r"C:/Users/runneradmin/mixed\separators.db",
        r"D:\Archive Data\100% done?\chat #1.db",
        r"\\server\share\backups\telegram_backup.db",
        r"\\?\C:\Data\telegram_backup.db",
        r"\Users\rooted\telegram_backup.db",
    ];

    fn opened_file(url: &str) -> std::path::PathBuf {
        use std::str::FromStr;
        let rest = url.strip_prefix("sqlite:").unwrap();
        let target = crate::connect::sqlite_target(rest);
        let options = sqlx::sqlite::SqliteConnectOptions::from_str(target).unwrap();
        std::path::absolute(options.get_filename()).unwrap()
    }

    #[test]
    fn sqlite_url_names_the_same_file_on_every_os() {
        let dir = tempfile::tempdir().unwrap();
        let local = [
            "a b/telegram_backup.db",
            "100%/x?y#z.db",
            "PROGRA~1/x.db",
            "José Ünïcode/телеграм ✓.db",
            "literal%3F/x%25.db",
        ];
        let paths = WINDOWS_SHAPES
            .iter()
            .map(std::path::PathBuf::from)
            .chain(local.iter().map(|name| dir.path().join(name)));
        for path in paths {
            let url = sqlite_url(&path).unwrap();
            assert_eq!(
                opened_file(&url),
                std::path::absolute(&path).unwrap(),
                "{url}"
            );
        }
    }

    #[test]
    fn sqlite_url_keeps_native_path_text() {
        // A file: URL would rewrite separators, spaces and drive letters.
        for path in WINDOWS_SHAPES.map(std::path::Path::new) {
            let native = std::path::absolute(path).unwrap();
            let url = sqlite_url(path).unwrap();
            let expected = native.to_str().unwrap().replace('%', "%25");
            let expected = expected.replace('?', "%3F").replace('#', "%23");
            assert_eq!(url, format!("sqlite:///{expected}"));
        }
    }

    #[tokio::test]
    async fn sqlite_url_creates_files_with_reserved_characters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short PROGRA~1 Ünï").join("50% #1 %3F.db");
        Database::connect(&sqlite_url(&path).unwrap())
            .await
            .unwrap()
            .close()
            .await;
        assert!(path.is_file());
    }

    // Windows forbids `?` in file names; the round-trip test covers it there.
    #[cfg(unix)]
    #[tokio::test]
    async fn sqlite_filename_is_not_a_query() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data %3F?.db");
        let url = archive_url(&path, |_| None).unwrap();
        Database::connect(&url).await.unwrap().close().await;
        assert!(path.is_file());
    }
}

#[cfg(test)]
#[tokio::test]
async fn resolved_sqlite_configuration() {
    let dir = tempfile::tempdir().unwrap();
    for flag in ["0", "false"] {
        let file = dir.path().join(format!("archive-{flag}.db"));
        let url = format!("sqlite:///{}?immutable={flag}", file.display());
        let config = ta_config::Config::from_map([
            ("DATABASE_URL", url.as_str()),
            ("DATABASE_TIMEOUT", "2"),
        ])
        .unwrap();
        let Database::Sqlite(pool) = Database::from_config(&config).await.unwrap() else {
            panic!()
        };
        assert!(file.is_file());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("PRAGMA busy_timeout")
                .fetch_one(&pool)
                .await
                .unwrap(),
            2000
        );
    }
}
