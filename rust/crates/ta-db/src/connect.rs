use crate::{Database, Error, Result, schema::Session};
use sqlx::{
    ConnectOptions, Connection,
    postgres::{PgConnectOptions, PgPoolOptions},
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
};
use std::{
    str::FromStr,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    time::Duration,
};

fn busy_timeout(seconds: f64) -> Duration {
    let secs = if seconds.is_finite() && seconds > 0.0 {
        seconds
    } else {
        60.0
    };
    Duration::from_millis((secs * 1000.0).clamp(1.0, i32::MAX as f64) as u64)
}

/// Parse SQLAlchemy PostgreSQL URLs for both health probes and archive access.
pub fn postgres_options(url: &str) -> Result<PgConnectOptions> {
    let (scheme, rest) = url.split_once("://").ok_or(Error::InvalidUrl)?;
    if !matches!(
        scheme,
        "postgres" | "postgresql" | "postgresql+asyncpg" | "postgres+asyncpg"
    ) {
        return Err(Error::InvalidUrl);
    }
    let rest = &recognized_query(&encoded_userinfo(rest)?)?;
    // The URL crate rejects userinfo without a hostname. SQLAlchemy allows
    // this for Unix sockets. Only fill that syntactic gap if SQLx really
    // selected a socket, so a bad path cannot silently fall back to TCP.
    if let Some((authority, path)) = rest.split_once('/')
        && authority.ends_with('@')
        && !authority.contains(['?', '#'])
    {
        let opts = PgConnectOptions::from_str(&format!("postgresql://{authority}localhost/{path}"))
            .map_err(|_| Error::InvalidUrl)?;
        if opts.get_socket().is_none() {
            return Err(Error::InvalidUrl);
        }
        return Ok(opts.extra_float_digits(None));
    }
    // SQLx asks for extra_float_digits at the start of a connection. PgBouncer
    // refuses that in its default configuration, and 9.x never asked.
    PgConnectOptions::from_str(&format!("postgresql://{rest}"))
        .map(|opts| opts.extra_float_digits(None))
        .map_err(|_| Error::InvalidUrl)
}

/// Split the userinfo the way 9.x did, through SQLAlchemy 2.0's `make_url`
/// (engine/url.py `_parse_url`). Its pattern starts with
/// `(?:(?P<username>[^:/]*)(?::(?P<password>[^@]*))?@)?`, so a password may
/// hold a raw `?`, `#` or `/` and ends at the first `@`. With no password,
/// the user ends at the last `@` before the first `:` or `/`. Both are
/// percent-decoded once, as `unquote` does, then encoded again, so SQLx reads
/// the same user and password and an encoded value is not encoded twice.
fn encoded_userinfo(rest: &str) -> Result<String> {
    use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
    let end = rest.find([':', '/']).unwrap_or(rest.len());
    let (user, password, host) = match rest[end..].strip_prefix(':') {
        Some(after) if after.contains('@') => {
            let (password, host) = after.split_once('@').unwrap_or_default();
            // `host:5433?sslmode=require&application_name=a@b` reads both as
            // a port and query, and as a password up to the `@`. Never guess
            // the target: digits up to the first `/` or `?` of a password that
            // holds a `?` are refused.
            let head = &password[..password.find(['/', '?']).unwrap_or(password.len())];
            if password.contains('?')
                && !head.is_empty()
                && head.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(Error::AmbiguousUrl);
            }
            (&rest[..end], Some(password), host)
        }
        _ => match rest[..end].rfind('@') {
            Some(at) => (&rest[..at], None, &rest[at + 1..]),
            None => return Ok(rest.to_owned()),
        },
    };
    // `db.invalid?sslmode=require&application_name=a@other.example` reads
    // both as a host and query, and as a user on another host. A raw `?` in
    // the user is refused, with or without a password.
    if user.contains('?') {
        return Err(Error::AmbiguousUrl);
    }
    // `make_url` would read a later raw `@` as part of the host name, which
    // no server has, so 9.x could not connect with such a URL either.
    if host[..host.find(['/', '?']).unwrap_or(host.len())].contains('@') {
        return Err(Error::InvalidUrl);
    }
    let encode = |raw: &str| {
        let decoded = percent_decode_str(raw).decode_utf8_lossy();
        utf8_percent_encode(&decoded, NON_ALPHANUMERIC).to_string()
    };
    let mut out = encode(user);
    if let Some(password) = password {
        out.push(':');
        out.push_str(&encode(password));
    }
    out.push('@');
    out.push_str(host);
    Ok(out)
}

/// Whether no raw `@` remains anywhere after the userinfo that
/// `encoded_userinfo` consumes (or anywhere in `rest` when it consumes none).
/// When a raw `@` remains, a password ending at a later `@` could have spilled
/// into host, port, path, or query, so callers hide the address and any driver
/// or server text.
fn postgres_url_unambiguous(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !matches!(
        scheme,
        "postgres" | "postgresql" | "postgresql+asyncpg" | "postgres+asyncpg"
    ) {
        return false;
    }
    let end = rest.find([':', '/']).unwrap_or(rest.len());
    let tail = match rest[end..].strip_prefix(':') {
        Some(after) if after.contains('@') => after.split_once('@').map_or(rest, |(_, host)| host),
        _ => match rest[..end].rfind('@') {
            Some(at) => &rest[at + 1..],
            None => rest,
        },
    };
    !tail.contains('@')
}

/// The query keys SQLx reads (sqlx-postgres 0.9 options/parse.rs).
fn sqlx_option(key: &str) -> bool {
    matches!(
        key,
        "sslmode"
            | "ssl-mode"
            | "sslrootcert"
            | "ssl-root-cert"
            | "ssl-ca"
            | "sslcert"
            | "ssl-cert"
            | "sslkey"
            | "ssl-key"
            | "statement-cache-capacity"
            | "host"
            | "hostaddr"
            | "port"
            | "dbname"
            | "user"
            | "password"
            | "application_name"
            | "options"
    ) || (key.starts_with("options[") && key.ends_with(']'))
}

/// asyncpg's `ssl` values (`SSLMode` in its connect_utils.py). 9.x passed
/// `?ssl=` to asyncpg unchanged, and asyncpg refused any other value.
const SSL_MODES: [&str; 6] = [
    "disable",
    "allow",
    "prefer",
    "require",
    "verify-ca",
    "verify-full",
];

/// Keep only the query keys SQLx reads (sqlx-postgres 0.9 options/parse.rs).
/// SQLx logs any other key at WARN with its value, so a key such as
/// `sslpassword` would print a secret once a logger is installed. The line
/// logged here does not print parts of the database URL. A command can read
/// the URL more than once, so the line comes once per process.
///
/// 9.x archives ask for TLS with asyncpg's `?ssl=require`, which SQLx does
/// not read. It becomes `sslmode`, so TLS stays enforced. 9.x could not
/// combine `ssl` with `sslmode`: asyncpg's `connect()` has no `sslmode`
/// parameter. So different values for `ssl`, `sslmode` and `ssl-mode` are
/// refused, and none of them silently wins.
fn recognized_query(rest: &str) -> Result<String> {
    let Some((base, query)) = rest.split_once('?') else {
        return Ok(rest.to_owned());
    };
    let query = query.split_once('#').map_or(query, |(query, _)| query);
    let pairs: Vec<_> = url::form_urlencoded::parse(query.as_bytes()).collect();
    let mut modes = pairs
        .iter()
        .filter(|(key, _)| matches!(&**key, "ssl" | "sslmode" | "ssl-mode"));
    if let Some((_, first)) = modes.next()
        && modes.any(|(_, value)| value != first)
    {
        return Err(Error::InvalidSsl);
    }
    let ssl = match pairs.iter().find(|(key, _)| key == "ssl") {
        Some((_, mode)) if SSL_MODES.contains(&&**mode) => Some(mode),
        Some(_) => return Err(Error::InvalidSsl),
        None => None,
    };
    static SAID: AtomicBool = AtomicBool::new(false);
    let mut kept = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in &pairs {
        let known = sqlx_option(key);
        let replaced = ssl.is_some() && matches!(&**key, "sslmode" | "ssl-mode");
        if key == "ssl" || replaced {
            continue;
        }
        if known {
            kept.append_pair(key, value);
        } else if log::log_enabled!(log::Level::Warn) && !SAID.swap(true, Relaxed) {
            log::warn!("ignoring an archive database URL option: it has no effect here");
        }
    }
    if let Some(mode) = ssl {
        // asyncpg's `allow` tries plaintext, then TLS. SQLx's `allow` never
        // tries TLS, so a TLS-only server would refuse it. `prefer` reaches
        // both kinds of server, and picks TLS when the server offers it.
        kept.append_pair("sslmode", if mode == "allow" { "prefer" } else { mode });
    }
    let kept = kept.finish();
    Ok(if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{kept}")
    })
}

#[test]
fn unrecognized_query_keys_never_reach_sqlx() {
    let secret = "pwzvxqj";
    let query = format!("sslmode=disable&sslpassword={secret}&options%5Bx%5D=1");
    let kept = recognized_query(&format!("u@db.invalid/archive?{query}")).unwrap();
    assert_eq!(
        kept,
        "u@db.invalid/archive?sslmode=disable&options%5Bx%5D=1"
    );
    let opts = postgres_options(&format!("postgresql://u@db.invalid/archive?{query}")).unwrap();
    assert!(!format!("{opts:?}").contains(secret));
}

#[test]
fn asyncpg_ssl_values_still_choose_the_tls_mode() {
    use sqlx::postgres::PgSslMode;
    let mode = |query: &str| {
        postgres_options(&format!(
            "postgresql+asyncpg://u@db.invalid/archive?{query}"
        ))
        .map(|opts| opts.get_ssl_mode())
    };
    assert!(matches!(mode("ssl=require"), Ok(PgSslMode::Require)));
    assert!(matches!(mode("ssl=verify-ca"), Ok(PgSslMode::VerifyCa)));
    assert!(matches!(mode("ssl=verify-full"), Ok(PgSslMode::VerifyFull)));
    assert!(matches!(mode("ssl=prefer"), Ok(PgSslMode::Prefer)));
    assert!(matches!(mode("ssl=allow"), Ok(PgSslMode::Prefer)));
    assert!(matches!(mode("ssl=disable"), Ok(PgSslMode::Disable)));
    // Different TLS settings are refused, so none silently wins.
    for query in [
        "sslmode=verify-full&ssl=require",
        "sslmode=disable&ssl=require",
        "ssl-mode=require&sslmode=disable",
        "ssl=require&ssl=disable",
    ] {
        assert!(matches!(mode(query), Err(Error::InvalidSsl)), "{query}");
    }
    // The same value twice is not a conflict.
    assert!(matches!(
        mode("sslmode=require&ssl=require"),
        Ok(PgSslMode::Require)
    ));
    assert_eq!(
        recognized_query("u@db.invalid/archive?ssl=require").unwrap(),
        "u@db.invalid/archive?sslmode=require"
    );
    // asyncpg 0.30+ refuses these, so 9.x never started with them.
    for value in ["true", "false", "1", "0", "no", ""] {
        assert!(
            matches!(mode(&format!("ssl={value}")), Err(Error::InvalidSsl)),
            "{value:?}"
        );
    }
}

#[test]
fn passwords_split_as_sqlalchemy_make_url_splits_them() {
    let login = |url: &str| {
        postgres_options(url).map(|opts| {
            (
                opts.get_username().to_owned(),
                format!("{opts:?}"),
                opts.get_host().to_owned(),
                opts.get_port(),
                opts.get_database().map(str::to_owned),
            )
        })
    };
    // make_url reads the password up to the first `@`, raw delimiters and all.
    for (url, password) in [
        (
            "postgresql://user:prefix?secret@db.invalid/db",
            "prefix?secret",
        ),
        ("postgresql://user:a#b/c?d@db.invalid/db", "a#b/c?d"),
        ("postgresql://user:p%40ss@db.invalid/db", "p@ss"),
        // Decoded once, as `unquote` does, never twice.
        ("postgresql://user:p%3Fw%2525d@db.invalid/db", "p?w%25d"),
    ] {
        let (user, debug, host, port, db) = login(url).unwrap();
        assert_eq!(
            (&*user, &*host, port),
            ("user", "db.invalid", 5432),
            "{url}"
        );
        assert_eq!(db.as_deref(), Some("db"), "{url}");
        assert!(
            debug.contains(&format!("password: Some({password:?})")),
            "{url}: {debug}"
        );
    }
    let (.., db) = login("postgresql://user:a?b@db.invalid:5433/db?sslmode=disable").unwrap();
    assert_eq!(db.as_deref(), Some("db"));
    // With no password, the user ends at the last `@` before the host.
    let (user, debug, host, port, _) = login("postgresql://us@er@db.invalid:5433/db").unwrap();
    assert_eq!((&*user, &*host, port), ("us@er", "db.invalid", 5433));
    // With none in the URL, the driver falls back to PGPASSWORD, as asyncpg
    // did in 9.x. The Windows CI runners set it.
    let fallback = std::env::var("PGPASSWORD").ok();
    assert!(
        debug.contains(&format!("password: {fallback:?}")),
        "{debug}"
    );
    for url in [
        "postgresql://role@db.invalid/archive",
        "postgresql://db.invalid:5433/archive",
        "postgresql://role:pw@[::1]:5433/archive",
        "postgresql://role@[::1]/archive",
    ] {
        assert!(login(url).is_ok(), "{url}");
    }
    // make_url would make `b@db.invalid` the host name, which 9.x could not
    // reach either.
    assert!(postgres_options("postgresql://user:a@b@db.invalid/db").is_err());
}

// A URL that reads both as `host:port?query` and as `user:password@host`
// is refused, and never connects to a guessed target.
#[cfg(test)]
fn refused_as_ambiguous(url: &str) {
    let error = postgres_options(url).unwrap_err();
    assert!(matches!(error, Error::AmbiguousUrl), "{url}: {error}");
    let text = error.to_string();
    assert!(text.contains("%3F") && text.contains("%40"), "{text}");
    assert!(
        !text.contains("db.invalid") && !text.contains("a@b"),
        "{text}"
    );
}

#[test]
fn a_port_followed_by_a_query_with_an_at_sign_is_refused() {
    refused_as_ambiguous("postgresql://db.invalid:5433?sslmode=require&application_name=a@b");
    refused_as_ambiguous("postgresql://db.invalid:5433/archive?ssl=require&application_name=a@b");
}

#[test]
fn a_port_followed_by_any_query_with_an_at_sign_is_refused() {
    refused_as_ambiguous(
        "postgresql://db.invalid:5433?extra=x&sslmode=require&application_name=a@b",
    );
}

#[test]
fn a_numeric_password_with_a_question_mark_is_refused() {
    refused_as_ambiguous("postgresql://user:1234?x@db.invalid/db");
}

// With a raw `?` before the `@`, a host and query also read as a user on
// another host, with or without a password.
#[test]
fn a_query_read_as_a_user_name_is_refused() {
    refused_as_ambiguous(
        "postgresql://db.invalid?sslmode=require&application_name=a@other.example",
    );
}

#[test]
fn a_query_read_as_a_user_name_and_password_is_refused() {
    refused_as_ambiguous("postgresql://db.invalid?application_name=a:b@other.example");
}

#[test]
fn a_database_path_before_the_query_keeps_host_and_tls_mode() {
    use sqlx::postgres::PgSslMode;
    let opts = postgres_options(
        "postgresql://db.invalid/archive?sslmode=require&application_name=a@other.example",
    )
    .unwrap();
    assert_eq!(
        (opts.get_host(), opts.get_database()),
        ("db.invalid", Some("archive"))
    );
    assert!(matches!(opts.get_ssl_mode(), PgSslMode::Require));
    assert_eq!(opts.get_application_name(), Some("a@other.example"));
}

#[test]
fn a_login_with_a_port_and_a_query_keeps_host_and_tls_mode() {
    use sqlx::postgres::PgSslMode;
    let opts = postgres_options(
        "postgresql://user:pw@db.invalid:5432?sslmode=require&application_name=a@b",
    )
    .unwrap();
    assert_eq!(
        (opts.get_username(), opts.get_host(), opts.get_port()),
        ("user", "db.invalid", 5432)
    );
    assert!(matches!(opts.get_ssl_mode(), PgSslMode::Require));
    assert_eq!(opts.get_application_name(), Some("a@b"));
}

#[test]
fn a_password_holding_a_query_keeps_the_9x_split() {
    let opts = postgres_options("postgresql://user:pw?sslmode=require@db.invalid/archive").unwrap();
    assert_eq!(
        (opts.get_username(), opts.get_host(), opts.get_database()),
        ("user", "db.invalid", Some("archive"))
    );
    assert!(format!("{opts:?}").contains(r#"password: Some("pw?sslmode=require")"#));
    // A port-like password with no `?` reads as no query, so it splits as 9.x did.
    let opts = postgres_options("postgresql://user:1234/abc@db.invalid/db").unwrap();
    assert!(format!("{opts:?}").contains(r#"password: Some("1234/abc")"#));
}

#[test]
fn valid_forms_including_at_in_db_name_keep_connecting() {
    // User with raw `@`
    let u = postgres_options("postgresql://us@er:pw@db.invalid/archive").unwrap();
    assert_eq!(
        (u.get_username(), u.get_host(), u.get_database()),
        ("us@er", "db.invalid", Some("archive"))
    );
    assert_eq!(
        safe_database_location("postgresql://us@er:pw@db.invalid/archive"),
        "postgresql://us@er:***@db.invalid:5432/archive"
    );
    // Forms that must keep connecting, including raw `@` in database name or query.
    for url in [
        "postgresql://user:p/w@db.invalid/archive",
        "postgresql://user:p?w@db.invalid/archive",
        "postgresql://user:p#w@db.invalid/archive",
        "postgresql://user:p%40ss@db.invalid/archive",
        "postgresql://user:pw@db.invalid/d%40b",
        "postgresql://user:pw@db.invalid/d@b",
        "postgresql+asyncpg://user@/archive?host=%2Ftmp%2Fpg",
        "postgresql://user:pw@db.invalid/archive?application_name=a@b",
        "postgresql://user:pw@db.invalid:5432?sslmode=require&application_name=a@b",
    ] {
        assert!(postgres_options(url).is_ok(), "must keep connecting: {url}");
    }
    // Forms with a remaining raw `@` after userinfo connect, with location hidden.
    for hidden in [
        "postgresql://user:pw@db.invalid/d@b",
        "postgresql://user:pw@db.invalid/archive?application_name=a@b",
        "postgresql://user:pw@db.invalid:5432?sslmode=require&application_name=a@b",
    ] {
        assert_eq!(
            safe_database_location(hidden),
            "<database URL hidden>",
            "{hidden}"
        );
    }
    // Raw `@` in password shifts host; 9.x/SQLAlchemy refused it as invalid URL.
    assert_eq!(
        postgres_options("postgresql://user:p@ss@db.invalid/archive").unwrap_err(),
        Error::InvalidUrl
    );
    assert_eq!(
        safe_database_location("postgresql://user:p@ss@db.invalid/archive"),
        "<database URL hidden>"
    );
}

#[tokio::test]
async fn ambiguous_postgres_urls_hide_location_and_open_error() {
    for (url, secret) in [
        ("postgresql://alice:p@qkz/vxj?r@127.0.0.1:1/a", "qkzvxj"),
        ("postgresql:///alice:qkz?vxj@127.0.0.1:1/a", "qkzvxj"),
        ("postgresql://al/ice:qkz?vxj@127.0.0.1:1/a", "qkzvxj"),
        ("postgresql:///alice:qkzvxj@127.0.0.1:1/db", "qkzvxj"),
        ("postgresql://al/ice:qkzvxj@127.0.0.1:1/db", "qkzvxj"),
        ("postgresql://alice:p@qkz/vxj@127.0.0.1:1/db", "qkzvxj"),
        ("postgresql://alice:p@qkz?vxj@127.0.0.1:1/db", "qkzvxj"),
        ("postgresql://alice:p@qkz?host=vxj@127.0.0.1:1/db", "qkzvxj"),
        ("postgresql://alice:p@qkz?user=vxj@127.0.0.1:1/db", "qkzvxj"),
    ] {
        assert_eq!(
            safe_database_location(url),
            "<database URL hidden>",
            "{url}"
        );
        let err = match postgres_options(url) {
            Ok(opts) => postgres(
                opts.disable_statement_logging(),
                Duration::from_secs(1),
                postgres_url_unambiguous(url),
                false,
            )
            .await
            .unwrap_err(),
            Err(e) => e,
        };
        let text = format!("{err} {err:?}");
        for start in 0..secret.len().saturating_sub(2) {
            let piece = &secret[start..start + 3];
            assert!(!text.contains(piece), "leaked {piece:?} for {url}: {text}");
        }
        if matches!(err, Error::OpenAt { .. }) {
            assert!(
                text.contains("<database URL hidden>")
                    && text.contains("percent-encode @ / ? # in the password"),
                "ambiguous OpenAt must hide target and give advice for {url}: {text}"
            );
        }
    }

    let ctrl = postgres_options("postgresql://al%0Aice:pw@db.invalid/arch%1Bive").unwrap();
    let target = postgres_target(&ctrl);
    assert!(
        !target.chars().any(char::is_control),
        "control char in {target:?}"
    );
    assert_eq!(target, "al ice@db.invalid:5432/arch ive");

    let sqlite_err = open_failed("bad\x1bpath\n.db", "no such file", Error::Open);
    let sqlite_text = sqlite_err.to_string();
    assert!(
        !sqlite_text.chars().any(char::is_control),
        "control char in SQLite open error: {sqlite_text:?}"
    );
}

#[test]
fn generated_special_chars_in_secret_never_leak_any_3char_piece() {
    let secret = "qkzvxj";
    let specials = ["/", "?", "#", ":", "@", "9"];
    let pieces: Vec<&str> = (0..secret.len() - 2).map(|i| &secret[i..i + 3]).collect();
    let mut variants = Vec::new();
    // Insert 1 special at every position 0..=6
    for pos in 0..=secret.len() {
        for sp in specials {
            let mut v = String::with_capacity(secret.len() + 1);
            v.push_str(&secret[..pos]);
            v.push_str(sp);
            v.push_str(&secret[pos..]);
            variants.push(v);
        }
    }
    // Insert 2 specials at every ordered pair of positions 0..=6
    for p1 in 0..=secret.len() {
        for s1 in specials {
            for p2 in p1..=secret.len() {
                for s2 in specials {
                    let mut v = String::with_capacity(secret.len() + 2);
                    v.push_str(&secret[..p1]);
                    v.push_str(s1);
                    v.push_str(&secret[p1..p2]);
                    v.push_str(s2);
                    v.push_str(&secret[p2..]);
                    variants.push(v);
                }
            }
        }
    }
    let templates = [
        "postgresql://alice:{}@db.invalid:5432/archive",
        "postgresql:///alice:{}@db.invalid:5432/archive",
        "postgresql://al/ice:{}@db.invalid:5432/archive",
    ];
    for tmpl in templates {
        for v in &variants {
            let url = tmpl.replace("{}", v);
            let loc = safe_database_location(&url);
            let open_text = postgres_options(&url).ok().map(|opts| {
                let simulated = sqlx::Error::Protocol(format!(
                    "database \"{}\" on \"{}\" for role \"{}\" does not exist",
                    opts.get_database().unwrap_or_default(),
                    opts.get_host(),
                    opts.get_username(),
                ));
                let err = postgres_open_failed(&opts, postgres_url_unambiguous(&url), simulated);
                format!("{err} {err:?}")
            });
            for piece in &pieces {
                assert!(
                    !loc.contains(piece),
                    "safe_database_location leaked {piece:?} for {url}: {loc}"
                );
                if let Some(ref text) = open_text {
                    assert!(
                        !text.contains(piece),
                        "postgres_open_failed leaked {piece:?} for {url}: {text}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_plain_url_keeps_its_port_and_tls_mode() {
    use sqlx::postgres::PgSslMode;
    let opts = postgres_options("postgresql://user:pw@db.invalid:5432/db?sslmode=require").unwrap();
    assert_eq!((opts.get_host(), opts.get_port()), ("db.invalid", 5432));
    assert!(matches!(opts.get_ssl_mode(), PgSslMode::Require));
}

#[test]
fn a_question_mark_in_a_word_password_keeps_the_9x_split() {
    let opts = postgres_options("postgresql://user:p?ss@db.invalid/db").unwrap();
    assert_eq!(opts.get_host(), "db.invalid");
    assert!(format!("{opts:?}").contains(r#"password: Some("p?ss")"#));
}

/// PgBouncer refuses a connection that asks for extra_float_digits.
#[test]
fn no_postgres_url_asks_for_extra_float_digits() {
    for url in [
        "postgresql://user:pw@db.invalid:5432/archive",
        "postgresql+asyncpg://user@db.invalid/archive?ssl=require",
        "postgresql:///archive?host=/tmp/pg&user=test",
        "postgresql+asyncpg://test:pw@/archive?host=%2Ftmp%2Fpg",
    ] {
        let opts = format!("{:?}", postgres_options(url).unwrap());
        assert!(opts.contains("extra_float_digits: None"), "{url}: {opts}");
    }
}

#[test]
fn sqlalchemy_socket_url_preserves_role_and_socket() {
    let opts =
        postgres_options("postgresql+asyncpg://test%20role@/archive?host=%2Ftmp%2Fpg").unwrap();
    assert_eq!(opts.get_username(), "test role");
    assert_eq!(opts.get_database(), Some("archive"));
    assert_eq!(opts.get_socket().unwrap(), std::path::Path::new("/tmp/pg"));
    assert!(postgres_options("postgresql://test@/archive").is_err());
    let opts = postgres_options("postgres://test@db.invalid:5433/other").unwrap();
    assert_eq!(opts.get_host(), "db.invalid");
    assert_eq!(opts.get_port(), 5433);
}

/// Accept Python database URLs, including async driver names. In particular
/// sqlite:///name is relative and sqlite:////dir/name is absolute. For a
/// viewer that must never create a file, specify ?mode=ro.
pub async fn connect(url: &str) -> Result<Database> {
    let timeout = ta_config::environment::var("DATABASE_TIMEOUT").unwrap_or_default();
    with_timeout(url, timeout.trim().parse().unwrap_or(60.0)).await
}

/// DB_ECHO=true logs the text of each statement, as in 9.x. Only LOG_LEVEL
/// CRITICAL (or FATAL) hides these lines, which 9.x still prints there.
/// SQLx never gives it the bound values. The logger prints these lines as INFO.
fn echo<O: ConnectOptions>(options: O) -> O {
    let echo = ta_config::environment::var("DB_ECHO").unwrap_or_default();
    if !echo.eq_ignore_ascii_case("true") {
        return options.disable_statement_logging();
    }
    options
        .log_statements(log::LevelFilter::Error)
        .log_slow_statements(log::LevelFilter::Off, Duration::MAX)
}

/// What [`with_timeout`] would open, parsed without opening anything.
pub(crate) enum Target<'a> {
    Sqlite(&'a str, Box<SqliteConnectOptions>),
    Postgres(Box<PgConnectOptions>),
}

pub(crate) fn target(url: &str) -> Result<Target<'_>> {
    let (scheme, rest) = url.split_once(':').ok_or(Error::InvalidUrl)?;
    match scheme {
        "sqlite" | "sqlite+aiosqlite" => {
            let target = sqlite_target(rest);
            let path = target.split_once('?').map_or(target, |(path, _)| path);
            if path.is_empty() {
                return Err(Error::InvalidUrl);
            }
            let options = SqliteConnectOptions::from_str(target).map_err(|_| Error::InvalidUrl)?;
            Ok(Target::Sqlite(target, Box::new(options)))
        }
        "postgres" | "postgresql" | "postgresql+asyncpg" | "postgres+asyncpg"
            if rest.starts_with("//") =>
        {
            Ok(Target::Postgres(Box::new(postgres_options(url)?)))
        }
        _ => Err(Error::InvalidUrl),
    }
}

pub(crate) async fn with_timeout(url: &str, timeout: f64) -> Result<Database> {
    open(url, timeout, false).await
}

/// `viewer` plans every PostgreSQL query for its own request, see [`postgres`].
pub(crate) async fn open(url: &str, timeout: f64, viewer: bool) -> Result<Database> {
    let db = match target(url)? {
        Target::Sqlite(target, options) => sqlite(target, *options, timeout, ACQUIRE).await,
        Target::Postgres(opts) => {
            postgres(echo(*opts), ACQUIRE, postgres_url_unambiguous(url), viewer).await
        }
    }?;
    match &db {
        Database::Sqlite(pool) => {
            // A lock or a read-only file often shows only here, on the first
            // read. Name the file with the advice, as an open failure does.
            let named = |error: Error| match error {
                Error::Busy | Error::Locked | Error::ReadOnly | Error::Full => open_failed(
                    pool.connect_options().get_filename().display(),
                    error.to_string(),
                    error,
                ),
                error => error,
            };
            let mut conn = pool.acquire().await.map_err(|e| named(e.into()))?;
            Session::Sqlite(&mut conn)
                .check_revision()
                .await
                .map_err(named)?;
            // SQLx normally returns a dropped connection in a background task.
            // An immediate legacy upgrade could open a second connection and
            // contend with the revision reader for the exclusive WAL lock.
            conn.return_to_pool().await;
        }
        Database::Postgres(pool) => {
            Session::Postgres(&mut *pool.acquire().await?)
                .check_revision()
                .await?
        }
    }
    Ok(db)
}

async fn sqlite(
    target: &str,
    options: SqliteConnectOptions,
    timeout: f64,
    acquire: Duration,
) -> Result<Database> {
    let (_, params) = target.split_once('?').unwrap_or((target, ""));
    let mut options = echo(options)
        .busy_timeout(busy_timeout(timeout))
        .pragma("cache_size", "-64000");
    let file = sqlite_file(&options)?;
    let memory = file.is_none();
    // SQLx already implements explicit modes. Never override mode=rw/ro
    // with CREATE, even when the path or parameters are percent-encoded.
    let mut create = true;
    for (key, value) in url::form_urlencoded::parse(params.as_bytes()) {
        match key.as_ref() {
            "mode" => create &= value == "rwc",
            "immutable" if matches!(value.as_ref(), "1" | "true") => create = false,
            _ => {}
        }
    }
    if let Some(file) = file {
        options = options.filename(file);
    }
    if !memory && create {
        if let Some(parent) = options.get_filename().parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| open_io(options.get_filename().display(), error))?;
        }
        options = options.create_if_missing(true);
    }
    // A new archive starts in WAL, as every archive 9.x wrote did. An
    // existing file keeps its journal mode, so a read-only viewer and a file
    // where WAL cannot work are never changed. synchronous=NORMAL is safe only
    // in WAL: with a rollback journal it can corrupt the file on power loss,
    // so such a file keeps SQLite's FULL, as it did under 9.x.
    if !memory && create && is_empty(options.get_filename()) {
        options = options.journal_mode(SqliteJournalMode::Wal);
    }
    // WAL initialization can wait for SQLite's full busy timeout. Let
    // SQLite report its error before SQLx replaces it with PoolTimedOut.
    // Allow a little extra time to start the worker and return the result.
    let acquire = acquire.max(busy_timeout(timeout) + Duration::from_secs(1));
    let mut pool = SqlitePoolOptions::new()
        .acquire_timeout(acquire)
        .after_connect(|conn, _| {
            Box::pin(async move {
                let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
                    .fetch_one(&mut *conn)
                    .await?;
                if mode.eq_ignore_ascii_case("wal") {
                    sqlx::query("PRAGMA synchronous=NORMAL")
                        .execute(&mut *conn)
                        .await?;
                }
                Ok(())
            })
        });
    if memory {
        pool = pool
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None);
    }
    let target = options.get_filename().to_path_buf();
    pool.connect_with(options)
        .await
        .map(Database::Sqlite)
        .map_err(|error| {
            // SQLITE_NOTADB stays its own error: status reports such a file
            // with the 9.x diagnostic.
            match crate::sqlite_code(&error) {
                Some(code) if code & 0xff == 26 => Error::NotDatabase,
                // A non-creating open also reports CANTOPEN for a missing
                // archive. A failed permission check must not look missing.
                Some(code)
                    if code & 0xff == 14
                        && !create
                        && !memory
                        && matches!(target.try_exists(), Ok(false)) =>
                {
                    let kind = Error::SqliteNotFound(code);
                    open_failed(target.display(), kind.to_string(), kind)
                }
                _ => open_failed(target.display(), sqlx_cause(&error), error.into()),
            }
        })
}

/// A missing file, or an empty one an installer made, has no journal mode yet.
fn is_empty(file: &std::path::Path) -> bool {
    match std::fs::metadata(file) {
        Ok(meta) => meta.len() == 0,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// SQLx's own default. Tests pass a shorter one.
const ACQUIRE: Duration = Duration::from_secs(30);
/// Bounds the one diagnostic attempt made after a pool timeout.
const PROBE: Duration = Duration::from_secs(5);

fn postgres_open_failed(opts: &PgConnectOptions, safe: bool, error: sqlx::Error) -> Error {
    if safe {
        let cause = sqlx_cause(&error);
        open_failed(postgres_target(opts), cause, error.into())
    } else {
        let kind: Error = error.into();
        let cause = format!("{kind}; percent-encode @ / ? # in the password");
        open_failed("<database URL hidden>", cause, kind)
    }
}

async fn postgres(
    opts: PgConnectOptions,
    acquire: Duration,
    safe: bool,
    viewer: bool,
) -> Result<Database> {
    let pool = PgPoolOptions::new()
        .max_connections(15)
        .acquire_timeout(acquire)
        .after_connect(move |conn, _| {
            Box::pin(async move {
                sqlx::query("SET TIME ZONE 'UTC'")
                    .execute(&mut *conn)
                    .await?;
                if viewer {
                    custom_plans(conn).await?;
                }
                Ok(())
            })
        })
        .connect_with(opts.clone())
        .await;
    match pool {
        Ok(pool) => Ok(Database::Postgres(pool)),
        // The pool retries a failed connection until its acquire timeout and
        // then reports only the timeout. One bounded direct attempt names the
        // real cause: refused, wrong password, TLS. A server that accepts and
        // then stalls keeps the timeout as the cause.
        Err(sqlx::Error::PoolTimedOut) => {
            let probe = async {
                match opts.connect().await {
                    Ok(conn) => {
                        let _ = conn.close().await;
                        None
                    }
                    Err(error) => Some(error),
                }
            };
            let error = tokio::time::timeout(PROBE, probe)
                .await
                .ok()
                .flatten()
                .unwrap_or(sqlx::Error::PoolTimedOut);
            Err(postgres_open_failed(&opts, safe, error))
        }
        Err(error) => Err(postgres_open_failed(&opts, safe, error)),
    }
}

/// After five runs PostgreSQL can keep one plan for every value of a query.
/// The viewer's searches need the plan of the word and chats asked for. This
/// is a statement, because a connection pooler refuses a startup parameter it
/// does not know. A server that refuses it, such as one before version 12,
/// only plans as before.
async fn custom_plans(conn: &mut sqlx::PgConnection) -> sqlx::Result<()> {
    match sqlx::query("SET plan_cache_mode = force_custom_plan")
        .execute(conn)
        .await
    {
        Ok(_) | Err(sqlx::Error::Database(_)) => Ok(()),
        Err(error) => Err(error),
    }
}

fn open_io(target: impl ToString, error: std::io::Error) -> Error {
    let kind = match error.kind() {
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
            Error::PermissionDenied
        }
        _ => Error::Open,
    };
    open_failed(target, error, kind)
}

fn open_failed(target: impl ToString, cause: impl ToString, kind: Error) -> Error {
    Error::OpenAt {
        target: sanitize_display(&target.to_string()),
        cause: cause.to_string(),
        kind: Box::new(kind),
    }
}

/// The driver's own words. A database error keeps only its message, so no
/// error wrapper can echo connection details.
/// A SQLite code with known advice adds that advice.
fn sqlx_cause(error: &sqlx::Error) -> String {
    let cause = match error {
        sqlx::Error::Database(e) => e.message().to_owned(),
        e => e.to_string(),
    };
    match crate::sqlite_code(error).and_then(Error::sqlite) {
        Some(advice) => format!("{cause}; {advice}"),
        None => cause,
    }
}

fn sanitize_display(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Name a server without its password or query string.
fn postgres_target(opts: &PgConnectOptions) -> String {
    let host = match opts.get_socket() {
        Some(socket) => sanitize_display(&socket.display().to_string()),
        None => sanitize_display(opts.get_host()),
    };
    format!(
        "{}@{host}:{}/{}",
        sanitize_display(opts.get_username()),
        opts.get_port(),
        sanitize_display(opts.get_database().unwrap_or_default())
    )
}

/// Format a database URL strictly from its parsed connection options, with no
/// password, no query string, and control characters replaced by spaces.
pub fn safe_database_location(url: &str) -> String {
    if postgres_url_unambiguous(url)
        && let Ok(opts) = postgres_options(url)
    {
        let host = match opts.get_socket() {
            Some(socket) => sanitize_display(&socket.display().to_string()),
            None => {
                let h = sanitize_display(opts.get_host());
                if h.contains(':') && !h.starts_with('[') {
                    format!("[{h}]")
                } else {
                    h
                }
            }
        };
        return format!(
            "postgresql://{}:***@{host}:{}/{}",
            sanitize_display(opts.get_username()),
            opts.get_port(),
            sanitize_display(opts.get_database().unwrap_or_default())
        );
    }
    if let Some(("sqlite" | "sqlite+aiosqlite", rest)) = url.split_once(':') {
        let target = sqlite_target(rest);
        let path = target.split_once('?').map_or(target, |(p, _)| p);
        if !path.is_empty()
            && let Ok(opts) = SqliteConnectOptions::from_str(target)
        {
            return match sqlite_file(&opts) {
                Ok(Some(file)) => sanitize_display(&file.display().to_string()),
                Ok(None) => ":memory:".to_owned(),
                Err(_) => "<database URL hidden>".to_owned(),
            };
        }
    }
    "<database URL hidden>".to_owned()
}

pub(crate) fn sqlite_target(rest: &str) -> &str {
    rest.strip_prefix("///")
        .or_else(|| rest.strip_prefix("//"))
        .unwrap_or(rest)
}

/// The file a SQLite target opens, as SQLx parsed it, or `None` for a memory
/// database. SQLx reads only a raw `:memory:` or `mode=memory` as memory and
/// percent-decodes any other name to a file, which `connect` makes absolute.
/// The `memdb` VFS keeps the data in memory whatever file it names.
pub(crate) fn sqlite_file(opts: &SqliteConnectOptions) -> Result<Option<std::path::PathBuf>> {
    // Render without the name: SQLx cannot render every file name as a URL.
    let memory = opts
        .clone()
        .filename("x")
        .to_url_lossy()
        .query_pairs()
        .any(|(key, value)| {
            (key == "mode" && value == "memory") || (key == "vfs" && value == "memdb")
        });
    if memory {
        return Ok(None);
    }
    std::path::absolute(opts.get_filename())
        .map(Some)
        .map_err(|error| open_io(opts.get_filename().display(), error))
}

/// Whether SQLite options open a memory database, which a second pool cannot
/// share.
pub fn sqlite_in_memory(opts: &SqliteConnectOptions) -> bool {
    matches!(sqlite_file(opts), Ok(None))
}

/// Report the Alembic stamp without creating a database or running the
/// startup migration. Never infer a stamp from an unstamped schema.
pub async fn read_stamp(url: &str) -> Result<Option<String>> {
    Ok(read_migration_status(url).await?.revision)
}

#[derive(Debug)]
pub struct MigrationStatus {
    pub revision: Option<String>,
    pub pending_indexes: Vec<&'static str>,
}

/// Inspect the stamp and optional change-feed indexes on one read-only connection.
pub async fn read_migration_status(url: &str) -> Result<MigrationStatus> {
    let seconds = ta_config::environment::var("DATABASE_TIMEOUT").unwrap_or_default();
    let limit = busy_timeout(seconds.trim().parse().unwrap_or(60.0));
    tokio::time::timeout(limit, read_stamp_inner(url, limit))
        .await
        .map_err(|_| Error::Open)?
}

fn pending_indexes(
    names: impl IntoIterator<Item = &'static str>,
    ready: impl Fn(&str) -> bool,
) -> Vec<&'static str> {
    names.into_iter().filter(|name| !ready(name)).collect()
}

async fn read_stamp_inner(url: &str, limit: Duration) -> Result<MigrationStatus> {
    match url.split_once(':') {
        Some(("sqlite" | "sqlite+aiosqlite", rest)) => {
            let opts = SqliteConnectOptions::from_str(sqlite_target(rest))
                .map_err(|_| Error::InvalidUrl)?;
            // A memory database has no stamp: never report its emptiness as
            // the state of the file it names. Read the file `connect` opens.
            let Some(file) = sqlite_file(&opts)? else {
                return Err(Error::InvalidUrl);
            };
            let opts = opts
                .filename(file)
                .disable_statement_logging()
                .busy_timeout(limit)
                .read_only(true)
                .create_if_missing(false);
            let target = opts.get_filename().display().to_string();
            let failed = |cause: String| open_failed(&target, cause, Error::Open);
            if !opts.get_filename().is_file() {
                return Err(failed("no such file".into()));
            }
            let mut conn = opts.connect().await.map_err(|e| failed(e.to_string()))?;
            // Read the header now, so a file that is not a database names
            // itself instead of failing later as an anonymous query error.
            sqlx::query("SELECT count(*) FROM main.sqlite_schema")
                .execute(&mut conn)
                .await
                .map_err(|e| failed(e.to_string()))?;
            let mut tx = conn.begin().await?;
            let revision = Session::Sqlite(&mut tx).stamp().await?;
            let pending_indexes = if revision.as_deref() == Some(crate::HEAD) {
                let indexes = crate::schema::sqlite_indexes(&mut tx).await?;
                pending_indexes(crate::OPTIONAL_INDEXES, |name| {
                    indexes.iter().any(|i| i == name)
                })
            } else {
                Vec::new()
            };
            tx.commit().await?;
            Ok(MigrationStatus {
                revision,
                pending_indexes,
            })
        }
        Some(("postgres" | "postgresql" | "postgresql+asyncpg" | "postgres+asyncpg", _)) => {
            let opts = postgres_options(url)?.disable_statement_logging();
            let safe = postgres_url_unambiguous(url);
            let failed = |e: sqlx::Error| postgres_open_failed(&opts, safe, e);
            let mut conn = opts.connect().await.map_err(failed)?;
            sqlx::query("SET default_transaction_read_only = on")
                .execute(&mut conn)
                .await
                .map_err(failed)?;
            let mut tx = conn.begin().await?;
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                .execute(&mut *tx)
                .await?;
            let mut session = Session::Postgres(&mut tx);
            let revision = session.stamp().await?;
            // Avoid probing legacy tables for an unstamped or older archive.
            let pending_indexes = if revision.as_deref() == Some(crate::HEAD) {
                let schema = session.inspect().await?;
                pending_indexes(crate::POSTGRES_CHANGE_INDEXES, |name| {
                    schema.has_index(name)
                })
            } else {
                Vec::new()
            };
            tx.commit().await?;
            Ok(MigrationStatus {
                revision,
                pending_indexes,
            })
        }
        _ => Err(Error::InvalidUrl),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn distinguish_invalid_sqlite_from_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        let url = format!("sqlite:///{}?mode=rw", path.display());
        assert!(matches!(
            connect(&url).await.unwrap_err(),
            Error::OpenAt { .. }
        ));
        std::fs::write(&path, b"invalid SQLite fixture").unwrap();
        assert_eq!(connect(&url).await.unwrap_err(), Error::NotDatabase);
        assert_eq!(std::fs::read(path).unwrap(), b"invalid SQLite fixture");
    }

    #[tokio::test]
    async fn a_sqlite_open_error_names_the_path_and_the_cause() {
        let dir = tempfile::tempdir().unwrap();
        // A directory cannot be opened as a database file. The name holds
        // characters the URL escapes, so only the plain path matches. A
        // Windows file name cannot hold `?`, so `#` stands in there.
        let name = if cfg!(windows) {
            "100% done# Ünï"
        } else {
            "100% done? Ünï"
        };
        let path = dir.path().join(name);
        std::fs::create_dir(&path).unwrap();
        let url = format!("{}?mode=rw", crate::sqlite_url(&path).unwrap());
        let message = connect(&url).await.unwrap_err().to_string();
        let shown = std::path::absolute(&path).unwrap();
        let prefix = format!("could not open archive database {}: ", shown.display());
        assert!(message.starts_with(&prefix), "{message}");
        assert!(!message.contains("?mode=rw"), "{message}");
        assert!(
            message.contains("unable to open database file"),
            "{message}"
        );
    }

    async fn journal(url: &str) -> (String, i64) {
        let Database::Sqlite(pool) = connect(url).await.unwrap() else {
            panic!()
        };
        let mut conn = pool.acquire().await.unwrap();
        let mode = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        let sync = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        (mode, sync)
    }

    #[tokio::test]
    async fn a_new_sqlite_archive_starts_in_wal_and_an_old_one_keeps_its_journal() {
        let dir = tempfile::tempdir().unwrap();
        let url = |name: &str| crate::sqlite_url(&dir.path().join(name)).unwrap();
        // 1 is NORMAL, 2 is FULL.
        assert_eq!(journal(&url("new.db")).await, ("wal".into(), 1));
        std::fs::write(dir.path().join("provisioned.db"), b"").unwrap();
        assert_eq!(journal(&url("provisioned.db")).await, ("wal".into(), 1));
        // A file in a rollback journal is left in it, and keeps FULL.
        let old = dir.path().join("old.db");
        let mut conn = SqliteConnectOptions::new()
            .filename(&old)
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        sqlx::raw_sql("CREATE TABLE t(x); DROP TABLE t;")
            .execute(&mut conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
        assert_eq!(journal(&url("old.db")).await, ("delete".into(), 2));
        // A reader of a WAL archive changes nothing and gets NORMAL.
        let ro = format!("{}?mode=ro", url("new.db"));
        assert_eq!(journal(&ro).await, ("wal".into(), 1));
    }

    #[tokio::test]
    async fn sqlite_failures_carry_their_own_advice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("advice.db");
        let url = crate::sqlite_url(&path).unwrap();
        let Database::Sqlite(pool) = connect(&url).await.unwrap() else {
            panic!()
        };
        sqlx::raw_sql("CREATE TABLE t(x)")
            .execute(&pool)
            .await
            .unwrap();
        // 5: another connection holds the write lock past the busy timeout.
        let Database::Sqlite(quick) = with_timeout(&url, 0.001).await.unwrap() else {
            panic!()
        };
        let mut holder = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO t VALUES(1)")
            .execute(&mut *holder)
            .await
            .unwrap();
        let busy = sqlx::query("INSERT INTO t VALUES(2)")
            .execute(&quick)
            .await
            .unwrap_err();
        assert_eq!(Error::from(busy), Error::Busy);
        holder.rollback().await.unwrap();
        // 8: a read-only open refuses writes.
        let Database::Sqlite(ro) = connect(&format!("{url}?mode=ro")).await.unwrap() else {
            panic!()
        };
        let readonly = sqlx::query("INSERT INTO t VALUES(3)")
            .execute(&ro)
            .await
            .unwrap_err();
        assert_eq!(Error::from(readonly), Error::ReadOnly);
        // 13: the file may not grow.
        let mut conn = SqliteConnectOptions::new()
            .filename(&path)
            .connect()
            .await
            .unwrap();
        let pages: i64 = sqlx::query_scalar("PRAGMA page_count")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA max_page_count={pages}"
        )))
        .execute(&mut conn)
        .await
        .unwrap();
        let full = sqlx::query("INSERT INTO t VALUES(zeroblob(1000000))")
            .execute(&mut conn)
            .await
            .unwrap_err();
        assert_eq!(Error::from(full), Error::Full);
        conn.close().await.unwrap();
        // Other failures keep the plain message.
        let other = sqlx::query("INSERT INTO missing VALUES(1)")
            .execute(&pool)
            .await
            .unwrap_err();
        assert_eq!(Error::from(other), Error::Sql);
    }

    #[tokio::test]
    async fn sqlite_busy_budget_can_exceed_the_pool_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locked.db");
        let mut holder = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        sqlx::query("BEGIN EXCLUSIVE")
            .execute(&mut holder)
            .await
            .unwrap();
        let url = crate::sqlite_url(&path).unwrap();
        // Scale down the production 30s pool and 60s busy deadlines.
        let Target::Sqlite(name, options) = target(&url).unwrap() else {
            unreachable!()
        };
        let error = sqlite(name, *options, 0.1, Duration::from_millis(50))
            .await
            .unwrap_err()
            .to_string();
        holder.close().await.unwrap();
        assert!(error.contains(&Error::Busy.to_string()), "{error}");
    }

    #[tokio::test]
    async fn locked_empty_archive_reports_lock_before_pool_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.db");
        let mut holder = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        sqlx::query("BEGIN EXCLUSIVE")
            .execute(&mut holder)
            .await
            .unwrap();
        assert_eq!(path.metadata().unwrap().len(), 0);
        let url = crate::sqlite_url(&path).unwrap();
        let message = tokio::time::timeout(Duration::from_secs(3), with_timeout(&url, 0.001))
            .await
            .expect("locked SQLite open outlasted the busy timeout")
            .unwrap_err()
            .to_string();
        holder.close().await.unwrap();
        assert!(
            message.starts_with(&format!(
                "could not open archive database {}: ",
                path.display()
            )),
            "{message}"
        );
        assert!(
            message.contains(&Error::Busy.to_string()) && !message.contains("pool timed out"),
            "{message}"
        );
        assert!(
            message.contains("local disk") && message.contains("PostgreSQL"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn a_locked_archive_names_the_file_and_the_advice_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("held.db");
        // A rollback journal, where an exclusive lock also stops readers.
        let mut holder = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        sqlx::raw_sql("CREATE TABLE t(x); BEGIN EXCLUSIVE; INSERT INTO t VALUES(1);")
            .execute(&mut holder)
            .await
            .unwrap();
        let url = crate::sqlite_url(&path).unwrap();
        let message = with_timeout(&url, 0.001).await.unwrap_err().to_string();
        let shown = std::path::absolute(&path).unwrap();
        let prefix = format!("could not open archive database {}: ", shown.display());
        assert!(message.starts_with(&prefix), "{message}");
        assert!(message.contains(&Error::Busy.to_string()), "{message}");
        holder.close().await.unwrap();
    }

    /// SQLite must create a WAL archive's -shm file before its first read, so
    /// a WAL archive in a folder it cannot write does not open at all, in
    /// 9.14.2 too. The open names the file and gives the read-only advice.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_wal_archive_in_a_read_only_folder_fails_at_open_with_the_advice() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("archive");
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("archive.db");
        let url = crate::sqlite_url(&path).unwrap();
        let db = connect(&url).await.unwrap();
        let Database::Sqlite(pool) = &db else {
            panic!()
        };
        let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(journal, "wal");
        // The last connection to close removes the -wal and -shm files.
        db.close().await;
        assert!(!folder.join("archive.db-shm").exists());
        let mode = |bits| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(bits));
        mode(0o555).unwrap();
        let opened = connect(&url).await.err();
        mode(0o755).unwrap();
        let Some(Error::OpenAt { target, cause, .. }) = opened else {
            panic!("{opened:?}")
        };
        assert_eq!(
            target,
            std::path::absolute(&path).unwrap().display().to_string()
        );
        assert!(cause.ends_with(&Error::ReadOnly.to_string()), "{cause}");
        assert!(cause.contains("its -wal and -shm files"), "{cause}");
    }

    fn fake_server(host: &str) -> (PgConnectOptions, String) {
        let (user, secret) = ("archive", "pwqkzvx".to_owned());
        let url = format!("postgresql://{user}:{secret}@{host}/archive?password={secret}");
        (postgres_options(&url).unwrap(), secret)
    }

    #[tokio::test]
    async fn a_postgres_open_error_names_the_cause_and_never_the_password() {
        // Port 1 refuses the connection without any server.
        let (opts, secret) = fake_server("127.0.0.1:1");
        let error = postgres(opts, Duration::from_secs(1), true, false)
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(
            message.starts_with("could not open archive database archive@127.0.0.1:1/archive: "),
            "{message}"
        );
        assert!(!message.contains(&secret), "{message}");
        // The cause is the system's own text for a refused connection.
        let refused = if cfg!(windows) {
            "actively refused"
        } else {
            "Connection refused"
        };
        assert!(message.contains(refused), "{message}");
    }

    #[tokio::test]
    async fn a_stalled_postgres_server_keeps_the_pool_timeout_within_the_bound() {
        // Accepts every connection and never answers the startup message.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                held.push(stream);
            }
        });
        let (opts, _) = fake_server(&host);
        let bound = Duration::from_secs(1) + PROBE + Duration::from_secs(10);
        let error =
            tokio::time::timeout(bound, postgres(opts, Duration::from_secs(1), true, false))
                .await
                .expect("the diagnostic attempt must be bounded")
                .unwrap_err();
        let message = error.to_string();
        assert!(
            message.ends_with(": pool timed out while waiting for an open connection"),
            "{message}"
        );
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL server on TA_DB_TEST_SOCKET"]
    async fn only_the_viewer_plans_each_postgres_query_for_its_values() {
        let socket = std::env::var("TA_DB_TEST_SOCKET").unwrap();
        let url = format!("postgresql:///postgres?host={socket}&user=fixture");
        for (viewer, expected) in [(true, "force_custom_plan"), (false, "auto")] {
            let Database::Postgres(pool) = open(&url, 60.0, viewer).await.unwrap() else {
                panic!("expected PostgreSQL");
            };
            // Every connection of the pool, not only the first.
            let mut held = Vec::new();
            for _ in 0..3 {
                let mut conn = pool.acquire().await.unwrap();
                for (name, expected) in [("plan_cache_mode", expected), ("TimeZone", "UTC")] {
                    let value: String = sqlx::query_scalar("SELECT current_setting($1)")
                        .bind(name)
                        .fetch_one(&mut *conn)
                        .await
                        .unwrap();
                    assert_eq!(value, expected, "{name}, viewer {viewer}");
                }
                held.push(conn);
            }
            // A server that refuses the statement still gets its viewer.
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SELECT 1/0")
                .execute(&mut *tx)
                .await
                .unwrap_err();
            sqlx::query("SET TIME ZONE 'UTC'")
                .execute(&mut *tx)
                .await
                .unwrap_err();
            custom_plans(&mut tx).await.unwrap();
        }
    }

    // SQLx reports an unrecognized URL key, with its value, through tracing,
    // which forwards to `log` when no tracing subscriber is set. The secret
    // must not even reach a logger.
    #[test]
    fn no_log_record_carries_an_unrecognized_url_secret() {
        static RECORDS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        struct Capture;
        impl log::Log for Capture {
            fn enabled(&self, _: &log::Metadata) -> bool {
                true
            }
            fn log(&self, record: &log::Record) {
                let line = format!("{} {}", record.target(), record.args());
                RECORDS.lock().unwrap_or_else(|e| e.into_inner()).push(line);
            }
            fn flush(&self) {}
        }
        log::set_logger(&Capture).unwrap();
        log::set_max_level(log::LevelFilter::Trace);
        let seen = |text: &str| {
            RECORDS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|r| r.contains(text))
        };
        // Positive control: SQLx's own parser does reach the logger.
        let _ = PgConnectOptions::from_str("postgresql://u@db.invalid/a?control-key=control-value");
        assert!(
            seen("control-value"),
            "{:?}",
            RECORDS.lock().unwrap_or_else(|e| e.into_inner())
        );
        let secret = "pwzvxqj";
        postgres_options(&format!("postgresql://u@db.invalid/a?sslpassword={secret}")).unwrap();
        // Do not print parts of the database URL, a key included.
        assert!(
            !seen("sslpassword"),
            "{:?}",
            RECORDS.lock().unwrap_or_else(|e| e.into_inner())
        );
        assert!(
            !seen(secret),
            "{:?}",
            RECORDS.lock().unwrap_or_else(|e| e.into_inner())
        );
        // A raw `?` in a password is password text, never a query key.
        for (prefix, suffix) in [("prefix", "sfxqkx"), ("5432", "sfxzvx")] {
            let _ = postgres_options(&format!(
                "postgresql://archive:{prefix}?{suffix}@db.invalid/archive"
            ));
            assert!(
                !seen(suffix),
                "{prefix}: {:?}",
                RECORDS.lock().unwrap_or_else(|e| e.into_inner())
            );
        }
        // Userinfo that ta-db cannot read as SQLAlchemy does still keeps
        // the text before its last `@` out of the log.
        for (secret, url) in [
            (
                "qkzvxj",
                "postgresql://user/name:prefix?{}@db.invalid/archive",
            ),
            (
                "zvxqkj",
                "postgresql://user:p@ss/word?{}@db.invalid/archive",
            ),
        ] {
            let _ = postgres_options(&url.replace("{}", secret));
            assert!(
                !seen(secret),
                "{url}: {:?}",
                RECORDS.lock().unwrap_or_else(|e| e.into_inner())
            );
        }
        assert!(seen(
            "ignoring an archive database URL option: it has no effect here"
        ));
    }

    #[test]
    fn postgres_target_names_the_server_without_secrets() {
        let secret = "pwzvxqj";
        for (url, shown) in [
            (
                "postgresql+asyncpg://role@/archive?host=%2Ftmp%2Fpg".to_owned(),
                "role@/tmp/pg:5432/archive",
            ),
            (
                format!("postgresql://role@db.invalid:5433/archive?password={secret}"),
                "role@db.invalid:5433/archive",
            ),
            (
                format!("postgresql://role@db.invalid/archive?sslmode=disable&password={secret}"),
                "role@db.invalid:5432/archive",
            ),
            (
                format!("postgresql://role@db.invalid/archive?sslpassword={secret}"),
                "role@db.invalid:5432/archive",
            ),
        ] {
            let target = postgres_target(&postgres_options(&url).unwrap());
            assert_eq!(target, shown, "{url}");
            assert!(!target.contains(secret));
        }
    }

    #[test]
    fn timeout_is_positive_and_fits_sqlite() {
        for raw in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
            assert_eq!(busy_timeout(raw), Duration::from_secs(60));
        }
        assert_eq!(busy_timeout(0.0001).as_millis(), 1);
        assert_eq!(busy_timeout(1e300).as_millis(), i32::MAX as u128);
    }

    #[tokio::test]
    async fn read_stamp_reports_without_creating_or_guessing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("archive.db");
        let url = format!("sqlite:///{}", file.display());
        let Err(Error::OpenAt { target, cause, .. }) = read_stamp(&url).await else {
            panic!("a missing file must name itself");
        };
        assert_eq!(
            (target.as_str(), cause.as_str()),
            (file.to_str().unwrap(), "no such file")
        );
        assert!(!file.exists(), "a status read must not create the database");
        assert!(matches!(
            read_stamp("mysql://example/db").await,
            Err(Error::InvalidUrl)
        ));
        let mut conn = SqliteConnectOptions::new()
            .filename(&file)
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        sqlx::query("CREATE TABLE chats (id INTEGER)")
            .execute(&mut conn)
            .await
            .unwrap();
        assert_eq!(read_stamp(&url).await.unwrap(), None);
        sqlx::query("CREATE TABLE alembic_version (version_num TEXT)")
            .execute(&mut conn)
            .await
            .unwrap();
        assert_eq!(read_stamp(&url).await.unwrap(), None);
        sqlx::query("INSERT INTO alembic_version VALUES ('001')")
            .execute(&mut conn)
            .await
            .unwrap();
        assert_eq!(read_stamp(&url).await.unwrap().as_deref(), Some("001"));
        assert_eq!(
            read_stamp(&format!("sqlite+aiosqlite:///{}", file.display()))
                .await
                .unwrap()
                .as_deref(),
            Some("001")
        );
        // A memory database would read as unstamped, whatever file it names.
        for memory in ["?mode=memory", "?cache=private&mode=memory", "?vfs=memdb"] {
            assert!(matches!(
                read_stamp(&format!("{url}{memory}")).await,
                Err(Error::InvalidUrl)
            ));
        }
        // SQLx reads only a raw `:memory:` as memory. An encoded one, or a
        // name that only starts with it, is a file in the working folder,
        // which the live connection opens: read that file.
        for (name, file) in [
            ("%3Amemory%3A", ":memory:"),
            (":memory:&x.db", ":memory:&x.db"),
        ] {
            let result = read_stamp(&format!("sqlite:///{name}")).await;
            assert!(
                matches!(&result, Err(Error::OpenAt { target, .. })
                    if std::path::Path::new(target).is_absolute() && target.ends_with(file)),
                "{name}: {result:?}"
            );
        }
        // Control: a file that only ends in `:memory:` is still a file.
        if cfg!(unix) {
            let named = dir.path().join(":memory:");
            assert!(matches!(
                read_stamp(&format!("sqlite:///{}", named.display())).await,
                Err(Error::OpenAt { .. })
            ));
        }
        // Control: an ordinary read-only file URL still reads the stamp.
        assert_eq!(
            read_stamp(&format!("{url}?mode=ro"))
                .await
                .unwrap()
                .as_deref(),
            Some("001")
        );
        assert!(matches!(
            read_stamp("sqlite::memory:").await,
            Err(Error::InvalidUrl)
        ));
        sqlx::query("INSERT INTO alembic_version VALUES ('002')")
            .execute(&mut conn)
            .await
            .unwrap();
        assert!(matches!(
            read_stamp(&url).await,
            Err(Error::UnknownRevision(_))
        ));
    }

    #[tokio::test]
    async fn read_stamp_names_the_file_and_the_driver_cause() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-an-archive.db");
        std::fs::write(&file, vec![b'x'; 4096]).unwrap();
        let error = read_stamp(&format!("sqlite:///{}", file.display()))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(file.to_str().unwrap()), "{error}");
        assert!(error.contains("file is not a database"), "{error}");
    }

    #[tokio::test]
    async fn read_stamp_never_shows_a_postgres_password() {
        // Port 1 refuses at once, so the connect error is real and fast.
        let url = "postgresql://archive:pw-not-real@127.0.0.1:1/telegram";
        let error = read_stamp(url).await.unwrap_err();
        let text = format!("{error} {error:?}");
        assert!(!text.contains("pw-not-real"), "{text}");
        assert!(text.contains("archive@127.0.0.1:1/telegram"), "{text}");
    }
}
