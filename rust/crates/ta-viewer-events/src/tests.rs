use super::*;
use axum::{
    Extension,
    body::{Body, to_bytes},
    http::{HeaderMap, Request},
};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use ta_scope::{ChatScope, Principal};
use tower::ServiceExt;

mod property;

fn settings() -> Settings {
    Settings {
        mode: "full".into(),
        contact: "mailto:viewer@example.invalid".into(),
        keys: None,
        configured: HashSet::from(["operator".into()]),
        display: None,
        origins: HashSet::from(["*".into(), "https://allowed.invalid".into()]),
        proxy_header: String::new(),
        lifetime: Duration::from_secs(86400),
        connections: 1,
        subscriptions: 1,
    }
}

/// Sends one request with the production client, HTTPS apart, and returns
/// every User-Agent value a local receiver reads.
async fn agents(client: reqwest::ClientBuilder) -> Vec<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://push.invalid:{}/",
        server.local_addr().unwrap().port()
    );
    let receive = async {
        let (mut socket, _) = server.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(socket.read_u8().await.unwrap());
        }
        let ok = b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";
        socket.write_all(ok).await.unwrap();
        String::from_utf8(head).unwrap()
    };
    let client = client.https_only(false).build().unwrap();
    let (head, sent) = tokio::join!(receive, client.get(url).send());
    assert_eq!(sent.unwrap().status(), 204);
    head.lines()
        .filter_map(|l| l.split_once(": "))
        .filter(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
        .map(|(_, value)| value.to_owned())
        .collect()
}

#[tokio::test]
async fn a_web_push_names_the_program_once() {
    let client = push::client("push.invalid", &["127.0.0.1:0".parse().unwrap()]);
    assert_eq!(agents(client.unwrap()).await, [ta_http::USER_AGENT]);
}

fn user(name: &str) -> Principal {
    Principal {
        username: name.to_owned(),
        role: "viewer".into(),
        scope: ChatScope::from_columns([], None, None, false),
        no_download: false,
    }
}

async fn fixture() -> (Arc<App>, SqlitePool) {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = db.clone() else {
        unreachable!()
    };
    sqlx::raw_sql("INSERT INTO chats(account_id,id,ref,type,title,last_synced_message_id)
        VALUES(1,7,'one','private','Room',0),(2,7,'two','private',NULL,0),(1,8,'three','private',NULL,0);
        INSERT INTO viewer_accounts(username,password_hash,salt,allowed_accounts) VALUES
        ('reader','x','x','[1]'), ('other','x','x',NULL);").execute(&pool).await.unwrap();
    (App::new(db, settings()), pool)
}

fn unlimited() -> ta_scope::Limited {
    user("reader").scope.limited()
}

async fn shared(app: &App) -> ta_db::SenderSource {
    app.db.sender_source(unlimited()).await
}

async fn request(
    app: &Arc<App>,
    principal: Option<Principal>,
    path: &str,
    data: &str,
) -> (u16, Value) {
    let mut req = Request::builder()
        .method(if path.ends_with("config") {
            "GET"
        } else {
            "POST"
        })
        .uri(path)
        .header("User-Agent", "a".repeat(520))
        .body(Body::from(data.to_owned()))
        .unwrap();
    if let Some(user) = principal {
        req.extensions_mut().insert(user);
    }
    let result = routes(app.clone()).oneshot(req).await.unwrap();
    let status = result.status().as_u16();
    let bytes = to_bytes(result.into_body(), 8192).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

const SUB: &str = "/api/push/subscribe";
const UNSUB: &str = "/api/push/unsubscribe";
// A numeric address exercises validation without DNS. These tests never
// start the delivery task or connect to a push endpoint.
const ENDPOINT: &str = "https://93.184.216.34/example";
// The P-256 generator point and an all-zero auth secret: well-formed keys
// that `vapid::encrypt` accepts, with no secret in them.
const P256DH: &str =
    "BGsX0fLhLEJH-Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT-NC4v4af5uO5-tKfA-eFivOM1drMV7Oy7ZAaDe_UfU";
const AUTH: &str = "AAAAAAAAAAAAAAAAAAAAAA";
fn body() -> Value {
    json!({"endpoint":ENDPOINT,"keys":{"p256dh":P256DH,"auth":AUTH}})
}

// F027: keys the encoder refuses are refused before anything is stored.
#[tokio::test]
async fn registration_refuses_keys_that_cannot_encrypt() {
    let (app, pool) = fixture().await;
    let mut point = P256DH.to_owned();
    point.replace_range(1..2, "A"); // 0x04 prefix becomes 0x00
    for (p256dh, auth) in [
        ("synthetic", AUTH),
        (point.as_str(), AUTH),
        (P256DH, "fixture"),
        (P256DH, "AAAAAAAAAAAAAAAAAAAA"),
    ] {
        let data = json!({"endpoint":ENDPOINT,"keys":{"p256dh":p256dh,"auth":auth}});
        assert_eq!(
            request(&app, Some(user("reader")), SUB, &data.to_string()).await,
            (400, json!({"detail":"Invalid subscription keys"}))
        );
    }
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 0);
    assert!(vapid::encrypt(P256DH, AUTH, b"x").is_some());
    assert_eq!(
        request(&app, Some(user("reader")), SUB, &body().to_string())
            .await
            .0,
        200
    );
}

// F028: a failed unsubscribe write is a retryable error, not "not_found".
#[tokio::test]
async fn a_failed_unsubscribe_write_is_retryable() {
    let (app, pool) = fixture().await;
    request(&app, Some(user("reader")), SUB, &body().to_string()).await;
    sqlx::query("ALTER TABLE push_subscriptions RENAME TO push_gone")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        request(&app, Some(user("reader")), UNSUB, &body().to_string())
            .await
            .0,
        503
    );
    sqlx::query("ALTER TABLE push_gone RENAME TO push_subscriptions")
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            request(&app, Some(user("reader")), UNSUB, &body().to_string()).await,
            (200, json!({"status":"unsubscribed"}))
        );
    }
}

#[tokio::test]
async fn config_and_endpoint_validation() {
    let (app, _) = fixture().await;
    let (_, config) = request(&app, None, "/api/push/config", "").await;
    assert_eq!(config["enabled"], true);
    let restarted = App::new(app.db.clone(), settings());
    assert_eq!(
        request(&restarted, None, "/api/push/config", "").await.1,
        config
    );
    let basic = App::new(
        app.db.clone(),
        Settings {
            mode: "basic".into(),
            ..settings()
        },
    );
    assert_eq!(
        request(&basic, None, "/api/push/config", "").await.1,
        json!({"mode":"basic","enabled":false,"vapid_public_key":null})
    );
    assert_eq!(
        request(&basic, Some(user("reader")), SUB, "{}").await.0,
        400
    );
    assert_eq!(request(&app, None, SUB, "{}").await.0, 401);
    for path in [SUB, UNSUB] {
        assert_eq!(
            request(&app, Some(user("reader")), path, "[").await.1["detail"],
            "Invalid JSON"
        );
        assert_eq!(request(&app, Some(user("reader")), path, "{}").await.0, 400);
    }
    for raw in [
        "http://example.invalid",
        "https://user@public.invalid",
        "https://a.local",
        "https://localhost.",
        "https://127.1",
        "https://[::1]",
        "https://[::ffff:192.168.1.1]",
        "https://169.254.1.1",
        "https://10.8.8.8",
        "https://224.0.0.1",
    ] {
        let mut data = body();
        data["endpoint"] = raw.into();
        assert_eq!(
            request(&app, Some(user("reader")), SUB, &data.to_string())
                .await
                .1["detail"],
            "Invalid subscription endpoint"
        );
    }
    let mut data = body();
    data["chat_id"] = 7.into();
    assert_eq!(
        request(&app, Some(user("reader")), SUB, &data.to_string())
            .await
            .0,
        400
    );
}

#[tokio::test]
async fn scoped_upsert_owner_delete_and_prune() {
    let (app, pool) = fixture().await;
    let mut data = body();
    let first = app.resolve("one").await.unwrap().unwrap();
    let second = app.resolve("two").await.unwrap().unwrap();
    for hidden in ["two", "absent"] {
        data["chat_ref"] = hidden.into();
        assert_eq!(
            request(&app, Some(user("reader")), SUB, &data.to_string()).await,
            (404, json!({"detail":"Chat not found"}))
        );
    }
    data["chat_ref"] = "one".into();
    let mut reader = user("reader");
    reader.scope = ChatScope::from_columns([], Some("[1]"), None, false);
    assert_eq!(
        request(&app, Some(reader), SUB, &data.to_string()).await,
        (200, json!({"status":"subscribed","chat_ref":"one"}))
    );
    let row:(String,String,String,i32)=sqlx::query_as("SELECT allowed_accounts,allowed_chat_refs,allowed_chat_ids,length(user_agent) FROM push_subscriptions")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(row, ("[1]".into(), r#"["one"]"#.into(), "[]".into(), 500));
    assert!(push::recipients(&app, &second).await.unwrap().is_empty());
    let (original, _) = push::recipients(&app, &first).await.unwrap().pop().unwrap();
    assert!(original.current(&app, &first).await.unwrap());
    assert_eq!(
        request(&app, Some(user("other")), UNSUB, &data.to_string())
            .await
            .1["status"],
        "unsubscribed"
    );
    assert!(original.current(&app, &first).await.unwrap());
    assert_eq!(
        request(&app, Some(user("other")), SUB, &body().to_string())
            .await
            .1["chat_ref"],
        Value::Null
    );
    assert!(!original.current(&app, &first).await.unwrap());
    original.prune(&app, 410).await;
    let (next, _) = push::recipients(&app, &second)
        .await
        .unwrap()
        .pop()
        .unwrap();
    next.prune(&app, 500).await;
    assert!(next.current(&app, &second).await.unwrap());
    // A 403 is a refused request (a VAPID or clock problem on our side, or a
    // provider rule), not proof the device unsubscribed: keep the channel.
    next.prune(&app, 403).await;
    assert!(next.current(&app, &second).await.unwrap());
    next.prune(&app, 404).await;
    assert!(!next.current(&app, &second).await.unwrap());
    request(&app, Some(user("reader")), SUB, &data.to_string()).await;
    assert_eq!(
        request(&app, Some(user("reader")), UNSUB, &data.to_string())
            .await
            .0,
        200
    );
    assert!(push::recipients(&app, &first).await.unwrap().is_empty());
}

#[tokio::test]
async fn push_liveness_grants_and_fail_closed_lookup() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    sqlx::raw_sql("INSERT INTO viewer_tokens(id,token_hash,token_salt,created_by,allowed_chat_ids,allowed_accounts)
       VALUES (4,'x','x','operator','[]','[1]');
       INSERT INTO push_subscriptions(endpoint,p256dh,auth,username,allowed_accounts,allowed_chat_ids) VALUES
       ('A','k','a','operator',NULL,NULL),('B','k','a','reader','[1]','[]'),('C','k','a',NULL,NULL,NULL),
       ('D','k','a','token:token:4','[1]',NULL),('H','k','a','token:token:4','[1]',NULL),('E','k','a','deleted',NULL,NULL),
       ('F','k','a','reader',NULL,'[7]'),('G','k','a',NULL,'not-json',NULL);").execute(&pool).await.unwrap();
    assert_eq!(push::recipients(&app, &chat).await.unwrap().len(), 5);
    sqlx::raw_sql("UPDATE viewer_accounts SET allowed_chat_refs='[]'; UPDATE viewer_tokens SET expires_at='2001-01-01 00:00:00';").execute(&pool).await.unwrap();
    assert_eq!(push::recipients(&app, &chat).await.unwrap().len(), 2);
    sqlx::raw_sql("UPDATE viewer_accounts SET is_active=0,allowed_chat_refs=NULL; UPDATE viewer_tokens SET expires_at=NULL,is_revoked=1;").execute(&pool).await.unwrap();
    assert_eq!(push::recipients(&app, &chat).await.unwrap().len(), 2);
    sqlx::query("DROP TABLE viewer_tokens")
        .execute(&pool)
        .await
        .unwrap();
    assert!(push::recipients(&app, &chat).await.is_err());
}

async fn subscribe_as(app: &Arc<App>, principal: Principal, cookie: Option<&str>) -> (u16, Value) {
    let mut req = Request::builder()
        .method("POST")
        .uri(SUB)
        .body(Body::from(body().to_string()))
        .unwrap();
    if let Some(cookie) = cookie {
        req.headers_mut().insert("cookie", cookie.parse().unwrap());
    }
    req.extensions_mut().insert(principal);
    let result = routes(app.clone()).oneshot(req).await.unwrap();
    let status = result.status().as_u16();
    let bytes = to_bytes(result.into_body(), 8192).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn channels(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions")
        .fetch_one(pool)
        .await
        .unwrap()
}

// Sessions are stored under the hashed cookie, as the access layer writes them.
fn sid(cookie: &str) -> String {
    ta_scope::viewer_session_id(cookie)
}

fn share(name: &str) -> Principal {
    Principal {
        role: "token".into(),
        ..user(name)
    }
}

// A master without a session cookie (the trusted proxy's) has no stored row,
// so its periodic refresh needs no connection: a pool that cannot hand one
// out must not close its socket as revoked.
#[tokio::test]
async fn a_master_without_a_cookie_refreshes_without_a_connection() {
    let (app, pool) = fixture().await;
    let master = Principal {
        role: "master".into(),
        ..user("admin")
    };
    let proxy = access::Identity::new(&app, master.clone(), &HeaderMap::new());
    let mut headers = HeaderMap::new();
    headers.insert("cookie", "viewer_auth=mock".parse().unwrap());
    let cookie = access::Identity::new(&app, master, &headers);
    pool.close().await;
    assert!(
        proxy.refresh(&app).await.unwrap().is_some(),
        "a cookie-less master must keep its scope without the database"
    );
    // Control: the pool is closed, and a cookie-backed master is still checked.
    assert!(cookie.refresh(&app).await.is_err());
}

// A link expires at its stored instant: `expires_at>now` refuses it at that
// exact second. 9.x stored the time with six fractional digits, so the
// bound must carry them too, or `.000000` sorts after the bare second.
#[tokio::test]
async fn a_share_link_is_refused_at_its_exact_expiry_second() {
    let (app, pool) = fixture().await;
    sqlx::raw_sql("INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_accounts,expires_at)
       VALUES (1,'shared','a','x','operator','[]','[1]','2030-01-01 00:00:00.000000');").execute(&pool).await.unwrap();
    let expiry = chrono::DateTime::from_timestamp(1_893_456_000, 0).unwrap();
    let identity = access::Identity::new(&app, share("token:shared"), &HeaderMap::new());
    let before = {
        let _clock = ta_clock::fix(expiry - chrono::Duration::microseconds(1));
        identity.refresh(&app).await.unwrap().is_some()
    };
    let at = {
        let _clock = ta_clock::fix(expiry);
        identity.refresh(&app).await.unwrap().is_some()
    };
    assert!(before);
    assert!(!at);
}

// A rename moves a link to a new name. Its old sessions keep the old name,
// which the link no longer mints, so they cannot register; the device opens
// the link again and subscribes under the new name. A later link with the
// old label owns that name alone.
#[tokio::test]
async fn a_renamed_share_link_subscribes_again_under_its_new_name() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    sqlx::raw_sql("INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_accounts)
       VALUES (1,'y','a','x','operator','[]','[1]');").execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO viewer_sessions(token,username,role,source_token_id,created_at,last_accessed)
       VALUES ($1,'token:x','token',1,unixepoch(),unixepoch()),
              ($2,'token:y','token',1,unixepoch(),unixepoch());",
    )
    .bind(ta_scope::viewer_session_id("before"))
    .bind(ta_scope::viewer_session_id("after"))
    .execute(&pool)
    .await
    .unwrap();
    let owners = || async {
        sqlx::query_scalar::<_, String>("SELECT username FROM push_subscriptions")
            .fetch_all(&pool)
            .await
            .unwrap()
    };
    // Link 1 was renamed from x to y. Its session from before the rename is
    // refused, while no link mints x and after link 2 takes the label.
    let before = Some("viewer_auth=before");
    assert_eq!(subscribe_as(&app, share("token:x"), before).await.0, 403);
    sqlx::raw_sql("INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_accounts)
       VALUES (2,'x','b','x','operator','[]','[1]');").execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO viewer_sessions(token,username,role,source_token_id,created_at,last_accessed)
       VALUES ($1,'token:x','token',2,unixepoch(),unixepoch());",
    )
    .bind(ta_scope::viewer_session_id("other"))
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(subscribe_as(&app, share("token:x"), before).await.0, 403);
    assert!(owners().await.is_empty());
    // Link 2 registers its own device under x.
    let other = Some("viewer_auth=other");
    assert_eq!(subscribe_as(&app, share("token:x"), other).await.0, 200);
    assert_eq!(owners().await, ["token:x"]);
    assert_eq!(push::recipients(&app, &chat).await.unwrap().len(), 1);
    // Link 1's device, opened again after the rename, registers under y.
    sqlx::query("DELETE FROM push_subscriptions")
        .execute(&pool)
        .await
        .unwrap();
    let after = Some("viewer_auth=after");
    assert_eq!(subscribe_as(&app, share("token:y"), after).await.0, 200);
    assert_eq!(owners().await, ["token:y"]);
    assert_eq!(push::recipients(&app, &chat).await.unwrap().len(), 1);
}

// A channel records only its owner name, as in 9.x. A share link owns it
// only while it is the one link that mints the name, counting revoked and
// expired links, and it is live. Anything else fails closed, and a
// registration delivery would not honour is refused with the reason.
#[tokio::test]
async fn share_push_needs_exactly_one_live_link_for_its_name() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    sqlx::raw_sql("INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_accounts)
       VALUES (1,'shared','a','x','operator','[]','[1]'),(2,'shared','b','x','operator','[]','[1]');").execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO viewer_sessions(token,username,role,source_token_id,created_at,last_accessed)
       VALUES ($1,'token:shared','token',1,unixepoch(),unixepoch());",
    )
    .bind(ta_scope::viewer_session_id("mock"))
    .execute(&pool)
    .await
    .unwrap();
    let cookie = Some("viewer_auth=mock");
    // Two live links share the label: refused, nothing stored.
    let (status, reply) = subscribe_as(&app, share("token:shared"), cookie).await;
    assert_eq!(status, 409);
    assert!(
        reply["detail"]
            .as_str()
            .unwrap()
            .contains("more than one share link")
    );
    assert_eq!(channels(&pool).await, 0);
    // A channel 9.x stored under that name gets nothing, and revoking link 1
    // keeps it silent while link 2 lives.
    sqlx::query("INSERT INTO push_subscriptions(endpoint,p256dh,auth,username) VALUES ('old','k','a','token:shared')")
        .execute(&pool)
        .await
        .unwrap();
    assert!(push::recipients(&app, &chat).await.unwrap().is_empty());
    sqlx::query("UPDATE viewer_tokens SET is_revoked=1 WHERE id=1")
        .execute(&pool)
        .await
        .unwrap();
    assert!(push::recipients(&app, &chat).await.unwrap().is_empty());
    sqlx::raw_sql("DELETE FROM push_subscriptions; DELETE FROM viewer_tokens WHERE id=2;")
        .execute(&pool)
        .await
        .unwrap();
    // One link mints the name. Revoked, its session ends too; live, it works.
    assert_eq!(
        subscribe_as(&app, share("token:shared"), cookie).await.0,
        401
    );
    sqlx::query("UPDATE viewer_tokens SET is_revoked=0")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        subscribe_as(&app, share("token:shared"), cookie).await.0,
        200
    );
    let live = push::recipients(&app, &chat).await.unwrap();
    assert_eq!(live.len(), 1);
    // An expired link keeps its session for reads, but its channel goes
    // silent and a new registration is refused.
    sqlx::query("UPDATE viewer_tokens SET expires_at='2001-01-01 00:00:00'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(push::recipients(&app, &chat).await.unwrap().is_empty());
    assert!(!live[0].0.current(&app, &chat).await.unwrap());
    let (status, reply) = subscribe_as(&app, share("token:shared"), cookie).await;
    assert_eq!(status, 403);
    assert!(
        reply["detail"]
            .as_str()
            .unwrap()
            .contains("has expired, was revoked or was renamed")
    );
    let mut headers = HeaderMap::new();
    headers.insert("cookie", "viewer_auth=mock".parse().unwrap());
    let identity = access::Identity::new(&app, share("token:shared"), &headers);
    assert!(identity.refresh(&app).await.unwrap().is_some());
}

// The channel lookup uses the name the token exchange mints, cut to the 255
// characters the session table holds.
#[tokio::test]
async fn a_long_share_label_keeps_its_push_channel() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    let label = "l".repeat(250);
    let name = ta_db::share_username(3, Some(&label));
    assert_eq!(name.chars().count(), 255);
    sqlx::query("INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_accounts)
       VALUES (3,$1,'a','x','operator','[]','[1]')").bind(&label).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO viewer_sessions(token,username,role,source_token_id,created_at,last_accessed)
       VALUES ($1,$2,'token',3,unixepoch(),unixepoch())",
    )
    .bind(ta_scope::viewer_session_id("long"))
    .bind(&name)
    .bind(sid("long"))
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        subscribe_as(&app, share(&name), Some("viewer_auth=long"))
            .await
            .0,
        200
    );
    assert_eq!(push::recipients(&app, &chat).await.unwrap().len(), 1);
}

// Delivery and registration go by the owner the name resolves to, never by
// the `token:` prefix. A viewer account and a share link that claim one name
// both lose push until the link is renamed or deleted. A revoked link still
// claims its name: its old channels must never pass to the viewer.
#[tokio::test]
async fn a_viewer_named_like_a_share_link_loses_push_until_the_link_is_gone() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    sqlx::query("INSERT INTO viewer_accounts(username,password_hash,salt,allowed_accounts) VALUES ('token:reader','x','x','[1]')")
        .execute(&pool)
        .await
        .unwrap();
    // Alone, the viewer works like any viewer.
    assert_eq!(subscribe_as(&app, user("token:reader"), None).await.0, 200);
    assert_eq!(push::recipients(&app, &chat).await.unwrap().len(), 1);
    // A live link minting the same name: nobody gets alerts, and a new
    // registration says why.
    sqlx::query("INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_accounts)
       VALUES (5,'reader','a','x','operator','[]','[1]')").execute(&pool).await.unwrap();
    assert!(push::recipients(&app, &chat).await.unwrap().is_empty());
    let (status, reply) = subscribe_as(&app, user("token:reader"), None).await;
    assert_eq!(status, 409);
    assert!(
        reply["detail"]
            .as_str()
            .unwrap()
            .contains("more than one account or share link")
    );
    // Revoked, the link still claims the name, and the refusal says what to
    // do about it.
    sqlx::query("UPDATE viewer_tokens SET is_revoked=1")
        .execute(&pool)
        .await
        .unwrap();
    assert!(push::recipients(&app, &chat).await.unwrap().is_empty());
    let (status, reply) = subscribe_as(&app, user("token:reader"), None).await;
    assert_eq!(status, 409);
    assert_eq!(
        reply["detail"],
        "Push is unavailable: a share link with this label still exists (expired or revoked). \
         Delete or rename it to turn on push for this name."
    );
    // Deleting the link gives the name back to the viewer.
    sqlx::query("DELETE FROM viewer_tokens")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(subscribe_as(&app, user("token:reader"), None).await.0, 200);
    assert_eq!(push::recipients(&app, &chat).await.unwrap().len(), 1);
}

#[tokio::test]
async fn exact_token_and_session_revocation() {
    let (app, pool) = fixture().await;
    sqlx::raw_sql("INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_accounts)
       VALUES (1,'shared','a','x','operator','[]','[1]'),(2,'shared','b','x','operator','[]','[2]');").execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO viewer_sessions(token,username,role,source_token_id,created_at,last_accessed)
       VALUES ($1,'token:shared','token',1,unixepoch(),unixepoch());",
    )
    .bind(ta_scope::viewer_session_id("mock"))
    .execute(&pool)
    .await
    .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("cookie", "x=1; viewer_auth=mock".parse().unwrap());
    let identity = access::Identity::new(
        &app,
        Principal {
            role: "token".into(),
            ..user("token:shared")
        },
        &headers,
    );
    let current = identity.refresh(&app).await.unwrap().unwrap();
    assert!(current.allows(&app.resolve("one").await.unwrap().unwrap()));
    assert!(!current.allows(&app.resolve("two").await.unwrap().unwrap()));
    sqlx::query("UPDATE viewer_tokens SET is_revoked=1 WHERE id=1")
        .execute(&pool)
        .await
        .unwrap();
    assert!(identity.refresh(&app).await.unwrap().is_none());
    sqlx::raw_sql("UPDATE viewer_tokens SET is_revoked=0; DELETE FROM viewer_sessions")
        .execute(&pool)
        .await
        .unwrap();
    assert!(identity.refresh(&app).await.unwrap().is_none());
}

// A session minted from a token stays bound to that token id.
// A label edit and link expiry leave the session alive, as on HTTP; only
// revocation ends it. The legacy push owner lookup by minted name still
// requires a live link.
#[tokio::test]
async fn exact_token_session_survives_label_edit_and_link_expiry() {
    let (app, pool) = fixture().await;
    sqlx::raw_sql("INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_accounts)
       VALUES (1,'shared','a','x','operator','[]','[1]');").execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO viewer_sessions(token,username,role,source_token_id,created_at,last_accessed)
       VALUES ($1,'token:shared','token',1,unixepoch(),unixepoch());",
    )
    .bind(ta_scope::viewer_session_id("mock"))
    .execute(&pool)
    .await
    .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("cookie", "viewer_auth=mock".parse().unwrap());
    let identity = access::Identity::new(
        &app,
        Principal {
            role: "token".into(),
            ..user("token:shared")
        },
        &headers,
    );
    let one = app.resolve("one").await.unwrap().unwrap();
    let two = app.resolve("two").await.unwrap().unwrap();
    sqlx::query("UPDATE viewer_tokens SET label='renamed' WHERE id=1")
        .execute(&pool)
        .await
        .unwrap();
    let current = identity.refresh(&app).await.unwrap().unwrap();
    assert!(current.allows(&one));
    assert!(!current.allows(&two));
    sqlx::query("UPDATE viewer_tokens SET label='shared', expires_at='2001-01-01 00:00:00'")
        .execute(&pool)
        .await
        .unwrap();
    let current = identity.refresh(&app).await.unwrap().unwrap();
    assert!(current.allows(&one));
    assert!(!app.owner_allows("token:shared", &one).await.unwrap());
    sqlx::query("UPDATE viewer_tokens SET expires_at=NULL")
        .execute(&pool)
        .await
        .unwrap();
    assert!(app.owner_allows("token:shared", &one).await.unwrap());
    sqlx::query("UPDATE viewer_tokens SET is_revoked=1")
        .execute(&pool)
        .await
        .unwrap();
    assert!(identity.refresh(&app).await.unwrap().is_none());
}

const INSERT: &str = r#"INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned,text,raw_data,sender_name)
    VALUES (1,7,5,CURRENT_TIMESTAMP,0,0,'hello','{"contact":{"vcard":"private","name":"stub"},"entities":[{"document_id":9007199254740993}]}','  Sender '),
           (2,7,5,CURRENT_TIMESTAMP,0,0,NULL,NULL,NULL);
    INSERT INTO media(account_id,chat_id,message_id,id,type,file_path,downloaded)
    VALUES(1,7,5,'7_5_photo_v2','photo','media/photo.jpg',1);"#;

#[tokio::test]
async fn offline_polling_frames_and_redaction() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    let empty = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();
    sqlx::raw_sql(INSERT).execute(&pool).await.unwrap();
    let initial = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();
    let events = feed::changes(&chat, &empty, &initial);
    assert_eq!(events.len(), 1);
    let msg = &events[0]["message"];
    assert_eq!(msg["media"]["url"], "/media/one/5_photo?v=2");
    assert_eq!(
        msg["raw_data"]["entities"][0]["document_id"],
        "9007199254740993"
    );
    assert!(msg.get("chat_id").is_none());
    let limited = feed::frame(events[0].clone(), true);
    assert!(
        limited["message"]["raw_data"]["contact"]
            .get("vcard")
            .is_none()
    );
    assert_eq!(limited["message"]["media"]["file_path"], Value::Null);
    assert_eq!(limited["message"]["media"]["no_download"], true);
    assert_eq!(msg["raw_data"]["contact"]["vcard"], "private");
    sqlx::raw_sql(r#"UPDATE messages SET text='new',is_pinned=1,raw_data='{"entities":[]}' WHERE account_id=1;
      UPDATE media SET file_path='new.jpg';
      INSERT INTO reactions(account_id,chat_id,message_id,emoji,count) VALUES(1,7,5,'ok',2),(2,7,5,'other',3);
      INSERT INTO media_transcripts(account_id,media_id,status,text,created_at,requested_at)
        VALUES(1,'7_5_photo_v2','done','never sent',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);"#).execute(&pool).await.unwrap();
    let after = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();
    let events = feed::changes(&chat, &initial, &after);
    assert_eq!(events.len(), 4);
    assert_eq!(events[0]["entities"], json!([]));
    assert_eq!(
        feed::frame(events[0].clone(), true)["media"]["url"],
        Value::Null
    );
    assert_eq!(
        events[1],
        json!({"type":"pin","chat_ref":"one","message_ids":[5],"pinned":true})
    );
    assert_eq!(events[2]["reactions"], json!([{"emoji":"ok","count":2}]));
    assert_eq!(
        events[3],
        json!({"type":"transcript","chat_ref":"one","message_id":5,"transcript_id":1,"status":"done"})
    );
    sqlx::query("UPDATE messages SET is_deleted=1, deleted_at=CURRENT_TIMESTAMP")
        .execute(&pool)
        .await
        .unwrap();
    let deleted = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();
    assert_eq!(
        feed::changes(&chat, &after, &deleted)[0]["deletion_mode"],
        "soft"
    );
    assert_eq!(
        feed::changes(&chat, &after, &empty)[0]["deletion_mode"],
        "hard"
    );
    assert!(feed::changes(&chat, &after, &after).is_empty());
}

// A downloaded media row wins over an older pending row, as on the
// media route.
#[tokio::test]
async fn snapshot_prefers_the_downloaded_media_row() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    sqlx::raw_sql(
        "INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
           VALUES(1,7,5,CURRENT_TIMESTAMP,0,0);
         INSERT INTO media(account_id,chat_id,message_id,id,type,file_path,downloaded) VALUES
           (1,7,5,'7_5_photo_a','photo',NULL,0),(1,7,5,'7_5_photo_b','photo','media/b.jpg',1);",
    )
    .execute(&pool)
    .await
    .unwrap();
    let state = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();
    let events = feed::changes(&chat, &Default::default(), &state);
    let media = &events[0]["message"]["media"];
    assert_eq!(media["downloaded"], true, "{media}");
    assert_eq!(media["file_path"], "media/b.jpg");
}

// A listener-style notification payload for account 1.
fn live(message: Value) -> Value {
    json!({"type":"new_message","account_id":1,"chat_id":7,"data":{"message":message}})
}

// Drain what `notify` queued. These tests never call `push::start` with
// queued notices, so nothing reaches a push service.
fn queued(app: &App) -> Vec<push::Notice> {
    let mut guard = app.push.rx.lock().unwrap();
    let rx = guard.as_mut().unwrap();
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

#[tokio::test]
async fn push_follows_live_new_message_events_only() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    // Backups, imports and listener backfills write rows without a
    // notification. They must not produce a push.
    sqlx::raw_sql(INSERT).execute(&pool).await.unwrap();
    assert!(queued(&app).is_empty());
    for (kind, data) in [
        ("edit", json!({"message_id":5,"new_text":"x"})),
        ("pin", json!({"message_ids":[5]})),
        ("reaction", json!({"message_id":5,"reactions":[]})),
        ("delete", json!({"message_id":5})),
        (
            "transcript",
            json!({"message_id":5,"transcript_id":1,"status":"done"}),
        ),
    ] {
        let payload = json!({"type":kind,"account_id":1,"chat_id":7,"data":data});
        push::notify(&app, &chat, &feed::incoming(&chat, &payload).unwrap());
    }
    assert!(queued(&app).is_empty());
    // The bridge passes the frame `feed::incoming` built, media reshaped.
    let message = json!({"id":5,"text":"hello","sender_name":"  Sender ",
        "media":{"type":"photo","file_path":"media/photo.jpg"}});
    let frame = feed::incoming(&chat, &live(message)).unwrap();
    push::notify(&app, &chat, &frame);
    let notices = queued(&app);
    assert_eq!(notices.len(), 1);
    assert!(notices[0].chat == chat);
    assert_eq!(notices[0].message_id, 5);
    assert_eq!(notices[0].text, "hello");
    assert_eq!(notices[0].sender.as_deref(), Some("Sender"));
    for mode in ["basic", "off"] {
        let other = App::new(
            app.db.clone(),
            Settings {
                mode: mode.into(),
                ..settings()
            },
        );
        push::notify(&other, &chat, &frame);
        assert!(queued(&other).is_empty());
    }
}

#[tokio::test]
async fn push_queue_is_bounded_and_never_waits() {
    let (app, _) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    let frame = feed::incoming(&chat, &live(json!({"id":1,"text":"x"}))).unwrap();
    // `notify` is synchronous: a burst past the bound drops the newest
    // notices instead of growing memory or waiting.
    for _ in 0..push::QUEUE + 50 {
        push::notify(&app, &chat, &frame);
    }
    assert_eq!(queued(&app).len(), push::QUEUE);
    // Once the receiver is gone, a notice is dropped and no task starts.
    app.push.rx.lock().unwrap().take();
    push::notify(&app, &chat, &frame);
    assert!(push::start(&app).is_none());
}

#[tokio::test]
async fn push_worker_starts_once_and_ends_with_the_app() {
    let (app, _) = fixture().await;
    let worker = push::start(&app).unwrap();
    assert!(push::start(&app).is_none());
    drop(app);
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn push_payload_matches_python_sender_title_and_preview() {
    let (app, pool) = fixture().await;
    sqlx::raw_sql(
        "INSERT INTO users(id,username,first_name,last_name,is_bot) VALUES
         (40,'handle','Ada',NULL,0),(41,'only',NULL,'  ',0);",
    )
    .execute(&pool)
    .await
    .unwrap();
    let one = app.resolve("one").await.unwrap().unwrap();
    let two = app.resolve("two").await.unwrap().unwrap();
    let hundred = "x".repeat(100);
    let notice = |chat: &access::Chat, message: Value| {
        push::Notice::from_event(chat, &feed::incoming(chat, &live(message)).unwrap())
    };

    let first = notice(
        &one,
        json!({"id":5,"text":"🌐".repeat(101),"sender_name":"  Sender "}),
    )
    .unwrap()
    .render(&app, shared(&app).await)
    .await
    .unwrap();
    assert_eq!(first["title"], "Room");
    assert_eq!(first["body"], format!("Sender: {}...", "🌐".repeat(100)));
    assert_eq!(first["tag"], "chat-one");
    assert_eq!(first["icon"], "/static/favicon.ico");
    assert_eq!(
        first["data"],
        json!({"type":"new_message","chat_ref":"one","message_id":5,"url":"/?chat=one&msg=5"})
    );

    for (chat, message, title, body) in [
        // No chat title falls back; empty text is media; first and last
        // name follow a blank sender name.
        (
            &two,
            json!({"id":6,"text":"","sender_name":" ","first_name":"Ada","last_name":"Lovelace","username":"x"}),
            "Telegram",
            "Ada Lovelace: [Media]",
        ),
        (
            &one,
            json!({"id":7,"text":null,"username":"user"}),
            "Room",
            "user: [Media]",
        ),
        (&one, json!({"id":8,"text":false}), "Room", "[Media]"),
        (
            &one,
            json!({"id":9,"text":hundred}),
            "Room",
            hundred.as_str(),
        ),
        // Only a frame without any name reads the sender row.
        (&one, json!({"text":"hi","sender_id":40}), "Room", "Ada: hi"),
        (
            &one,
            json!({"text":"hi","sender_id":41}),
            "Room",
            "only: hi",
        ),
        (&one, json!({"text":"hi","sender_id":99}), "Room", "hi"),
        (
            &one,
            json!({"text":"hi","sender_name":"Bob","sender_id":40}),
            "Room",
            "Bob: hi",
        ),
    ] {
        let payload = notice(chat, message)
            .unwrap()
            .render(&app, shared(&app).await)
            .await
            .unwrap();
        assert_eq!(
            (payload["title"].as_str(), payload["body"].as_str()),
            (Some(title), Some(body))
        );
    }
    // A missing id is 0, as `message.get("id", 0)`.
    let zero = notice(&one, json!({"text":"hi"}))
        .unwrap()
        .render(&app, shared(&app).await)
        .await
        .unwrap();
    assert_eq!(zero["data"]["url"], "/?chat=one&msg=0");

    // Shapes Python cannot read send no push there either.
    for message in [
        json!(null),
        json!({"id":1,"text":5}),
        json!({"id":"1","text":"x"}),
    ] {
        assert!(notice(&one, message).is_none());
    }
    let pin = feed::incoming(&one, &json!({"type":"pin","chat_id":7,"data":{}})).unwrap();
    assert!(push::Notice::from_event(&one, &pin).is_none());
}

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest},
};

type Socket = WebSocketStream<tokio::io::DuplexStream>;

// Complete the actual Hyper upgrade over in-memory duplex I/O.
async fn open_socket(app: &Arc<App>, origin: &str) -> Result<Socket, u16> {
    open_socket_with(app, origin, None).await
}

/// `signal` is what the login layer adds: it says that a session ended.
async fn open_socket_with(
    app: &Arc<App>,
    origin: &str,
    signal: Option<tokio::sync::watch::Receiver<()>>,
) -> Result<Socket, u16> {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let mut router = routes(app.clone()).layer(Extension(user("reader")));
    if let Some(signal) = signal {
        router = router.layer(Extension(signal));
    }
    tokio::spawn(async move {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(
                hyper_util::rt::TokioIo::new(server),
                hyper_util::service::TowerToHyperService::new(router),
            )
            .with_upgrades()
            .await;
    });
    let mut req = "ws://viewer.invalid/ws/updates"
        .into_client_request()
        .unwrap();
    req.headers_mut().insert("origin", origin.parse().unwrap());
    match tokio_tungstenite::client_async(req, client).await {
        Ok((socket, _)) => Ok(socket),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            Err(response.status().as_u16())
        }
        Err(e) => panic!("unexpected handshake result {e}"),
    }
}

async fn receive(socket: &mut Socket) -> Message {
    tokio::time::timeout(Duration::from_secs(6), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

async fn exchange(socket: &mut Socket, value: Value) -> Value {
    socket.send(Message::text(value.to_string())).await.unwrap();
    serde_json::from_str(receive(socket).await.into_text().unwrap().as_str()).unwrap()
}

#[tokio::test]
async fn socket_protocol_origin_limits_and_live_revocation() {
    let (app, pool) = fixture().await;
    assert_eq!(
        open_socket(&app, "https://different.invalid")
            .await
            .unwrap_err(),
        403
    );
    let mut ws = open_socket(&app, "https://viewer.invalid").await.unwrap();
    assert_eq!(
        exchange(&mut ws, json!({"action":"ping"})).await,
        json!({"type":"pong"})
    );
    let mut extra = open_socket(&app, "https://allowed.invalid").await.unwrap();
    let Message::Close(Some(rejected)) = receive(&mut extra).await else {
        panic!()
    };
    assert_eq!(u16::from(rejected.code), 1013);
    let sub = |name: &str| json!({"action":"subscribe","chat_ref":name});
    assert_eq!(
        exchange(&mut ws, sub("two")).await,
        json!({"type":"subscribe_denied","chat_ref":"two"})
    );
    for _ in 0..2 {
        assert_eq!(
            exchange(&mut ws, sub("one")).await,
            json!({"type":"subscribed","chat_ref":"one"})
        );
    }
    assert_eq!(
        exchange(&mut ws, sub("three")).await["reason"],
        "subscription_limit"
    );
    for _ in 0..2 {
        assert_eq!(
            exchange(&mut ws, json!({"action":"unsubscribe","chat_ref":"one"})).await["type"],
            "unsubscribed"
        );
    }
    assert_eq!(exchange(&mut ws, sub("one")).await["type"], "subscribed");
    sqlx::query("UPDATE viewer_accounts SET no_download=1")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(INSERT).execute(&pool).await.unwrap();
    let event: Value =
        serde_json::from_str(receive(&mut ws).await.into_text().unwrap().as_str()).unwrap();
    assert_eq!(event["type"], "new_message");
    assert_eq!(event["message"]["media"]["no_download"], true);
    // v10 shape: a flag is a boolean and the SQLite timestamp gains a Z.
    assert_eq!(event["message"]["is_outgoing"], false);
    assert!(event["message"]["date"].as_str().unwrap().ends_with('Z'));
    sqlx::raw_sql("UPDATE viewer_accounts SET is_active=0; UPDATE messages SET text='withheld';")
        .execute(&pool)
        .await
        .unwrap();
    let Message::Close(Some(revoked)) = receive(&mut ws).await else {
        panic!()
    };
    assert_eq!(u16::from(revoked.code), 4001);
    assert_eq!(revoked.reason, "Session revoked");
}

/// The code and the text of the next frame, which must close the socket.
async fn closed(socket: &mut Socket) -> (u16, String) {
    match receive(socket).await {
        Message::Close(Some(frame)) => (frame.code.into(), frame.reason.to_string()),
        other => panic!("{other:?}"),
    }
}

/// The session may be valid still, so the page has to try again.
#[tokio::test]
async fn an_outage_closes_a_socket_with_try_again_later() {
    let away = (1013, "Database temporarily unavailable".to_owned());
    let origin = "https://viewer.invalid";
    let subscribe = json!({"action":"subscribe","chat_ref":"one"});
    // The check every two seconds.
    let (app, pool) = fixture().await;
    let mut ws = open_socket(&app, origin).await.unwrap();
    assert_eq!(
        exchange(&mut ws, subscribe.clone()).await["type"],
        "subscribed"
    );
    pool.close().await;
    assert_eq!(closed(&mut ws).await, away);
    // The check before a subscription.
    let (app, pool) = fixture().await;
    let mut ws = open_socket(&app, origin).await.unwrap();
    exchange(&mut ws, json!({"action":"ping"})).await;
    pool.close().await;
    // On a slow machine the other check can come first.
    let _ = ws.send(Message::text(subscribe.to_string())).await;
    assert_eq!(closed(&mut ws).await, away);
    // The check before a live message.
    let (app, pool) = fixture().await;
    let mut ws = open_socket(&app, origin).await.unwrap();
    exchange(&mut ws, subscribe).await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    pool.close().await;
    app.feeds
        .publish(
            &chat,
            json!({"type":"edit","chat_ref":"one","message_id":1}),
        )
        .await;
    assert_eq!(closed(&mut ws).await, away);
}

/// An ended session closes its socket at once. The check every two seconds
/// stays for a change that another program made.
#[tokio::test]
async fn an_ended_session_closes_its_socket_at_once() {
    let (app, pool) = fixture().await;
    let ended = tokio::sync::watch::Sender::new(());
    let origin = "https://viewer.invalid";
    // The regular check cannot come before two seconds from here.
    let begun = std::time::Instant::now();
    let mut ws = open_socket_with(&app, origin, Some(ended.subscribe()))
        .await
        .unwrap();
    let ping = json!({"action":"ping"});
    exchange(&mut ws, ping.clone()).await;
    // The first check is due when the socket opens. The idle socket runs it
    // now, and the next answer comes after it.
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Another session ended: this one stays.
    ended.send_replace(());
    assert_eq!(exchange(&mut ws, ping).await["type"], "pong");
    sqlx::query("DELETE FROM viewer_accounts WHERE username='reader'")
        .execute(&pool)
        .await
        .unwrap();
    ended.send_replace(());
    assert_eq!(closed(&mut ws).await, (4001, "Session revoked".to_owned()));
    let took = begun.elapsed();
    assert!(took < Duration::from_secs(2), "{took:?}");
}

/// A session that ends elsewhere does not move the regular checks of this
/// socket. Else all open pages would check at the same moment from then on.
#[tokio::test]
async fn a_signal_keeps_the_times_of_the_regular_checks() {
    let (app, pool) = fixture().await;
    let ended = tokio::sync::watch::Sender::new(());
    let begun = std::time::Instant::now();
    let mut ws = open_socket_with(&app, "https://viewer.invalid", Some(ended.subscribe()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    ended.send_replace(());
    tokio::time::sleep(Duration::from_millis(100)).await;
    let ping = json!({"action":"ping"});
    assert_eq!(exchange(&mut ws, ping).await["type"], "pong");
    // This change sends no signal, so the check two seconds after the start
    // finds it.
    sqlx::query("DELETE FROM viewer_accounts WHERE username='reader'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(closed(&mut ws).await.0, 4001);
    let took = begun.elapsed();
    assert!(took < Duration::from_secs(3), "{took:?}");
}

/// The login layer can go first at a stop. That wakes no socket and does not
/// keep one busy.
#[tokio::test]
async fn a_lost_signal_leaves_the_regular_check() {
    let (app, pool) = fixture().await;
    let (ended, signal) = tokio::sync::watch::channel(());
    let mut ws = open_socket_with(&app, "https://viewer.invalid", Some(signal))
        .await
        .unwrap();
    drop(ended);
    let pong = exchange(&mut ws, json!({"action":"ping"})).await;
    assert_eq!(pong["type"], "pong");
    sqlx::query("DELETE FROM viewer_accounts WHERE username='reader'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(closed(&mut ws).await.0, 4001);
}

// A login without a session row, such as one the proxy signs in, keeps its
// socket when an admin edits its grant. The page connects again by itself.
#[tokio::test]
async fn a_grant_given_to_an_open_socket_ends_its_unlimited_feed() {
    let (app, pool) = fixture().await;
    let grant = async |accounts: Option<&str>| {
        sqlx::query("UPDATE viewer_accounts SET allowed_accounts=$1 WHERE username='reader'")
            .bind(accounts)
            .execute(&pool)
            .await
            .unwrap();
    };
    let subscribe = json!({"action":"subscribe","chat_ref":"one"});
    grant(None).await;
    let mut ws = open_socket(&app, "https://viewer.invalid").await.unwrap();
    let reply = exchange(&mut ws, subscribe.clone()).await;
    assert_eq!(reply["type"], "subscribed");
    // The grant still allows the chat.
    grant(Some("[1]")).await;
    let Message::Close(Some(ended)) = receive(&mut ws).await else {
        panic!()
    };
    assert_eq!(u16::from(ended.code), 4001);
    while ws.next().await.is_some() {}

    // Without the grant again, a socket opened under it stays open.
    let mut ws = open_socket(&app, "https://viewer.invalid").await.unwrap();
    let reply = exchange(&mut ws, subscribe).await;
    assert_eq!(reply["type"], "subscribed");
    grant(None).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let pong = exchange(&mut ws, json!({"action":"ping"})).await;
    assert_eq!(pong["type"], "pong");
}

#[tokio::test]
async fn independent_receiver_opens_record_and_checks_vapid_signature() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as b64};
    use p256::{
        PublicKey, SecretKey,
        ecdsa::{Signature, VerifyingKey, signature::Verifier},
        elliptic_curve::{Generate, sec1::ToSec1Point},
    };
    use ring::{aead, hkdf};
    let (app, _) = fixture().await;
    let keys = app.keys().await.unwrap();
    let header = keys.authorization("https://example.invalid", &app.settings.contact);
    let (jwt, public) = header
        .strip_prefix("vapid t=")
        .unwrap()
        .split_once(", k=")
        .unwrap();
    let (signed, sig) = jwt.rsplit_once('.').unwrap();
    let key = VerifyingKey::from_sec1_bytes(&b64.decode(public).unwrap()).unwrap();
    key.verify(
        signed.as_bytes(),
        &Signature::from_slice(&b64.decode(sig).unwrap()).unwrap(),
    )
    .unwrap();
    let claims: Value =
        serde_json::from_slice(&b64.decode(signed.split_once('.').unwrap().1).unwrap()).unwrap();
    assert_eq!(claims["aud"], "https://example.invalid");
    assert_eq!(claims["sub"], "mailto:viewer@example.invalid");

    let peer = SecretKey::generate();
    let client = peer.public_key().to_sec1_point(false);
    let auth = [42u8; 16];
    let mut body = vapid::encrypt(&b64.encode(client), &b64.encode(auth), b"example").unwrap();
    assert_eq!(body[16..21], [0, 0, 16, 0, 65]);
    let server = PublicKey::from_sec1_bytes(&body[21..86]).unwrap();
    let shared = p256::ecdh::diffie_hellman(peer.to_nonzero_scalar(), server.as_affine());
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &auth).extract(shared.raw_secret_bytes());
    let mut ikm = [0; 32];
    let info = [
        b"WebPush: info\x00".as_slice(),
        client.as_bytes(),
        &body[21..86],
    ]
    .concat();
    prk.expand(&[&info], hkdf::HKDF_SHA256)
        .unwrap()
        .fill(&mut ikm)
        .unwrap();
    let material = hkdf::Salt::new(hkdf::HKDF_SHA256, &body[..16]).extract(&ikm);
    let key = aead::LessSafeKey::new(
        material
            .expand(&[b"Content-Encoding: aes128gcm\x00"], &aead::AES_128_GCM)
            .unwrap()
            .into(),
    );
    struct NonceLength;
    impl hkdf::KeyType for NonceLength {
        fn len(&self) -> usize {
            12
        }
    }
    let mut iv = [0; 12];
    material
        .expand(&[b"Content-Encoding: nonce\x00"], NonceLength)
        .unwrap()
        .fill(&mut iv)
        .unwrap();
    let nonce = aead::Nonce::assume_unique_for_key(iv);
    assert_eq!(
        key.open_in_place(nonce, aead::Aad::empty(), &mut body[86..])
            .unwrap(),
        b"example\x02"
    );
    assert!(vapid::encrypt("bad", "bad", b"").is_none());
}

// When a full window moves forward, a dropped row that no longer
// exists was hard-deleted, not evicted, and gets its delete frame. The same
// chat id and message ids of another account do not count as stored.
#[tokio::test]
async fn poll_reports_a_hard_delete_that_left_a_full_window() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    sqlx::query(
        "WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM n WHERE id<256)
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
        SELECT a,7,id,CURRENT_TIMESTAMP,0,0 FROM n, (SELECT 1 AS a UNION ALL SELECT 2)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let initial = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();
    assert_eq!(initial.len(), 256);
    let insert = |id: i64| {
        sqlx::query(
            "INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
             VALUES(1,7,$1,CURRENT_TIMESTAMP,0,0)",
        )
        .bind(id)
        .execute(&pool)
    };
    // Control: a plain eviction stays silent.
    insert(257).await.unwrap();
    let (evicted, events) = feed::poll(&app.db, &chat, &initial, shared(&app).await)
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "new_message");
    assert_eq!(events[0]["message"]["id"], 257);
    // A hard delete of the oldest row in the same interval as an arrival.
    sqlx::query("DELETE FROM messages WHERE account_id=1 AND id=2")
        .execute(&pool)
        .await
        .unwrap();
    insert(258).await.unwrap();
    let (_, events) = feed::poll(&app.db, &chat, &evicted, shared(&app).await)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["message"]["id"], 258);
    assert_eq!(
        events[1],
        json!({"type":"delete","chat_ref":"one","message_id":2,"deletion_mode":"hard","deleted_at":null})
    );
}

// A dropped row that was soft-deleted in the same interval gets its soft
// delete frame, not the silence of an eviction.
#[tokio::test]
async fn poll_reports_a_soft_delete_that_left_a_full_window() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    sqlx::query(
        "WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM n WHERE id<256)
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
        SELECT 1,7,id,CURRENT_TIMESTAMP,0,0 FROM n",
    )
    .execute(&pool)
    .await
    .unwrap();
    let initial = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();
    sqlx::raw_sql(
        "UPDATE messages SET is_deleted=1, deleted_at='2024-01-02 03:04:05' WHERE id=1;
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
        VALUES(1,7,257,CURRENT_TIMESTAMP,0,0);",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (_, events) = feed::poll(&app.db, &chat, &initial, shared(&app).await)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["message"]["id"], 257);
    assert_eq!(
        events[1],
        json!({"type":"delete","chat_ref":"one","message_id":1,"deletion_mode":"soft","deleted_at":"2024-01-02T03:04:05"})
    );
}

#[tokio::test]
async fn window_edges_do_not_replay_or_skip_a_burst() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    sqlx::query(
        "WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM n WHERE id<260)
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
        SELECT 1,7,id,CURRENT_TIMESTAMP,0,0 FROM n",
    )
    .execute(&pool)
    .await
    .unwrap();
    let initial = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();
    assert_eq!(initial.len(), 256);
    sqlx::query("DELETE FROM messages WHERE id=20")
        .execute(&pool)
        .await
        .unwrap();
    let refill = feed::snapshot(&app.db, &chat, Some(260), shared(&app).await)
        .await
        .unwrap();
    let delta = feed::changes(&chat, &initial, &refill);
    assert_eq!(delta.len(), 1);
    assert_eq!(delta[0]["message_id"], 20);
    sqlx::query(
        "WITH RECURSIVE n(id) AS (SELECT 261 UNION ALL SELECT id+1 FROM n WHERE id<560)
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
        SELECT 1,7,id,CURRENT_TIMESTAMP,0,0 FROM n",
    )
    .execute(&pool)
    .await
    .unwrap();
    let page = feed::snapshot(&app.db, &chat, Some(260), shared(&app).await)
        .await
        .unwrap();
    let tail = feed::snapshot(&app.db, &chat, Some(516), shared(&app).await)
        .await
        .unwrap();
    let mut events = feed::changes(&chat, &refill, &page);
    events.extend(feed::changes(&chat, &page, &tail));
    assert_eq!(events.len(), 300);
    for (offset, event) in events.iter().enumerate() {
        assert_eq!(event["type"], "new_message");
        assert_eq!(event["message"]["id"], 261 + offset);
    }
}

#[tokio::test]
async fn current_grants_bound_global_snapshots_and_display_limits_apply() {
    let (app, pool) = fixture().await;
    let mut reader = user("reader");
    reader.scope = ChatScope::from_columns([], Some("[1,2]"), Some(r#"["one","two"]"#), false);
    assert_eq!(
        request(&app, Some(reader), SUB, &body().to_string())
            .await
            .0,
        200
    );
    sqlx::query("UPDATE viewer_accounts SET allowed_accounts=NULL")
        .execute(&pool)
        .await
        .unwrap();
    let second = app.resolve("two").await.unwrap().unwrap();
    assert!(push::recipients(&app, &second).await.unwrap().is_empty());
    let restricted = App::new(
        app.db.clone(),
        Settings {
            display: Some(vec![8]),
            ..settings()
        },
    );
    let first = app.resolve("one").await.unwrap().unwrap();
    assert!(
        push::recipients(&restricted, &first)
            .await
            .unwrap()
            .is_empty()
    );
    let mut data = body();
    data["chat_ref"] = "one".into();
    assert_eq!(
        request(&restricted, Some(user("reader")), SUB, &data.to_string())
            .await
            .0,
        404
    );
}

// The display filter is the process-wide one the access layer uses. A
// database outage while it is cold falls back to the configured ids and is
// not cached.
#[tokio::test]
async fn display_filter_is_shared_and_a_cold_failure_is_not_cached() {
    // Ids unique to this test: the normalized filter is process-wide.
    let (_, pool) = fixture().await;
    let db = Database::Sqlite(pool.clone());
    let app = App::new(
        db,
        Settings {
            display: Some(vec![525_252]),
            ..settings()
        },
    );
    sqlx::query("ALTER TABLE chats RENAME TO chats_away")
        .execute(&pool)
        .await
        .unwrap();
    assert!(app.displayed(525_252).await.unwrap());
    assert!(!app.displayed(7).await.unwrap());
    sqlx::raw_sql(
        "ALTER TABLE chats_away RENAME TO chats;
        INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
        VALUES(1,-1000000525252,'marked','channel',0);",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(app.displayed(-1_000_000_525_252).await.unwrap());
    assert!(!app.displayed(525_252).await.unwrap());
    assert_eq!(display_ids(" 1, -2 ,"), Some(vec![1, -2]));
    assert_eq!(display_ids(" , "), None);
    assert_eq!(display_ids("7,typo"), Some(vec![]));
}

#[tokio::test]
async fn a_malformed_display_list_shows_no_chat() {
    let (_, pool) = fixture().await;
    let open = App::new(
        Database::Sqlite(pool.clone()),
        Settings {
            display: display_ids(""),
            ..settings()
        },
    );
    assert!(open.displayed(7).await.unwrap());
    let app = App::new(
        Database::Sqlite(pool),
        Settings {
            display: display_ids("7,typo"),
            ..settings()
        },
    );
    // No id stands in for "none", so not even a chat 0 row shows.
    for id in [7, -7, -1_000_000_000_007, 0] {
        assert!(!app.displayed(id).await.unwrap(), "{id}");
    }
}

#[tokio::test]
async fn edits_pair_in_either_order_only_within_the_same_account() {
    use tokio_stream::wrappers::BroadcastStream;

    async fn next(stream: &mut BroadcastStream<feed::Batch>) -> feed::Batch {
        tokio::time::timeout(Duration::from_secs(6), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    let (app, pool) = fixture().await;
    sqlx::raw_sql(INSERT).execute(&pool).await.unwrap();
    let one = app.resolve("one").await.unwrap().unwrap();
    let two = app.resolve("two").await.unwrap().unwrap();
    let mut first = app
        .feeds
        .subscribe(&app.db, one, unlimited())
        .await
        .unwrap();
    let mut second = app
        .feeds
        .subscribe(&app.db, two, unlimited())
        .await
        .unwrap();
    let notify = |account, text| {
        json!({
            "type":"edit","account_id":account,"chat_id":7,
            "data":{"message_id":5,"new_text":text,"edit_date":"2024-01-03T12:00:00.000000Z","edit_hide":0}
        })
    };

    // Ambiguous legacy events must not leak into either feed.
    bridge::deliver(&app, notify(None, "ambiguous"))
        .await
        .unwrap();
    bridge::deliver(&app, notify(Some(1), "after"))
        .await
        .unwrap();
    let early = next(&mut first).await;
    assert_eq!(early[0]["chat_ref"], "one");
    assert_eq!(early[0]["new_text"], "after");

    // Pin is a barrier in the same poll batch. It must survive filtering.
    sqlx::query(
        "UPDATE messages SET text='after',edit_date='2024-01-03 12:00:00.000000',
        edit_hide=0,is_pinned=1 WHERE chat_id=7 AND id=5",
    )
    .execute(&pool)
    .await
    .unwrap();
    let polled = next(&mut first).await;
    assert_eq!(polled.len(), 1);
    assert_eq!(polled[0]["type"], "pin");
    let other = next(&mut second).await;
    assert_eq!(other.len(), 2);
    assert_eq!(other[0]["type"], "edit");
    assert_eq!(other[0]["chat_ref"], "two");
    assert_eq!(other[0]["new_text"], "after");
    assert_eq!(other[1]["type"], "pin");

    bridge::deliver(&app, notify(Some(2), "after"))
        .await
        .unwrap();
    bridge::deliver(&app, notify(Some(2), "only in notification"))
        .await
        .unwrap();
    assert_eq!(
        next(&mut second).await[0]["new_text"],
        "only in notification"
    );
}

#[tokio::test]
async fn only_an_unscoped_notification_can_fall_back_to_a_unique_chat() {
    let (app, _) = fixture().await;
    let chat = app.resolve("three").await.unwrap().unwrap();
    let mut stream = app
        .feeds
        .subscribe(&app.db, chat, unlimited())
        .await
        .unwrap();
    for (account, text) in [
        (json!("invalid"), "malformed"),
        (json!(2), "wrong account"),
        (Value::Null, "legacy"),
    ] {
        let payload = json!({"type":"edit","account_id":account,"chat_id":8,
            "data":{"message_id":5,"new_text":text}});
        bridge::deliver(&app, payload).await.unwrap();
    }
    let batch = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(batch[0]["new_text"], "legacy");
}

#[tokio::test]
async fn polling_distinguishes_message_content_from_metadata() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    sqlx::raw_sql(INSERT).execute(&pool).await.unwrap();
    sqlx::query("UPDATE media SET downloaded=0,file_path=NULL")
        .execute(&pool)
        .await
        .unwrap();
    let before = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();

    sqlx::raw_sql(
        r#"UPDATE messages SET edit_hide=1,edit_date='2024-01-04 12:00:00'
        WHERE account_id=1 AND chat_id=7 AND id=5;
        INSERT INTO reactions(account_id,chat_id,message_id,emoji,count) VALUES(1,7,5,'ok',1);"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    let hidden = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();
    let events = feed::changes(&chat, &before, &hidden);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "reaction");

    sqlx::query("UPDATE media SET downloaded=1,file_path='photo.jpg'")
        .execute(&pool)
        .await
        .unwrap();
    let downloaded = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();
    assert!(feed::changes(&chat, &hidden, &downloaded).is_empty());

    sqlx::query(
        r#"UPDATE messages SET edit_hide=0,
        raw_data='{"entities":[{"document_id":9007199254740993}],"poll":{"closed":true}}'
        WHERE account_id=1"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    let metadata = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();
    assert!(feed::changes(&chat, &downloaded, &metadata).is_empty());

    sqlx::query(r#"UPDATE messages SET raw_data='{"entities":[]}' WHERE account_id=1"#)
        .execute(&pool)
        .await
        .unwrap();
    let formatted = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();
    let events = feed::changes(&chat, &metadata, &formatted);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "edit");
    assert_eq!(events[0]["entities"], json!([]));

    sqlx::query("UPDATE media SET id='7_5_photo_v3',file_path=NULL,downloaded=0")
        .execute(&pool)
        .await
        .unwrap();
    let replaced = feed::snapshot(&app.db, &chat, None, shared(&app).await)
        .await
        .unwrap();
    let events = feed::changes(&chat, &formatted, &replaced);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["type"], "edit");
    assert_eq!(events[0]["media"]["downloaded"], false);
    assert!(events[0]["media"]["url"].is_null());
}

// A database failure while loading the VAPID keys is retried on the
// next call. A stored pair that does not match stays rejected.
#[tokio::test]
async fn vapid_key_load_retries_after_a_database_error() {
    let (app, pool) = fixture().await;
    sqlx::query("ALTER TABLE metadata RENAME TO metadata_away")
        .execute(&pool)
        .await
        .unwrap();
    assert!(app.keys().await.is_none());
    sqlx::query("ALTER TABLE metadata_away RENAME TO metadata")
        .execute(&pool)
        .await
        .unwrap();
    let public = app.keys().await.unwrap().public.clone();
    let stored: String =
        sqlx::query_scalar("SELECT value FROM metadata WHERE key='vapid_public_key'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, public);
    assert!(
        sqlx::query_scalar::<_, String>("SELECT value FROM metadata WHERE key='vapid_private_key'")
            .fetch_one(&pool)
            .await
            .is_ok()
    );

    use p256::{elliptic_curve::Generate, pkcs8::EncodePrivateKey};
    let (app, pool) = fixture().await;
    let pem = p256::SecretKey::generate()
        .to_pkcs8_pem(p256::pkcs8::LineEnding::LF)
        .unwrap();
    sqlx::query(
        "INSERT INTO metadata(key,value) VALUES('vapid_private_key',$1),('vapid_public_key','mismatch')",
    )
    .bind(pem.as_str())
    .execute(&pool)
    .await
    .unwrap();
    // web/push.py:193, once and without a part of a key.
    let lines = ta_db::viewer_log::capture(async || {
        assert!(app.keys().await.is_none());
        assert!(app.keys().await.is_none());
    })
    .await;
    assert_eq!(
        lines,
        [
            "INFO - Loaded VAPID keys from database",
            "ERROR - Failed to initialize VAPID: the private key is not readable or does not belong to the public key"
        ]
    );
}

// A stored private key in any form `Keys::parse` accepts, here base64 of
// PKCS#8 DER, rebuilds a missing public key instead of disabling push.
#[tokio::test]
async fn a_missing_public_key_is_rebuilt_from_a_base64_private_key() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as b64};
    use p256::elliptic_curve::Generate;
    use p256::pkcs8::EncodePrivateKey;
    let (app, pool) = fixture().await;
    let secret = p256::SecretKey::generate();
    let der = b64.encode(secret.to_pkcs8_der().unwrap().as_bytes());
    sqlx::query("INSERT INTO metadata(key,value) VALUES('vapid_private_key',$1)")
        .bind(&der)
        .execute(&pool)
        .await
        .unwrap();
    let public = app.keys().await.expect("push keys").public.clone();
    use p256::elliptic_curve::sec1::ToSec1Point;
    assert_eq!(public, b64.encode(secret.public_key().to_sec1_point(false)));
    let stored: (String, String) = sqlx::query_as(
        "SELECT a.value,b.value FROM metadata a, metadata b
         WHERE a.key='vapid_private_key' AND b.key='vapid_public_key'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored, (der, public));
}

// 9.x reads a stored key with whitespace around it, such as a PEM key that
// starts with a newline (`telegram_archive/web/push.py:185`).
#[test]
fn a_stored_private_key_may_carry_surrounding_whitespace() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as b64};
    use p256::{
        elliptic_curve::{Generate, sec1::ToSec1Point},
        pkcs8::EncodePrivateKey,
    };
    let secret = p256::SecretKey::generate();
    let public = b64.encode(secret.public_key().to_sec1_point(false));
    let pem = secret.to_pkcs8_pem(p256::pkcs8::LineEnding::LF).unwrap();
    let der = b64.encode(secret.to_pkcs8_der().unwrap().as_bytes());
    for stored in [
        format!("\n  {}", pem.as_str()),
        format!("{}\n\n", pem.as_str()),
        format!(" {der}\n"),
    ] {
        assert!(vapid::Keys::parse(&stored, &public).is_some(), "{stored:?}");
    }
}

// The socket and push routes read the session cookie with the access
// layer's rule: the last occurrence wins and quotes are removed.
#[tokio::test]
async fn session_cookie_uses_the_access_layer_rule() {
    let (app, pool) = fixture().await;
    sqlx::query(
        "INSERT INTO viewer_sessions(token,username,role,created_at,last_accessed)
       VALUES ($1,'reader','viewer',unixepoch(),unixepoch());",
    )
    .bind(ta_scope::viewer_session_id("mock"))
    .execute(&pool)
    .await
    .unwrap();
    let mut headers = HeaderMap::new();
    headers.append("cookie", "viewer_auth=stale; x=1".parse().unwrap());
    headers.append("cookie", "viewer_auth=\"mock\"".parse().unwrap());
    let identity = access::Identity::new(&app, user("reader"), &headers);
    assert!(identity.refresh(&app).await.unwrap().is_some());
}

// A configured principal claims its name like any other principal. A share
// link minting the same name collides with it, live or dead, and a share
// session never registers as the configured principal.
#[tokio::test]
async fn a_configured_name_counts_and_never_admits_a_share_session() {
    let (_, pool) = fixture().await;
    let mut configured = settings();
    configured.configured = HashSet::from(["token:ops".to_owned()]);
    let app = App::new(Database::Sqlite(pool.clone()), configured);
    let chat = app.resolve("one").await.unwrap().unwrap();
    sqlx::raw_sql("INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_accounts)
       VALUES (1,'ops','a','x','operator','[]','[1]');").execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO viewer_sessions(token,username,role,source_token_id,created_at,last_accessed)
       VALUES ($1,'token:ops','token',1,unixepoch(),unixepoch());",
    )
    .bind(ta_scope::viewer_session_id("link"))
    .execute(&pool)
    .await
    .unwrap();
    let operator = Principal {
        role: "master".into(),
        ..user("token:ops")
    };
    let link = Some("viewer_auth=link");
    // A live link and the configured name: nobody registers.
    for (principal, cookie) in [(operator.clone(), None), (share("token:ops"), link)] {
        let (status, reply) = subscribe_as(&app, principal, cookie).await;
        assert_eq!(status, 409);
        assert!(
            reply["detail"]
                .as_str()
                .unwrap()
                .contains("more than one account or share link")
        );
    }
    // Expired, the link still claims the name: its session cannot register
    // as the configured principal, and neither can the operator.
    sqlx::query("UPDATE viewer_tokens SET expires_at='2001-01-01 00:00:00'")
        .execute(&pool)
        .await
        .unwrap();
    for (principal, cookie) in [(operator.clone(), None), (share("token:ops"), link)] {
        let (status, reply) = subscribe_as(&app, principal, cookie).await;
        assert_eq!(status, 409);
        assert!(reply["detail"].as_str().unwrap().contains("still exists"));
    }
    assert_eq!(channels(&pool).await, 0);
    // Renamed, the link no longer claims the name, so the configured
    // principal owns it. The link's old session keeps the old name and is
    // still valid, yet a share session never registers as configured.
    sqlx::query("UPDATE viewer_tokens SET label='renamed', expires_at=NULL")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(subscribe_as(&app, share("token:ops"), link).await.0, 403);
    assert_eq!(channels(&pool).await, 0);
    assert_eq!(subscribe_as(&app, operator, None).await.0, 200);
    assert_eq!(push::recipients(&app, &chat).await.unwrap().len(), 1);
}

// A session registers only for an owner of its own kind: a master session
// for a configured principal, a viewer session for a viewer account. The
// anonymous viewer is configured and carries the viewer role.
#[tokio::test]
async fn a_session_registers_only_for_an_owner_of_its_kind() {
    let (app, pool) = fixture().await;
    let master = |name: &str| Principal {
        role: "master".into(),
        ..user(name)
    };
    // `reader` is a viewer account and `operator` is configured.
    assert_eq!(subscribe_as(&app, master("reader"), None).await.0, 403);
    assert_eq!(subscribe_as(&app, user("operator"), None).await.0, 403);
    assert_eq!(channels(&pool).await, 0);
    assert_eq!(subscribe_as(&app, user("reader"), None).await.0, 200);
    assert_eq!(subscribe_as(&app, master("operator"), None).await.0, 200);
    let mut anonymous = settings();
    anonymous.configured = HashSet::from(["anonymous".to_owned()]);
    let app = App::new(Database::Sqlite(pool.clone()), anonymous);
    assert_eq!(subscribe_as(&app, user("anonymous"), None).await.0, 200);
}

// On PostgreSQL READ COMMITTED, subscribe must check session liveness inside
// the locked transaction (after ta_db::lock_name), and lock_name must
// serialize subscribe against purge_channels. This test fails deterministically
// if either (1) session refresh runs before lock_name, or (2) lock_name is
// removed.
#[tokio::test]
#[ignore = "requires an empty events_test database on a private PostgreSQL socket"]
async fn postgres_subscribe_cannot_outlive_concurrent_session_end() {
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
    /// Up to 5 s in steps of 10 ms for subscribe to finish or block.
    const POLLS: usize = 500;

    let socket = std::env::var("TA_EVENTS_TEST_SOCKET").unwrap();
    let options = PgConnectOptions::new()
        .socket(socket)
        .port(5432)
        .username("fixture")
        .database("events_test")
        .ssl_mode(PgSslMode::Disable);
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await
        .unwrap();
    sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .execute(&pool)
        .await
        .unwrap();
    let db = Database::Postgres(pool.clone());
    db.migrate().await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO chats(account_id,id,ref,type,title,last_synced_message_id)
         VALUES(1,7,'one','private','Room',0);
         INSERT INTO viewer_accounts(username,password_hash,salt,allowed_accounts,is_active)
         VALUES('reader','x','x','[1]',1);
         INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_chat_refs)
         VALUES(1,'share','h','s','operator','[]','[\"one\"]');",
    )
    .execute(&pool)
    .await
    .unwrap();
    let app = App::new(db.clone(), settings());
    // Warm VAPID keys before the concurrent section.
    assert!(app.keys().await.is_some());

    // Exercise both a viewer session (Logout / PasswordReset / EndAll) and a
    // share-link session (Logout / tokens::update with invalidate=true).
    for (sess_key, owner, principal, source_id) in [
        ("viewer-sess", "reader", user("reader"), None::<i32>),
        ("share-sess", "token:share", share("token:share"), Some(1)),
    ] {
        let now = ta_clock::now().timestamp_millis() as f64 / 1000.0;
        sqlx::query(
            "INSERT INTO viewer_sessions(token,username,role,source_token_id,created_at,last_accessed)
             VALUES($1,$2,$3,$4,$5,$5)",
        )
        .bind(ta_scope::viewer_session_id(sess_key))
        .bind(owner)
        .bind(&principal.role)
        .bind(source_id)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();

        // The seeded session signs in. Without this, the 401 below could come
        // from a session the access layer never found, and prove no race.
        let cookie = format!("viewer_auth={sess_key}");
        let before = if source_id.is_some() {
            share(owner)
        } else {
            user(owner)
        };
        assert_eq!(
            subscribe_as(&app, before, Some(&cookie)).await.0,
            200,
            "{owner}: the seeded session must sign in"
        );

        // Begin the session-ending transaction (DELETE session + purge_channels,
        // which acquires ta_db::lock_name), but keep it uncommitted while
        // subscribe runs.
        let mut ender = pool.begin().await.unwrap();
        sqlx::query("DELETE FROM viewer_sessions WHERE token = $1")
            .bind(ta_scope::viewer_session_id(sess_key))
            .execute(&mut *ender)
            .await
            .unwrap();
        ta_db::purge_channels(&mut *ender, owner).await.unwrap();

        let sub_app = app.clone();
        let sub =
            tokio::spawn(async move { subscribe_as(&sub_app, principal, Some(&cookie)).await });

        // Wait until subscribe either finishes (when lock_name is absent) or
        // blocks on advisory lock classid 1182 (when lock_name is present).
        // If neither is seen, the race never ran: fail instead of committing,
        // or a late subscribe would return 401 and the test would prove nothing.
        let mut observed = false;
        for _ in 0..POLLS {
            if sub.is_finished() {
                observed = true;
                break;
            }
            let waiting: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_locks
                 WHERE locktype = 'advisory' AND classid = 1182 AND NOT granted",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting > 0 {
                observed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            observed,
            "{owner}: subscribe neither finished nor waited on lock_name before the session end"
        );

        ender.commit().await.unwrap();
        let (status, _) = sub.await.unwrap();
        assert_eq!(
            status, 401,
            "{owner}: subscribe succeeded after session end"
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            count, 0,
            "{owner}: push_subscriptions row survived session end"
        );
    }
    db.close().await;
}

// A clean stop records the sign-in and push tables, and a start keeps the
// stored push subscriptions only while that record still matches.
async fn clean_stop_record(pool: &SqlitePool) -> Option<String> {
    sqlx::query_scalar("SELECT value FROM metadata WHERE key=$1")
        .bind(clean_stop::KEY)
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn delivered(app: &Arc<App>) -> Vec<String> {
    let chat = app.resolve("one").await.unwrap().unwrap();
    push::recipients(app, &chat)
        .await
        .unwrap()
        .iter()
        .map(|(s, _)| s.endpoint().to_owned())
        .collect()
}

#[tokio::test]
async fn a_start_without_a_clean_stop_clears_push_until_the_app_is_opened() {
    let (app, pool) = fixture().await;
    let db = Database::Sqlite(pool.clone());
    assert_eq!(subscribe_as(&app, user("reader"), None).await.0, 200);
    assert_eq!(delivered(&app).await, [ENDPOINT]);
    assert_eq!(clean_stop::settle(&db).await.unwrap(), 1);
    assert_eq!(channels(&pool).await, 0);
    assert!(delivered(&app).await.is_empty());
    // The browser subscribes again when the app is opened.
    assert_eq!(subscribe_as(&app, user("reader"), None).await.0, 200);
    assert_eq!(delivered(&app).await, [ENDPOINT]);
}

#[tokio::test]
async fn a_start_after_another_write_to_the_sign_in_tables_clears_push() {
    for write in [
        // A link deleted, and a new link with its label, with no cleanup.
        "DELETE FROM viewer_tokens WHERE id=1;
         INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_chat_refs)
         VALUES (2,'team','y','y','operator','[]','[\"one\"]');",
        // A subscription and nothing else.
        "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username,allowed_chat_refs)
         VALUES ('endpoint-2','k','a','token:team','[\"one\"]');",
        // #793: after a rollback, 9.x stores a channel under a name 10.0 had
        // renamed away. 10.0 purges only current names, so the start must.
        "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username,allowed_chat_refs)
         VALUES ('endpoint-3','k','a','token:before-rename','[\"one\"]');",
    ] {
        let (app, pool) = fixture().await;
        let db = Database::Sqlite(pool.clone());
        sqlx::raw_sql(
            "INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_chat_refs)
             VALUES (1,'team','x','x','operator','[]','[\"one\"]');
             INSERT INTO push_subscriptions(endpoint,p256dh,auth,username,allowed_chat_refs)
             VALUES ('endpoint-1','k','a','token:team','[\"one\"]');",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(delivered(&app).await, ["endpoint-1"]);
        clean_stop::record(&db).await.unwrap();
        sqlx::raw_sql(write).execute(&pool).await.unwrap();
        clean_stop::settle(&db).await.unwrap();
        assert_eq!(channels(&pool).await, 0);
        assert!(delivered(&app).await.is_empty());
    }
}

#[tokio::test]
async fn a_start_after_a_stop_that_was_not_clean_clears_push() {
    let (app, pool) = fixture().await;
    let db = Database::Sqlite(pool.clone());
    assert_eq!(subscribe_as(&app, user("reader"), None).await.0, 200);
    clean_stop::record(&db).await.unwrap();
    // This start keeps the subscription and removes the record, so a crash
    // before the next clean stop leaves none.
    assert_eq!(clean_stop::settle(&db).await.unwrap(), 0);
    assert_eq!(clean_stop_record(&pool).await, None);
    assert_eq!(delivered(&app).await, [ENDPOINT]);
    assert_eq!(clean_stop::settle(&db).await.unwrap(), 1);
    assert!(delivered(&app).await.is_empty());
}

#[tokio::test]
async fn a_clean_restart_keeps_push() {
    let (app, pool) = fixture().await;
    let db = Database::Sqlite(pool.clone());
    assert_eq!(subscribe_as(&app, user("reader"), None).await.0, 200);
    clean_stop::record(&db).await.unwrap();
    let digest = clean_stop::digest(&db).await.unwrap();
    assert_eq!(digest.len(), 64);
    assert_eq!(clean_stop_record(&pool).await, Some(digest));
    assert_eq!(clean_stop::settle(&db).await.unwrap(), 0);
    assert_eq!(clean_stop_record(&pool).await, None);
    assert_eq!(delivered(&app).await, [ENDPOINT]);
}

#[tokio::test]
async fn push_delivery_stops_on_request_while_the_app_lives() {
    let (app, _) = fixture().await;
    let delivery = Delivery {
        app: Arc::downgrade(&app),
        task: push::start(&app),
    };
    assert!(delivery.task.is_some());
    assert!(delivery.stop(Duration::from_secs(5)).await);
    drop(app);
}

// Through the admin API: deleting a link and giving a new link its label
// leaves none of the old link's subscriptions to deliver to.
#[tokio::test]
async fn a_new_link_with_a_deleted_links_label_reaches_no_earlier_device() {
    let (app, pool) = fixture().await;
    let master = Principal {
        role: "master".into(),
        ..user("operator")
    };
    let admin = ta_viewer_admin::router(Database::Sqlite(pool.clone())).layer(Extension(master));
    let call = |method: &'static str, path: &'static str, body: Value| {
        let admin = admin.clone();
        async move {
            let req = Request::builder()
                .method(method)
                .uri(format!("/api/admin/{path}"))
                .header("content-type", "application/json")
                .body(Body::from(if body.is_null() {
                    String::new()
                } else {
                    body.to_string()
                }))
                .unwrap();
            admin.oneshot(req).await.unwrap().status().as_u16()
        }
    };
    let link = json!({"label":"team","allowed_chat_refs":["one"]});
    assert_eq!(call("POST", "tokens", link.clone()).await, 200);
    sqlx::raw_sql(
        "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username,allowed_chat_refs)
         VALUES ('endpoint-1','k','a','token:team','[\"one\"]');",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(delivered(&app).await, ["endpoint-1"]);
    assert_eq!(call("DELETE", "tokens/1", Value::Null).await, 200);
    assert_eq!(call("POST", "tokens", link).await, 200);
    assert_eq!(channels(&pool).await, 0);
    assert!(delivered(&app).await.is_empty());
}

async fn events_postgres() -> Database {
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
    let options = PgConnectOptions::new()
        .socket(std::env::var("TA_EVENTS_TEST_SOCKET").unwrap())
        .port(5432)
        .username("fixture")
        .database("events_test")
        .ssl_mode(PgSslMode::Disable);
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await
        .unwrap();
    sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .execute(&pool)
        .await
        .unwrap();
    let db = Database::Postgres(pool);
    db.migrate().await.unwrap();
    db
}

// Two viewers on one archive: the second start finds no record, because
// the first start removed it, and clears the subscriptions.
#[tokio::test]
#[ignore = "requires an empty events_test database on a private PostgreSQL socket"]
async fn postgres_a_second_viewer_start_clears_push() {
    let db = events_postgres().await;
    let Database::Postgres(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "INSERT INTO chats(account_id,id,ref,type,title,last_synced_message_id)
         VALUES(1,7,'one','private','Room',0);
         INSERT INTO viewer_accounts(username,password_hash,salt,allowed_accounts)
         VALUES('reader','x','x','[1]');",
    )
    .execute(pool)
    .await
    .unwrap();
    let app = App::new(db.clone(), settings());
    assert_eq!(subscribe_as(&app, user("reader"), None).await.0, 200);
    clean_stop::record(&db).await.unwrap();
    assert_eq!(clean_stop::settle(&db).await.unwrap(), 0);
    assert_eq!(delivered(&app).await, [ENDPOINT]);
    assert_eq!(clean_stop::settle(&db).await.unwrap(), 1);
    assert!(delivered(&app).await.is_empty());
    db.close().await;
}

// The same rows give the same digest on both engines, and any changed
// value, NULL against empty text included, gives another.
#[tokio::test]
#[ignore = "requires an empty events_test database on a private PostgreSQL socket"]
async fn postgres_and_sqlite_digest_the_same_rows_alike() {
    const ROWS: &str = "INSERT INTO viewer_accounts(id,username,password_hash,salt,allowed_chat_ids,
           allowed_accounts,allowed_chat_refs,is_active,no_download,created_by,created_at,updated_at)
         VALUES (1,'reader','h','s',NULL,'[1]',NULL,1,0,NULL,
           '2030-01-02 03:04:05.000000','2030-01-02 03:04:05.000000');
         INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,
           allowed_accounts,allowed_chat_refs,is_revoked,no_download,expires_at,last_used_at,
           use_count,created_at)
         VALUES (1,'team','x','y','operator','[]',NULL,'[\"one\"]',0,0,NULL,
           '2030-01-02 03:04:05.250000',3,'2030-01-01 00:00:00.000000'),
           (2,NULL,'z','y','operator','[]','[1]',NULL,1,1,'2031-01-01 00:00:00.000000',NULL,
           0,'2030-01-01 00:00:00.000000');
         INSERT INTO push_subscriptions(id,endpoint,p256dh,auth,chat_id,username,
           allowed_chat_ids,allowed_accounts,allowed_chat_refs,user_agent,created_at,last_used_at)
         VALUES (1,'endpoint-1','k','a',-1007,'token:team',NULL,NULL,'[\"one\"]','',
           '2030-01-01 00:00:00.000000',NULL);";
    let postgres = events_postgres().await;
    let sqlite = Database::connect("sqlite::memory:").await.unwrap();
    sqlite.migrate().await.unwrap();
    for db in [&postgres, &sqlite] {
        match db {
            Database::Sqlite(pool) => sqlx::raw_sql(ROWS).execute(pool).await.map(drop),
            Database::Postgres(pool) => sqlx::raw_sql(ROWS).execute(pool).await.map(drop),
        }
        .unwrap();
    }
    let digest = clean_stop::digest(&sqlite).await.unwrap();
    assert_eq!(clean_stop::digest(&postgres).await.unwrap(), digest);
    let Database::Sqlite(pool) = &sqlite else {
        unreachable!()
    };
    let mut seen = HashSet::from([digest]);
    for change in [
        "UPDATE push_subscriptions SET user_agent=NULL",
        "UPDATE viewer_tokens SET use_count=4 WHERE id=1",
        "UPDATE viewer_tokens SET label='team' WHERE id=2",
        "UPDATE viewer_accounts SET created_at='2030-01-02 03:04:05.000001'",
    ] {
        sqlx::query(change).execute(pool).await.unwrap();
        assert!(
            seen.insert(clean_stop::digest(&sqlite).await.unwrap()),
            "{change}"
        );
    }
    postgres.close().await;
}

/// Wait until the backend `pid` waits on a lock. Fails after 5 s, so a test
/// never goes on believing an interleaving ran when it did not.
async fn waits_on_a_lock(pool: &sqlx::PgPool, pid: i32, what: &str) {
    for _ in 0..500 {
        let event: Option<String> =
            sqlx::query_scalar("SELECT wait_event_type FROM pg_stat_activity WHERE pid=$1")
                .bind(pid)
                .fetch_one(pool)
                .await
                .unwrap();
        if event.as_deref() == Some("Lock") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} never waited on a lock");
}

fn sqlstate(error: &sqlx::Error) -> String {
    error
        .as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
        .unwrap_or_default()
}

// The purge paths take row locks first and the name lock last: end_session
// deletes the session row (and, for a share session, locks the link row
// through share_link_name) before purge_channels. Subscribe takes the name
// lock first and then only reads rows. This runs the interleaving where each
// holds its first lock: the session end has its rows, subscribe holds the
// name and has stored its channel, and the purge then waits for the name.
// Subscribe never waits on a row, so it commits, the purge goes on and
// removes the channel, and nothing deadlocks. The control makes subscribe
// also lock the row the session end holds, as a later change might.
// PostgreSQL must then abort one of the two with deadlock_detected (40P01),
// which proves the test sees a lock cycle when there is one.
#[tokio::test]
#[ignore = "requires an empty events_test database on a private PostgreSQL socket"]
async fn postgres_purge_holding_rows_and_subscribe_holding_the_name_do_not_deadlock() {
    for control in [false, true] {
        for (key, owner, principal, source) in [
            ("viewer-sess", "reader", user("reader"), None::<i32>),
            ("share-sess", "token:share", share("token:share"), Some(1)),
        ] {
            let case = format!("{owner}, control {control}");
            let db = events_postgres().await;
            let Database::Postgres(pool) = &db else {
                unreachable!()
            };
            let stored = ta_scope::viewer_session_id(key);
            sqlx::raw_sql(
                "INSERT INTO chats(account_id,id,ref,type,title,last_synced_message_id)
                 VALUES(1,7,'one','private','Room',0);
                 INSERT INTO viewer_accounts(username,password_hash,salt,allowed_accounts,is_active)
                 VALUES('reader','x','x','[1]',1);
                 INSERT INTO viewer_tokens(id,label,token_hash,token_salt,created_by,allowed_chat_ids,allowed_chat_refs)
                 VALUES(1,'share','h','s','operator','[]','[\"one\"]');",
            )
            .execute(pool)
            .await
            .unwrap();
            let now = ta_clock::now().timestamp_millis() as f64 / 1000.0;
            sqlx::query(
                "INSERT INTO viewer_sessions(token,username,role,source_token_id,created_at,last_accessed)
                 VALUES($1,$2,$3,$4,$5,$5)",
            )
            .bind(&stored)
            .bind(owner)
            .bind(&principal.role)
            .bind(source)
            .bind(now)
            .execute(pool)
            .await
            .unwrap();
            let app = App::new(db.clone(), settings());
            let mut headers = HeaderMap::new();
            headers.insert("cookie", format!("viewer_auth={key}").parse().unwrap());
            let identity = access::Identity::new(&app, principal, &headers);
            let pid = "SELECT pg_backend_pid()";

            // The session end, as end_session runs it, up to its purge.
            let mut ender = pool.begin().await.unwrap();
            let ender_pid: i32 = sqlx::query_scalar(pid)
                .fetch_one(&mut *ender)
                .await
                .unwrap();
            if let Some(id) = source {
                let name = ta_db::share_link_name(&mut *ender, id.into())
                    .await
                    .unwrap();
                assert_eq!(name.as_deref(), Some(owner), "{case}");
            }
            let ended: Option<String> =
                sqlx::query_scalar("DELETE FROM viewer_sessions WHERE token=$1 RETURNING username")
                    .bind(&stored)
                    .fetch_optional(&mut *ender)
                    .await
                    .unwrap();
            assert_eq!(ended.as_deref(), Some(owner), "{case}");

            // Subscribe, in its order: the name first.
            let mut subscriber = pool.begin().await.unwrap();
            let subscriber_pid: i32 = sqlx::query_scalar(pid)
                .fetch_one(&mut *subscriber)
                .await
                .unwrap();
            ta_db::lock_name(&mut *subscriber, owner).await.unwrap();

            if !control {
                // The end is not committed, so the session still reads as live.
                let access = identity
                    .refresh_postgres(&app, &mut subscriber)
                    .await
                    .unwrap();
                assert!(access.is_some(), "{case}: the session must still be live");
                sqlx::query(
                    "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username) VALUES($1,'k','a',$2)",
                )
                .bind(ENDPOINT)
                .bind(owner)
                .execute(&mut *subscriber)
                .await
                .unwrap();
                let owner_name = owner.to_owned();
                let purge = tokio::spawn(async move {
                    ta_db::purge_channels(&mut *ender, &owner_name)
                        .await
                        .map(|()| ender)
                });
                waits_on_a_lock(pool, ender_pid, "the purge").await;
                subscriber.commit().await.unwrap();
                purge.await.unwrap().unwrap().commit().await.unwrap();
                assert_eq!(
                    channels_pg(pool).await,
                    0,
                    "{case}: the purge must remove the channel"
                );
            } else {
                let lock = if source.is_some() {
                    "SELECT id FROM viewer_tokens WHERE id=1 FOR UPDATE"
                } else {
                    "SELECT 1 FROM viewer_sessions WHERE token=$1 FOR UPDATE"
                };
                let token = stored.clone();
                let row = tokio::spawn(async move {
                    let result = sqlx::query(lock)
                        .bind(token)
                        .fetch_optional(&mut *subscriber)
                        .await;
                    subscriber.rollback().await.unwrap();
                    result.map(|_| ())
                });
                waits_on_a_lock(pool, subscriber_pid, "the subscriber's row lock").await;
                let purged = ta_db::purge_channels(&mut *ender, owner).await;
                ender.rollback().await.unwrap();
                let locked = row.await.unwrap();
                let aborted: Vec<String> = [purged.err(), locked.err()]
                    .iter()
                    .flatten()
                    .map(sqlstate)
                    .collect();
                assert_eq!(aborted, ["40P01"], "{case}: one side must hit the deadlock");
            }
            db.close().await;
        }
    }
}

async fn channels_pg(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions")
        .fetch_one(pool)
        .await
        .unwrap()
}

// A message whose sender the listener still looks for (#1026), and the event
// that names it. The first push waits for that name, up to push::NAME_WAIT.
fn unnamed(id: i64) -> Value {
    let mut payload = live(json!({"id":id,"text":"hello"}));
    payload["data"]["name_pending"] = true.into();
    payload
}

fn naming(id: i64) -> Value {
    json!({"type":"edit","account_id":1,"chat_id":7,"data":{"message_id":id,"new_text":"hello",
        "edit_date":null,"edit_hide":0,"sender_name":"Test User"}})
}

struct Pushes {
    app: Arc<App>,
    chat: access::Chat,
}

impl Pushes {
    // The clock stands still from here, and nothing below uses the database.
    async fn new() -> Self {
        let (app, _) = fixture().await;
        let chat = app.resolve("one").await.unwrap().unwrap();
        tokio::time::pause();
        Self { app, chat }
    }
    fn event(&self, payload: &Value) {
        let event = feed::incoming(&self.chat, payload).unwrap();
        push::notify(&self.app, &self.chat, &event);
    }
    async fn after(&self, millis: u64) -> Vec<(i64, Option<String>)> {
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_millis(millis)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        queued(&self.app)
            .into_iter()
            .map(|n| (n.message_id, n.sender))
            .collect()
    }
}

#[tokio::test]
async fn a_push_waits_for_the_name_and_goes_out_once() {
    let pushes = Pushes::new().await;
    pushes.event(&unnamed(5));
    assert_eq!(pushes.after(4_900).await, []);
    pushes.event(&naming(5));
    assert_eq!(pushes.after(0).await, [(5, Some("Test User".into()))]);
    // The limit passes, and the name comes again: no second push.
    pushes.event(&naming(5));
    assert_eq!(pushes.after(20_000).await, []);
}

#[tokio::test]
async fn a_push_goes_out_without_the_name_at_its_limit() {
    let pushes = Pushes::new().await;
    pushes.event(&unnamed(5));
    assert_eq!(pushes.after(4_900).await, []);
    // The same for a lookup that failed: no name ever comes.
    assert_eq!(pushes.after(200).await, [(5, None)]);
    pushes.event(&naming(5));
    assert_eq!(pushes.after(20_000).await, []);
}

#[tokio::test]
async fn a_push_with_a_known_name_does_not_wait() {
    let pushes = Pushes::new().await;
    pushes.event(&live(
        json!({"id":5,"text":"hello","sender_name":"Test User"}),
    ));
    assert_eq!(pushes.after(0).await, [(5, Some("Test User".into()))]);
    pushes.event(&naming(5));
    assert_eq!(pushes.after(20_000).await, []);
}

#[tokio::test]
async fn waiting_pushes_hold_back_no_other() {
    let pushes = Pushes::new().await;
    for id in 1..=50 {
        pushes.event(&unnamed(id));
    }
    pushes.event(&live(
        json!({"id":51,"text":"hello","sender_name":"Other User"}),
    ));
    assert_eq!(pushes.after(0).await, [(51, Some("Other User".into()))]);
    pushes.event(&naming(50));
    assert_eq!(pushes.after(0).await, [(50, Some("Test User".into()))]);
    assert_eq!(pushes.after(5_100).await.len(), 49);
}

#[tokio::test]
async fn a_repeated_event_does_not_add_a_waiting_push() {
    let pushes = Pushes::new().await;
    pushes.event(&unnamed(5));
    pushes.event(&unnamed(5));
    assert_eq!(pushes.after(5_100).await, [(5, None)]);
}

// Waiting is bounded like the queue. Past the bound a push goes out at once.
#[tokio::test]
async fn too_many_waiting_pushes_do_not_wait() {
    let pushes = Pushes::new().await;
    let extra = i64::try_from(push::QUEUE).unwrap() + 1;
    for id in 1..=extra {
        pushes.event(&unnamed(id));
    }
    assert_eq!(pushes.after(0).await, [(extra, None)]);
}

// One account that fills the bound takes no other account's wait.
#[tokio::test]
async fn waiting_pushes_are_counted_per_account() {
    let mut pushes = Pushes::new().await;
    for id in 1..=i64::try_from(push::QUEUE).unwrap() {
        pushes.event(&unnamed(id));
    }
    pushes.chat.account_id = 2;
    pushes.event(&unnamed(5));
    assert_eq!(pushes.after(0).await, []);
    pushes.event(&naming(5));
    assert_eq!(pushes.after(0).await, [(5, Some("Test User".into()))]);
}

// Waits of two accounts can end together, with more pushes than the queue
// holds. The rest waits for room.
#[tokio::test]
async fn pushes_released_together_wait_for_room_in_the_queue() {
    let mut pushes = Pushes::new().await;
    for id in 1..=i64::try_from(push::QUEUE).unwrap() {
        pushes.event(&unnamed(id));
    }
    pushes.chat.account_id = 2;
    pushes.event(&unnamed(501));
    assert_eq!(pushes.after(5_100).await.len(), push::QUEUE);
    assert_eq!(pushes.after(0).await.len(), 1);
    assert_eq!(pushes.after(20_000).await, []);
}

// A clean stop also drops a push that waits for room.
#[tokio::test]
async fn a_push_that_waits_for_room_ends_at_a_clean_stop() {
    let mut pushes = Pushes::new().await;
    for id in 1..=i64::try_from(push::QUEUE).unwrap() {
        pushes.event(&unnamed(id));
    }
    pushes.chat.account_id = 2;
    pushes.event(&unnamed(501));
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_millis(5_100)).await;
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    let tasks = || pushes.app.push.stop.receiver_count();
    assert_eq!(tasks(), 1);
    pushes.app.push.stop.send_replace(true);
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert_eq!(tasks(), 0);
    assert_eq!(queued(&pushes.app).len(), push::QUEUE);
    assert_eq!(pushes.after(0).await, []);
}

// The replay of a message whose lookup is over has no name to wait for.
#[tokio::test]
async fn a_replay_without_a_lookup_releases_the_waiting_push() {
    let pushes = Pushes::new().await;
    pushes.event(&unnamed(5));
    pushes.event(&live(json!({"id":5,"text":"hello"})));
    assert_eq!(pushes.after(0).await, [(5, None)]);
    assert_eq!(pushes.after(20_000).await, []);
}

// As any notice that is still queued at a clean stop.
#[tokio::test]
async fn a_push_that_waits_at_a_clean_stop_is_dropped() {
    let pushes = Pushes::new().await;
    pushes.event(&unnamed(5));
    assert_eq!(pushes.after(0).await, []);
    pushes.app.push.stop.send_replace(true);
    assert_eq!(pushes.after(20_000).await, []);
}

// The page gets the name as an `edit` event under the same account and chat,
// and never the listener's note that a name is pending.
#[tokio::test]
async fn the_name_reaches_only_the_sockets_of_its_own_chat() {
    let (app, _) = fixture().await;
    app.feeds.attach_bridge();
    let chat = |name| {
        let app = app.clone();
        async move { app.resolve(name).await.unwrap().unwrap() }
    };
    let mut one = app
        .feeds
        .subscribe(&app.db, chat("one").await, unlimited())
        .await
        .unwrap();
    let mut two = app
        .feeds
        .subscribe(&app.db, chat("two").await, unlimited())
        .await
        .unwrap();
    // The end of a lookup without a name concerns only the push.
    for payload in [unnamed(5), ended(6), naming(5)] {
        bridge::deliver(&app, payload).await.unwrap();
    }
    let mut next = async || one.next().await.unwrap().unwrap()[0].clone();
    assert_eq!(
        next().await,
        json!({"type":"new_message","chat_ref":"one","message":{"id":5,"text":"hello"}})
    );
    assert_eq!(
        next().await,
        json!({"type":"edit","chat_ref":"one","message_id":5,"new_text":"hello",
            "edit_date":null,"edit_hide":0,"sender_name":"Test User"})
    );
    let other = tokio::time::timeout(Duration::from_millis(50), two.next()).await;
    assert!(other.is_err());
}

fn known(id: i64) -> Value {
    live(json!({"id":id,"text":"hello","sender_name":"Test User"}))
}

// The listener can deliver a message again. The replay can carry the name
// that the first event lacked.
#[tokio::test]
async fn a_replay_with_the_name_releases_the_waiting_push() {
    let pushes = Pushes::new().await;
    pushes.event(&unnamed(5));
    pushes.event(&known(5));
    assert_eq!(pushes.after(0).await, [(5, Some("Test User".into()))]);
    pushes.event(&naming(5));
    assert_eq!(pushes.after(20_000).await, []);
}

// As in 9.x, an event that comes again after its push is a push again.
#[tokio::test]
async fn a_replay_after_the_push_is_a_new_event() {
    let pushes = Pushes::new().await;
    pushes.event(&unnamed(5));
    pushes.event(&naming(5));
    assert_eq!(pushes.after(0).await, [(5, Some("Test User".into()))]);
    pushes.event(&known(5));
    assert_eq!(pushes.after(0).await, [(5, Some("Test User".into()))]);
    assert_eq!(pushes.after(20_000).await, []);
}

// The lookup ended without a name. The push need not wait for its limit.
#[tokio::test]
async fn a_push_goes_out_at_the_end_of_a_failed_lookup() {
    let pushes = Pushes::new().await;
    pushes.event(&unnamed(5));
    pushes.event(&ended(5));
    assert_eq!(pushes.after(0).await, [(5, None)]);
    pushes.event(&naming(5));
    assert_eq!(pushes.after(20_000).await, []);
}

fn ended(id: i64) -> Value {
    json!({"type":"edit","account_id":1,"chat_id":7,"data":{"message_id":id,"name_pending":false}})
}

#[tokio::test]
async fn each_message_of_one_sender_gets_its_own_push() {
    let pushes = Pushes::new().await;
    pushes.event(&unnamed(5));
    pushes.event(&unnamed(6));
    pushes.event(&naming(5));
    assert_eq!(pushes.after(0).await, [(5, Some("Test User".into()))]);
    pushes.event(&naming(6));
    assert_eq!(pushes.after(0).await, [(6, Some("Test User".into()))]);
}

// The name came, and the message comes again before the waiting task ran. The
// entry is still that task's own.
#[tokio::test]
async fn a_key_that_comes_back_belongs_to_the_first_push() {
    let pushes = Pushes::new().await;
    pushes.event(&unnamed(5));
    pushes.event(&naming(5));
    pushes.event(&unnamed(5));
    pushes.event(&naming(5));
    assert_eq!(pushes.after(0).await, [(5, Some("Test User".into()))]);
    assert_eq!(pushes.after(20_000).await, []);
}

// An event without a message id names no message to compare.
#[tokio::test]
async fn events_without_an_id_are_not_repeats_of_each_other() {
    let pushes = Pushes::new().await;
    for _ in 0..2 {
        pushes.event(&live(json!({"text":"hello"})));
    }
    assert_eq!(pushes.after(0).await, [(0, None), (0, None)]);
}

// The five seconds belong to the message, not to the task that waits.
#[tokio::test]
async fn the_push_limit_counts_from_the_arrival_of_the_message() {
    let pushes = Pushes::new().await;
    pushes.event(&unnamed(5));
    tokio::time::advance(Duration::from_secs(6)).await;
    assert_eq!(pushes.after(0).await, [(5, None)]);
}

// Fast pairs of events leave no more tasks than pushes may wait. Past the
// limit a push goes out at once.
#[tokio::test]
async fn waiting_pushes_keep_a_fixed_number_of_tasks() {
    let pushes = Pushes::new().await;
    let limit = i64::try_from(push::QUEUE).unwrap();
    for id in 1..=limit + 40 {
        pushes.event(&unnamed(id));
        pushes.event(&naming(id));
    }
    assert!(pushes.app.push.stop.receiver_count() <= push::QUEUE);
    let at_once: Vec<_> = queued(&pushes.app)
        .into_iter()
        .map(|n| (n.message_id, n.sender))
        .collect();
    let expected: Vec<_> = (limit + 1..=limit + 40).map(|id| (id, None)).collect();
    assert_eq!(at_once, expected);
    let named = pushes.after(0).await;
    assert_eq!(named.len(), push::QUEUE);
    assert!(named.iter().all(|(_, name)| name.is_some()));
}

#[tokio::test]
async fn push_logs_a_failed_subscription_lookup() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    let notice = push::Notice::from_event(
        &chat,
        &json!({"type": "new_message", "message": {"id": 1, "text": "hello"}}),
    )
    .unwrap();
    // The keys load before the table goes, so only the lookup fails.
    assert!(app.keys().await.is_some());
    sqlx::raw_sql("ALTER TABLE push_subscriptions RENAME TO push_subscriptions_gone")
        .execute(&pool)
        .await
        .unwrap();

    app.keys().await.unwrap();
    let lines = crate::log::capture(|| async {
        push::deliver_with_transport(&app, notice, |_ep, _auth, _body| async move { Some(201) })
            .await;
    })
    .await;

    assert_eq!(lines.len(), 1, "expected one error line, got: {lines:?}");
    assert!(
        lines[0].starts_with("ERROR - Failed to get push subscriptions: "),
        "{lines:?}"
    );
    assert!(!lines[0].contains("hello"), "{lines:?}");
}

#[tokio::test]
async fn push_logs_a_failed_name_lookup() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    let sample = body();
    sqlx::query(
        "INSERT INTO push_subscriptions(endpoint, p256dh, auth, username) VALUES ($1, $2, $3, 'other')",
    )
    .bind("https://push.example/201")
    .bind(sample["keys"]["p256dh"].as_str().unwrap())
    .bind(sample["keys"]["auth"].as_str().unwrap())
    .execute(&pool)
    .await
    .unwrap();
    let notice = push::Notice::from_event(
        &chat,
        &json!({"type": "new_message", "message": {"id": 1, "sender_id": 5, "text": "hello"}}),
    )
    .unwrap();
    // The device is found; only the name of the sender cannot be read.
    sqlx::raw_sql("ALTER TABLE users RENAME TO users_gone")
        .execute(&pool)
        .await
        .unwrap();

    app.keys().await.unwrap();
    let lines = crate::log::capture(|| async {
        push::deliver_with_transport(&app, notice, |_ep, _auth, _body| async move { Some(201) })
            .await;
    })
    .await;

    assert_eq!(lines.len(), 1, "expected one warning, got: {lines:?}");
    assert!(
        lines[0].starts_with("WARNING - Realtime callback failed: "),
        "{lines:?}"
    );
    assert!(!lines[0].contains("hello"), "{lines:?}");
}

#[tokio::test]
async fn push_delivery_path_logs_sent_count_warnings_and_prunes_404_410() {
    let (app, pool) = fixture().await;
    let first = app.resolve("one").await.unwrap().unwrap();
    let sample = body();
    let p256dh = sample["keys"]["p256dh"].as_str().unwrap().to_owned();
    let auth = sample["keys"]["auth"].as_str().unwrap().to_owned();
    for ep in [
        "https://push.example/201",
        "https://push.example/403",
        "https://push.example/404",
        "https://push.example/410",
    ] {
        sqlx::query(
            "INSERT INTO push_subscriptions(endpoint, p256dh, auth, username) VALUES ($1, $2, $3, 'other')",
        )
        .bind(ep)
        .bind(&p256dh)
        .bind(&auth)
        .execute(&pool)
        .await
        .unwrap();
    }
    let notice = push::Notice::from_event(
        &first,
        &json!({"type": "new_message", "message": {"id": 1, "text": "hello"}}),
    )
    .unwrap();

    app.keys().await.unwrap();
    let lines = crate::log::capture(|| async {
        push::deliver_with_transport(&app, notice, |ep, _auth, _body| async move {
            if ep.ends_with("/201") {
                Some(201)
            } else if ep.ends_with("/403") {
                Some(403)
            } else if ep.ends_with("/404") {
                Some(404)
            } else if ep.ends_with("/410") {
                Some(410)
            } else {
                None
            }
        })
        .await;
    })
    .await;

    assert_eq!(
        lines.len(),
        6,
        "expected 3 warnings, 2 removals and 1 sent summary, got: {lines:?}"
    );
    let removed = "INFO - Push subscription removed: the push service no longer has it";
    assert_eq!(lines.iter().filter(|l| *l == removed).count(), 2);
    assert!(
        lines
            .iter()
            .any(|l| l == "INFO - Sent 1 push notifications"),
        "{lines:?}"
    );
    for status in [403, 404, 410] {
        assert!(
            lines
                .iter()
                .any(|l| l == &format!("WARNING - Push notification failed: HTTP {status}")),
            "expected WARNING for HTTP {status}, got: {lines:?}"
        );
    }
    assert!(
        lines
            .iter()
            .all(|l| !l.contains("push.example") && !l.contains(&p256dh) && !l.contains(&auth)),
        "endpoint or keys leaked in push logs: {lines:?}"
    );

    let remaining: Vec<String> =
        sqlx::query_scalar("SELECT endpoint FROM push_subscriptions ORDER BY endpoint")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        remaining,
        vec!["https://push.example/201", "https://push.example/403"],
        "only 404 and 410 should be pruned; 201 and 403 must stay"
    );
}

#[tokio::test]
async fn rejected_internal_push_logs_reason_and_caller_without_secret() {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;

    let (app, _pool) = fixture().await;

    let with_secret = bridge::routes_with_secret(app.clone(), Some("expected-secret-961".into()));
    let lines_wrong = crate::log::capture(|| async {
        let mut req = Request::builder()
            .method("POST")
            .uri("/internal/push")
            .header("authorization", "Bearer wrong")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(
            "172.17.0.1:4321".parse::<SocketAddr>().unwrap(),
        ));
        let resp = with_secret.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 403);
    })
    .await;
    assert!(
        lines_wrong
            .iter()
            .any(|l| l.contains("Rejected /internal/push")
                && l.to_ascii_lowercase().contains("secret")
                && l.contains("172.17.0.1")),
        "expected Rejected /internal/push secret log, got: {lines_wrong:?}"
    );
    assert!(
        lines_wrong
            .iter()
            .all(|l| !l.contains("wrong") && !l.contains("expected-secret-961")),
        "secret or header leaked in logs: {lines_wrong:?}"
    );

    let lines_public = crate::log::capture(|| async {
        let mut req = Request::builder()
            .method("POST")
            .uri("/internal/push")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(
            "198.51.100.7:4321".parse::<SocketAddr>().unwrap(),
        ));
        let resp = with_secret.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 403);
    })
    .await;
    assert!(
        lines_public
            .iter()
            .any(|l| l.contains("Rejected /internal/push") && l.contains("198.51.100.7")),
        "expected Rejected /internal/push public IP log, got: {lines_public:?}"
    );

    let without_secret = bridge::routes_with_secret(app.clone(), None);
    let lines_missing = crate::log::capture(|| async {
        let mut req = Request::builder()
            .method("POST")
            .uri("/internal/push")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(
            "172.17.0.2:4321".parse::<SocketAddr>().unwrap(),
        ));
        let resp = without_secret.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 403);
    })
    .await;
    assert!(
        lines_missing
            .iter()
            .any(|l| l.contains("Rejected /internal/push")
                && l.contains("INTERNAL_PUSH_SECRET")
                && l.contains("172.17.0.2")),
        "expected Rejected /internal/push missing secret log, got: {lines_missing:?}"
    );
}

/// One push from this machine, with an optional extra header.
async fn local_push(
    app: &Arc<App>,
    secret: Option<&str>,
    header: Option<(&'static str, &str)>,
) -> u16 {
    use axum::extract::ConnectInfo;
    let mut request = Request::post("/internal/push").header("content-type", "application/json");
    if let Some((name, value)) = header {
        request = request.header(name, value);
    }
    let mut request = request.body(Body::from("{}")).unwrap();
    let peer: std::net::SocketAddr = "127.0.0.1:4321".parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    let routes = bridge::routes_with_secret(app.clone(), secret.map(str::to_owned));
    routes.oneshot(request).await.unwrap().status().as_u16()
}

/// The route never reads this database, so no server is needed.
fn unused_postgres() -> Arc<App> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://unused@127.0.0.1:1/unused")
        .unwrap();
    App::new(Database::Postgres(pool), settings())
}

#[tokio::test]
async fn postgres_without_a_secret_refuses_a_local_push() {
    assert_eq!(local_push(&unused_postgres(), None, None).await, 403);
}

#[tokio::test]
async fn postgres_with_a_secret_takes_a_push_that_carries_it() {
    let app = unused_postgres();
    let right = Some(("authorization", "Bearer sample-secret"));
    assert_eq!(local_push(&app, Some("sample-secret"), right).await, 200);
    assert_eq!(local_push(&app, Some("sample-secret"), None).await, 403);
}

#[tokio::test]
async fn sqlite_without_a_secret_takes_a_direct_local_push() {
    let (app, _pool) = fixture().await;
    assert_eq!(local_push(&app, None, None).await, 200);
}

#[tokio::test]
async fn sqlite_without_a_secret_refuses_a_local_push_from_a_proxy() {
    let (app, _pool) = fixture().await;
    for name in [
        "X-Forwarded-For",
        "X-Real-IP",
        "Forwarded",
        "X-Forwarded-Proto",
        "X-Forwarded-Host",
        "Via",
    ] {
        for value in ["127.0.0.1", ""] {
            let status = local_push(&app, None, Some((name, value))).await;
            assert_eq!(status, 403, "{name}: {value:?}");
        }
    }
}

#[tokio::test]
async fn deliver_with_transport_rejects_private_endpoint_before_post() {
    let (app, pool) = fixture().await;
    let first = app.resolve("one").await.unwrap().unwrap();
    let sample = body();
    let p256dh = sample["keys"]["p256dh"].as_str().unwrap().to_owned();
    let auth = sample["keys"]["auth"].as_str().unwrap().to_owned();
    sqlx::query(
        "INSERT INTO push_subscriptions(endpoint, p256dh, auth, username) VALUES ($1, $2, $3, 'other')",
    )
    .bind("https://127.0.0.1/push")
    .bind(&p256dh)
    .bind(&auth)
    .execute(&pool)
    .await
    .unwrap();
    let notice = push::Notice::from_event(
        &first,
        &json!({"type": "new_message", "message": {"id": 1, "text": "hello"}}),
    )
    .unwrap();
    let posts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let posts_ref = posts.clone();
    push::deliver_with_transport(&app, notice, move |_ep, _auth, _body| {
        let posts_ref = posts_ref.clone();
        async move {
            posts_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(201)
        }
    })
    .await;
    assert_eq!(
        posts.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "private loopback endpoint must be rejected before POST"
    );
}

#[tokio::test]
async fn displayed_never_rewrites_bare_id_when_other_form_configured() {
    let (app, pool) = fixture().await;
    sqlx::query(
        "INSERT INTO chats(id, type, title, ref, last_synced_message_id) VALUES (-1000000000811, 'channel', 'Chan 811', 'c811', 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let app_fwd = App::new(
        app.db.clone(),
        Settings {
            display: Some(vec![811, -811]),
            ..settings()
        },
    );
    assert!(
        !app_fwd.displayed(-1_000_000_000_811).await.unwrap(),
        "7,-7 must never expose unconfigured channel -1000000000811"
    );
    let app_rev = App::new(
        app.db.clone(),
        Settings {
            display: Some(vec![-811, 811]),
            ..settings()
        },
    );
    assert!(
        !app_rev.displayed(-1_000_000_000_811).await.unwrap(),
        "-7,7 must never expose unconfigured channel -1000000000811"
    );
}

#[tokio::test]
async fn subscription_deleted_during_lookup_sends_no_post() {
    let (app, pool) = fixture().await;
    let first = app.resolve("one").await.unwrap().unwrap();
    let sample = body();
    let p256dh = sample["keys"]["p256dh"].as_str().unwrap().to_owned();
    let auth = sample["keys"]["auth"].as_str().unwrap().to_owned();
    sqlx::query(
        "INSERT INTO push_subscriptions(endpoint, p256dh, auth, username) VALUES ($1, $2, $3, 'other')",
    )
    .bind("https://push.example/logout-during-dns")
    .bind(&p256dh)
    .bind(&auth)
    .execute(&pool)
    .await
    .unwrap();
    let notice = push::Notice::from_event(
        &first,
        &json!({"type": "new_message", "message": {"id": 1, "text": "secret"}}),
    )
    .unwrap();
    let posts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let posts_ref = posts.clone();
    let pool_for_lookup = pool.clone();
    push::deliver_with(
        &app,
        notice,
        move |raw: String| {
            let pool = pool_for_lookup.clone();
            async move {
                // Simulate the device signing out while DNS resolution is in flight.
                sqlx::query("DELETE FROM push_subscriptions WHERE endpoint = $1")
                    .bind(&raw)
                    .execute(&pool)
                    .await
                    .unwrap();
                let url = url::Url::parse(&raw).ok()?;
                Some((
                    url,
                    vec![std::net::SocketAddr::from(([198, 51, 100, 1], 443))],
                ))
            }
        },
        move |_client, _url, _auth, _body| {
            let posts_ref = posts_ref.clone();
            async move {
                posts_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(201)
            }
        },
    )
    .await;
    assert_eq!(
        posts.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "subscription ended during DNS lookup must never receive a POST"
    );
}

/// web/main.py:4836
#[tokio::test]
async fn a_refused_push_endpoint_is_one_line_without_the_endpoint() {
    let (app, _pool) = fixture().await;
    let mut data = body();
    data["endpoint"] = "https://127.0.0.1/secret".into();
    app.keys().await.unwrap();
    let lines = crate::log::capture(|| async {
        let refused = request(&app, Some(user("reader")), SUB, &data.to_string()).await;
        assert_eq!(refused.0, 400);
        let taken = request(&app, Some(user("reader")), SUB, &body().to_string()).await;
        assert_eq!(taken.0, 200, "{taken:?}");
    })
    .await;
    assert_eq!(
        lines,
        [
            "WARNING - Rejected push subscription with invalid endpoint",
            "INFO - Push subscription stored for reader",
        ]
    );
    // web/push.py:298. The second time there is nothing left to remove.
    let lines = crate::log::capture(|| async {
        for _ in 0..2 {
            let gone = request(&app, Some(user("reader")), UNSUB, &body().to_string()).await;
            assert_eq!(gone.0, 200);
        }
    })
    .await;
    assert_eq!(lines, ["INFO - Push subscription removed for reader"]);
}

/// web/push.py:136 and web/main.py:736.
#[tokio::test]
async fn the_push_mode_and_the_source_of_the_keys_are_in_the_log() {
    let lines = async |settings: Settings, db: &Database| {
        crate::log::capture(|| async {
            let app = App::new(db.clone(), settings);
            app.log_mode();
            let _ = app.keys().await;
            let _ = app.keys().await;
        })
        .await
    };
    let (app, pool) = fixture().await;
    for mode in ["basic", "off"] {
        let mut settings = settings();
        settings.mode = mode.into();
        let expected = format!("INFO - Push notifications mode: {mode}");
        assert_eq!(lines(settings, &app.db).await, [expected]);
    }
    let full = "INFO - Initializing Web Push notifications (PUSH_NOTIFICATIONS=full)";
    for source in [
        "Generated and stored new VAPID keys",
        "Loaded VAPID keys from database",
    ] {
        let expected = [full.to_owned(), format!("INFO - {source}")];
        assert_eq!(lines(settings(), &app.db).await, expected);
    }
    let stored = "SELECT a.value,b.value FROM metadata a, metadata b
         WHERE a.key='vapid_private_key' AND b.key='vapid_public_key'";
    let pair: (String, String) = sqlx::query_as(stored).fetch_one(&pool).await.unwrap();
    let mut given = settings();
    given.keys = Some(pair);
    let expected = "INFO - Using VAPID keys from environment variables";
    assert_eq!(lines(given, &app.db).await, [full, expected]);
}

/// web/main.py:5087. The reason names a place in the body, not its text.
#[tokio::test]
async fn a_refused_internal_push_body_says_why() {
    use axum::extract::ConnectInfo;
    let (app, _pool) = fixture().await;
    let routes = bridge::routes_with_secret(app, None);
    for (data, reason) in [
        ("{private", "key must be a string at line 1 column 2"),
        ("[\"private\"]", "the body is not a JSON object"),
    ] {
        let lines = crate::log::capture(|| async {
            let mut request = Request::post("/internal/push")
                .body(Body::from(data))
                .unwrap();
            let peer: std::net::SocketAddr = "127.0.0.1:4321".parse().unwrap();
            request.extensions_mut().insert(ConnectInfo(peer));
            let reply = routes.clone().oneshot(request).await.unwrap();
            assert_eq!(reply.status(), 500);
        })
        .await;
        let expected = format!("WARNING - Error handling internal push: {reason}");
        assert_eq!(lines, [expected]);
    }
}

/// web/main.py:393 and the check of the open sessions. An outage meets every
/// socket every two seconds, and is one line in ten seconds.
#[tokio::test]
async fn an_outage_is_one_line_for_all_sockets() {
    let (app, pool) = fixture().await;
    let chat = app.resolve("one").await.unwrap().unwrap();
    let identity = access::Identity::new(&app, user("reader"), &HeaderMap::new());
    let both = async || {
        crate::log::capture(|| async {
            for _ in 0..3 {
                let access = socket::check(&app, &identity).await;
                assert_eq!(access.is_ok(), !pool.is_closed());
                let read = socket::current(&app, &chat).await;
                assert_eq!(read.is_ok(), !pool.is_closed());
            }
        })
        .await
    };
    assert_eq!(both().await, Vec::<String>::new());
    pool.close().await;
    let lines = both().await;
    assert_eq!(lines.len(), 2, "{lines:?}");
    let sweep = "WARNING - Session revalidation sweep failed (";
    assert!(lines[0].starts_with(sweep), "{lines:?}");
    let read = "WARNING - Realtime chat resolution failed (";
    assert!(lines[1].starts_with(read), "{lines:?}");
    assert!(lines[1].ends_with("); dropping event"), "{lines:?}");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::resume();
    assert_eq!(both().await.len(), 2);
}

/// web/main.py:261 and :276. The sockets run in tasks of their own, so this
/// test reads the lines of a child process.
#[tokio::test]
async fn a_refused_and_a_broken_socket_are_one_line_each() {
    const NAME: &str = "tests::a_refused_and_a_broken_socket_are_one_line_each";
    const CHILD: &str = "TA_TEST_VIEWER_SOCKETS";
    if std::env::var_os(CHILD).is_none() {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let err = String::from_utf8(child.stderr).unwrap();
        assert!(child.status.success(), "{err}");
        let lines: Vec<_> = err
            .lines()
            .filter(|l| l.contains("ebSocket") || l.contains("websocket"))
            .collect();
        assert_eq!(
            lines,
            [
                "WARNING - WebSocket refused: connection cap reached (1)",
                "WARNING - Failed to send to websocket: the connection is closed",
                "ERROR - WebSocket error: expected ident at line 1 column 2",
                "ERROR - WebSocket error: the message is not a JSON object",
                "ERROR - WebSocket error: the message is not text",
            ]
        );
        return;
    }
    let (app, pool) = fixture().await;
    let origin = "https://viewer.invalid";
    let free = async || {
        while app.connections.available_permits() == 0 {
            tokio::task::yield_now().await;
        }
    };
    let mut closed = open_socket(&app, origin).await.unwrap();
    let sub = json!({"action":"subscribe","chat_ref":"one"});
    assert_eq!(
        exchange(&mut closed, sub.clone()).await["type"],
        "subscribed"
    );
    let mut extra = open_socket(&app, origin).await.unwrap();
    assert!(matches!(receive(&mut extra).await, Message::Close(_)));
    // A closed browser tab is no failed message.
    closed.close(None).await.unwrap();
    drop(closed);
    free().await;
    let mut gone = open_socket(&app, origin).await.unwrap();
    assert_eq!(exchange(&mut gone, sub).await["type"], "subscribed");
    // The feed must never see a short text first.
    let large = INSERT.replace("hello", &"a".repeat(256 * 1024));
    sqlx::raw_sql(sqlx::AssertSqlSafe(large))
        .execute(&pool)
        .await
        .unwrap();
    // The message is larger than the connection holds, so it is half sent.
    let mut start = [0; 2];
    tokio::io::AsyncReadExt::read_exact(gone.get_mut(), &mut start)
        .await
        .unwrap();
    drop(gone);
    free().await;
    // web/main.py:6017.
    for wrong in [
        Message::text("no json"),
        Message::text("[]"),
        Message::binary(&b"{}"[..]),
    ] {
        let mut socket = open_socket(&app, origin).await.unwrap();
        socket.send(wrong).await.unwrap();
        let _ = socket.next().await;
        drop(socket);
        free().await;
    }
}

// Account 2 stores a private chat with 41 only. The shared rows of 40 and 41
// say "Common", account 2's own row says "Own".
const SENDERS: &str = "
    INSERT INTO accounts(id,label) VALUES(2,'second');
    INSERT INTO chats(account_id,id,ref,type,title,last_synced_message_id) VALUES
     (1,7,'one','private','Room',0),(2,7,'two','private','Room',0);
    INSERT INTO chats(account_id,id,ref,type,first_name,last_name,username,last_synced_message_id) VALUES
     (2,-50,'group-2','group','OwnGroup',NULL,'own_group',0),
     (1,40,'dm-1','private','OwnOne',NULL,NULL,0),(2,41,'dm-2','private','OwnTwo','OwnLast','own_two',0);
    INSERT INTO users(id,first_name,last_name,username,is_bot) VALUES
     (40,'CommonA','CommonB','common_one',0),(41,'CommonC',NULL,'common_two',0);
    INSERT INTO viewer_accounts(username,password_hash,salt,allowed_accounts,allowed_chat_refs) VALUES
     ('full','x','x',NULL,NULL),('first','x','x','[1]',NULL),('second','x','x','[2]',NULL),
     ('both','x','x','[1,2]',NULL),('chat','x','x',NULL,'[\"two\"]'),('broken','x','x','not json',NULL);
    INSERT INTO viewer_tokens(token_hash,token_salt,label,created_by,allowed_chat_ids,allowed_chat_refs)
     VALUES('x','x','link','operator','[]','[\"two\"]');
    INSERT INTO push_subscriptions(endpoint,p256dh,auth,username,chat_id,allowed_chat_ids,allowed_accounts,allowed_chat_refs) VALUES
     ('operator','x','x','operator',NULL,NULL,NULL,NULL),('full','x','x','full',NULL,NULL,NULL,NULL),
     ('full kept','x','x','full',NULL,'[]','[2]',NULL),('full topic','x','x','full',7,'[]',NULL,'[\"two\"]'),('first','x','x','first',NULL,'[]','[1]',NULL),
     ('second','x','x','second',NULL,'[]','[2]',NULL),('second topic','x','x','second',7,'[]','[2]','[\"two\"]'),
     ('both','x','x','both',NULL,'[]','[1,2]',NULL),('chat','x','x','chat',NULL,'[]',NULL,'[\"two\"]'),
     ('link','x','x','token:link',NULL,'[]',NULL,'[\"two\"]'),('broken','x','x','broken',NULL,'[]','not json',NULL),
     ('nobody','x','x',NULL,NULL,NULL,NULL,NULL);";

async fn execute(db: &Database, sql: &'static str) {
    match db {
        Database::Sqlite(pool) => sqlx::raw_sql(sql).execute(pool).await.map(drop),
        Database::Postgres(pool) => sqlx::raw_sql(sql).execute(pool).await.map(drop),
    }
    .unwrap();
}

// The text each subscriber's device would show for one live message.
async fn texts(app: &App, chat: &access::Chat, message: Value) -> Vec<(String, String)> {
    let notice =
        push::Notice::from_event(chat, &feed::incoming(chat, &live(message)).unwrap()).unwrap();
    let mut out = Vec::new();
    for (sub, body) in push::addressed(app, &notice).await.unwrap() {
        let payload: Value = serde_json::from_str(&body).unwrap();
        out.push((
            sub.endpoint().to_owned(),
            payload["body"].as_str().unwrap().to_owned(),
        ));
    }
    out.sort();
    out
}

async fn push_text_uses_each_subscribers_sender_details(db: Database) {
    execute(&db, SENDERS).await;
    let app = App::new(db, settings());
    let two = app.resolve("two").await.unwrap().unwrap();
    // One event, one queue: the grant decides each text.
    for (message, shared, own) in [
        (
            json!({"text":"hi","sender_id":40}),
            "CommonA CommonB: hi",
            "hi",
        ),
        (
            json!({"text":"hi","sender_id":41}),
            "CommonC: hi",
            "OwnTwo OwnLast: hi",
        ),
        // A group that posts as itself has no personal details.
        (json!({"text":"hi","sender_id":-50}), "hi", "hi"),
        (
            json!({"text":"hi","sender_id":40,"sender_name":"OwnStored"}),
            "OwnStored: hi",
            "OwnStored: hi",
        ),
    ] {
        let expected = [
            ("both", own),
            ("chat", own),
            ("full", shared),
            // Registered under a grant that its login no longer has.
            ("full kept", own),
            ("full topic", shared),
            ("link", own),
            // A channel without an owner has no grant to read.
            ("nobody", own),
            ("operator", shared),
            ("second", own),
            ("second topic", own),
        ]
        .map(|(name, text)| (name.to_owned(), text.to_owned()));
        assert_eq!(texts(&app, &two, message).await, expected);
    }
    let one = app.resolve("one").await.unwrap().unwrap();
    let sent = texts(&app, &one, json!({"text":"hi","sender_id":40})).await;
    assert!(sent.contains(&("first".into(), "OwnOne: hi".into())));
    assert!(sent.contains(&("both".into(), "OwnOne: hi".into())));
    assert!(sent.contains(&("full".into(), "CommonA CommonB: hi".into())));
}

#[tokio::test]
async fn sqlite_push_text_uses_each_subscribers_sender_details() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    push_text_uses_each_subscribers_sender_details(db).await;
}

#[tokio::test]
#[ignore = "requires an empty events_test database on a private PostgreSQL socket"]
async fn postgres_push_text_uses_each_subscribers_sender_details() {
    push_text_uses_each_subscribers_sender_details(events_postgres().await).await;
}

type Frames = tokio_stream::wrappers::BroadcastStream<feed::Batch>;

async fn follow(app: &App, chat: &access::Chat, accounts: Option<&str>) -> Frames {
    let limited = ChatScope::from_columns([], accounts, None, false).limited();
    app.feeds
        .subscribe(&app.db, chat.clone(), limited)
        .await
        .unwrap()
}

async fn polled_frames_use_each_subscribers_sender_details(db: Database) {
    execute(&db, SENDERS).await;
    let app = App::new(db, settings());
    let two = app.resolve("two").await.unwrap().unwrap();
    let mut full = follow(&app, &two, None).await;
    let mut limited = follow(&app, &two, Some("[2]")).await;
    let mut broken = follow(&app, &two, Some("not json")).await;
    // The socket passes its login's own grant on.
    let mut login = user("second");
    login.scope = ChatScope::from_columns([], Some("[2]"), None, false);
    let identity = access::Identity::new(&app, login, &HeaderMap::new());
    let mut socket = tokio_stream::StreamMap::new();
    let request = json!({"action":"subscribe","chat_ref":"two"});
    let reply = socket::action(&app, &identity, &mut socket, request).await;
    assert_eq!(reply.unwrap().unwrap()["type"], "subscribed");
    execute(
        &app.db,
        "INSERT INTO messages(account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES(2,7,1,40,'2026-01-01 00:00:00','hi',0,0),(2,7,2,41,'2026-01-01 00:00:01','hi',0,0)",
    )
    .await;
    let mut names = Vec::new();
    let wait = Duration::from_secs(6);
    let mut batches = Vec::new();
    for stream in [&mut full, &mut limited, &mut broken] {
        batches.push(tokio::time::timeout(wait, stream.next()).await.unwrap());
    }
    let sent = tokio::time::timeout(wait, socket.next()).await.unwrap();
    batches.push(sent.map(|(_, batch)| batch));
    for batch in batches {
        let batch = batch.unwrap().unwrap();
        names.push(
            batch
                .iter()
                .map(|e| {
                    let m = &e["message"];
                    json!([m["first_name"], m["last_name"], m["username"]])
                })
                .collect::<Vec<_>>(),
        );
    }
    let own = vec![
        json!([null, null, null]),
        json!(["OwnTwo", "OwnLast", "own_two"]),
    ];
    let shared = vec![
        json!(["CommonA", "CommonB", "common_one"]),
        json!(["CommonC", null, "common_two"]),
    ];
    assert_eq!(names, [shared, own.clone(), own.clone(), own]);
}

#[tokio::test]
async fn sqlite_polled_frames_use_each_subscribers_sender_details() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    polled_frames_use_each_subscribers_sender_details(db).await;
}

#[tokio::test]
#[ignore = "requires an empty events_test database on a private PostgreSQL socket"]
async fn postgres_polled_frames_use_each_subscribers_sender_details() {
    polled_frames_use_each_subscribers_sender_details(events_postgres().await).await;
}
