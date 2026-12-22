use std::{num::NonZeroU32, sync::Arc};

use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Request},
};
use ring::pbkdf2;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use ta_db::{Claimant, Database, PushOwner};
use ta_scope::{ChatScope, Principal};
use ta_viewer_admin::{LiveSessions, Revocation, router};
use tower::ServiceExt;

fn master() -> Principal {
    Principal {
        username: "operator".into(),
        role: "master".into(),
        scope: ChatScope::from_columns([], None, None, false),
        no_download: false,
    }
}

async fn setup() -> (SqlitePool, Router) {
    let db = Database::connect("sqlite:///:memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    (pool.clone(), router(db).layer(Extension(master())))
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    body: &str,
    headers: &[(&str, &str)],
    status: u16,
) -> (HeaderMap, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(format!("/api/admin/{path}"));
    for (key, value) in headers {
        req = req.header(*key, *value);
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let (parts, body) = res.into_parts();
    let bytes = to_bytes(body, 1 << 20).await.unwrap();
    assert_eq!(
        parts.status.as_u16(),
        status,
        "{method} {path}: {}",
        String::from_utf8_lossy(&bytes)
    );
    (parts.headers, serde_json::from_slice(&bytes).unwrap())
}

async fn call(app: &Router, method: &str, path: &str, body: Value, status: u16) -> Value {
    send(app, method, path, &body.to_string(), &[], status)
        .await
        .1
}

async fn get(app: &Router, path: &str) -> Value {
    call(app, "GET", path, Value::Null, 200).await
}

async fn session(pool: &SqlitePool, key: &str, name: &str, source: Option<i32>) {
    sqlx::query("INSERT INTO viewer_sessions (token, username, role, source_token_id, created_at, last_accessed)
        VALUES ($1, $2, $3, $4, 1, 1)")
        .bind(ta_scope::viewer_session_id(key)).bind(name).bind(if source.is_some() {"token"} else if name=="operator" {"master"} else {"viewer"})
        .bind(source).execute(pool).await.unwrap();
    sqlx::query(
        "INSERT INTO push_subscriptions (endpoint, username, p256dh, auth)
        VALUES ($1,$2,'fixture','fixture') ON CONFLICT(endpoint) DO NOTHING",
    )
    .bind(format!("https://push.invalid/{name}"))
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
}

fn stored(keys: &[&str]) -> Vec<String> {
    let mut ids: Vec<_> = keys
        .iter()
        .map(|key| ta_scope::viewer_session_id(key))
        .collect();
    ids.sort();
    ids
}

async fn sessions(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT token FROM viewer_sessions ORDER BY token")
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn owners(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar("SELECT username FROM push_subscriptions ORDER BY username")
        .fetch_all(pool)
        .await
        .unwrap()
}

fn verify(secret: &str, salt: &[u8], digest: &str) {
    pbkdf2::verify(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(600_000).unwrap(),
        salt,
        secret.as_bytes(),
        &hex::decode(digest).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn auth_precedes_queries_and_body_validation_on_every_route() {
    let (pool, app) = setup().await;
    let bare = router(Database::Sqlite(pool.clone()));
    let viewer = bare.clone().layer(Extension(Principal {
        role: "viewer".into(),
        ..master()
    }));
    let token = bare.clone().layer(Extension(Principal {
        role: "token".into(),
        ..master()
    }));
    for (method, path) in [
        ("GET", "viewers"),
        ("POST", "viewers"),
        ("PUT", "viewers/1"),
        ("DELETE", "viewers/1"),
        ("GET", "tokens"),
        ("POST", "tokens"),
        ("PUT", "tokens/1"),
        ("DELETE", "tokens/1"),
        ("GET", "chats"),
        ("GET", "audit"),
        ("POST", "sessions/end-all"),
        ("GET", "settings"),
        ("PUT", "settings/key"),
    ] {
        send(&bare, method, path, "", &[], 401).await;
        for restricted in [&viewer, &token] {
            assert_eq!(
                send(restricted, method, path, "", &[], 403).await.1["detail"],
                "Admin access required"
            );
        }
        send(&app, method, path, "", &[("X-Viewer-Only", "TrUe")], 403).await;
    }
}

#[tokio::test]
async fn picker_preserves_copies_and_intersects_grants() {
    let (pool, app) = setup().await;
    sqlx::raw_sql("INSERT INTO chats (account_id,id,ref,type,title,username,first_name,last_name,last_synced_message_id)
        VALUES (1,7,'one','channel','first',NULL,NULL,NULL,0),
               (2,7,'two','channel',NULL,NULL,'Second','Copy',0),
               (2,8,'three','private',NULL,'fallback',NULL,NULL,0),
               (2,9,'four','private',NULL,NULL,NULL,NULL,0);
        INSERT INTO messages(account_id,id,chat_id,date,is_outgoing,is_pinned)
        VALUES (1,1,7,'2024-01-01 00:00:00',0,0);").execute(&pool).await.unwrap();
    let rows = get(&app, "chats").await["chats"].clone();
    assert_eq!(
        rows.as_array()
            .unwrap()
            .iter()
            .map(|v| v["title"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["first", "9", "fallback", "Second Copy"]
    );
    let restricted = router(Database::Sqlite(pool)).layer(Extension(Principal {
        scope: ChatScope::from_columns([], Some("[2]"), Some(r#"["one","two"]"#), false),
        ..master()
    }));
    assert_eq!(get(&restricted, "chats").await["chats"], json!([rows[3]]));
    call(&restricted, "GET", "viewers", Value::Null, 403).await;
    call(&restricted, "POST", "sessions/end-all", json!({}), 403).await;
}

#[tokio::test]
async fn viewer_grants_round_trip_and_revoke_on_partial_updates_or_delete() {
    let (pool, app) = setup().await;
    let data = json!({"username":" reader ","password":" fixture-password ","allowed_accounts":["2",1,1],
        "allowed_chat_refs":["z","a","z"],"no_download":true});
    assert_eq!(
        call(&app, "POST", "viewers", data.clone(), 200).await,
        json!({"id":1,"username":"reader","allowed_accounts":[1,2],"allowed_chat_refs":["a","z"],"no_download":1,"is_active":1})
    );
    call(&app, "POST", "viewers", data, 409).await;
    let (salt, digest, legacy): (String, String, String) =
        sqlx::query_as("SELECT salt,password_hash,allowed_chat_ids FROM viewer_accounts")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(legacy, "[]");
    assert_eq!(salt.len(), 64);
    verify("fixture-password", salt.as_bytes(), &digest);
    let row = &get(&app, "viewers").await["viewers"][0];
    assert_eq!(row["created_by"], "operator");
    assert!(row.get("salt").is_none() && row.get("password_hash").is_none());

    session(&pool, "reader-1", "reader", None).await;
    session(&pool, "other-1", "other", None).await;
    let updated = call(
        &app,
        "PUT",
        "viewers/1",
        json!({"allowed_accounts":null}),
        200,
    )
    .await;
    assert_eq!(
        updated,
        json!({"id":1,"username":"reader","allowed_accounts":null,"allowed_chat_refs":["a","z"],"is_active":1})
    );
    assert_eq!(sessions(&pool).await, stored(&["other-1"]));
    assert_eq!(owners(&pool).await, ["other"]);
    let legacy = "SELECT allowed_chat_ids FROM viewer_accounts";
    assert_eq!(
        sqlx::query_scalar::<_, String>(legacy)
            .fetch_one(&pool)
            .await
            .unwrap(),
        "[]"
    );
    call(
        &app,
        "PUT",
        "viewers/1",
        json!({"allowed_chat_refs":null,"is_active":false}),
        200,
    )
    .await;
    assert!(
        sqlx::query_scalar::<_, Option<String>>(legacy)
            .fetch_one(&pool)
            .await
            .unwrap()
            .is_none()
    );
    call(
        &app,
        "PUT",
        "viewers/1",
        json!({"allowed_accounts":[]}),
        200,
    )
    .await;
    assert_eq!(
        sqlx::query_scalar::<_, String>(legacy)
            .fetch_one(&pool)
            .await
            .unwrap(),
        "[]"
    );
    sqlx::query("UPDATE viewer_accounts SET allowed_chat_refs='broken', allowed_accounts='[true]'")
        .execute(&pool)
        .await
        .unwrap();
    let row = &get(&app, "viewers").await["viewers"][0];
    assert_eq!(row["allowed_accounts"], json!([]));
    assert_eq!(row["allowed_chat_refs"], json!([]));
    for field in [
        json!({}),
        json!({"password":"short"}),
        json!({"allowed_accounts":[{}]}),
        json!({"allowed_chat_refs":[""]}),
    ] {
        call(&app, "PUT", "viewers/1", field, 400).await;
    }
    session(&pool, "password-change", "reader", None).await;
    call(
        &app,
        "PUT",
        "viewers/1",
        json!({"password":"new-fixture-password"}),
        200,
    )
    .await;
    let (next_salt, next_digest): (String, String) =
        sqlx::query_as("SELECT salt, password_hash FROM viewer_accounts")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_ne!(salt, next_salt);
    verify("new-fixture-password", next_salt.as_bytes(), &next_digest);
    assert_eq!(sessions(&pool).await, stored(&["other-1"]));

    session(&pool, "reader-2", "reader", None).await;
    call(&app, "DELETE", "viewers/1", Value::Null, 200).await;
    assert_eq!(sessions(&pool).await, stored(&["other-1"]));
    assert_eq!(owners(&pool).await, ["other"]);
    call(&app, "DELETE", "viewers/1", Value::Null, 404).await;
    call(&app, "PUT", "viewers/1", json!({}), 404).await;
}

#[tokio::test]
async fn token_is_returned_once_and_access_edits_revoke_only_its_sessions() {
    let (pool, app) = setup().await;
    let created = call(
        &app,
        "POST",
        "tokens",
        json!({"label":" shared ","allowed_chat_refs":["b","a","a"],
        "expires_at":"2030-02-01T01:00:00+03:00","allowed_accounts":[1],"no_download":true}),
        200,
    )
    .await;
    assert_eq!(created["label"], "shared");
    assert_eq!(created["expires_at"], "2030-01-31T22:00:00");
    assert_eq!(created["allowed_chat_refs"], json!(["a", "b"]));
    let secret = created["token"].as_str().unwrap();
    assert_eq!(secret.len(), 64);
    let (salt, digest, legacy): (String, String, String) =
        sqlx::query_as("SELECT token_salt,token_hash,allowed_chat_ids FROM viewer_tokens")
            .fetch_one(&pool)
            .await
            .unwrap();
    verify(secret, &hex::decode(&salt).unwrap(), &digest);
    assert_eq!(legacy, "[]");
    let listed = get(&app, "tokens").await;
    let row = &listed["tokens"][0];
    assert_eq!(row["no_download"], 1);
    assert!(row["allowed_accounts"].is_null());
    for private in ["token", "token_salt", "token_hash"] {
        assert!(row.get(private).is_none());
    }
    assert!(!get(&app, "audit").await.to_string().contains(secret));
    session(&pool, "first", "token:shared", Some(1)).await;
    session(&pool, "second", "token:other", Some(2)).await;
    let updated = call(&app, "PUT", "tokens/1", json!({"label":"  "}), 200).await;
    assert!(updated["label"].is_null());
    assert_eq!(sessions(&pool).await, stored(&["first", "second"]));
    // Renaming to an empty label moved token 1 to `token:token:1` and purged
    // its old `token:shared` channel; re-seed under its current name.
    assert_eq!(owners(&pool).await, ["token:other"]);
    channel(&pool, Some("token:token:1")).await;
    for field in [
        json!({"no_download":true}),
        json!({"allowed_chat_refs":["other"]}),
        json!({"is_revoked":true}),
    ] {
        call(&app, "PUT", "tokens/1", field, 200).await;
        assert_eq!(sessions(&pool).await, stored(&["second"]));
        assert_eq!(owners(&pool).await, ["token:other"]);
        session(&pool, "first", "token:token:1", Some(1)).await;
    }
    call(&app, "DELETE", "tokens/1", Value::Null, 200).await;
    assert_eq!(sessions(&pool).await, stored(&["second"]));
    assert_eq!(owners(&pool).await, ["token:other"]);
    call(&app, "DELETE", "tokens/1", Value::Null, 404).await;
    call(&app, "PUT", "tokens/1", json!({"label":"x"}), 404).await;
}

// #966: a link whose expiry has already passed never works, so creating one
// is refused instead of handing out a secret that every sign-in rejects.
#[tokio::test]
async fn a_share_link_that_has_already_expired_is_refused() {
    let (pool, app) = setup().await;
    for past in [
        "2000-01-01T00:00:00Z",
        "2000-01-01",
        "2000-01-01T05:00:00+03:00",
    ] {
        let refused = call(
            &app,
            "POST",
            "tokens",
            json!({"label":"test-link","allowed_chat_refs":["a"],"expires_at":past}),
            400,
        )
        .await;
        assert_eq!(
            refused,
            json!({"detail":"expires_at must be in the future"}),
            "{past}"
        );
    }
    let rows: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM viewer_tokens),(SELECT COUNT(*) FROM viewer_audit_log)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        (0, 0),
        "a refused link leaves no row and no audit entry"
    );
    let created = call(
        &app,
        "POST",
        "tokens",
        json!({"label":"test-link","allowed_chat_refs":["a"],"expires_at":"2999-01-01T00:00:00Z"}),
        200,
    )
    .await;
    assert_eq!(created["expires_at"], "2999-01-01T00:00:00");
}

#[tokio::test]
async fn invalid_grants_and_malformed_requests_are_rejected() {
    let (_, app) = setup().await;
    for (method, path) in [
        ("POST", "viewers"),
        ("PUT", "viewers/1"),
        ("POST", "tokens"),
        ("PUT", "tokens/1"),
    ] {
        assert_eq!(
            send(&app, method, path, "{", &[], 400).await.1["detail"],
            "Invalid JSON"
        );
        assert_eq!(
            call(&app, method, path, json!({"allowed_chat_ids":[]}), 400).await["detail"],
            "allowed_chat_ids is no longer accepted; send allowed_chat_refs"
        );
    }
    for field in [
        json!(null),
        json!([]),
        json!([3]),
        json!([""]),
        json!(["x".repeat(65)]),
    ] {
        call(
            &app,
            "POST",
            "tokens",
            json!({"allowed_chat_refs":field}),
            400,
        )
        .await;
        call(
            &app,
            "PUT",
            "tokens/1",
            json!({"allowed_chat_refs":field}),
            400,
        )
        .await;
    }
    call(
        &app,
        "POST",
        "tokens",
        json!({"allowed_chat_refs":["a"],"expires_at":"later"}),
        400,
    )
    .await;
    call(&app, "PUT", "tokens/1", json!({"expires_at":null}), 400).await;
    call(
        &app,
        "POST",
        "viewers",
        json!({"username":"ab","password":"fixture-password"}),
        400,
    )
    .await;
    call(
        &app,
        "POST",
        "viewers",
        json!({"username":"reader","password":"short"}),
        400,
    )
    .await;
    call(&app, "DELETE", "viewers/bad", Value::Null, 422).await;
    call(&app, "DELETE", "tokens/bad", Value::Null, 422).await;
}

#[tokio::test]
async fn settings_upsert_and_audit_filters() {
    let (_, app) = setup().await;
    assert_eq!(
        call(&app, "PUT", "settings/sample", json!({"value":true}), 200).await,
        json!({"key":"sample","value":"True"})
    );
    call(&app, "PUT", "settings/sample", json!({"value":42}), 200).await;
    call(&app, "PUT", "settings/theme", json!({"value":"dark"}), 200).await;
    assert_eq!(
        get(&app, "settings").await,
        json!({"settings":{"sample":"42","theme":"dark"}})
    );
    call(&app, "PUT", "settings/sample", json!({"value":null}), 400).await;
    call(
        &app,
        "PUT",
        &format!("settings/{}", "z".repeat(256)),
        json!({"value":0}),
        400,
    )
    .await;
    let audit = get(
        &app,
        "audit?username=operator&action=setting_updated&limit=1&offset=1",
    )
    .await;
    assert_eq!(audit["limit"], 1);
    assert_eq!(audit["offset"], 1);
    assert_eq!(audit["logs"].as_array().unwrap().len(), 1);
    assert_eq!(audit["logs"][0]["action"], "setting_updated:sample");
    assert_eq!(audit["logs"][0]["endpoint"], "/api/admin/settings/sample");
    assert_eq!(get(&app, "audit?username=other").await["logs"], json!([]));
    assert_eq!(get(&app, "audit?action=other").await["logs"], json!([]));
    for query in ["limit=0", "limit=501", "offset=-1", "limit=bad"] {
        call(&app, "GET", &format!("audit?{query}"), Value::Null, 422).await;
    }
    let bad_audit = call(&app, "GET", "audit?limit=bad", Value::Null, 422).await;
    assert_eq!(
        bad_audit["detail"][0]["msg"],
        "Input should be a valid integer, unable to parse string as an integer"
    );
    assert_eq!(bad_audit["detail"][0]["input"], "bad");
}

const END: &str = "sessions/end-all";
const COOKIE: &[(&str, &str)] = &[("cookie", "misc=sample; viewer_auth=current")];

#[tokio::test]
async fn end_all_validates_first_and_clears_cookie_even_if_audit_fails() {
    let (pool, app) = setup().await;
    link(&app, "one").await;
    session(&pool, "current", "operator", None).await;
    session(&pool, "other", "reader", None).await;
    session(&pool, "share", "token:one", Some(1)).await;
    for body in ["{", "[]", r#"{"keep_current":"yes"}"#] {
        send(&app, "POST", END, body, COOKIE, 400).await;
    }
    send(
        &app,
        "POST",
        &format!("{END}?keep_current=maybe"),
        "",
        COOKIE,
        422,
    )
    .await;
    assert_eq!(sessions(&pool).await.len(), 3);
    let (headers, response) = send(
        &app,
        "POST",
        &format!("{END}?keep_current=true"),
        "not JSON",
        COOKIE,
        200,
    )
    .await;
    assert_eq!(
        response,
        json!({"success":true,"ended":2,"current_session_ended":false})
    );
    assert!(!headers.contains_key("set-cookie"));
    assert_eq!(sessions(&pool).await, stored(&["current"]));
    assert_eq!(owners(&pool).await, ["operator"]);
    assert_eq!(
        get(&app, "audit").await["logs"][0]["action"],
        "sessions_ended_all:kept_current"
    );
    sqlx::query("DROP TABLE viewer_audit_log")
        .execute(&pool)
        .await
        .unwrap();
    let (headers, response) = send(&app, "POST", END, "", COOKIE, 200).await;
    assert_eq!(
        response,
        json!({"success":true,"ended":1,"current_session_ended":true})
    );
    assert_eq!(headers["clear-site-data"], "\"cache\"");
    assert!(
        headers["set-cookie"]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );
    assert!(sessions(&pool).await.is_empty());
    assert!(owners(&pool).await.is_empty());
}

#[tokio::test]
async fn end_all_reads_the_session_cookie_like_the_access_layer() {
    // Quoted values and the last duplicate win, as in the authentication layer.
    for cookie in [
        r#"viewer_auth="current""#,
        "viewer_auth=bogus; viewer_auth=current",
    ] {
        let (pool, app) = setup().await;
        session(&pool, "current", "operator", None).await;
        session(&pool, "bogus", "operator", None).await;
        let headers = [("cookie", cookie)];
        let (set, response) =
            send(&app, "POST", END, r#"{"keep_current":true}"#, &headers, 200).await;
        assert_eq!(
            response,
            json!({"success":true,"ended":1,"current_session_ended":false}),
            "{cookie}"
        );
        assert!(!set.contains_key("set-cookie"));
        assert_eq!(sessions(&pool).await, stored(&["current"]), "{cookie}");
        let (set, response) = send(&app, "POST", END, "", &headers, 200).await;
        assert_eq!(
            response,
            json!({"success":true,"ended":1,"current_session_ended":true}),
            "{cookie}"
        );
        assert_eq!(set["clear-site-data"], "\"cache\"");
        assert!(set["set-cookie"].to_str().unwrap().contains("Max-Age=0"));
    }
}

#[tokio::test]
async fn a_token_and_its_audit_row_commit_together() {
    let (pool, app) = setup().await;
    sqlx::query(
        "CREATE TRIGGER refuse_audit BEFORE INSERT ON viewer_audit_log
        BEGIN SELECT RAISE(ABORT, 'fixture driver detail'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let body = json!({"label":"x","allowed_chat_refs":["a"]});
    let failed = call(&app, "POST", "tokens", body.clone(), 500).await;
    assert_eq!(failed, json!({"detail":"Internal server error"}));
    let count = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM viewer_tokens")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert_eq!(count().await, 0);
    sqlx::query("DROP TRIGGER refuse_audit")
        .execute(&pool)
        .await
        .unwrap();
    let created = call(&app, "POST", "tokens", body, 200).await;
    assert_eq!(count().await, 1);
    assert_eq!(
        get(&app, "audit").await["logs"][0]["action"],
        format!("token_created:{}", created["id"])
    );
}

#[tokio::test]
async fn revoking_a_share_link_removes_every_channel_with_its_name() {
    let (pool, app) = setup().await;
    for label in ["shared", "shared", "shared", "other"] {
        call(
            &app,
            "POST",
            "tokens",
            json!({"label":label,"allowed_chat_refs":["a"]}),
            200,
        )
        .await;
    }
    let channel = |n: u8, name: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO push_subscriptions (endpoint, username, p256dh, auth)
                VALUES ($1, $2, 'fixture', 'fixture')",
            )
            .bind(format!("https://push.invalid/{n}"))
            .bind(name)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    channel(1, "token:shared").await;
    channel(2, "token:shared").await;
    channel(3, "token:other").await;
    // A channel records only its owner name, so revoking link 1, which has
    // no session, removes the channels of links 2 and 3 with the same label.
    call(&app, "PUT", "tokens/1", json!({"is_revoked":true}), 200).await;
    assert_eq!(owners(&pool).await, ["token:other"]);
    channel(4, "token:shared").await;
    session(&pool, "second", "token:shared", Some(2)).await;
    call(&app, "DELETE", "tokens/2", Value::Null, 200).await;
    assert_eq!(owners(&pool).await, ["token:other"]);
    assert!(sessions(&pool).await.is_empty());
}

#[tokio::test]
async fn renaming_a_share_link_turns_off_its_push_until_it_subscribes_again() {
    let (pool, app) = setup().await;
    let db = Database::Sqlite(pool.clone());
    let now = chrono::NaiveDate::from_ymd_opt(2030, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    call(
        &app,
        "POST",
        "tokens",
        json!({"label":"x","allowed_chat_refs":["a"]}),
        200,
    )
    .await;
    let channel = |n: u8, name: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO push_subscriptions (endpoint, username, p256dh, auth)
                VALUES ($1, $2, 'fixture', 'fixture')",
            )
            .bind(format!("https://push.invalid/{n}"))
            .bind(name)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    channel(1, "token:x").await;
    // Saving the same label keeps the name, so the channel stays.
    call(&app, "PUT", "tokens/1", json!({"label":" x "}), 200).await;
    assert_eq!(owners(&pool).await, ["token:x"]);
    // A rename whose channel cleanup fails is not made.
    sqlx::raw_sql(
        "CREATE TRIGGER refuse_purge BEFORE DELETE ON push_subscriptions
        BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    call(&app, "PUT", "tokens/1", json!({"label":"y"}), 500).await;
    assert_eq!(
        db.push_owner("token:x", &Default::default(), now)
            .await
            .unwrap(),
        PushOwner::Owner(Claimant::Share(1))
    );
    assert_eq!(owners(&pool).await, ["token:x"]);
    sqlx::query("DROP TRIGGER refuse_purge")
        .execute(&pool)
        .await
        .unwrap();
    // Renaming link 1 from x to y removes every channel under the old name.
    call(&app, "PUT", "tokens/1", json!({"label":"y"}), 200).await;
    assert!(owners(&pool).await.is_empty());
    // Link 2 takes the old label and receives none of link 1's channels,
    // and link 1 is the one live owner of its new name.
    call(
        &app,
        "POST",
        "tokens",
        json!({"label":"x","allowed_chat_refs":["a"]}),
        200,
    )
    .await;
    assert_eq!(
        db.push_owner("token:x", &Default::default(), now)
            .await
            .unwrap(),
        PushOwner::Owner(Claimant::Share(2))
    );
    assert_eq!(
        db.push_owner("token:y", &Default::default(), now)
            .await
            .unwrap(),
        PushOwner::Owner(Claimant::Share(1))
    );
    channel(2, "token:y").await;
    assert_eq!(owners(&pool).await, ["token:y"]);
    // Clearing the label moves the link to token:token:1, the same rule.
    call(&app, "PUT", "tokens/1", json!({"label":""}), 200).await;
    assert!(owners(&pool).await.is_empty());
}

#[tokio::test]
async fn account_changes_and_their_push_cleanup_commit_together() {
    let (pool, app) = setup().await;
    sqlx::raw_sql(
        "INSERT INTO viewer_accounts (username, password_hash, salt)
        VALUES ('reader', 'fixture', 'fixture');
        CREATE TRIGGER refuse_purge BEFORE DELETE ON push_subscriptions
        BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    session(&pool, "current", "reader", None).await;
    let hash = || async {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT password_hash FROM viewer_accounts WHERE username = 'reader'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap()
    };
    let reset = json!({"password":"fixture-password-0001"});
    call(&app, "PUT", "viewers/1", reset.clone(), 500).await;
    call(&app, "DELETE", "viewers/1", Value::Null, 500).await;
    // Neither change committed without its push cleanup.
    assert_eq!(hash().await, Some(Some("fixture".into())));
    assert_eq!(sessions(&pool).await, stored(&["current"]));
    assert_eq!(owners(&pool).await, ["reader"]);
    sqlx::query("DROP TRIGGER refuse_purge")
        .execute(&pool)
        .await
        .unwrap();
    call(&app, "PUT", "viewers/1", reset, 200).await;
    assert_ne!(hash().await, Some(Some("fixture".into())));
    assert!(sessions(&pool).await.is_empty());
    assert!(owners(&pool).await.is_empty());
    session(&pool, "next", "reader", None).await;
    call(&app, "DELETE", "viewers/1", Value::Null, 200).await;
    assert_eq!(hash().await, None);
    assert!(owners(&pool).await.is_empty());
}

#[tokio::test]
async fn proxy_cannot_keep_another_users_session() {
    let (pool, app) = setup().await;
    session(&pool, "current", "reader", None).await;
    let (headers, response) =
        send(&app, "POST", END, r#"{"keep_current":true}"#, COOKIE, 200).await;
    assert_eq!(
        response,
        json!({"success":true,"ended":1,"current_session_ended":false})
    );
    assert!(!headers.contains_key("set-cookie"));
    assert!(sessions(&pool).await.is_empty());
    assert_eq!(
        get(&app, "audit").await["logs"][0]["action"],
        "sessions_ended_all"
    );
}

struct Cache;
impl LiveSessions for Cache {
    fn matching(&self, target: Revocation<'_>) -> Vec<(String, String)> {
        self.revoke(target)
    }

    fn revoke(&self, target: Revocation<'_>) -> Vec<(String, String)> {
        assert!(matches!(
            target,
            Revocation::All {
                keep: Some(("current", "operator"))
            }
        ));
        vec![
            ("duplicate".into(), "reader".into()),
            ("memory".into(), "operator".into()),
        ]
    }
}

// Cache-only sessions, removed only by `revoke`.
struct Memory(std::sync::Mutex<Vec<(String, String)>>);
impl LiveSessions for Memory {
    fn matching(&self, _: Revocation<'_>) -> Vec<(String, String)> {
        self.0.lock().unwrap().clone()
    }

    fn revoke(&self, _: Revocation<'_>) -> Vec<(String, String)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[tokio::test]
async fn a_failed_push_cleanup_keeps_cached_sessions_for_the_retry() {
    let (pool, app) = setup().await;
    let memory = Arc::new(Memory(std::sync::Mutex::new(vec![(
        "memory".into(),
        "reader".into(),
    )])));
    let cache: Arc<dyn LiveSessions> = memory.clone();
    let app = app.layer(Extension(cache));
    sqlx::raw_sql(
        "INSERT INTO push_subscriptions (endpoint, username, p256dh, auth)
        VALUES ('https://push.invalid/reader', 'reader', 'fixture', 'fixture');
        CREATE TRIGGER refuse_purge BEFORE DELETE ON push_subscriptions
        BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    send(&app, "POST", END, "", &[], 500).await;
    // The cached session and its channel both survive the failed cleanup.
    assert_eq!(memory.0.lock().unwrap().len(), 1);
    assert_eq!(owners(&pool).await, ["reader"]);
    sqlx::query("DROP TRIGGER refuse_purge")
        .execute(&pool)
        .await
        .unwrap();
    let response = send(&app, "POST", END, "", &[], 200).await.1;
    assert_eq!(response["ended"], 1);
    assert!(memory.0.lock().unwrap().is_empty());
    assert!(owners(&pool).await.is_empty());
}

#[tokio::test]
async fn cached_and_persistent_sessions_are_counted_once_per_key() {
    let (pool, app) = setup().await;
    let cache: Arc<dyn LiveSessions> = Arc::new(Cache);
    let app = app.layer(Extension(cache));
    session(&pool, "current", "operator", None).await;
    session(&pool, "duplicate", "reader", None).await;
    let response = send(&app, "POST", END, r#"{"keep_current":true}"#, COOKIE, 200)
        .await
        .1;
    assert_eq!(
        response,
        json!({"success":true,"ended":2,"current_session_ended":false})
    );
    assert_eq!(sessions(&pool).await, stored(&["current"]));
    assert!(owners(&pool).await.is_empty());
}

#[tokio::test]
async fn picker_reads_archives_before_account_deletion_tracking() {
    let (pool, app) = setup().await;
    sqlx::raw_sql(
        "ALTER TABLE chats DROP COLUMN account_deleted_at;
        INSERT INTO chats (account_id, id, ref, type, phone, last_synced_message_id)
        VALUES (2, 99, 'fixture', 'private', 'not-for-picker', 0);",
    )
    .execute(&pool)
    .await
    .unwrap();
    let row = &get(&app, "chats").await["chats"][0];
    assert_eq!(row.get("account_deleted_at"), Some(&Value::Null));
    assert!(row.get("phone").is_none());
}

#[tokio::test]
async fn failed_revocation_rolls_back_access_changes_without_exposing_driver_errors() {
    let (pool, app) = setup().await;
    sqlx::raw_sql(
        "INSERT INTO viewer_accounts (username, password_hash, salt)
        VALUES ('reader', 'fixture', 'fixture');
        CREATE TRIGGER refuse_delete BEFORE DELETE ON viewer_sessions
        BEGIN SELECT RAISE(ABORT, 'fixture driver detail'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    session(&pool, "current", "reader", None).await;
    let result = call(&app, "PUT", "viewers/1", json!({"is_active":false}), 500).await;
    assert_eq!(result, json!({"detail":"Internal server error"}));
    assert_eq!(get(&app, "viewers").await["viewers"][0]["is_active"], 1);
    assert_eq!(sessions(&pool).await, stored(&["current"]));
    assert_eq!(owners(&pool).await, ["reader"]);
    assert!(
        get(&app, "audit").await["logs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

const REFUSE_PURGE: &str = "CREATE TRIGGER refuse_purge BEFORE DELETE ON push_subscriptions
    BEGIN SELECT RAISE(ABORT, 'fixture'); END;";

async fn link(app: &Router, label: &str) {
    call(
        app,
        "POST",
        "tokens",
        json!({"label":label,"allowed_chat_refs":["a"]}),
        200,
    )
    .await;
}

async fn run(pool: &SqlitePool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

// After a rename, revoking or deleting the link purges its current name
// atomically (so a failed purge leaves everything for the retry), and never
// touches channels under its old name, which another principal may own now.
#[tokio::test]
async fn revoking_or_deleting_a_renamed_link_purges_only_its_current_name() {
    for (method, body) in [("PUT", json!({"is_revoked":true})), ("DELETE", Value::Null)] {
        let (pool, app) = setup().await;
        link(&app, "old").await;
        session(&pool, "redeemed", "token:old", Some(1)).await;
        call(&app, "PUT", "tokens/1", json!({"label":"new"}), 200).await;
        assert!(owners(&pool).await.is_empty());
        // A new link reuses the old label and subscribes, while token 1
        // subscribes under its current name.
        link(&app, "old").await;
        channel(&pool, Some("token:old")).await;
        channel(&pool, Some("token:new")).await;
        run(&pool, REFUSE_PURGE).await;
        call(&app, method, "tokens/1", body.clone(), 500).await;
        assert_eq!(sessions(&pool).await, stored(&["redeemed"]));
        assert_eq!(owners(&pool).await, ["token:new", "token:old"]);
        run(&pool, "DROP TRIGGER refuse_purge").await;
        call(&app, method, "tokens/1", body, 200).await;
        assert!(sessions(&pool).await.is_empty(), "{method}");
        assert_eq!(owners(&pool).await, ["token:old"], "{method}");
    }
}

// Two links share a label, so neither owns its name. Renaming one leaves the
// other the only owner, and none of the renamed link's channels go with it.
#[tokio::test]
async fn renaming_one_of_two_links_with_a_label_hands_over_no_channels() {
    let (pool, app) = setup().await;
    let db = Database::Sqlite(pool.clone());
    let now = ta_clock::now().naive_utc();
    link(&app, "shared").await;
    link(&app, "shared").await;
    assert_eq!(
        db.push_owner("token:shared", &Default::default(), now)
            .await
            .unwrap(),
        PushOwner::Collision(ta_db::Collision::SharedLabel)
    );
    session(&pool, "first", "token:shared", Some(1)).await;
    assert_eq!(owners(&pool).await, ["token:shared"]);
    call(&app, "PUT", "tokens/1", json!({"label":"renamed"}), 200).await;
    assert_eq!(
        db.push_owner("token:shared", &Default::default(), now)
            .await
            .unwrap(),
        PushOwner::Owner(Claimant::Share(2))
    );
    assert!(owners(&pool).await.is_empty());
}

// A committed account change always ends the cached sessions, even when a
// later database step of the same request fails: only memory is touched
// after the commit, and the cache goes first.
#[tokio::test]
async fn a_committed_account_delete_ends_cached_sessions_when_the_audit_fails() {
    let (pool, app) = setup().await;
    let memory = Arc::new(Memory(std::sync::Mutex::new(vec![(
        "memory".into(),
        "reader".into(),
    )])));
    let cache: Arc<dyn LiveSessions> = memory.clone();
    let app = app.layer(Extension(cache));
    run(
        &pool,
        "INSERT INTO viewer_accounts (username, password_hash, salt)
        VALUES ('reader', 'fixture', 'fixture');
        INSERT INTO push_subscriptions (endpoint, username, p256dh, auth)
        VALUES ('https://push.invalid/reader', 'reader', 'fixture', 'fixture');
        CREATE TRIGGER refuse_audit BEFORE INSERT ON viewer_audit_log
        BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
    )
    .await;
    call(&app, "DELETE", "viewers/1", Value::Null, 500).await;
    let accounts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM viewer_accounts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(accounts, 0);
    assert!(owners(&pool).await.is_empty());
    assert!(memory.0.lock().unwrap().is_empty());
}

async fn channel(pool: &SqlitePool, name: Option<&str>) {
    sqlx::query(
        "INSERT INTO push_subscriptions (endpoint, username, p256dh, auth)
        VALUES ($1, $2, 'fixture', 'fixture')",
    )
    .bind(format!(
        "https://push.invalid/left/{}",
        name.unwrap_or("null")
    ))
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
}

// A configured principal removed at a restart leaves its channels under its
// name. Whatever claims that name next, a viewer account, a new link or a
// link renamed onto it, removes them in the same transaction, so a channel
// only ever reaches the principal that registered it after taking the name.
#[tokio::test]
async fn claiming_a_name_drops_the_channels_left_under_it() {
    let (pool, app) = setup().await;
    for name in ["ops", "token:fresh", "token:moved", "taken"] {
        channel(&pool, Some(name)).await;
    }
    run(
        &pool,
        "INSERT INTO viewer_accounts (username, password_hash, salt)
        VALUES ('taken', 'fixture', 'fixture')",
    )
    .await;
    let viewer = |name: &str| json!({"username":name,"password":"fixture-password-0001"});
    // A refused claim changes nothing.
    call(&app, "POST", "viewers", viewer("taken"), 409).await;
    // The claim and the purge commit together.
    run(&pool, REFUSE_PURGE).await;
    call(&app, "POST", "viewers", viewer("ops"), 500).await;
    run(&pool, "DROP TRIGGER refuse_purge").await;
    let accounts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM viewer_accounts WHERE username = 'ops'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(accounts, 0);
    assert_eq!(
        owners(&pool).await,
        ["ops", "taken", "token:fresh", "token:moved"]
    );
    call(&app, "POST", "viewers", viewer("ops"), 200).await;
    link(&app, "fresh").await;
    link(&app, "old").await;
    call(&app, "PUT", "tokens/2", json!({"label":"moved"}), 200).await;
    assert_eq!(owners(&pool).await, ["taken"]);
}

// Ends the sessions it was asked about, and one more that logged in after
// end-all read the cache.
struct Late;
impl LiveSessions for Late {
    fn matching(&self, _: Revocation<'_>) -> Vec<(String, String)> {
        vec![("early".into(), "reader".into())]
    }

    fn revoke(&self, _: Revocation<'_>) -> Vec<(String, String)> {
        vec![
            ("early".into(), "reader".into()),
            ("late".into(), "latecomer".into()),
        ]
    }
}

// End-all removes the channels of every session it ends: one cached after
// its snapshot too, and the channels 9.x stored without a name, which belong
// to the configured master, whose sessions end as well.
#[tokio::test]
async fn end_all_removes_the_channels_of_every_session_it_ends() {
    let (pool, app) = setup().await;
    let cache: Arc<dyn LiveSessions> = Arc::new(Late);
    let app = app.layer(Extension(cache));
    for name in [
        Some("reader"),
        Some("latecomer"),
        Some(""),
        None,
        Some("other"),
    ] {
        channel(&pool, name).await;
    }
    let (_, response) = send(&app, "POST", END, "", &[], 200).await;
    assert_eq!(response["ended"], 2);
    let left: Vec<Option<String>> =
        sqlx::query_scalar("SELECT username FROM push_subscriptions ORDER BY endpoint")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(left, [Some("other".to_owned())]);
}

// End-all with keep_current=true preserves the kept master's legacy unnamed
// 9.x channels (username NULL or empty string).
#[tokio::test]
async fn end_all_keep_current_preserves_legacy_unnamed_channels() {
    let (pool, app) = setup().await;
    session(&pool, "kept-master", "operator", None).await;
    session(&pool, "ended-viewer", "reader", None).await;
    for name in [Some(""), None] {
        channel(&pool, name).await;
    }
    let (_, response) = send(
        &app,
        "POST",
        &format!("{END}?keep_current=true"),
        "",
        &[("cookie", "viewer_auth=kept-master")],
        200,
    )
    .await;
    assert_eq!(response["ended"], 1);
    assert_eq!(response["current_session_ended"], false);
    let left: Vec<Option<String>> =
        sqlx::query_scalar("SELECT username FROM push_subscriptions ORDER BY username NULLS FIRST")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        left,
        [None, Some(String::new()), Some("operator".to_owned())]
    );
}

// End-all must never purge push channels under a stale pre-rename share-link
// username: after a share link is renamed and another principal takes the old
// name, end-all purges the renamed link's current name and keeps the new
// owner's channel (even when the stale session is also in LiveSessions).
#[tokio::test]
async fn end_all_does_not_purge_stale_renamed_share_name() {
    let (pool, app) = setup().await;
    let memory = Arc::new(Memory(std::sync::Mutex::new(vec![(
        "s1".into(),
        "token:old".into(),
    )])));
    let cache: Arc<dyn LiveSessions> = memory;
    let app = app.layer(Extension(cache));

    link(&app, "old").await;
    session(&pool, "s1", "token:old", Some(1)).await;
    call(&app, "PUT", "tokens/1", json!({"label": "new"}), 200).await;
    assert!(owners(&pool).await.is_empty());

    // Another principal takes the old name and subscribes, while token 1
    // subscribes under its current name.
    link(&app, "old").await;
    channel(&pool, Some("token:old")).await;
    channel(&pool, Some("token:new")).await;

    let (_, response) = send(&app, "POST", END, "", &[], 200).await;
    assert_eq!(response["ended"], 1);
    assert_eq!(owners(&pool).await, ["token:old"]);
}

// End-all through the session cache. The cache keeps each session under its
// cookie, while viewer_sessions stores the hashed id. A session in both is
// one session: it is counted once, leaves the cache, so its cookie no longer
// signs in there, and its owner's channel goes. A session only in the cache
// is ended too.
#[tokio::test]
async fn end_all_through_the_cache_counts_each_session_once() {
    let (pool, app) = setup().await;
    let memory = Arc::new(Memory(std::sync::Mutex::new(vec![
        ("both".into(), "reader".into()),
        ("cache-only".into(), "visitor".into()),
    ])));
    let cache: Arc<dyn LiveSessions> = memory.clone();
    let app = app.layer(Extension(cache));
    session(&pool, "both", "reader", None).await;
    for name in ["reader", "visitor", "other"] {
        channel(&pool, Some(name)).await;
    }
    let (_, response) = send(&app, "POST", END, "", &[], 200).await;
    assert_eq!(
        response,
        json!({"success":true,"ended":2,"current_session_ended":false})
    );
    assert!(memory.0.lock().unwrap().is_empty());
    assert!(sessions(&pool).await.is_empty());
    assert_eq!(owners(&pool).await, ["other"]);
}

// Creating an inactive viewer claims nothing in push_owner, so existing
// channels owned by another principal under that name must survive.
#[tokio::test]
async fn creating_an_inactive_viewer_does_not_purge_existing_channels() {
    let (pool, app) = setup().await;
    link(&app, "shared").await;
    channel(&pool, Some("token:shared")).await;
    call(
        &app,
        "POST",
        "viewers",
        json!({
            "username": "token:shared",
            "password": "fixture-password-0001",
            "is_active": false,
        }),
        200,
    )
    .await;
    assert_eq!(owners(&pool).await, ["token:shared"]);
}

// On PostgreSQL READ COMMITTED, tokens::update and tokens::delete must lock
// the viewer_tokens row when reading `before` (SELECT ... FOR UPDATE), so a
// concurrent rename to a middle name cannot leave a channel under that middle
// name unpurged.
#[tokio::test]
#[ignore = "requires an empty admin_test database on a private PostgreSQL socket"]
async fn postgres_token_update_and_delete_lock_row_against_concurrent_rename() {
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
    use std::time::Duration;

    let socket = std::env::var("TA_ADMIN_TEST_SOCKET").unwrap();
    let options = PgConnectOptions::new()
        .socket(socket)
        .port(5432)
        .username("fixture")
        .database("admin_test")
        .ssl_mode(PgSslMode::Disable);
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await
        .unwrap();
    let db = Database::Postgres(pool.clone());

    for (method, body) in [("PUT", json!({"label": "b"})), ("DELETE", Value::Null)] {
        sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
            .execute(&pool)
            .await
            .unwrap();
        db.migrate().await.unwrap();
        let app = router(db.clone()).layer(Extension(master()));
        let created = call(
            &app,
            "POST",
            "tokens",
            json!({"label": "a", "allowed_chat_refs": ["one"]}),
            200,
        )
        .await;
        let id = created["id"].as_i64().unwrap();

        // Hold a row lock on viewer_tokens(id) before starting the concurrent
        // update/delete. Without FOR UPDATE on share_link_name, the racing
        // handler reads `before = "token:a"` and then blocks on UPDATE/DELETE.
        let mut holder = pool.begin().await.unwrap();
        sqlx::query_scalar::<_, i32>("SELECT id FROM viewer_tokens WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *holder)
            .await
            .unwrap();

        let racing_app = app.clone();
        let path = format!("tokens/{id}");
        let racing = tokio::spawn(async move { call(&racing_app, method, &path, body, 200).await });

        // Wait until the racing handler is blocked on our row lock.
        let mut blocked = false;
        for _ in 0..100 {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_locks WHERE locktype = 'transactionid' AND NOT granted",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting > 0 {
                blocked = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            blocked,
            "{method}: racing handler never blocked on row lock"
        );

        // Rename the link to middle name "m" and register a channel under
        // "token:m" before committing.
        sqlx::query("UPDATE viewer_tokens SET label = 'm' WHERE id = $1")
            .bind(id)
            .execute(&mut *holder)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO push_subscriptions (endpoint, username, p256dh, auth)
             VALUES ('https://push.invalid/middle', 'token:m', 'fixture', 'fixture')",
        )
        .execute(&mut *holder)
        .await
        .unwrap();
        holder.commit().await.unwrap();

        racing.await.unwrap();
        let left: Vec<Option<String>> =
            sqlx::query_scalar("SELECT username FROM push_subscriptions")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            left.is_empty(),
            "{method}: middle-name channel survived concurrent rename: {left:?}"
        );
    }
    db.close().await;
}

// On PostgreSQL, a share login that commits between end-all's scan of the
// links and its DELETE leaves a session whose link end-all never locked.
// Locking that link after deleting its session reverses the order token
// deletes use (link, then sessions), and the two deadlock. End-all must
// start again instead, so both requests succeed.
#[tokio::test]
#[ignore = "requires an empty admin_test database on a private PostgreSQL socket"]
async fn postgres_end_all_and_token_delete_never_deadlock_over_a_late_login() {
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
    use std::time::Duration;

    let socket = std::env::var("TA_ADMIN_TEST_SOCKET").unwrap();
    let options = PgConnectOptions::new()
        .socket(socket)
        .port(5432)
        .username("fixture")
        .database("admin_test")
        .ssl_mode(PgSslMode::Disable);
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await
        .unwrap();
    sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .execute(&pool)
        .await
        .unwrap();
    let db = Database::Postgres(pool.clone());
    db.migrate().await.unwrap();
    let app = router(db.clone()).layer(Extension(master()));
    let mut links = Vec::new();
    for label in ["one", "two"] {
        let created = call(
            &app,
            "POST",
            "tokens",
            json!({"label": label, "allowed_chat_refs": ["one"]}),
            200,
        )
        .await;
        links.push(created["id"].as_i64().unwrap() as i32);
    }
    let insert = |key: &'static str, name: &'static str, link: i32| {
        sqlx::query(
            "INSERT INTO viewer_sessions (token, username, role, source_token_id, created_at, last_accessed)
             VALUES ($1, $2, 'token', $3, 1, 1)",
        )
        .bind(ta_scope::viewer_session_id(key))
        .bind(name)
        .bind(link)
    };
    insert("first", "token:one", links[0])
        .execute(&pool)
        .await
        .unwrap();
    // Wait until at least `n` lock requests are waiting.
    let waiters = |n: i64, what: &'static str| {
        let pool = pool.clone();
        async move {
            for _ in 0..500 {
                let waiting: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM pg_locks WHERE NOT granted")
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                if waiting >= n {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("{what} never waited");
        }
    };
    let status = |app: Router, method: &'static str, path: String, body: &'static str| async move {
        let res = app
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(format!("/api/admin/{path}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let code = res.status().as_u16();
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (code, String::from_utf8_lossy(&bytes).into_owned())
    };

    // Stop end-all after its scan, while it locks the first link.
    let mut first = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM viewer_tokens WHERE id = $1 FOR UPDATE")
        .bind(links[0])
        .execute(&mut *first)
        .await
        .unwrap();
    let ender = tokio::spawn(status(app.clone(), "POST", "sessions/end-all".into(), "{}"));
    waiters(1, "end-all on the first link").await;
    // A login on the second link commits after the scan. Hold its row, so
    // end-all's DELETE queues on it before the token delete does.
    insert("late", "token:two", links[1])
        .execute(&pool)
        .await
        .unwrap();
    let mut late = pool.begin().await.unwrap();
    sqlx::query("SELECT token FROM viewer_sessions WHERE token = $1 FOR UPDATE")
        .bind(ta_scope::viewer_session_id("late"))
        .execute(&mut *late)
        .await
        .unwrap();
    first.commit().await.unwrap();
    waiters(1, "end-all's DELETE on the late session").await;
    let deleter = tokio::spawn(status(
        app.clone(),
        "DELETE",
        format!("tokens/{}", links[1]),
        "",
    ));
    waiters(2, "the token delete on the late session").await;
    late.commit().await.unwrap();

    let (ended, ended_body) = ender.await.unwrap();
    let (deleted, deleted_body) = deleter.await.unwrap();
    assert_eq!(
        (ended, deleted),
        (200, 200),
        "end-all: {ended_body}; token delete: {deleted_body}"
    );
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM viewer_sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        .execute(&pool)
        .await
        .unwrap();
    db.close().await;
}

#[tokio::test]
async fn audit_log_query_validation_matches_9x_table() {
    let (_pool, app) = setup().await;
    type Case<'a> = (&'a str, u16, usize, Option<&'a str>, Option<&'a str>);
    let cases: &[Case<'_>] = &[
        ("limit=2.0", 200, 0, None, None),
        ("offset=0.0", 200, 0, None, None),
        (
            "limit=99999999999999999999",
            422,
            1,
            Some("less_than_equal"),
            Some("le"),
        ),
        (
            "offset=-99999999999999999999",
            422,
            1,
            Some("greater_than_equal"),
            Some("ge"),
        ),
        (
            "limit=501&offset=-1",
            422,
            2,
            Some("less_than_equal"),
            Some("le"),
        ),
        ("limit=no&offset=no", 422, 2, Some("int_parsing"), None),
        (
            "limit=0&offset=-1",
            422,
            2,
            Some("greater_than_equal"),
            Some("ge"),
        ),
        ("limit=500&offset=0", 200, 0, None, None),
    ];
    for &(qs, want_status, want_len, want_type, want_ctx) in cases {
        let (_, body) = send(&app, "GET", &format!("audit?{qs}"), "", &[], want_status).await;
        if want_status == 422 {
            let detail = body["detail"].as_array().expect("422 detail array");
            assert_eq!(detail.len(), want_len, "qs={qs} detail={detail:?}");
            if let Some(t) = want_type {
                assert_eq!(detail[0]["type"], t, "qs={qs} detail={detail:?}");
            }
            if let Some(k) = want_ctx {
                assert!(
                    detail[0]["ctx"].get(k).is_some(),
                    "qs={qs} detail={detail:?}"
                );
            }
            if want_len == 2 {
                assert_eq!(detail[0]["loc"], json!(["query", "limit"]));
                assert_eq!(detail[1]["loc"], json!(["query", "offset"]));
            }
        }
    }
}
