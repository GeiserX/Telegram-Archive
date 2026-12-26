use super::*;
use axum::{
    Extension,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{HeaderMap, header},
};
use serde_json::Value;
use sqlx::{
    postgres::{PgConnectOptions, PgPoolOptions},
    sqlite::SqlitePoolOptions,
};
use tower::ServiceExt;

const MASTER: &str = r#"{"username":"operator","password":"fixture-operator-token-0000"}"#;
const VIEWER: &str = r#"{"username":"reader","password":" fixture-viewer-token-0000 "}"#;
const SHARE: &str = r#"{"token":" example-share "}"#;
const CHECK: &str = "/api/auth/check";
const END: &str = "/api/admin/sessions/end-all";

async fn memory() -> Database {
    let db = Database::Sqlite(
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap(),
    );
    db.migrate().await.unwrap();
    db
}

fn config() -> Config {
    Config::from_vars(|key| {
        match key {
            "VIEWER_USERNAME" => "operator",
            "VIEWER_PASSWORD" => " fixture-operator-token-0000 ",
            "AUTH_PROXY_HEADER" => "X-Identity",
            "AUTH_PROXY_ADMIN_USERS" => "proxy-admin",
            "AUTH_SESSION_DAYS" => "2",
            "DISPLAY_CHAT_IDS" => "-7",
            "TRUST_PROXY_HEADERS" => "true",
            _ => "",
        }
        .to_owned()
    })
    .unwrap()
}

fn app(db: &Database, cfg: Config) -> Router {
    async fn who(Extension(p): Extension<Principal>) -> Json<Value> {
        Json(json!([
            p.role,
            p.username,
            p.scope.allows(2, -7, "room"),
            p.scope.allows(3, -7, "room"),
            p.scope.allows(2, -8, "room"),
            p.scope.allows(2, -7, "other"),
            p.no_download
        ]))
    }
    build(
        db.clone(),
        Router::new()
            .route("/private", get(who))
            .route("/ws/updates", get(who))
            .route("/api/admin/test", get(who)),
        cfg,
    )
}

struct Reply {
    headers: HeaderMap,
    body: Value,
}
impl Reply {
    fn cookie(&self) -> String {
        let value = self.headers[header::SET_COOKIE].to_str().unwrap();
        assert!(value.starts_with("viewer_auth="));
        assert!(value.contains("HttpOnly; Max-Age=172800; Path=/; SameSite=lax"));
        assert_eq!(self.headers.get_all(header::SET_COOKIE).iter().count(), 2);
        let pair = value.split(';').next().unwrap();
        assert_eq!(pair.len(), "viewer_auth=".len() + 43);
        pair.into()
    }
}

async fn request(
    app: &Router,
    path: &str,
    body: &str,
    headers: &[(&str, &str)],
    status: u16,
) -> Reply {
    let method =
        if path.starts_with(END) || matches!(path, "/api/login" | "/auth/token" | "/api/logout") {
            "POST"
        } else {
            "GET"
        };
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .extension(ConnectInfo(
            "192.0.2.1:9000".parse::<std::net::SocketAddr>().unwrap(),
        ));
    for &(k, v) in headers {
        req = req.header(k, v)
    }
    let response = app
        .clone()
        .oneshot(req.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), status, "{path}");
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    Reply {
        headers,
        body: if status == 302 || (path == "/ws/updates" && status == 403) {
            assert!(bytes.is_empty());
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        },
    }
}

macro_rules! execute {
    ($db:expr,$query:literal) => {{
        match $db {
            Database::Sqlite(pool) => {
                sqlx::query($query).execute(pool).await.unwrap();
            }
            Database::Postgres(pool) => {
                sqlx::query($query).execute(pool).await.unwrap();
            }
        }
    }};
}
macro_rules! count {
    ($db:expr,$query:literal) => {{
        let n: i64 = match $db {
            Database::Sqlite(pool) => sqlx::query_scalar($query).fetch_one(pool).await.unwrap(),
            Database::Postgres(pool) => sqlx::query_scalar($query).fetch_one(pool).await.unwrap(),
        };
        n
    }};
}

async fn lifecycle(db: &Database) {
    execute!(
        db,
        "INSERT INTO viewer_sessions(token,username,role,created_at,last_accessed) VALUES
        ('old_fixture_a','reader','viewer',1,10),('old_fixture_b','operator','master',2,20)"
    );
    assert_eq!(protect_sessions(db).await.unwrap(), 2);
    assert_eq!(protect_sessions(db).await.unwrap(), 0);
    assert_eq!(
        count!(
            db,
            "SELECT COUNT(*) FROM viewer_sessions WHERE substr(token,1,7)='sha256:' AND length(token)=50 AND last_accessed=created_at*10"
        ),
        2
    );
    assert_eq!(
        store::remove(db, "old_fixture_b").await.unwrap(),
        Some(("operator".into(), "master".into()))
    );
    execute!(db, "DELETE FROM viewer_sessions");

    execute!(
        db,
        "INSERT INTO chats(id,ref,type,last_synced_message_id)
        VALUES (-1000000000007,'example','channel',0)"
    );
    assert_eq!(
        ta_db::normalize_display_chat_ids(db, &[7, -8])
            .await
            .unwrap(),
        [-1000000000007, -8]
    );
    // Python hashlib.pbkdf2_hmac with the same synthetic salt as text for
    // viewer passwords and decoded from hex for share links.
    execute!(db,"INSERT INTO viewer_accounts(username,password_hash,salt,allowed_accounts,allowed_chat_refs,no_download)
        VALUES ('reader','53ef7d15a867077da4ee26893939f1b5d91b620e22e62950fdcfa18f7d38b884','616263','[2,2]','[\"room\"]',1)");
    execute!(db,"INSERT INTO viewer_tokens(token_hash,token_salt,label,created_by,allowed_chat_ids,allowed_chat_refs,no_download)
        VALUES ('ebe48722779da2afad43d960c14be23647c78d15fcf3b7bba3f29f7cdb20f549','616263','demo','operator','[]','[\"room\"]',1)");
    let router = app(db, config());
    let a = &router;
    assert_eq!(
        request(a, CHECK, "", &[], 200).await.body,
        json!({"authenticated":false,"auth_required":true,"oidc_enabled":false})
    );
    request(a, "/private", "", &[], 401).await;
    request(a, "/api/login", MASTER, &[("x-viewer-only", "TRUE")], 401).await;
    let signed = request(
        a,
        "/api/login",
        MASTER,
        &[
            ("x-forwarded-proto", "https"),
            ("x-forwarded-for", "192.0.2.5, 192.0.2.6"),
        ],
        200,
    )
    .await;
    assert!(
        signed.headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .contains("Secure")
    );
    assert_eq!(
        signed.body,
        json!({"success":true,"username":"operator","role":"master"})
    );
    let master = signed.cookie();
    assert_eq!(
        count!(
            db,
            "SELECT COUNT(*) FROM viewer_sessions WHERE substr(token,1,7)='sha256:' AND length(token)=50"
        ),
        1
    );
    assert_eq!(protect_sessions(db).await.unwrap(), 0);
    let m = [("cookie", master.as_str())];
    assert_eq!(
        request(a, "/private", "", &m, 200).await.body,
        json!(["master", "operator", true, true, false, true, false])
    );
    assert_eq!(
        count!(
            db,
            "SELECT COUNT(*) FROM viewer_audit_log WHERE action='login_success' AND ip_address='192.0.2.5'"
        ),
        1
    );
    let v = request(a, "/api/login", VIEWER, &[], 200).await.cookie();
    let reader = [("cookie", v.as_str())];
    assert_eq!(
        request(&app(db, config()), "/private", "", &reader, 200)
            .await
            .body,
        json!(["viewer", "reader", true, false, false, false, true])
    );
    assert_eq!(
        count!(
            db,
            "SELECT COUNT(*) FROM viewer_sessions WHERE role='viewer' AND allowed_chat_ids='[]' AND allowed_accounts='[2]'"
        ),
        1
    );
    request(a, "/api/admin/test", "", &reader, 403).await;
    request(a, END, "", &[m[0], ("x-viewer-only", "true")], 403).await;
    request(a, END, "", &reader, 403).await;
    let exchange = request(a, "/auth/token", SHARE, &[], 200).await;
    assert_eq!(
        exchange.body,
        json!({"success":true,"username":"token:demo","role":"token","no_download":true})
    );
    let s = exchange.cookie();
    let token = [("cookie", s.as_str())];
    assert_eq!(
        request(a, "/private", "", &token, 200).await.body,
        json!(["token", "token:demo", true, true, false, false, true])
    );
    assert_eq!(
        count!(
            db,
            "SELECT COUNT(*) FROM viewer_tokens t JOIN viewer_sessions s ON t.id=s.source_token_id WHERE use_count=1 AND last_used_at IS NOT NULL"
        ),
        1
    );
    let candidate = store::candidates(db).await.unwrap().pop().unwrap();
    execute!(
        db,
        "UPDATE viewer_tokens SET expires_at='2000-01-01 00:00:00'"
    );
    assert!(matches!(
        store::issue(
            db,
            "synthetic",
            store::Login::Share(candidate),
            &mut store::Waits::new(db)
        )
        .await,
        Err(Failure::TOKEN)
    ));
    request(a, "/auth/token", SHARE, &[], 401).await;
    request(a, "/private", "", &token, 200).await;
    execute!(db, "UPDATE viewer_tokens SET is_revoked=1,expires_at=NULL");
    request(a, "/private", "", &token, 401).await;
    request(a, "/auth/token", SHARE, &[], 401).await;
    assert_eq!(
        count!(db, "SELECT COUNT(*) FROM viewer_tokens WHERE use_count=1"),
        1
    );
    assert_eq!(
        request(a, CHECK, "", &[m[0], ("x-identity", " new-user ")], 200)
            .await
            .body,
        json!({"authenticated":true,"auth_required":true,"proxy_auth":true,"username":"new-user","role":"viewer","no_download":false})
    );
    assert_eq!(
        count!(
            db,
            "SELECT COUNT(*) FROM viewer_accounts WHERE username='new-user' AND allowed_chat_refs='[]' AND allowed_chat_ids='[]' AND created_by='proxy-auth'"
        ),
        1
    );
    execute!(
        db,
        "UPDATE viewer_accounts SET is_active=0 WHERE username='reader'"
    );
    request(a, "/private", "", &reader, 401).await;
    request(a, "/private", "", &[m[0], ("x-identity", "reader")], 403).await;
    request(
        a,
        "/api/admin/test",
        "",
        &[("x-identity", "proxy-admin")],
        200,
    )
    .await;
    execute!(
        db,
        "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username)
        VALUES ('https://example.invalid/viewer','sample','sample','reader'),
        ('https://example.invalid/share','sample','sample','token:demo')"
    );
    revoke_viewer(db, "reader").await.unwrap();
    revoke_share(db, 1).await.unwrap();
    assert_eq!(count!(db, "SELECT COUNT(*) FROM push_subscriptions"), 0);
    request(a, "/api/login", MASTER, &[], 200).await;
    request(a, "/api/login", MASTER, &[], 200).await;
    request(a, END, "[]", &m, 400).await;
    request(
        a,
        "/api/admin/sessions/end-all?keep_current=bad",
        "",
        &m,
        422,
    )
    .await;
    assert_eq!(
        request(
            a,
            "/api/admin/sessions/end-all?keep_current=yes",
            "invalid",
            &m,
            200
        )
        .await
        .body,
        json!({"success":true,"ended":2,"current_session_ended":false})
    );
    request(a, "/private", "", &m, 200).await;
    let another = request(a, "/api/login", MASTER, &[], 200).await.cookie();
    execute!(
        db,
        "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username) VALUES ('https://example.invalid/test','sample','sample','operator')"
    );
    let logout = request(
        a,
        "/api/logout",
        "",
        &[("cookie", &format!("{another}; oidc_session=1"))],
        200,
    )
    .await;
    assert_eq!(logout.headers["clear-site-data"], "\"cache\"");
    assert_eq!(logout.headers.get_all(header::SET_COOKIE).iter().count(), 2);
    assert_eq!(count!(db, "SELECT COUNT(*) FROM push_subscriptions"), 0);
    request(a, "/private", "", &[("cookie", &another)], 401).await;
    assert!(
        !request(a, "/api/logout", "", &[], 200)
            .await
            .headers
            .contains_key("clear-site-data")
    );
    let ended = request(a, END, "{}", &m, 200).await;
    assert_eq!(
        ended.body,
        json!({"success":true,"ended":1,"current_session_ended":true})
    );
    assert_eq!(ended.headers["clear-site-data"], "\"cache\"");
    request(a, "/private", "", &m, 401).await;
    assert_eq!(count!(db, "SELECT COUNT(*) FROM viewer_sessions"), 0);
}

#[tokio::test]
async fn sqlite_lifecycle() {
    lifecycle(&memory().await).await
}

#[tokio::test]
#[ignore = "requires an empty access_test database on a private PostgreSQL socket"]
async fn postgres_lifecycle() {
    let socket = std::env::var("TA_ACCESS_TEST_SOCKET").unwrap();
    let options = PgConnectOptions::new()
        .socket(socket)
        .port(5432)
        .username("viewer_test")
        .database("access_test")
        .ssl_mode(sqlx::postgres::PgSslMode::Disable);
    let db = Database::Postgres(PgPoolOptions::new().connect_with(options).await.unwrap());
    db.migrate().await.unwrap();
    lifecycle(&db).await;
    sso::lifecycle(&db).await;
    db.close().await;
}

// On PostgreSQL, end-all must hold each ended session's share link until it
// has purged the link's current name. Otherwise the link can be renamed in
// between, another link can claim the freed name and register a channel,
// and end-all deletes that other link's channel.
#[tokio::test]
#[ignore = "requires an empty access_test database on a private PostgreSQL socket"]
async fn postgres_end_all_holds_the_link_until_its_name_is_purged() {
    use std::time::Duration;
    let socket = std::env::var("TA_ACCESS_TEST_SOCKET").unwrap();
    let options = PgConnectOptions::new()
        .socket(socket)
        .port(5432)
        .username("viewer_test")
        .database("access_test")
        .ssl_mode(sqlx::postgres::PgSslMode::Disable);
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await
        .unwrap();
    let reset = "DROP SCHEMA public CASCADE; CREATE SCHEMA public;";
    sqlx::raw_sql(reset).execute(&pool).await.unwrap();
    let db = Database::Postgres(pool.clone());
    db.migrate().await.unwrap();
    // Link 1 is named token:a now. Its session was minted under an older name.
    sqlx::raw_sql(
        "INSERT INTO viewer_tokens(id,token_hash,token_salt,label,created_by,allowed_chat_ids,allowed_chat_refs)
         VALUES (1,'one','616263','a','operator','[]','[\"room\"]');
         INSERT INTO viewer_sessions(token,username,role,source_token_id,created_at,last_accessed)
         VALUES ('old','token:x','token',1,extract(epoch from now()),extract(epoch from now()));",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Hold token:a's name lock, as a registration does, so end-all stops
    // after reading the link's name and before purging it.
    let mut registrar = pool.begin().await.unwrap();
    ta_db::lock_name(&mut *registrar, "token:a").await.unwrap();
    let ender_db = db.clone();
    let ender = tokio::spawn(async move { store::end_all(&ender_db, None, None, false).await });
    let mut waiting = false;
    for _ in 0..500 {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks WHERE locktype='advisory' AND classid=1182 AND NOT granted",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        if n > 0 {
            waiting = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(waiting, "end-all never reached the purge of token:a");

    // Rename link 1 away from token:a, bounded by lock_timeout.
    let mut renamer = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout = '1s'")
        .execute(&mut *renamer)
        .await
        .unwrap();
    let renamed = sqlx::query("UPDATE viewer_tokens SET label='b' WHERE id=1")
        .execute(&mut *renamer)
        .await;
    if renamed.is_ok() {
        renamer.commit().await.unwrap();
        // Link 2 claims the freed name and registers a channel under it.
        sqlx::raw_sql(
            "INSERT INTO viewer_tokens(id,token_hash,token_salt,label,created_by,allowed_chat_ids,allowed_chat_refs)
             VALUES (2,'two','616263','a','operator','[]','[\"room\"]')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username)
             VALUES ('https://example.invalid/reclaimed','sample','sample','token:a')",
        )
        .execute(&mut *registrar)
        .await
        .unwrap();
    } else {
        renamer.rollback().await.unwrap();
    }
    registrar.commit().await.unwrap();
    let (ended, kept) = ender.await.unwrap().unwrap();
    assert_eq!((ended.len(), kept), (1, false));
    if renamed.is_ok() {
        let left: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM push_subscriptions WHERE endpoint='https://example.invalid/reclaimed'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            left, 1,
            "end-all purged token:a after link 1 gave it up and link 2 claimed it"
        );
    }
    let code = renamed
        .as_ref()
        .err()
        .and_then(|e| e.as_database_error())
        .and_then(|e| e.code().map(|c| c.into_owned()));
    assert_eq!(
        code.as_deref(),
        Some("55P03"),
        "the rename must wait for end-all's lock on link 1"
    );
    sqlx::raw_sql(reset).execute(&pool).await.unwrap();
    db.close().await;
}

#[tokio::test]
async fn setup_proxy_and_anonymous() {
    let db = memory().await;
    let a = app(&db, Config::default());
    assert_eq!(
        request(&a, CHECK, "", &[], 200).await.body["setup_required"],
        true
    );
    request(&a, "/private", "", &[], 503).await;
    let cfg = Config {
        anonymous: true,
        ..Default::default()
    };
    let a = app(&db, cfg);
    assert_eq!(
        request(&a, CHECK, "", &[], 200).await.body,
        json!({"authenticated":true,"auth_required":false,"role":"viewer","username":"anonymous","no_download":false})
    );
    request(&a, "/api/admin/test", "", &[], 403).await;
    let cookie = request(&app(&db, config()), "/api/login", MASTER, &[], 200)
        .await
        .cookie();
    let mut cfg = config();
    cfg.password.clear();
    cfg.proxy_all = true;
    let a = app(&db, cfg);
    request(&a, "/private", "", &[("cookie", &cookie)], 401).await;
    assert_eq!(
        request(&a, "/private", "", &[("x-identity", "sample")], 200)
            .await
            .body[2],
        true
    );
    execute!(&db, "UPDATE viewer_accounts SET allowed_chat_ids='[7]'");
    assert_eq!(
        request(&a, "/private", "", &[("x-identity", "sample")], 200)
            .await
            .body[2],
        false
    );
    execute!(&db, "UPDATE viewer_accounts SET allowed_chat_refs='broken'");
    assert_eq!(
        request(&a, "/private", "", &[("x-identity", "sample")], 200)
            .await
            .body[2],
        false
    );
}

/// As in 9.x: no session lasts, and the ways in without a session still work.
#[tokio::test]
async fn zero_session_days_keep_anonymous_and_proxy_access() {
    let db = memory().await;
    let with = |name: &'static str, value: &'static str| {
        let cfg = Config::from_vars(|key| {
            let set = [("AUTH_SESSION_DAYS", "0"), (name, value)];
            let found = set.iter().find(|(k, _)| *k == key);
            found.map_or("", |(_, value)| value).to_owned()
        });
        app(&db, cfg.unwrap())
    };
    let anonymous = with("ALLOW_ANONYMOUS_VIEWER", "true");
    request(&anonymous, "/private", "", &[], 200).await;
    let proxy = with("AUTH_PROXY_HEADER", "X-Identity");
    request(&proxy, "/private", "", &[], 401).await;
    request(&proxy, "/private", "", &[("x-identity", "sample")], 200).await;

    let mut cfg = config();
    cfg.lifetime = 0;
    let password = app(&db, cfg);
    let reply = request(&password, "/api/login", MASTER, &[], 200).await;
    let cookie = reply.headers[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie.contains("Max-Age=0"), "{cookie}");
}

#[tokio::test]
async fn wrong_password_takes_as_long_for_any_name() {
    let db = memory().await;
    execute!(
        &db,
        "INSERT INTO viewer_accounts(username,password_hash,salt,is_active) VALUES
        ('reader','53ef7d15a867077da4ee26893939f1b5d91b620e22e62950fdcfa18f7d38b884','616263',1),
        ('disabled','53ef7d15a867077da4ee26893939f1b5d91b620e22e62950fdcfa18f7d38b884','616263',0),
        ('proxied','','proxy-auth',1)"
    );
    let a = app(&db, config());
    // The fastest of three, so a busy machine only slows some of them.
    let mut fastest = Vec::new();
    for name in ["reader", "disabled", "proxied", "nobody"] {
        let body = json!({"username": name, "password": "wrong"}).to_string();
        let mut best = std::time::Duration::MAX;
        for _ in 0..3 {
            let start = std::time::Instant::now();
            request(&a, "/api/login", &body, &[], 401).await;
            best = best.min(start.elapsed());
        }
        fastest.push((name, best));
    }
    // Without the hash, a login takes a few percent of the time.
    let known = fastest[0].1;
    for (name, time) in &fastest[1..] {
        assert!(*time > known / 3, "{name}: {time:?}, reader: {known:?}");
    }
}

#[tokio::test]
async fn rate_limit_shared_and_invalid_input_is_free() {
    let db = memory().await;
    let mut cfg = config();
    cfg.trust_forwarded = false;
    let a = app(&db, cfg);
    for bad in ["{", "[]", "{}", "{\"username\":null}"] {
        request(&a, "/api/login", bad, &[], 400).await;
    }
    request(&a, "/auth/token", "{\"token\":false}", &[], 400).await;
    for _ in 0..14 {
        request(
            &a,
            "/api/login",
            r#"{"username":"reader","password":"wrong"}"#,
            &[],
            401,
        )
        .await;
    }
    request(&a, "/api/login", MASTER, &[], 200).await;
    request(&a, "/auth/token", SHARE, &[("x-real-ip", "192.0.2.3")], 429).await;
    request(&a, "/api/login", MASTER, &[], 429).await;
    assert_eq!(
        count!(
            &db,
            "SELECT COUNT(*) FROM viewer_audit_log WHERE action='login_failed' AND ip_address='192.0.2.1'"
        ),
        14
    );
}

#[tokio::test]
async fn session_cap_expiry_and_configuration_changes() {
    let db = memory().await;
    let a = app(&db, config());
    let first = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    for _ in 0..10 {
        request(&a, "/api/login", MASTER, &[], 200).await;
    }
    request(&a, "/private", "", &[("cookie", &first)], 401).await;
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_sessions"), 10);
    let current = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    let mut cfg = config();
    cfg.master = "new-name".into();
    request(&app(&db, cfg), "/private", "", &[("cookie", &current)], 401).await;
    request(&a, "/private", "", &[("cookie", &current)], 401).await;
    let current = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    execute!(&db, "UPDATE viewer_sessions SET created_at=0");
    assert_eq!(
        request(&a, "/private", "", &[("cookie", &current)], 401)
            .await
            .body["detail"],
        "Session expired"
    );
}

#[tokio::test]
async fn unavailable_database_and_unsupported_identity() {
    let db = memory().await;
    let a = app(&db, config());
    request(&a, "/api/oidc/login", "", &[], 404).await;
    request(&a, "/api/oidc/callback", "", &[], 404).await;
    let cookie = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    execute!(&db, "UPDATE viewer_sessions SET role='unsupported'");
    request(&a, "/private", "", &[("cookie", &cookie)], 401).await;
    db.close().await;
    request(&a, "/api/login", VIEWER, &[], 503).await;
    let temporary = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    let headers = [("cookie", temporary.as_str())];
    request(&a, "/private", "", &headers, 200).await;
    // Logout cannot remove the master's push channels while the database is
    // down, so it fails and the session stays usable for a retry.
    request(&a, "/api/logout", "", &headers, 503).await;
    request(&a, "/private", "", &headers, 200).await;
}

#[test]
fn invalid_config_cannot_disable_restrictions() {
    assert!(
        Config::from_vars(|key| if key == "DISPLAY_CHAT_IDS" {
            "bad".into()
        } else {
            String::new()
        })
        .is_none()
    );
    assert!(
        Config::from_vars(|key| if key == "AUTH_PROXY_HEADER" {
            "invalid header".into()
        } else {
            String::new()
        })
        .is_none()
    );
}

// The set push ownership uses is the set these logins admit as configured:
// the password master, the OIDC admins (lowercased), the proxy admins and
// the anonymous viewer, each only when its login path is on.
#[test]
fn configured_principals_are_the_configured_logins() {
    let cases: &[&[(&str, &str)]] = &[
        &[("VIEWER_USERNAME", "admin"), ("VIEWER_PASSWORD", "pw")],
        &[("VIEWER_USERNAME", "admin")],
        &[
            ("VIEWER_USERNAME", "admin"),
            ("VIEWER_PASSWORD", "pw"),
            ("OIDC_ISSUER", "https://id.example/"),
            ("OIDC_CLIENT_ID", "c"),
            ("OIDC_CLIENT_SECRET", "s"),
            ("OIDC_REDIRECT_URI", "https://app.example/cb"),
            ("OIDC_ADMIN_USERS", " Alice@Example.com, bob "),
        ],
        &[
            ("VIEWER_USERNAME", "admin"),
            ("OIDC_ISSUER", "https://id.example"),
            ("OIDC_CLIENT_ID", "c"),
            ("OIDC_CLIENT_SECRET", "s"),
            ("OIDC_REDIRECT_URI", "https://app.example/cb"),
            ("OIDC_ADMIN_USERS", "alice@example.com"),
        ],
        &[
            ("VIEWER_USERNAME", "admin"),
            ("VIEWER_PASSWORD", "pw"),
            ("OIDC_ISSUER", "/"),
            ("OIDC_CLIENT_ID", "c"),
            ("OIDC_CLIENT_SECRET", "s"),
            ("OIDC_REDIRECT_URI", "https://app.example/cb"),
            ("OIDC_ADMIN_USERS", "alice@example.com"),
        ],
        &[
            ("AUTH_PROXY_HEADER", "X-User"),
            ("AUTH_PROXY_ADMIN_USERS", "ops, Root"),
        ],
        &[("AUTH_PROXY_ADMIN_USERS", "ops")],
        &[("ALLOW_ANONYMOUS_VIEWER", "TRUE")],
        &[
            ("ALLOW_ANONYMOUS_VIEWER", "true"),
            ("VIEWER_USERNAME", "admin"),
            ("VIEWER_PASSWORD", "pw"),
        ],
        &[
            ("ALLOW_ANONYMOUS_VIEWER", "true"),
            ("AUTH_PROXY_HEADER", "X-User"),
        ],
    ];
    for vars in cases {
        let get = |key: &str| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map_or_else(String::new, |(_, v)| (*v).to_owned())
        };
        let cfg = Config::from_vars(get).unwrap();
        let mut admitted = std::collections::HashSet::new();
        if cfg.passwords() {
            admitted.insert(cfg.master.clone());
            if let Some(oidc) = &cfg.oidc {
                admitted.extend(oidc.admins.iter().cloned());
            }
        }
        if cfg.proxy.is_some() {
            admitted.extend(cfg.admins.iter().cloned());
        }
        if cfg.unconfigured() && cfg.anonymous {
            admitted.insert("anonymous".to_owned());
        }
        assert_eq!(ta_scope::configured_principals(get), admitted, "{vars:?}");
    }
}

fn display_app(db: &Database, cfg: Config) -> Router {
    async fn ids(Extension(p): Extension<Principal>) -> Json<Value> {
        Json(json!(p.scope.display_ids()))
    }
    build(db.clone(), Router::new().route("/private", get(ids)), cfg)
}

#[tokio::test]
async fn display_filter_failure_is_not_cached_and_never_blocks_a_session() {
    // Ids unique to this test: the normalized filter is process-wide.
    let db = memory().await;
    let mut cfg = config();
    cfg.display = vec![424_242];
    let a = display_app(&db, cfg);
    let cookie = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    let headers = [("cookie", cookie.as_str())];
    execute!(&db, "ALTER TABLE chats RENAME TO chats_unavailable");
    assert_eq!(
        request(&a, "/private", "", &headers, 200).await.body,
        json!([424_242])
    );
    execute!(&db, "ALTER TABLE chats_unavailable RENAME TO chats");
    execute!(
        &db,
        "INSERT INTO chats(id,ref,type,last_synced_message_id)
        VALUES (-1000000424242,'example','channel',0)"
    );
    assert_eq!(
        request(&a, "/private", "", &headers, 200).await.body,
        json!([-1_000_000_424_242_i64])
    );

    // A temporary master keeps working while the database is down.
    let db = memory().await;
    let mut cfg = config();
    cfg.display = vec![434_343];
    let a = display_app(&db, cfg);
    db.close().await;
    let temporary = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    assert_eq!(
        request(&a, "/private", "", &[("cookie", &temporary)], 200)
            .await
            .body,
        json!([434_343])
    );
}

#[tokio::test]
async fn offline_master_is_checked_against_its_lifetime_after_the_lookup() {
    let db = memory().await;
    let auth = Auth {
        reader: db.clone(),
        probe: Default::default(),
        db,
        cfg: config(),
        attempts: Mutex::default(),
        temporary: Mutex::default(),
        sessions: Mutex::default(),
        generation: AtomicU64::new(0),
        ended: watch::Sender::default(),
        hashing: Arc::new(Semaphore::new(1)),
        stale_warned: Default::default(),
    };
    let lifetime = auth.cfg.lifetime as f64;
    assert!(temporary_live(1000.0, auth.cfg.lifetime, 1000.0 + lifetime));
    assert!(!temporary_live(
        1000.0,
        auth.cfg.lifetime,
        1000.5 + lifetime
    ));
    auth.temporary.lock().unwrap().insert("kept".into(), 1000.0);
    let Ok(kept) = auth.offline_master("kept", 1000.0 + lifetime) else {
        panic!("a session within its lifetime is kept")
    };
    assert_eq!((kept.username.as_str(), kept.role), ("operator", "master"));
    let expired = auth.offline_master("kept", 1001.0 + lifetime);
    assert!(expired.err() == Some(Failure::fixed(401, "Session expired")));
    assert!(auth.temporary.lock().unwrap().is_empty());
    assert!(auth.offline_master("kept", 0.0).err() == Some(Failure::DENIED));
}

// 9.x stores and compares SQLite times as text with six fractional digits.
// A link is still valid at its exact expiry second (`expires_at >= now`),
// and the times this exchange writes carry all six digits.
#[tokio::test]
async fn share_times_are_written_and_compared_as_9x_text() {
    let db = memory().await;
    execute!(&db,"INSERT INTO viewer_tokens(token_hash,token_salt,label,created_by,allowed_chat_ids,allowed_chat_refs,expires_at)
        VALUES ('ebe48722779da2afad43d960c14be23647c78d15fcf3b7bba3f29f7cdb20f549','616263',
        'demo','operator','[]','[\"room\"]','2030-01-01 00:00:00.000000')");
    let a = app(&db, config());
    let expiry = chrono::DateTime::from_timestamp(1_893_456_000, 0).unwrap();
    {
        let _clock = ta_clock::fix(expiry);
        request(&a, "/auth/token", SHARE, &[], 200).await;
    }
    {
        let _clock = ta_clock::fix(expiry + chrono::Duration::microseconds(1));
        request(&a, "/auth/token", SHARE, &[], 401).await;
    }
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let used: String = sqlx::query_scalar("SELECT CAST(last_used_at AS TEXT) FROM viewer_tokens")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(used, "2030-01-01 00:00:00.000000");
    let audited: Vec<String> =
        sqlx::query_scalar("SELECT CAST(created_at AS TEXT) FROM viewer_audit_log ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(
        audited,
        ["2030-01-01 00:00:00.000000", "2030-01-01 00:00:00.000001"]
    );
}

#[tokio::test]
async fn long_share_labels_mint_a_username_that_fits() {
    let db = memory().await;
    execute!(&db,"INSERT INTO viewer_tokens(token_hash,token_salt,label,created_by,allowed_chat_ids,allowed_chat_refs)
        VALUES ('ebe48722779da2afad43d960c14be23647c78d15fcf3b7bba3f29f7cdb20f549','616263',
        'é' || substr(hex(zeroblob(200)),1,299),'operator','[]','[\"room\"]')");
    let a = app(&db, config());
    let reply = request(&a, "/auth/token", SHARE, &[], 200).await;
    let name = reply.body["username"].as_str().unwrap();
    assert_eq!(name.chars().count(), 255);
    assert!(name.starts_with("token:é0000"));
    assert_eq!(
        count!(
            &db,
            "SELECT COUNT(*) FROM viewer_sessions WHERE length(username)=255 AND source_token_id=1"
        ),
        1
    );
    let cookie = reply.cookie();
    request(&a, "/private", "", &[("cookie", &cookie)], 200).await;
}

#[tokio::test]
async fn a_new_login_survives_the_session_cap_whatever_the_clock_says() {
    let db = memory().await;
    // Ten sessions stamped later than now, with keys sorting after any new key.
    for n in 0..10 {
        match &db {
            Database::Sqlite(pool) => sqlx::query(
                "INSERT INTO viewer_sessions(token,username,role,created_at,last_accessed)
                VALUES ($1,'operator','master',4102444800,4102444800)",
            )
            .bind(format!("~{n}"))
            .execute(pool)
            .await
            .unwrap(),
            Database::Postgres(_) => unreachable!(),
        };
    }
    let a = app(&db, config());
    let cookie = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    request(&a, "/private", "", &[("cookie", &cookie)], 200).await;
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_sessions"), 10);
    assert_eq!(
        count!(&db, "SELECT COUNT(*) FROM viewer_sessions WHERE token='~0'"),
        0
    );
}

#[tokio::test]
async fn logout_and_end_all_fail_rather_than_leave_push_channels() {
    let db = memory().await;
    let a = app(&db, config());
    let cookie = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    let m = [("cookie", cookie.as_str())];
    execute!(
        &db,
        "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username)
        VALUES ('https://example.invalid/master','sample','sample','operator')"
    );
    execute!(
        &db,
        "CREATE TRIGGER refuse_purge BEFORE DELETE ON push_subscriptions
        BEGIN SELECT RAISE(FAIL,'fixture'); END"
    );
    request(&a, "/api/logout", "", &m, 503).await;
    request(&a, END, "", &m, 503).await;
    request(&a, "/private", "", &m, 200).await;
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_sessions"), 1);
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM push_subscriptions"), 1);
    execute!(&db, "DROP TRIGGER refuse_purge");
    request(&a, "/api/logout", "", &m, 200).await;
    request(&a, "/private", "", &m, 401).await;
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_sessions"), 0);
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM push_subscriptions"), 0);
}

// A proxy login that creates the account claims the name, so a channel left
// under it goes with the insert. A login to an existing account purges
// nothing.
#[tokio::test]
async fn a_new_proxy_account_drops_the_channels_left_under_its_name() {
    let db = memory().await;
    let a = app(&db, config());
    execute!(
        &db,
        "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username)
        VALUES ('https://example.invalid/left','sample','sample','newcomer'),
        ('https://example.invalid/kept','sample','sample','regular')"
    );
    execute!(
        &db,
        "INSERT INTO viewer_accounts(username,password_hash,salt) VALUES ('regular','','proxy-auth')"
    );
    request(&a, CHECK, "", &[("x-identity", "newcomer")], 200).await;
    request(&a, CHECK, "", &[("x-identity", "regular")], 200).await;
    assert_eq!(
        count!(
            &db,
            "SELECT COUNT(*) FROM viewer_accounts WHERE username='newcomer'"
        ),
        1
    );
    assert_eq!(
        count!(
            &db,
            "SELECT COUNT(*) FROM push_subscriptions WHERE username='regular'"
        ),
        1
    );
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM push_subscriptions"), 1);
}

#[tokio::test]
async fn share_links_with_one_label_lose_push_and_revoking_one_clears_the_name() {
    let db = memory().await;
    execute!(&db,"INSERT INTO viewer_tokens(id,token_hash,token_salt,label,created_by,allowed_chat_ids,allowed_chat_refs) VALUES
        (1,'retired','616263','shared','operator','[]','[\"a\"]'),
        (2,'ebe48722779da2afad43d960c14be23647c78d15fcf3b7bba3f29f7cdb20f549','616263','shared','operator','[]','[\"b\"]'),
        (3,'unused','616263','other','operator','[]','[\"c\"]')");
    execute!(
        &db,
        "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username) VALUES
        ('https://example.invalid/1','sample','sample','token:shared'),
        ('https://example.invalid/2','sample','sample','token:shared'),
        ('https://example.invalid/3','sample','sample','token:other')"
    );
    let channels = || async {
        match &db {
            Database::Sqlite(pool) => sqlx::query_scalar::<_, String>(
                "SELECT endpoint FROM push_subscriptions ORDER BY endpoint",
            )
            .fetch_all(pool)
            .await
            .unwrap(),
            Database::Postgres(_) => unreachable!(),
        }
    };
    let owner = |name: &'static str| {
        let db = &db;
        async move {
            db.push_owner(name, &Default::default(), ta_clock::now().naive_utc())
                .await
                .unwrap()
        }
    };
    // Two live links mint one name, so no channel with it is live.
    assert_eq!(
        owner("token:shared").await,
        ta_db::PushOwner::Collision(ta_db::Collision::SharedLabel)
    );
    assert_eq!(
        owner("token:other").await,
        ta_db::PushOwner::Owner(ta_db::Claimant::Share(3))
    );
    // A share session of link 2 still signs in: only push is affected.
    let a = app(&db, config());
    let cookie = request(&a, "/auth/token", SHARE, &[], 200).await.cookie();
    request(&a, "/private", "", &[("cookie", &cookie)], 200).await;
    // Revoking link 1, which has no session, removes every channel with its
    // name, link 2's too. The revoked link still counts, so the name stays
    // ambiguous until it is deleted.
    revoke_share(&db, 1).await.unwrap();
    assert_eq!(channels().await, ["https://example.invalid/3"]);
    execute!(&db, "UPDATE viewer_tokens SET is_revoked=1 WHERE id=1");
    assert_eq!(
        owner("token:shared").await,
        ta_db::PushOwner::Collision(ta_db::Collision::SharedLabel)
    );
    execute!(&db, "DELETE FROM viewer_tokens WHERE id=1");
    assert_eq!(
        owner("token:shared").await,
        ta_db::PushOwner::Owner(ta_db::Claimant::Share(2))
    );
    // Logging out of a share session removes the channels of its name.
    execute!(
        &db,
        "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username)
        VALUES ('https://example.invalid/4','sample','sample','token:shared')"
    );
    request(&a, "/api/logout", "", &[("cookie", &cookie)], 200).await;
    assert_eq!(channels().await, ["https://example.invalid/3"]);
}

// A stale session of a renamed share link must never delete channels now
// owned by another principal under its old label, whether the stale session
// logs out or the renamed link is revoked.
#[tokio::test]
async fn stale_renamed_share_session_never_purges_new_owners_channels() {
    let db = memory().await;
    execute!(
        &db,
        "INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids)
         VALUES (1,'a','h1','s','operator','[]'), (2,'a','h2','s','operator','[]');
         INSERT INTO viewer_sessions(token,username,role,source_token_id,created_at,last_accessed)
         VALUES ('s1','token:a','token',1,unixepoch(),unixepoch()),
                ('s1-second','token:a','token',1,unixepoch(),unixepoch());
         UPDATE viewer_tokens SET label='b' WHERE id=1;
         INSERT INTO push_subscriptions(endpoint,p256dh,auth,username)
         VALUES ('https://example.invalid/token2','sample','sample','token:a'),
                ('https://example.invalid/token1','sample','sample','token:b')"
    );
    // The rows above hold raw cookies, as 9.x wrote them. Startup stores
    // them as session ids, which end_session looks up.
    assert_eq!(protect_sessions(&db).await.unwrap(), 2);
    let remaining = || {
        let db = &db;
        async move {
            let Database::Sqlite(pool) = db else {
                unreachable!()
            };
            sqlx::query_scalar::<_, String>(
                "SELECT endpoint FROM push_subscriptions ORDER BY endpoint",
            )
            .fetch_all(pool)
            .await
            .unwrap()
        }
    };
    // Path (a): logging out s1 purges token 1's current name (`token:b`) and
    // leaves token 2's channel under `token:a` intact.
    end_session(&db, "s1").await.unwrap();
    assert_eq!(remaining().await, ["https://example.invalid/token2"]);
    // Path (b): revoking token 1 (with another stale `token:a` session) also
    // leaves token 2's channel under `token:a` intact.
    execute!(
        &db,
        "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username)
         VALUES ('https://example.invalid/token1b','sample','sample','token:b')"
    );
    revoke_share(&db, 1).await.unwrap();
    assert_eq!(remaining().await, ["https://example.invalid/token2"]);
}

// End-all with keep_current=true preserves the kept master's legacy unnamed
// 9.x channels (username NULL or empty string).
#[tokio::test]
async fn end_all_keep_current_preserves_legacy_unnamed_channels() {
    let db = memory().await;
    let a = app(&db, config());
    let master_cookie = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    execute!(
        &db,
        "INSERT INTO viewer_sessions(token,username,role,created_at,last_accessed)
         VALUES ('other-sess','reader','viewer',unixepoch(),unixepoch());
         INSERT INTO push_subscriptions(endpoint,p256dh,auth,username)
         VALUES ('https://example.invalid/null','sample','sample',NULL),
                ('https://example.invalid/empty','sample','sample',''),
                ('https://example.invalid/reader','sample','sample','reader')"
    );
    request(
        &a,
        "/api/admin/sessions/end-all",
        r#"{"keep_current":true}"#,
        &[("cookie", &master_cookie)],
        200,
    )
    .await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let left: Vec<String> =
        sqlx::query_scalar("SELECT endpoint FROM push_subscriptions ORDER BY endpoint")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(
        left,
        [
            "https://example.invalid/empty",
            "https://example.invalid/null"
        ]
    );
}

// On SQLite WAL, end_session must take the write lock up front (BEGIN
// IMMEDIATE). A deferred BEGIN reads first and then upgrades to a write; if
// another connection commits a write in between, the upgrade fails with
// SQLITE_BUSY_SNAPSHOT (517).
#[tokio::test]
async fn end_session_uses_begin_immediate_on_sqlite() {
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::Duration;

    let path = std::env::temp_dir().join(format!(
        "ta-access-m1-{}-{}.db",
        std::process::id(),
        ta_clock::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    let opts = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::ZERO);
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(opts.clone())
        .await
        .unwrap();
    let db = Database::Sqlite(pool);
    db.migrate().await.unwrap();
    execute!(
        &db,
        "INSERT INTO viewer_sessions(token,username,role,created_at,last_accessed)
         VALUES ('s1','reader','viewer',unixepoch(),unixepoch());
         INSERT INTO push_subscriptions(endpoint,p256dh,auth,username)
         VALUES ('https://example.invalid/m1','sample','sample','reader')"
    );
    // The rows above hold raw cookies, as 9.x wrote them. Startup stores
    // them as session ids, which end_session looks up.
    assert_eq!(protect_sessions(&db).await.unwrap(), 1);

    let writer_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();
    let writer_blocked = Arc::new(AtomicBool::new(false));
    let wp = writer_pool.clone();
    let wb = writer_blocked.clone();
    let hook: store::AfterReadHook = Box::new(move || {
        Box::pin(async move {
            // Try a concurrent write on a second connection right after
            // end_session's initial SELECT. With BEGIN IMMEDIATE, end_session
            // already holds the write lock so this writer is blocked
            // (SQLITE_BUSY). With a deferred BEGIN, this writer commits and
            // advances the WAL, causing end_session's DELETE to fail with
            // SQLITE_BUSY_SNAPSHOT (517).
            match wp.begin_with("BEGIN IMMEDIATE").await {
                Ok(mut tx) => {
                    sqlx::query(
                        "INSERT INTO viewer_sessions(token,username,role,created_at,last_accessed)
                         VALUES ('other','other','viewer',unixepoch(),unixepoch())",
                    )
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                    tx.commit().await.unwrap();
                }
                Err(_) => wb.store(true, Ordering::SeqCst),
            }
        })
    });

    let result = store::with_after_read_hook(hook, end_session(&db, "s1")).await;
    writer_pool.close().await;
    db.close().await;
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(format!("{}-wal", path.display()));
    let _ = std::fs::remove_file(format!("{}-shm", path.display()));

    assert!(
        result.is_ok(),
        "end_session failed under concurrent writer: {result:?}"
    );
    assert_eq!(
        result.unwrap(),
        Some(("reader".to_owned(), "viewer".to_owned()))
    );
    assert!(
        writer_blocked.load(Ordering::SeqCst),
        "concurrent writer should have been blocked by BEGIN IMMEDIATE"
    );
}

// revoke_share reads the link's name before its DELETE. On SQLite a
// deferred transaction would make that read a snapshot, and a writer that
// commits before the DELETE would fail it with SQLITE_BUSY_SNAPSHOT (517).
#[tokio::test]
async fn revoke_share_uses_begin_immediate_on_sqlite() {
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::Duration;

    let path = std::env::temp_dir().join(format!(
        "ta-access-revoke-{}-{}.db",
        std::process::id(),
        ta_clock::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    let opts = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::ZERO);
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(opts.clone())
        .await
        .unwrap();
    let db = Database::Sqlite(pool);
    db.migrate().await.unwrap();
    execute!(
        &db,
        "INSERT INTO viewer_tokens(id,token_hash,token_salt,label,created_by,allowed_chat_ids,allowed_chat_refs)
         VALUES (1,'one','616263','a','operator','[]','[\"room\"]');
         INSERT INTO viewer_sessions(token,username,role,source_token_id,created_at,last_accessed)
         VALUES ('s1','token:a','token',1,unixepoch(),unixepoch());
         INSERT INTO push_subscriptions(endpoint,p256dh,auth,username)
         VALUES ('https://example.invalid/revoke','sample','sample','token:a')"
    );

    let writer_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();
    let writer_blocked = Arc::new(AtomicBool::new(false));
    let wp = writer_pool.clone();
    let wb = writer_blocked.clone();
    let hook: store::AfterReadHook = Box::new(move || {
        Box::pin(async move {
            // Right after the name read, try to commit a write on a second
            // connection. BEGIN IMMEDIATE in revoke_share blocks it.
            match wp.begin_with("BEGIN IMMEDIATE").await {
                Ok(mut tx) => {
                    sqlx::query(
                        "INSERT INTO viewer_sessions(token,username,role,created_at,last_accessed)
                         VALUES ('other','other','viewer',unixepoch(),unixepoch())",
                    )
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                    tx.commit().await.unwrap();
                }
                Err(_) => wb.store(true, Ordering::SeqCst),
            }
        })
    });

    let result = store::with_after_read_hook(hook, revoke_share(&db, 1)).await;
    let left = (
        count!(
            &db,
            "SELECT COUNT(*) FROM viewer_sessions WHERE source_token_id=1"
        ),
        count!(&db, "SELECT COUNT(*) FROM push_subscriptions"),
    );
    writer_pool.close().await;
    db.close().await;
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(format!("{}-wal", path.display()));
    let _ = std::fs::remove_file(format!("{}-shm", path.display()));

    assert!(
        result.is_ok(),
        "revoke_share failed under a concurrent writer: {result:?}"
    );
    assert_eq!(left, (0, 0), "the share session or its channel survived");
    assert!(
        writer_blocked.load(Ordering::SeqCst),
        "the concurrent writer should have been blocked by BEGIN IMMEDIATE"
    );
}

// The end_session hook belongs to the task that installed it. Tests run in
// parallel in one process, so an end_session on another database, in
// another task, must neither take nor run it.
#[tokio::test]
async fn the_end_session_hook_reaches_only_its_own_task() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let (mine, other) = (memory().await, memory().await);
    for db in [&mine, &other] {
        execute!(
            db,
            "INSERT INTO viewer_sessions(token,username,role,created_at,last_accessed)
             VALUES ('s1','reader','viewer',unixepoch(),unixepoch())"
        );
        assert_eq!(protect_sessions(db).await.unwrap(), 1);
    }
    let fired = Arc::new(AtomicBool::new(false));
    let flag = fired.clone();
    let hook: store::AfterReadHook = Box::new(move || {
        Box::pin(async move {
            flag.store(true, Ordering::SeqCst);
        })
    });
    store::with_after_read_hook(hook, async {
        let parallel = tokio::spawn(async move { end_session(&other, "s1").await.unwrap() });
        assert!(parallel.await.unwrap().is_some());
        assert!(
            !fired.load(Ordering::SeqCst),
            "an end_session in another task took this task's hook"
        );
        assert!(end_session(&mine, "s1").await.unwrap().is_some());
    })
    .await;
    assert!(
        fired.load(Ordering::SeqCst),
        "the hook never ran in its own task"
    );
}

// A logout can end the kept session while end-all runs. Then no master
// session is kept, so the unnamed 9.x master channels go with the rest.
#[tokio::test]
async fn end_all_keeps_unnamed_channels_only_while_the_kept_session_lives() {
    let db = memory().await;
    let unnamed = || async {
        count!(
            &db,
            "SELECT COUNT(*) FROM push_subscriptions WHERE username IS NULL"
        )
    };
    execute!(
        &db,
        "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username)
         VALUES ('https://example.invalid/legacy','sample','sample',NULL)"
    );
    // Control: a kept session that is still stored keeps them.
    execute!(
        &db,
        "INSERT INTO viewer_sessions(token,username,role,created_at,last_accessed)
         VALUES ('here','admin','master',unixepoch(),unixepoch())"
    );
    assert_eq!(protect_sessions(&db).await.unwrap(), 1);
    let (_, kept) = store::end_all(&db, Some("here"), None, false)
        .await
        .unwrap();
    assert!(kept);
    assert_eq!(unnamed().await, 1);
    // A kept session that lives only in memory keeps them too.
    let (_, kept) = store::end_all(&db, Some("memory"), None, true)
        .await
        .unwrap();
    assert!(kept);
    assert_eq!(unnamed().await, 1);
    // The kept session is gone: nothing is kept, and they go.
    execute!(&db, "DELETE FROM viewer_sessions");
    let (_, kept) = store::end_all(&db, Some("here"), None, false)
        .await
        .unwrap();
    assert!(
        !kept,
        "a session that no longer exists was reported as kept"
    );
    assert_eq!(
        unnamed().await,
        0,
        "unnamed master channels survived an end-all that kept no session"
    );
}

mod sso;

#[tokio::test]
async fn share_exchange_is_refused_where_its_cookie_cannot_sign_in() {
    let db = memory().await;
    execute!(&db,"INSERT INTO viewer_tokens(token_hash,token_salt,label,created_by,allowed_chat_ids,allowed_chat_refs)
        VALUES ('ebe48722779da2afad43d960c14be23647c78d15fcf3b7bba3f29f7cdb20f549','616263',
        'demo','operator','[]','[\"room\"]')");
    let unconfigured = Config::from_vars(|_| String::new()).unwrap();
    let anonymous = Config::from_vars(|key| {
        if key == "ALLOW_ANONYMOUS_VIEWER" {
            "true"
        } else {
            ""
        }
        .to_owned()
    })
    .unwrap();
    let mut proxy_only = config();
    proxy_only.password.clear();
    for cfg in [unconfigured, anonymous, proxy_only] {
        let a = app(&db, cfg);
        let reply = request(&a, "/auth/token", SHARE, &[], 403).await;
        assert!(reply.headers.get(header::SET_COOKIE).is_none());
    }
    // Behind the proxy the header identity wins over any cookie.
    let a = app(&db, config());
    request(&a, "/auth/token", SHARE, &[("x-identity", "sample")], 403).await;
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_sessions"), 0);
    assert_eq!(
        count!(&db, "SELECT COUNT(*) FROM viewer_tokens WHERE use_count>0"),
        0
    );
    let cookie = request(&a, "/auth/token", SHARE, &[], 200).await.cookie();
    request(&a, "/private", "", &[("cookie", &cookie)], 200).await;
}

#[tokio::test]
async fn failed_conversion_keeps_all_rows_at_their_original_revision() {
    let db = memory().await;
    execute!(
        &db,
        "INSERT INTO viewer_sessions(token,username,role,created_at,last_accessed) VALUES
       ('old_a','one','viewer',1,10),('old_b','two','viewer',2,20)"
    );
    execute!(
        &db,
        "CREATE TRIGGER refuse_second BEFORE UPDATE ON viewer_sessions WHEN OLD.username='two'
       BEGIN SELECT RAISE(ABORT, 'fixture'); END"
    );
    assert!(protect_sessions(&db).await.is_err());
    assert_eq!(
        count!(
            &db,
            "SELECT COUNT(*) FROM viewer_sessions WHERE token IN ('old_a','old_b')"
        ),
        2
    );
    execute!(&db, "DROP TRIGGER refuse_second");
    assert_eq!(protect_sessions(&db).await.unwrap(), 2);
    assert_eq!(protect_sessions(&db).await.unwrap(), 0);
}

/// Another process holds the SQLite write lock (#884). The pool waits 60 s for
/// a lock, as a real archive does, so a request that waits on the lock runs
/// into the 5 s limit here instead of answering at once.
async fn held_write_lock(mode: sqlx::sqlite::SqliteJournalMode, wal: bool) {
    use sqlx::sqlite::SqliteConnectOptions;
    use std::time::{Duration, Instant};

    async fn quick(app: &Router, path: &str, cookie: &str, status: u16) -> Reply {
        let start = Instant::now();
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            request(app, path, "", &[("cookie", cookie)], status),
        )
        .await
        .unwrap_or_else(|_| panic!("{path} waited for the write lock"));
        let took = start.elapsed();
        assert!(took < Duration::from_secs(1), "{path} took {took:?}");
        reply
    }

    let path = std::env::temp_dir().join(format!(
        "ta-access-lock-{}-{}.db",
        if wal { "wal" } else { "delete" },
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let opts = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .journal_mode(mode)
        .busy_timeout(Duration::from_secs(60));
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(opts.clone())
        .await
        .unwrap();
    let db = Database::Sqlite(pool.clone());
    db.migrate().await.unwrap();
    let a = app(&db, config());
    let cold = app(&db, config());

    let cached = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    let ended = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    let deleted = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    assert_eq!(quick(&a, "/private", &cached, 200).await.body[0], "master");
    request(&a, "/api/logout", "", &[("cookie", ended.as_str())], 200).await;
    // Another process ends a session. This viewer sees it on the next request.
    let raw = deleted.trim_start_matches("viewer_auth=");
    sqlx::query("DELETE FROM viewer_sessions WHERE token=$1")
        .bind(ta_scope::viewer_session_id(raw))
        .execute(&pool)
        .await
        .unwrap();
    quick(&a, "/private", &deleted, 401).await;

    let locker = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts.busy_timeout(Duration::from_secs(5)))
        .await
        .unwrap();
    let lock = locker.begin_with("BEGIN EXCLUSIVE").await.unwrap();

    for _ in 0..2 {
        assert_eq!(
            quick(&a, CHECK, &cached, 200).await.body["authenticated"],
            true
        );
        assert_eq!(quick(&a, "/private", &cached, 200).await.body[0], "master");
    }
    for revoked in [&ended, &deleted] {
        assert_eq!(
            quick(&a, CHECK, revoked, 200).await.body["authenticated"],
            false
        );
        quick(&a, "/private", revoked, 401).await;
    }
    if wal {
        // WAL readers never wait for the writer, so the database still answers.
        assert_eq!(
            quick(&cold, CHECK, &cached, 200).await.body["authenticated"],
            true
        );
        assert_eq!(
            quick(&cold, "/private", &cached, 200).await.body[0],
            "master"
        );
        quick(&cold, "/private", &ended, 401).await;
    } else {
        // Nothing can be read: a session this viewer never saw fails closed.
        quick(&cold, CHECK, &cached, 503).await;
        quick(&cold, "/private", &cached, 503).await;
        quick(&cold, "/private", &ended, 503).await;
    }

    lock.rollback().await.unwrap();
    locker.close().await;
    assert_eq!(
        quick(&cold, "/private", &cached, 200).await.body[0],
        "master"
    );
    quick(&cold, "/private", &ended, 401).await;
    db.close().await;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[tokio::test]
async fn wal_write_lock_neither_blocks_nor_signs_out_a_session() {
    held_write_lock(sqlx::sqlite::SqliteJournalMode::Wal, true).await;
}

#[tokio::test]
async fn rollback_journal_write_lock_neither_blocks_nor_signs_out_a_session() {
    held_write_lock(sqlx::sqlite::SqliteJournalMode::Delete, false).await;
}

#[tokio::test]
async fn database_error_keeps_cached_session_and_returns_503_when_uncached() {
    let db = memory().await;
    execute!(
        &db,
        "INSERT INTO viewer_accounts(username,password_hash,salt,allowed_accounts,allowed_chat_refs,no_download)
         VALUES ('reader','53ef7d15a867077da4ee26893939f1b5d91b620e22e62950fdcfa18f7d38b884','616263','[2]','[\"room\"]',1)"
    );
    let a = app(&db, config());
    let cold = app(&db, config());

    let master_cookie = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    let viewer_cookie = request(&a, "/api/login", VIEWER, &[], 200).await.cookie();
    let m = [("cookie", master_cookie.as_str())];
    let v = [("cookie", viewer_cookie.as_str())];

    assert_eq!(request(&a, "/private", "", &m, 200).await.body[0], "master");
    assert_eq!(request(&a, "/private", "", &v, 200).await.body[0], "viewer");

    // Simulate a database outage (e.g., PostgreSQL stopped).
    db.close().await;

    // Cached sessions stay authenticated on both /api/auth/check and data routes.
    let check_m = request(&a, CHECK, "", &m, 200).await;
    assert_eq!(check_m.body["authenticated"], true);
    assert_eq!(check_m.body["role"], "master");
    assert_eq!(request(&a, "/private", "", &m, 200).await.body[0], "master");

    let check_v = request(&a, CHECK, "", &v, 200).await;
    assert_eq!(check_v.body["authenticated"], true);
    assert_eq!(check_v.body["role"], "viewer");
    assert_eq!(
        request(&a, "/private", "", &v, 200).await.body,
        json!(["viewer", "reader", true, false, false, false, true])
    );

    // With no cached session, a database error returns 503, never 401/403 or authenticated:false.
    request(&cold, CHECK, "", &m, 503).await;
    request(&cold, "/private", "", &m, 503).await;
    request(&cold, "/ws/updates", "", &m, 503).await;

    // An unauthenticated visitor with no cookie still gets authenticated:false.
    assert_eq!(
        request(&cold, CHECK, "", &[], 200).await.body["authenticated"],
        false
    );
}

#[tokio::test]
async fn deleted_session_row_returns_401_immediately() {
    let db = memory().await;
    let a = app(&db, config());
    let cookie = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    let headers = [("cookie", cookie.as_str())];

    // Warm the cache.
    assert_eq!(
        request(&a, "/private", "", &headers, 200).await.body[0],
        "master"
    );
    assert_eq!(
        request(&a, CHECK, "", &headers, 200).await.body["authenticated"],
        true
    );

    // Delete the session row directly (revocation / another process).
    execute!(&db, "DELETE FROM viewer_sessions");

    // Revocation takes effect immediately (0 s bound).
    request(&a, "/private", "", &headers, 401).await;
    assert_eq!(
        request(&a, CHECK, "", &headers, 200).await.body["authenticated"],
        false
    );
    request(&a, "/ws/updates", "", &headers, 403).await;

    // A later database outage keeps the ended session refused.
    db.close().await;
    request(&a, "/private", "", &headers, 401).await;
}

// An uncached lookup reads a live session, then end-all ends it before the
// lookup caches it. The lookup must not leave an entry that a later
// database error would honour.
#[tokio::test]
async fn end_all_during_an_uncached_lookup_leaves_no_usable_session() {
    let db = memory().await;
    let a = app(&db, config());
    // Signed in on another viewer, so this one has neither session cached.
    let other = app(&db, config());
    let target = request(&other, "/api/login", MASTER, &[], 200)
        .await
        .cookie();
    let caller = request(&other, "/api/login", MASTER, &[], 200)
        .await
        .cookie();
    let t = [("cookie", target.as_str())];

    let (end_app, end_cookie) = (a.clone(), caller.clone());
    let hook: store::AfterReadHook = Box::new(move || {
        Box::pin(async move {
            let reply = request(&end_app, END, "", &[("cookie", end_cookie.as_str())], 200).await;
            assert_eq!(reply.body["ended"], 2);
        })
    });
    // Its read came before end-all, so this request itself still passes.
    AFTER_LOOKUP
        .scope(
            std::cell::RefCell::new(Some(hook)),
            request(&a, "/private", "", &t, 200),
        )
        .await;
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_sessions"), 0);

    db.close().await;
    request(&a, "/private", "", &t, 503).await;
    request(&a, CHECK, "", &t, 503).await;
    request(&a, "/private", "", &[("cookie", caller.as_str())], 401).await;
}

// Editing or deleting an account and revoking a share link end the cached
// sessions of this viewer with the commit, so a database error right after
// never lets them through. Each change also wakes the open sockets.
#[tokio::test]
async fn admin_revocations_end_cached_sessions() {
    type Signal = Arc<Mutex<Option<tokio::sync::watch::Receiver<()>>>>;
    async fn socket(
        Extension(slot): Extension<Signal>,
        Extension(signal): Extension<tokio::sync::watch::Receiver<()>>,
    ) -> Json<Value> {
        *slot.lock().unwrap() = Some(signal);
        Json(Value::Null)
    }
    async fn whoami(Extension(p): Extension<Principal>) -> Json<Value> {
        Json(json!(p.username))
    }
    async fn send(app: &Router, method: &str, path: &str, body: &str, cookie: &str) -> u16 {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("cookie", cookie)
            .header("content-type", "application/json")
            .extension(ConnectInfo(
                "192.0.2.1:9000".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(Body::from(body.to_owned()))
            .unwrap();
        app.clone().oneshot(req).await.unwrap().status().as_u16()
    }
    let db = memory().await;
    execute!(
        &db,
        "INSERT INTO viewer_accounts(username,password_hash,salt,allowed_accounts,allowed_chat_refs,no_download)
         VALUES ('reader','53ef7d15a867077da4ee26893939f1b5d91b620e22e62950fdcfa18f7d38b884','616263','[2]','[\"room\"]',1),
                ('second','53ef7d15a867077da4ee26893939f1b5d91b620e22e62950fdcfa18f7d38b884','616263','[2]','[\"room\"]',1)"
    );
    execute!(&db,"INSERT INTO viewer_tokens(token_hash,token_salt,label,created_by,allowed_chat_ids,allowed_chat_refs,no_download)
        VALUES ('ebe48722779da2afad43d960c14be23647c78d15fcf3b7bba3f29f7cdb20f549','616263','demo','operator','[]','[\"room\"]',1)");
    let slot = Signal::default();
    let a = build(
        db.clone(),
        ta_viewer_admin::management_routes(db.clone())
            .route("/private", get(whoami))
            .route("/ws/updates", get(socket))
            .layer(Extension(slot.clone())),
        config(),
    );
    let master = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    let reader = request(&a, "/api/login", VIEWER, &[], 200).await.cookie();
    let second = request(
        &a,
        "/api/login",
        &VIEWER.replacen("\"reader\"", "\"second\"", 1),
        &[],
        200,
    )
    .await
    .cookie();
    let share = request(&a, "/auth/token", SHARE, &[], 200).await.cookie();
    for cookie in [&master, &reader, &second, &share] {
        request(&a, "/private", "", &[("cookie", cookie.as_str())], 200).await;
    }
    request(&a, "/ws/updates", "", &[("cookie", &master)], 200).await;
    let mut signal = slot.lock().unwrap().take().unwrap();
    let mut woken = || {
        let woken = signal.has_changed().unwrap();
        signal.mark_unchanged();
        woken
    };
    assert!(!woken());
    let id = count!(
        &db,
        "SELECT id FROM viewer_accounts WHERE username='reader'"
    );
    let second_id = count!(
        &db,
        "SELECT id FROM viewer_accounts WHERE username='second'"
    );
    let token = count!(&db, "SELECT id FROM viewer_tokens");
    let path = format!("/api/admin/viewers/{id}");
    assert_eq!(
        send(&a, "PUT", &path, r#"{"is_active":false}"#, &master).await,
        200
    );
    assert!(woken());
    let path = format!("/api/admin/viewers/{second_id}");
    assert_eq!(send(&a, "DELETE", &path, "", &master).await, 200);
    assert!(woken());
    let path = format!("/api/admin/tokens/{token}");
    assert_eq!(send(&a, "DELETE", &path, "", &master).await, 200);
    assert!(woken());
    // Anybody can send a logout with a cookie nobody issued.
    let unknown = [("cookie", "viewer_auth=unknown")];
    request(&a, "/api/logout", "", &unknown, 200).await;
    assert!(!woken());
    let other = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    assert!(!woken());
    request(&a, "/api/logout", "", &[("cookie", &other)], 200).await;
    assert!(woken());

    db.close().await;
    for cookie in [&reader, &second, &share] {
        let c = [("cookie", cookie.as_str())];
        request(&a, "/private", "", &c, 401).await;
        assert_eq!(
            request(&a, CHECK, "", &c, 200).await.body["authenticated"],
            false
        );
    }
    request(&a, "/private", "", &[("cookie", master.as_str())], 200).await;
}

// A login that ends the user's oldest session also ends it in this cache.
#[tokio::test]
async fn a_session_pruned_by_a_login_stays_refused_while_the_database_is_unreadable() {
    let db = memory().await;
    let a = app(&db, config());
    let first = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    request(&a, "/private", "", &[("cookie", first.as_str())], 200).await;
    // Nine newer sessions, so the next login keeps them and ends the first.
    for n in 0..9 {
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query(
            "INSERT INTO viewer_sessions(token,username,role,created_at,last_accessed)
            VALUES ($1,'operator','master',4102444800,4102444800)",
        )
        .bind(format!("~{n}"))
        .execute(pool)
        .await
        .unwrap();
    }
    let latest = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_sessions"), 10);

    db.close().await;
    request(&a, "/private", "", &[("cookie", first.as_str())], 401).await;
    request(&a, "/private", "", &[("cookie", latest.as_str())], 200).await;
}

// A session ended in another process is unknown to this cache. A database
// error honours a cached session only for STALE_SECS after its last
// successful read, then answers 503 without signing the user out.
#[tokio::test]
async fn a_database_error_honours_a_cached_session_for_30_seconds_only() {
    let db = memory().await;
    let a = app(&db, config());
    let at = chrono::DateTime::from_timestamp(1_893_456_000, 0).unwrap();
    let cookie = {
        let _clock = ta_clock::fix(at);
        let cookie = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
        request(&a, "/private", "", &[("cookie", cookie.as_str())], 200).await;
        cookie
    };
    let c = [("cookie", cookie.as_str())];
    {
        let _clock = ta_clock::fix(at + chrono::Duration::seconds(20));
        request(&a, "/private", "", &c, 200).await;
    }
    db.close().await;
    {
        let _clock = ta_clock::fix(at + chrono::Duration::seconds(50));
        assert_eq!(
            request(&a, CHECK, "", &c, 200).await.body["authenticated"],
            true
        );
        request(&a, "/private", "", &c, 200).await;
    }
    {
        let _clock = ta_clock::fix(at + chrono::Duration::milliseconds(50_001));
        request(&a, "/private", "", &c, 503).await;
        request(&a, CHECK, "", &c, 503).await;
    }
    {
        // A clock that steps back confirms nothing either.
        let _clock = ta_clock::fix(at + chrono::Duration::seconds(10));
        request(&a, "/private", "", &c, 503).await;
    }
}

// A lookup that read a live session before its logout must not cache it
// after the logout tombstone is evicted, or a database error would let the
// ended cookie through.
#[tokio::test]
async fn a_lookup_older_than_a_logout_never_revives_the_session() {
    let db = memory().await;
    let a = app(&db, config());
    // Signed in on another viewer, so this one has no entry for it yet.
    let other = app(&db, config());
    let target = request(&other, "/api/login", MASTER, &[], 200)
        .await
        .cookie();
    let t = [("cookie", target.as_str())];
    // Live sessions that will fill the cache. Denied cookies take no cache
    // room, so only verified sessions can evict the logout tombstone.
    let fillers: Vec<String> = (0..MAX_CACHED_SESSIONS + 16)
        .map(|n| format!("filler-{n:032}"))
        .collect();
    for key in &fillers {
        match &db {
            Database::Sqlite(pool) => sqlx::query(
                "INSERT INTO viewer_sessions(token,username,role,created_at,last_accessed)
                VALUES ($1,'operator','master',unixepoch(),unixepoch())",
            )
            .bind(ta_scope::viewer_session_id(key))
            .execute(pool)
            .await
            .unwrap(),
            Database::Postgres(_) => unreachable!(),
        };
    }

    let (logout_app, cookie) = (a.clone(), target.clone());
    let hook: store::AfterReadHook = Box::new(move || {
        Box::pin(async move {
            request(
                &logout_app,
                "/api/logout",
                "",
                &[("cookie", cookie.as_str())],
                200,
            )
            .await;
            // Verified sessions fill the cache and evict the logout tombstone.
            for key in &fillers {
                let filler = format!("viewer_auth={key}");
                request(
                    &logout_app,
                    "/private",
                    "",
                    &[("cookie", filler.as_str())],
                    200,
                )
                .await;
            }
        })
    });
    // Its read came before the logout, so this request itself still passes.
    AFTER_LOOKUP
        .scope(
            std::cell::RefCell::new(Some(hook)),
            request(&a, "/private", "", &t, 200),
        )
        .await;
    assert_eq!(
        count!(&db, "SELECT COUNT(*) FROM viewer_sessions"),
        (MAX_CACHED_SESSIONS + 16) as i64
    );

    db.close().await;
    request(&a, "/private", "", &t, 503).await;
    request(&a, CHECK, "", &t, 503).await;
}

// Denied cookies change nothing for other viewers: they take no cache room
// from a verified session, and a lookup that overlaps them still caches.
#[tokio::test]
async fn denied_cookies_never_evict_or_block_a_verified_session() {
    let db = memory().await;
    let a = app(&db, config());
    let live = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    let l = [("cookie", live.as_str())];
    request(&a, "/private", "", &l, 200).await;
    for n in 0..MAX_CACHED_SESSIONS + 16 {
        let unknown = format!("viewer_auth=unknown-{n:032}");
        request(&a, CHECK, "", &[("cookie", unknown.as_str())], 200).await;
    }

    // Signed in on another viewer, so this one has no entry for it yet.
    let other = app(&db, config());
    let fresh = request(&other, "/api/login", MASTER, &[], 200)
        .await
        .cookie();
    let f = [("cookie", fresh.as_str())];
    let denials = a.clone();
    let hook: store::AfterReadHook = Box::new(move || {
        Box::pin(async move {
            for n in 0..4 {
                let unknown = format!("viewer_auth=unknown-{n:032}");
                request(
                    &denials,
                    "/private",
                    "",
                    &[("cookie", unknown.as_str())],
                    401,
                )
                .await;
            }
        })
    });
    AFTER_LOOKUP
        .scope(
            std::cell::RefCell::new(Some(hook)),
            request(&a, "/private", "", &f, 200),
        )
        .await;

    // Within the freshness window, both verified sessions answer from the
    // cache. A denied cookie was never cached, so it cannot answer.
    db.close().await;
    request(&a, "/private", "", &l, 200).await;
    request(&a, "/private", "", &f, 200).await;
    let denied = format!("viewer_auth=unknown-{:032}", 0);
    request(&a, "/private", "", &[("cookie", denied.as_str())], 503).await;
}

// A lookup that cannot reach the database gives up after LOOKUP_DEADLINE,
// so a cached session still answers within STALE_SECS. The wait confirms
// nothing: the session stays bound to its last successful read.
#[tokio::test]
async fn a_stalled_lookup_falls_back_to_the_cache_before_it_goes_stale() {
    let db = memory().await;
    let a = app(&db, config());
    let at = chrono::DateTime::from_timestamp(1_893_456_000, 0).unwrap();
    let cookie = {
        let _clock = ta_clock::fix(at);
        let cookie = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
        request(&a, "/private", "", &[("cookie", cookie.as_str())], 200).await;
        cookie
    };
    let c = [("cookie", cookie.as_str())];
    db.close().await;
    {
        let _clock = ta_clock::fix(at + chrono::Duration::seconds(20));
        let stall: store::AfterReadHook = Box::new(|| Box::pin(std::future::pending::<()>()));
        let started = Instant::now();
        let answered = tokio::time::timeout(
            LOOKUP_DEADLINE + Duration::from_secs(10),
            BEFORE_LOOKUP.scope(
                std::cell::RefCell::new(Some(stall)),
                request(&a, "/private", "", &c, 200),
            ),
        )
        .await;
        assert!(answered.is_ok(), "the stalled lookup was not bounded");
        assert!(started.elapsed() >= LOOKUP_DEADLINE);
    }
    {
        let _clock = ta_clock::fix(at + chrono::Duration::milliseconds(30_001));
        request(&a, "/private", "", &c, 503).await;
    }
}

#[tokio::test]
async fn whitespace_auth_and_share_token_only_behave_as_unconfigured() {
    let db = memory().await;
    for (label, vars) in [
        (
            "whitespace password",
            &[("VIEWER_USERNAME", "admin"), ("VIEWER_PASSWORD", "   ")][..],
        ),
        ("whitespace proxy", &[("AUTH_PROXY_HEADER", "   ")][..]),
        ("share-token-only", &[][..]),
    ] {
        let cfg = Config::from_vars(|k| {
            vars.iter()
                .find(|(key, _)| *key == k)
                .map_or_else(String::new, |(_, v)| (*v).to_owned())
        })
        .unwrap();
        assert!(!cfg.auth_configured(), "{label}");
        let app = app(&db, cfg);
        let _ = request(&app, "/private", "", &[], 503).await;
        let _ = request(&app, "/auth/token", r#"{"token":"tok"}"#, &[], 403).await;
    }
}

#[tokio::test]
async fn display_chat_ids_never_rewrites_bare_id_when_marked_channel_also_configured() {
    let db = memory().await;
    // Start with only the channel -1000000000007 archived; user chat 7 is not archived yet.
    execute!(
        &db,
        "INSERT INTO chats(id, type, title, ref, last_synced_message_id) VALUES (-1000000000007, 'channel', 'Chan 7', 'c7', 0)"
    );
    for display in ["7,-1000000000007", "-1000000000007,7"] {
        let cfg = Config::from_vars(|k| match k {
            "ALLOW_ANONYMOUS_VIEWER" => "true".to_owned(),
            "DISPLAY_CHAT_IDS" => display.to_owned(),
            _ => String::new(),
        })
        .unwrap();
        let probe = Router::new().route(
            "/allows-7",
            axum::routing::get(
                |axum::Extension(p): axum::Extension<Principal>| async move {
                    axum::Json(json!({
                        "user7": p.scope.allows(1, 7, "u7"),
                        "chan7": p.scope.allows(1, -1_000_000_000_007, "c7"),
                    }))
                },
            ),
        );
        let app = build(db.clone(), probe, cfg);
        // Prime the running viewer while only the channel is archived.
        let _ = request(&app, "/allows-7", "", &[], 200).await;
        // Archive user chat 7 while the viewer is running (no restart).
        execute!(
            &db,
            "INSERT OR IGNORE INTO chats(id, type, title, ref, last_synced_message_id) VALUES (7, 'private', 'User 7', 'u7', 0)"
        );
        // An allowed login must now see chat 7 without restarting the viewer.
        let r2 = request(&app, "/allows-7", "", &[], 200).await;
        assert_eq!(
            r2.body,
            json!({"user7": true, "chan7": true}),
            "display={display}: chat 7 stayed hidden until restart"
        );
        execute!(&db, "DELETE FROM chats WHERE id = 7");
    }
    // A lone bare id 7 when only channel -1000000000007 exists is still corrected.
    let lone = ta_db::normalize_display_chat_ids(&db, &[7]).await.unwrap();
    assert_eq!(lone, vec![-1_000_000_000_007]);
}

#[tokio::test]
async fn display_chat_ids_never_rewrites_when_opposite_sign_or_all_three_configured() {
    let db = memory().await;
    execute!(
        &db,
        "INSERT INTO chats(id, type, title, ref, last_synced_message_id) VALUES
         (-1000000000701, 'channel', 'Chan 701', 'c701', 0),
         (-1000000000702, 'channel', 'Chan 702', 'c702', 0),
         (-1000000000703, 'channel', 'Chan 703', 'c703', 0)"
    );
    // Both orders of 701,-701: channel -1000000000701 is NOT on the list and must stay hidden.
    for display in ["701,-701", "-701,701"] {
        let cfg = Config::from_vars(|k| match k {
            "ALLOW_ANONYMOUS_VIEWER" => "true".to_owned(),
            "DISPLAY_CHAT_IDS" => display.to_owned(),
            _ => String::new(),
        })
        .unwrap();
        let probe = Router::new().route(
            "/allows-701",
            axum::routing::get(
                |axum::Extension(p): axum::Extension<Principal>| async move {
                    axum::Json(json!({
                        "user": p.scope.allows(1, 701, "u701"),
                        "group": p.scope.allows(1, -701, "g701"),
                        "chan": p.scope.allows(1, -1_000_000_000_701, "c701"),
                    }))
                },
            ),
        );
        let app = build(db.clone(), probe, cfg);
        let r = request(&app, "/allows-701", "", &[], 200).await;
        assert_eq!(
            r.body,
            json!({"user": true, "group": true, "chan": false}),
            "display={display}: unconfigured channel must not become visible"
        );
    }
    // All three forms in both orders: bare 702 is not rewritten.
    for display in ["702,-702,-1000000000702", "-1000000000702,-702,702"] {
        let cfg = Config::from_vars(|k| match k {
            "ALLOW_ANONYMOUS_VIEWER" => "true".to_owned(),
            "DISPLAY_CHAT_IDS" => display.to_owned(),
            _ => String::new(),
        })
        .unwrap();
        let probe = Router::new().route(
            "/allows-702",
            axum::routing::get(
                |axum::Extension(p): axum::Extension<Principal>| async move {
                    axum::Json(json!({
                        "user": p.scope.allows(1, 702, "u702"),
                        "group": p.scope.allows(1, -702, "g702"),
                        "chan": p.scope.allows(1, -1_000_000_000_702, "c702"),
                    }))
                },
            ),
        );
        let app = build(db.clone(), probe, cfg);
        let r = request(&app, "/allows-702", "", &[], 200).await;
        assert_eq!(
            r.body,
            json!({"user": true, "group": true, "chan": true}),
            "display={display}: all three forms must stay allowed"
        );
    }
    // Lone 703 with only channel -1000000000703 archived is still corrected.
    let cfg = Config::from_vars(|k| match k {
        "ALLOW_ANONYMOUS_VIEWER" => "true".to_owned(),
        "DISPLAY_CHAT_IDS" => "703".to_owned(),
        _ => String::new(),
    })
    .unwrap();
    let probe = Router::new().route(
        "/allows-703",
        axum::routing::get(
            |axum::Extension(p): axum::Extension<Principal>| async move {
                axum::Json(json!({
                    "user": p.scope.allows(1, 703, "u703"),
                    "chan": p.scope.allows(1, -1_000_000_000_703, "c703"),
                }))
            },
        ),
    );
    let app = build(db.clone(), probe, cfg);
    let r = request(&app, "/allows-703", "", &[], 200).await;
    assert_eq!(r.body, json!({"user": false, "chan": true}));
}

#[test]
fn allow_anonymous_viewer_is_not_trimmed() {
    let cfg = Config::from_vars(|k| match k {
        "ALLOW_ANONYMOUS_VIEWER" => " true ".to_owned(),
        _ => String::new(),
    })
    .unwrap();
    assert!(!cfg.anonymous, "ALLOW_ANONYMOUS_VIEWER must not be trimmed");
    assert!(
        !cfg.auth_configured(),
        "whitespace-padded ALLOW_ANONYMOUS_VIEWER must not count as configured"
    );
}

#[tokio::test]
async fn proxy_only_login_reports_password_signin_not_configured() {
    let db = memory().await;
    let proxy_only = Config::from_vars(|k| match k {
        "AUTH_PROXY_HEADER" => "X-Remote-User".to_owned(),
        _ => String::new(),
    })
    .unwrap();
    let app_proxy = app(&db, proxy_only);
    let resp = request(&app_proxy, "/api/login", MASTER, &[], 503).await;
    assert_eq!(
        resp.body["detail"], "Password sign-in is not configured",
        "proxy-only auth must not report Viewer authentication is not configured"
    );

    let unconfigured = Config::from_vars(|_| String::new()).unwrap();
    let app_none = app(&db, unconfigured);
    let resp_none = request(&app_none, "/api/login", MASTER, &[], 503).await;
    assert_eq!(
        resp_none.body["detail"],
        "Viewer authentication is not configured"
    );
}

/// The lines of one step, without those of the HTTP layer.
async fn logged(step: impl Future<Output = ()>) -> Vec<String> {
    crate::log::capture(|| step).await
}

fn starts(lines: &[String], expected: &[&str]) {
    let same =
        lines.len() == expected.len() && lines.iter().zip(expected).all(|(l, e)| l.starts_with(e));
    assert!(same, "{lines:#?}");
}

/// web/main.py: ALLOW_ANONYMOUS_VIEWER turns the login off.
#[tokio::test]
async fn an_open_viewer_says_so_at_the_start() {
    let db = memory().await;
    let open = Config {
        anonymous: true,
        ..Default::default()
    };
    let lines = logged(async { drop(app(&db, open)) }).await;
    let disabled =
        "WARNING - Viewer authentication is DISABLED by explicit ALLOW_ANONYMOUS_VIEWER=true";
    assert_eq!(lines, [disabled]);
    let both = Config {
        anonymous: true,
        ..config()
    };
    let lines = logged(async { drop(app(&db, both)) }).await;
    assert!(lines.iter().all(|l| l != disabled), "{lines:?}");
}

/// web/main.py:2897 and the other audit rows. 9.x names who signed in. A name
/// typed at a login can be a password, so no line has one.
#[tokio::test]
async fn a_lost_audit_row_names_the_event_and_no_one() {
    let db = memory().await;
    execute!(
        &db,
        "INSERT INTO viewer_accounts(username,password_hash,salt)
         VALUES ('reader','53ef7d15a867077da4ee26893939f1b5d91b620e22e62950fdcfa18f7d38b884','616263')"
    );
    execute!(&db, "DROP TABLE viewer_audit_log");
    let a = app(&db, config());
    let wrong = r#"{"username":"typed-secret","password":"other-secret"}"#;
    for (data, status, event) in [
        (wrong, 401, " for failed login ("),
        (MASTER, 200, " for master login ("),
        (VIEWER, 200, " for viewer login ("),
    ] {
        let lines = logged(async {
            request(&a, "/api/login", data, &[], status).await;
        })
        .await;
        starts(
            &lines,
            &[&format!("WARNING - Failed to write audit log{event}")],
        );
        for name in ["secret", "operator", "reader"] {
            assert!(!lines[0].contains(name), "{lines:?}");
        }
    }
    let headers: HeaderMap = [(header::USER_AGENT, "test".parse().unwrap())]
        .into_iter()
        .collect();
    let mut req = Request::builder().uri("/");
    *req.headers_mut().unwrap() = headers;
    let meta = RequestInfo::read(&req.body(Body::empty()).unwrap(), &config());
    for (action, endpoint, event) in [
        ("login_failed", oidc::CALLBACK, " for failed OIDC login ("),
        ("login_success", oidc::CALLBACK, " for OIDC login ("),
        ("logout", "/api/logout", " ("),
    ] {
        let lines = logged(store::audit(
            &db, &meta, "secret", "viewer", action, endpoint,
        ))
        .await;
        starts(
            &lines,
            &[&format!("WARNING - Failed to write audit log{event}")],
        );
        assert!(!lines[0].contains("secret"), "{lines:?}");
    }
}

/// web/main.py: a login while the database is away.
#[tokio::test]
async fn a_login_without_the_database_says_what_it_did() {
    let db = memory().await;
    let a = app(&db, config());
    db.close().await;
    let lines = logged(async {
        request(&a, "/api/login", MASTER, &[], 200).await;
    })
    .await;
    starts(
        &lines,
        &[
            "WARNING - Database unavailable during login, falling back to env credentials: ",
            "WARNING - Failed to persist session to database: ",
            "WARNING - Failed to write audit log for master login (",
        ],
    );
    assert!(lines.iter().all(|l| !l.contains("operator")), "{lines:?}");
}

/// Every request reads its session again in an outage. 9.x waits ten seconds.
#[tokio::test]
async fn an_outage_logs_the_kept_session_once_in_ten_seconds() {
    let db = memory().await;
    let a = app(&db, config());
    let cookie = request(&a, "/api/login", MASTER, &[], 200).await.cookie();
    let c = [("cookie", cookie.as_str())];
    request(&a, "/private", "", &c, 200).await;
    db.close().await;
    let twice = async || {
        logged(async {
            for _ in 0..2 {
                request(&a, "/private", "", &c, 200).await;
            }
        })
        .await
    };
    let kept = "WARNING - Session revalidation failed (";
    starts(&twice().await, &[kept]);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::resume();
    starts(&twice().await, &[kept]);
}

#[tokio::test]
async fn the_session_clean_up_logs_its_count_and_its_failure() {
    let db = memory().await;
    let a = app(&db, config());
    request(&a, "/api/login", MASTER, &[], 200).await;
    let swept = logged(store::sweep(&db, now() + 60.)).await;
    assert_eq!(
        swept,
        ["INFO - Cleaned up 1 expired sessions from database"]
    );
    assert!(logged(store::sweep(&db, now() + 60.)).await.is_empty());
    execute!(&db, "DROP TABLE viewer_sessions");
    let failed = logged(store::sweep(&db, now())).await;
    starts(&failed, &["WARNING - DB session cleanup failed: "]);
}

/// web/main.py:981. The grant of 7.x gives no chat, and the line says why the
/// person sees none. Not for each request of one session.
#[tokio::test]
async fn an_old_grant_is_one_line_for_each_session() {
    const LINE: &str =
        "WARNING - Viewer identity carries an unconverted legacy grant; denying all chats";
    let db = memory().await;
    execute!(
        &db,
        "INSERT INTO viewer_accounts(username,password_hash,salt,allowed_chat_ids)
         VALUES ('reader','53ef7d15a867077da4ee26893939f1b5d91b620e22e62950fdcfa18f7d38b884','616263','[7]')"
    );
    let a = app(&db, config());
    let login = logged(async {
        let cookie = request(&a, "/api/login", VIEWER, &[], 200).await.cookie();
        let c = [("cookie", cookie.as_str())];
        for _ in 0..3 {
            let seen = request(&a, "/private", "", &c, 200).await;
            assert_eq!(seen.body[2], false);
        }
    })
    .await;
    assert_eq!(login, [LINE]);
    // A session row that 7.x wrote is read after a restart of the viewer.
    let cookie = request(&a, "/api/login", VIEWER, &[], 200).await.cookie();
    execute!(
        &db,
        "UPDATE viewer_sessions
         SET allowed_accounts=NULL,allowed_chat_refs=NULL,allowed_chat_ids='[7]'"
    );
    let restarted = app(&db, config());
    let c = [("cookie", cookie.as_str())];
    let again = logged(async {
        for _ in 0..3 {
            request(&restarted, "/private", "", &c, 200).await;
        }
    })
    .await;
    assert_eq!(again, [LINE]);
    execute!(&db, "UPDATE viewer_accounts SET allowed_chat_ids=NULL");
    let converted = logged(async {
        request(&a, "/api/login", VIEWER, &[], 200).await;
    })
    .await;
    assert_eq!(converted, Vec::<String>::new());
}

#[tokio::test]
async fn a_proxy_on_this_machine_without_its_setting_is_one_warning() {
    let read = |cfg: &Config, peer: &str, forwarded: bool| {
        let mut req = Request::builder().uri("/");
        if forwarded {
            req = req.header("x-forwarded-for", "203.0.113.9");
        }
        let mut req = req.body(Body::empty()).unwrap();
        let peer: std::net::SocketAddr = peer.parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        RequestInfo::read(&req, cfg).ip
    };
    let mut cfg = config();
    cfg.trust_forwarded = false;
    let lines = logged(async {
        read(&cfg, "127.0.0.1:9", false);
        read(&cfg, "192.0.2.7:9", true);
    })
    .await;
    assert_eq!(lines, Vec::<String>::new());
    let lines = logged(async {
        // The address that counts stays the one of the connection.
        assert_eq!(read(&cfg, "127.0.0.1:9", true), "127.0.0.1");
        assert_eq!(read(&cfg, "[::1]:9", true), "::1");
        assert_eq!(read(&cfg, "[::ffff:127.0.0.1]:9", true), "::ffff:127.0.0.1");
    })
    .await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("WARNING - "), "{lines:?}");
    assert!(lines[0].contains("TRUST_PROXY_HEADERS"), "{lines:?}");
    assert!(!lines[0].contains("127.0.0.1") && !lines[0].contains("203.0"));
    let trusted = config();
    let lines = logged(async {
        assert_eq!(read(&trusted, "127.0.0.1:9", true), "203.0.113.9");
    })
    .await;
    assert_eq!(lines, Vec::<String>::new());
}

/// web/main.py:910. One line says how people sign in.
#[tokio::test]
async fn the_login_mode_is_one_line_at_the_start() {
    let db = memory().await;
    let start = async |set: &[(&str, &str)]| {
        let cfg = Config::from_vars(|key| {
            let found = set.iter().find(|(k, _)| *k == key);
            found.map_or("", |(_, value)| value).to_owned()
        });
        logged(async { drop(app(&db, cfg.unwrap())) }).await
    };
    let login = [("VIEWER_USERNAME", "admin"), ("VIEWER_PASSWORD", "pw")];
    let password = |days| {
        format!("INFO - Viewer authentication is ENABLED (Master: admin, Session: {days} days)")
    };
    let proxy = ("AUTH_PROXY_HEADER", "X-Remote-User");
    assert_eq!(start(&login).await, [password(30)]);
    let both = [login[0], login[1], proxy, ("AUTH_SESSION_DAYS", "7")];
    assert_eq!(start(&both).await, [password(7)]);
    assert_eq!(
        start(&[proxy]).await,
        ["INFO - Trusted proxy authentication is ENABLED (Header: X-Remote-User)"]
    );
}

/// web/main.py:1578, once and without the name.
#[tokio::test]
async fn a_new_proxy_account_is_one_line_without_its_name() {
    let db = memory().await;
    let a = app(&db, config());
    let lines = logged(async {
        for _ in 0..2 {
            request(&a, "/private", "", &[("x-identity", "newperson")], 200).await;
        }
    })
    .await;
    assert_eq!(lines, ["INFO - Auto-created proxy-auth viewer account"]);
}

/// One failed wait of the database in these tests. A login that waits twice
/// takes at least double.
const WAIT: Duration = Duration::from_secs(3);

/// Send one login and check that it waited for the database once. One failed
/// wait takes `wait`.
async fn waits_once(a: &Router, wait: Duration, data: &str, status: u16) -> Vec<String> {
    let begun = Instant::now();
    let lines = logged(async {
        request(a, "/api/login", data, &[], status).await;
    })
    .await;
    let took = begun.elapsed();
    assert!(took >= wait / 2, "the login did not wait: {took:?}");
    assert!(took < wait * 2, "{took:?} {lines:?}");
    lines
}

const OUTAGE: [&str; 3] = [
    "WARNING - Database unavailable during login, falling back to env credentials: PoolTimedOut",
    "WARNING - Failed to persist session to database: PoolTimedOut",
    "WARNING - Failed to write audit log for master login (PoolTimedOut)",
];

#[tokio::test]
async fn a_login_waits_once_for_a_stopped_postgres() {
    // Nothing listens on this port. The pool tries again until its limit.
    let pool = PgPoolOptions::new()
        .acquire_timeout(WAIT)
        .connect_lazy("postgresql://unused@127.0.0.1:1/unused")
        .unwrap();
    let a = app(&Database::Postgres(pool), config());
    assert_eq!(waits_once(&a, WAIT, MASTER, 200).await, OUTAGE);
    let wrong = r#"{"username":"operator","password":"wrong"}"#;
    let refused = waits_once(&a, WAIT, wrong, 503).await;
    starts(&refused, &OUTAGE[..1]);
    // Only the database knows this account, so nothing lets it in.
    starts(&waits_once(&a, WAIT, VIEWER, 503).await, &OUTAGE[..1]);
}

/// The pool of the viewer waits 30 s for PostgreSQL. A login gives up as early
/// as a session lookup.
#[tokio::test]
async fn a_login_does_not_wait_the_whole_pool_timeout_for_a_stopped_postgres() {
    let pool = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(30))
        .connect_lazy("postgresql://unused@127.0.0.1:1/unused")
        .unwrap();
    let a = app(&Database::Postgres(pool), config());
    let wrong = r#"{"username":"operator","password":"wrong"}"#;
    let login = async |path, data, status| {
        let begun = Instant::now();
        request(&a, path, data, &[], status).await;
        begun.elapsed()
    };
    let (master, wrong, viewer, share) = tokio::join!(
        login("/api/login", MASTER, 200),
        login("/api/login", wrong, 503),
        login("/api/login", VIEWER, 503),
        login("/auth/token", SHARE, 503),
    );
    for took in [master, wrong, viewer, share] {
        assert!(
            took >= LOOKUP_DEADLINE && took < LOOKUP_DEADLINE * 2,
            "master {master:?}, wrong password {wrong:?}, account {viewer:?}, share {share:?}"
        );
    }
}

/// A server that refuses a connection for a reason of its own is there, so the
/// login waits for its read. One that starts or stops counts as away.
#[tokio::test]
async fn a_login_waits_for_a_postgres_that_only_refuses_more_clients() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let login = async |code: &'static str| {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut client, _) = server.accept().await.unwrap();
                let _ = client.read(&mut [0; 1024]).await;
                let fields = format!("SFATAL\0VFATAL\0C{code}\0Mno\0\0");
                let mut answer = vec![b'E'];
                answer.extend((fields.len() as u32 + 4).to_be_bytes());
                answer.extend(fields.as_bytes());
                let _ = client.write_all(&answer).await;
            }
        });
        let url = format!("postgresql://unused@127.0.0.1:{port}/unused?sslmode=disable");
        let db = Database::Postgres(PgPoolOptions::new().connect_lazy(&url).unwrap());
        let read = || async {
            tokio::time::sleep(Duration::from_secs(7)).await;
            Ok::<_, sqlx::Error>(())
        };
        let begun = Instant::now();
        let read = store::Waits::new(&db)
            .first(&db, &store::Probe::default(), read)
            .await;
        (read.is_ok(), begun.elapsed())
    };
    let (full, starting) = tokio::join!(login("53300"), login("57P03"));
    assert!(full.0, "too many clients: {full:?}");
    assert!(
        !starting.0 && starting.1 < LOOKUP_DEADLINE + Duration::from_secs(1),
        "starting up: {starting:?}"
    );
}

/// Only the first read of a login on PostgreSQL has the short limit. What it
/// leaves of the whole wait is there for the steps after it.
#[tokio::test(start_paused = true)]
async fn only_the_first_read_of_a_postgres_login_has_the_short_limit() {
    let whole = Duration::from_secs(30);
    let url = "postgresql://unused@127.0.0.1:1/unused";
    let pool = PgPoolOptions::new().acquire_timeout(whole);
    let postgres = Database::Postgres(pool.connect_lazy(url).unwrap());
    let pool = SqlitePoolOptions::new().acquire_timeout(whole);
    let sqlite = Database::Sqlite(pool.connect_lazy("sqlite::memory:").unwrap());
    let work = async |seconds| {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        Ok::<_, sqlx::Error>(())
    };

    let probe = store::Probe::default();
    let mut waits = store::Waits::new(&postgres);
    assert!(waits.first(&postgres, &probe, || work(4)).await.is_ok());
    assert!(waits.step(work(25)).await.is_ok());
    assert!(waits.step(work(2)).await.is_err());

    let begun = tokio::time::Instant::now();
    let mut waits = store::Waits::new(&postgres);
    assert!(waits.first(&postgres, &probe, || work(6)).await.is_err());
    // Nothing after it asks the database.
    assert!(waits.step(work(1)).await.is_err());
    let took = begun.elapsed();
    assert!(
        took < LOOKUP_DEADLINE + Duration::from_secs(1),
        "the login waited {took:?}"
    );

    let mut waits = store::Waits::new(&sqlite);
    assert!(waits.first(&sqlite, &probe, || work(20)).await.is_ok());

    // The first read hangs. A second one finds PostgreSQL back.
    let reads = std::cell::Cell::new(0);
    let read = || {
        reads.set(reads.get() + 1);
        work(if reads.get() == 1 { 60 } else { 1 })
    };
    let mut waits = store::Waits::new(&postgres);
    assert!(waits.first(&postgres, &probe, read).await.is_ok());
}

/// PostgreSQL is back 3 s after the login. The pool alone tries to connect
/// 2.55 s and 5.11 s after its first attempt, which is too late.
#[cfg(unix)]
#[tokio::test]
#[ignore = "requires an empty access_test database on a private PostgreSQL socket"]
async fn postgres_login_outlasts_a_short_outage() {
    let ready = PgPoolOptions::new()
        .connect_with(private_postgres())
        .await
        .unwrap();
    let reset = "DROP SCHEMA public CASCADE; CREATE SCHEMA public;";
    sqlx::raw_sql(reset).execute(&ready).await.unwrap();
    let db = Database::Postgres(ready);
    db.migrate().await.unwrap();
    logins(&db).await;
    // The server listens only on its own socket. This one leads to it.
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join(".s.PGSQL.5432");
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    let server = std::env::var("TA_ACCESS_TEST_SOCKET").unwrap();
    let pool = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(30))
        .connect_lazy_with(private_postgres().socket(folder.path()));
    let a = app(&Database::Postgres(pool), config());
    let back = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let server = format!("{server}/.s.PGSQL.5432");
        std::os::unix::fs::symlink(server, folder.path().join("new")).unwrap();
        std::fs::rename(folder.path().join("new"), &path).unwrap();
    };
    tokio::join!(
        back,
        request(&a, "/api/login", MASTER, &[], 200),
        request(&a, "/api/login", VIEWER, &[], 200),
        request(&a, "/auth/token", SHARE, &[], 200),
    );
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_sessions"), 3);
}

/// PostgreSQL is there, but another program locks the tables of the logins, or
/// long requests hold every connection of the pool. The logins wait for it.
#[tokio::test]
#[ignore = "requires an empty access_test database on a private PostgreSQL socket"]
async fn postgres_logins_wait_for_a_slow_or_busy_server() {
    let pool = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(30))
        .connect_with(private_postgres())
        .await
        .unwrap();
    let reset = "DROP SCHEMA public CASCADE; CREATE SCHEMA public;";
    sqlx::raw_sql(reset).execute(&pool).await.unwrap();
    let db = Database::Postgres(pool.clone());
    db.migrate().await.unwrap();
    logins(&db).await;
    let busy = Duration::from_secs(9);
    for locked in [true, false] {
        let mut held = Vec::new();
        let connections = if locked {
            1
        } else {
            pool.options().get_max_connections()
        };
        for _ in 0..connections {
            held.push(pool.begin().await.unwrap());
        }
        if locked {
            sqlx::query("LOCK TABLE viewer_accounts, viewer_tokens IN ACCESS EXCLUSIVE MODE")
                .execute(&mut *held[0])
                .await
                .unwrap();
        }
        let a = app(&db, config());
        let login = async |path, data, status| {
            let begun = Instant::now();
            request(&a, path, data, &[], status).await;
            begun.elapsed()
        };
        let wrong = r#"{"username":"reader","password":"wrong"}"#;
        let (_, master, viewer, share, wrong) = tokio::join!(
            async {
                tokio::time::sleep(busy).await;
                drop(held);
            },
            login("/api/login", MASTER, 200),
            login("/api/login", VIEWER, 200),
            login("/auth/token", SHARE, 200),
            login("/api/login", wrong, 401),
        );
        for took in [master, viewer, share, wrong] {
            assert!(
                took >= busy - Duration::from_secs(1) && took < busy * 2,
                "locked {locked}: {master:?} {viewer:?} {share:?} {wrong:?}"
            );
        }
        assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_sessions"), 3);
        execute!(&db, "DELETE FROM viewer_sessions");
    }
    db.close().await;
}

/// A SQLite archive whose write lock another program can take. A write waits
/// `wait` for it. The folder goes with the first value.
async fn lockable(wait: Duration) -> (tempfile::TempDir, Database, sqlx::SqlitePool) {
    let folder = tempfile::tempdir().unwrap();
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(folder.path().join("archive.db"))
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .busy_timeout(wait);
    let pool = SqlitePoolOptions::new()
        .connect_with(options)
        .await
        .unwrap();
    let db = Database::Sqlite(pool.clone());
    db.migrate().await.unwrap();
    (folder, db, pool)
}

#[tokio::test]
async fn a_login_waits_once_for_a_locked_sqlite() {
    let (_folder, db, pool) = lockable(WAIT).await;
    execute!(
        &db,
        "INSERT INTO viewer_accounts(username,password_hash,salt)
         VALUES ('reader','53ef7d15a867077da4ee26893939f1b5d91b620e22e62950fdcfa18f7d38b884','616263')"
    );
    let a = app(&db, config());
    let lock = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    starts(
        &waits_once(&a, WAIT, MASTER, 200).await,
        &[
            "WARNING - Failed to persist session to database: DatabaseError (code 5",
            "WARNING - Failed to write audit log for master login (DatabaseError (code 5",
        ],
    );
    // The database keeps the last word on an account of its own.
    request(&a, "/api/login", VIEWER, &[], 503).await;
    drop(lock);
    // The next login asks the database again.
    let lines = logged(async {
        request(&a, "/api/login", MASTER, &[], 200).await;
    })
    .await;
    assert_eq!(lines, Vec::<String>::new());
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_sessions"), 1);
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_audit_log"), 1);
}

/// Only a wait ends the database work of a login. After an error that came at
/// once the session is stored, so it lasts.
#[tokio::test]
async fn a_login_stores_its_session_after_an_error_that_came_at_once() {
    let db = memory().await;
    let a = app(&db, config());
    execute!(&db, "ALTER TABLE viewer_accounts RENAME TO away");
    request(&a, "/api/login", MASTER, &[], 200).await;
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_sessions"), 1);
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_audit_log"), 1);
}

/// DATABASE_TIMEOUT can be below one second.
#[tokio::test]
async fn a_login_waits_once_for_a_locked_sqlite_with_a_short_timeout() {
    let wait = Duration::from_millis(900);
    let (_folder, db, pool) = lockable(wait).await;
    let a = app(&db, config());
    let _lock = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    waits_once(&a, wait, MASTER, 200).await;
}

/// The time limit of the login in the slow-commit tests, and one COMMIT.
const LIMIT: Duration = Duration::from_secs(2);
const COMMIT: Duration = Duration::from_millis(2500);

/// A viewer account and a share link that can sign in.
async fn logins(db: &Database) {
    execute!(
        db,
        "INSERT INTO viewer_accounts(username,password_hash,salt)
         VALUES ('reader','53ef7d15a867077da4ee26893939f1b5d91b620e22e62950fdcfa18f7d38b884','616263')"
    );
    execute!(
        db,
        "INSERT INTO viewer_tokens(token_hash,token_salt,label,created_by,allowed_chat_ids,allowed_chat_refs)
         VALUES ('ebe48722779da2afad43d960c14be23647c78d15fcf3b7bba3f29f7cdb20f549','616263','demo','operator','[]','[\"room\"]')"
    );
}

/// A COMMIT that takes longer than a login may wait still stores the
/// session. So the login reports success, and its logout ends the session.
/// `slow` makes the next COMMIT that stores a session slow.
async fn slow_commits(db: &Database, slow: impl Fn()) {
    logins(db).await;
    let a = app(db, config());
    for (path, data) in [
        ("/api/login", MASTER),
        ("/api/login", VIEWER),
        ("/auth/token", SHARE),
    ] {
        slow();
        let begun = Instant::now();
        let mut cookie = String::new();
        let lines = logged(async {
            cookie = request(&a, path, data, &[], 200).await.cookie();
        })
        .await;
        let took = begun.elapsed();
        let stored = count!(db, "SELECT COUNT(*) FROM viewer_sessions");
        request(&a, "/api/logout", "", &[("cookie", &cookie)], 200).await;
        let left = count!(db, "SELECT COUNT(*) FROM viewer_sessions");
        assert_eq!((stored, left), (1, 0), "{path} {took:?} {lines:?}");
        assert_eq!(lines, Vec::<String>::new());
        assert!(took >= COMMIT, "the COMMIT was not slow: {took:?}");
    }
}

#[tokio::test]
async fn a_slow_commit_never_leaves_the_session_of_a_failed_login() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .acquire_timeout(LIMIT)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let db = Database::Sqlite(pool.clone());
    db.migrate().await.unwrap();
    let slow = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let armed = slow.clone();
    let mut conn = pool.acquire().await.unwrap();
    conn.lock_handle().await.unwrap().set_commit_hook(move || {
        if armed.swap(false, Ordering::SeqCst) {
            std::thread::sleep(COMMIT);
        }
        true
    });
    drop(conn);
    slow_commits(&db, || slow.store(true, Ordering::SeqCst)).await;
}

fn private_postgres() -> PgConnectOptions {
    let socket = std::env::var("TA_ACCESS_TEST_SOCKET").unwrap();
    PgConnectOptions::new()
        .socket(socket)
        .port(5432)
        .username("viewer_test")
        .database("access_test")
        .ssl_mode(sqlx::postgres::PgSslMode::Disable)
}

#[tokio::test]
#[ignore = "requires an empty access_test database on a private PostgreSQL socket"]
async fn postgres_slow_commit_never_leaves_the_session_of_a_failed_login() {
    let pool = PgPoolOptions::new()
        .acquire_timeout(LIMIT)
        .connect_with(private_postgres())
        .await
        .unwrap();
    let reset = "DROP SCHEMA public CASCADE; CREATE SCHEMA public;";
    sqlx::raw_sql(reset).execute(&pool).await.unwrap();
    let db = Database::Postgres(pool.clone());
    db.migrate().await.unwrap();
    // A deferred trigger runs inside the COMMIT.
    sqlx::raw_sql(
        "CREATE FUNCTION slow() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN PERFORM pg_sleep(2.5); RETURN NULL; END $$;
         CREATE CONSTRAINT TRIGGER slow AFTER INSERT ON viewer_sessions
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION slow();",
    )
    .execute(&pool)
    .await
    .unwrap();
    slow_commits(&db, || {}).await;
    db.close().await;
}

/// BEGIN takes no lock on PostgreSQL, so a statement after it can meet a lock
/// another connection holds.
#[tokio::test]
#[ignore = "requires an empty access_test database on a private PostgreSQL socket"]
async fn postgres_login_behind_a_lock_ends_in_time_and_stores_nothing() {
    // One connection: the next login needs the one that waited.
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(LIMIT)
        .connect_with(private_postgres())
        .await
        .unwrap();
    let reset = "DROP SCHEMA public CASCADE; CREATE SCHEMA public;";
    sqlx::raw_sql(reset).execute(&pool).await.unwrap();
    let db = Database::Postgres(pool);
    db.migrate().await.unwrap();
    logins(&db).await;
    let other = PgPoolOptions::new()
        .connect_with(private_postgres())
        .await
        .unwrap();
    let a = app(&db, config());
    for (path, data, status) in [
        ("/api/login", MASTER, 200),
        ("/api/login", VIEWER, 503),
        ("/auth/token", SHARE, 503),
    ] {
        let mut lock = other.begin().await.unwrap();
        sqlx::query("LOCK TABLE viewer_sessions IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut *lock)
            .await
            .unwrap();
        let login = request(&a, path, data, &[], status);
        let answer = tokio::time::timeout(LIMIT * 4, login).await;
        assert!(answer.is_ok(), "{path} still waits after {:?}", LIMIT * 4);
        lock.rollback().await.unwrap();
        // Only the session of the next login is there.
        request(&a, path, data, &[], 200).await;
        assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_sessions"), 1);
        execute!(&db, "DELETE FROM viewer_sessions");
    }
    db.close().await;
}

/// Lock the login tables, as another program could.
async fn lock_logins(other: &sqlx::PgPool) -> sqlx::PgTransaction<'static> {
    let mut lock = other.begin().await.unwrap();
    sqlx::query(
        "LOCK TABLE viewer_accounts, viewer_tokens, viewer_sessions IN ACCESS EXCLUSIVE MODE",
    )
    .execute(&mut *lock)
    .await
    .unwrap();
    lock
}

/// While another program locks the login tables, a session confirmed in the
/// last 30 seconds goes on, and one that ended here stays out, both after a
/// short wait. Nothing else gets in. When PostgreSQL answers, it decides.
#[tokio::test]
#[ignore = "requires an empty access_test database on a private PostgreSQL socket"]
async fn postgres_lock_on_the_login_tables_holds_up_no_signed_in_page() {
    let pool = PgPoolOptions::new()
        .max_connections(15)
        .acquire_timeout(Duration::from_secs(30))
        .connect_with(private_postgres())
        .await
        .unwrap();
    let reset = "DROP SCHEMA public CASCADE; CREATE SCHEMA public;";
    sqlx::raw_sql(reset).execute(&pool).await.unwrap();
    let db = Database::Postgres(pool.clone());
    db.migrate().await.unwrap();
    logins(&db).await;
    execute!(
        &db,
        "INSERT INTO viewer_accounts(username,password_hash,salt)
         SELECT name,password_hash,salt FROM viewer_accounts,(VALUES ('second'),('third')) n(name)"
    );
    let locker = PgPoolOptions::new()
        .connect_with(private_postgres())
        .await
        .unwrap();
    async fn who(Extension(p): Extension<Principal>) -> Json<Value> {
        Json(json!(p.no_download))
    }
    let routes = || {
        ta_viewer_admin::management_routes(db.clone())
            .route("/private", get(who))
            .route("/ws/updates", get(who))
    };
    let a = build(db.clone(), routes(), config());
    let other = build(db.clone(), routes(), config());
    // One address may try 15 logins.
    let address = std::cell::Cell::new(0);
    let sign_in = async |app: &Router, path: &str, data: &str| {
        address.set(address.get() + 1);
        let from = format!("192.0.2.{}", address.get());
        let cookie = request(app, path, data, &[("x-forwarded-for", &from)], 200)
            .await
            .cookie();
        request(app, "/private", "", &[("cookie", &cookie)], 200).await;
        cookie
    };
    let admin = async |method: &str, path: String, body: &str, cookie: &str| {
        let req = Request::builder()
            .method(method)
            .uri(&path)
            .header("cookie", cookie)
            .header("content-type", "application/json")
            .extension(ConnectInfo(
                "192.0.2.1:9000".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(Body::from(body.to_owned()))
            .unwrap();
        assert_eq!(a.clone().oneshot(req).await.unwrap().status(), 200);
    };
    let page = async |path: &str, cookie: &str, status| {
        let begun = Instant::now();
        let reply = request(&a, path, "", &[("cookie", cookie)], status).await;
        (reply.body, begun.elapsed())
    };
    let named = |name: &str| VIEWER.replacen("reader", name, 1);
    let soon = Duration::from_secs(2);

    // Ended here: the oldest of eleven, by an account edit, by an account
    // delete, with its share link, and by a logout.
    let mut masters = Vec::new();
    for _ in 0..11 {
        masters.push(sign_in(&a, "/api/login", MASTER).await);
    }
    let master = masters.pop().unwrap();
    let logout = masters.pop().unwrap();
    let edited = sign_in(&a, "/api/login", &named("second")).await;
    let deleted = sign_in(&a, "/api/login", &named("third")).await;
    let revoked = sign_in(&a, "/auth/token", SHARE).await;
    let id = count!(
        &db,
        "SELECT id::BIGINT FROM viewer_accounts WHERE username='second'"
    );
    let body = r#"{"is_active":false}"#;
    admin("PUT", format!("/api/admin/viewers/{id}"), body, &master).await;
    let id = count!(
        &db,
        "SELECT id::BIGINT FROM viewer_accounts WHERE username='third'"
    );
    admin("DELETE", format!("/api/admin/viewers/{id}"), "", &master).await;
    let id = count!(&db, "SELECT id::BIGINT FROM viewer_tokens");
    let body = r#"{"is_revoked":true}"#;
    admin("PUT", format!("/api/admin/tokens/{id}"), body, &master).await;
    request(&a, "/api/logout", "", &[("cookie", &logout)], 200).await;
    let ended = [&masters[0], &edited, &deleted, &revoked, &logout];

    let reader = sign_in(&a, "/api/login", VIEWER).await;
    let unknown = sign_in(&other, "/api/login", VIEWER).await;
    // Another viewer ends this session. This one has not heard of it.
    let elsewhere = sign_in(&a, "/api/login", VIEWER).await;
    request(&other, "/api/logout", "", &[("cookie", &elsewhere)], 200).await;
    // The grant of a stored session changes, and this viewer has not read it.
    execute!(
        &db,
        "UPDATE viewer_sessions SET no_download=1 WHERE username='reader'"
    );

    page("/private", &master, 200).await;
    let confirmed = ta_clock::now();
    let lock = lock_logins(&locker).await;
    for cookie in [&master, &reader, &elsewhere] {
        for path in ["/private", "/ws/updates", CHECK] {
            let (body, took) = page(path, cookie, 200).await;
            assert!(took < soon, "{path} waited {took:?}");
            assert!(path != CHECK || body["authenticated"] == true);
        }
    }
    assert_eq!(page("/private", &reader, 200).await.0, false);
    for cookie in ended {
        for (path, status) in [("/private", 401), ("/ws/updates", 403), (CHECK, 200)] {
            let (body, took) = page(path, cookie, status).await;
            assert!(took < soon, "{path} waited {took:?}");
            assert!(path != CHECK || body["authenticated"] == false);
        }
    }
    // Many pages at once leave the other queries of a page their connections.
    let pages: Vec<_> = (0..100)
        .map(|_| {
            let (a, cookie) = (a.clone(), master.clone());
            tokio::spawn(async move {
                request(&a, "/private", "", &[("cookie", &cookie)], 200).await;
            })
        })
        .collect();
    let begun = Instant::now();
    for page in pages {
        page.await.unwrap();
    }
    let answered = begun.elapsed();
    sqlx::query("SELECT 1").execute(&pool).await.unwrap();
    let took = begun.elapsed();
    assert!(
        took < soon,
        "answered after {answered:?}, pool after {took:?}"
    );
    // The memory never lets in a session it does not know.
    let waited = tokio::join!(
        page("/private", &unknown, 503),
        page("/ws/updates", &unknown, 503),
        page(CHECK, &unknown, 503),
    );
    for (_, took) in [waited.0, waited.1, waited.2] {
        assert!(took > LOOKUP_DEADLINE - Duration::from_secs(1));
    }
    // The memory could end during a short wait: PostgreSQL gets the full time.
    {
        let _clock = ta_clock::fix(confirmed + chrono::Duration::milliseconds(29_500));
        let (_, took) = page("/private", &master, 200).await;
        assert!(took > LOOKUP_DEADLINE - Duration::from_secs(1), "{took:?}");
    }
    // Nor one it confirmed longer ago.
    {
        let _clock = ta_clock::fix(ta_clock::now() + chrono::Duration::seconds(31));
        tokio::join!(
            page("/private", &master, 503),
            page("/private", &reader, 503),
            page("/private", &elsewhere, 503),
        );
    }

    // PostgreSQL answers again, and the first answer decides.
    lock.rollback().await.unwrap();
    page("/private", &elsewhere, 401).await;
    assert_eq!(page("/private", &reader, 200).await.0, true);
    page("/private", &master, 200).await;
    page("/private", &unknown, 200).await;
    // An end of every session holds here too, but for the one kept.
    let all = format!("{END}?keep_current=true");
    request(&a, &all, "", &[("cookie", &master)], 200).await;
    let _lock = lock_logins(&locker).await;
    page("/private", &reader, 401).await;
    page("/private", &master, 200).await;
}
