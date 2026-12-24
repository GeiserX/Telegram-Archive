//! In-process provider. All discovery, JWKS and token traffic terminates here.
use super::*;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD as B64},
};
use openidconnect::{HttpResponse, http, url::Url};
use ring::{
    digest,
    signature::{Ed25519KeyPair, KeyPair},
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const START: &str = "/api/oidc/login";
const ISSUER: &str = "https://issuer.example/tenant";
const REDIRECT: &str = "https://viewer.example/archive/api/oidc/callback";

fn settings(overrides: &[(&str, &str)]) -> Config {
    Config::from_vars(|k| {
        overrides
            .iter()
            .find(|(key, _)| *key == k)
            .map(|(_, v)| *v)
            .unwrap_or(match k {
                "VIEWER_USERNAME" => "Operator",
                "VIEWER_PASSWORD" => "fixture-operator-token-0000",
                "AUTH_PROXY_ADMIN_USERS" => "ProxyAdmin",
                "AUTH_SESSION_DAYS" => "2",
                "SECURE_COOKIES" => "true",
                "OIDC_ISSUER" => " https://issuer.example/tenant/ ",
                "OIDC_CLIENT_ID" => "viewer",
                "OIDC_CLIENT_SECRET" => "synthetic",
                "OIDC_REDIRECT_URI" => REDIRECT,
                "OIDC_ADMIN_USERS" => " ADMIN , ",
                "OIDC_USER_MAP" => "broken, Boss=operator ,delegate=wrong,DELEGATE=reader",
                _ => "",
            })
            .to_owned()
    })
    .unwrap()
}

/// Sends one request with the production client, HTTPS apart, and returns
/// every User-Agent value a local receiver reads.
async fn agents(client: reqwest::ClientBuilder) -> Vec<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}/", server.local_addr().unwrap().port());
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
    let client = client.https_only(false).no_proxy().build().unwrap();
    let (head, sent) = tokio::join!(receive, client.get(url).send());
    assert_eq!(sent.unwrap().status(), 204);
    head.lines()
        .filter_map(|l| l.split_once(": "))
        .filter(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
        .map(|(_, value)| value.to_owned())
        .collect()
}

#[tokio::test]
async fn a_provider_request_names_the_program_once() {
    let client = crate::oidc::provider::client(None).unwrap();
    assert_eq!(agents(client).await, [ta_http::USER_AGENT]);
}

fn document() -> Value {
    json!({
        "issuer": ISSUER, "authorization_endpoint": "https://issuer.example/auth?ui=1",
        "jwks_uri":"https://issuer.example/keys", "token_endpoint":"https://issuer.example/token",
        "end_session_endpoint":"https://issuer.example/end?ui=1",
        "response_types_supported":["code"], "subject_types_supported":["public"],
        "id_token_signing_alg_values_supported":["EdDSA"]
    })
}

fn response(value: Value) -> HttpResponse {
    http::Response::builder()
        .header("content-type", "application/json")
        .body(serde_json::to_vec(&value).unwrap())
        .unwrap()
}

#[derive(Default)]
struct Provider {
    discovery: AtomicUsize,
    exchanges: AtomicUsize,
    keys: AtomicUsize,
    // The provider signs with a second key, under another key ID.
    rotated: AtomicBool,
    // The key address answers with an error document and status 200.
    broken: AtomicBool,
    // Token headers carry no key ID.
    anonymous: AtomicBool,
    authorization: Mutex<HashMap<String, String>>,
    overrides: Mutex<Value>,
}

fn mock(db: &Database, mut cfg: Config, post: bool) -> (Router, Arc<Provider>) {
    let provider = Arc::new(Provider::default());
    let p = provider.clone();
    let signer = |p: &Provider| {
        let (seed, kid) = if p.rotated.load(Ordering::Relaxed) {
            ([9; 32], "next")
        } else {
            ([7; 32], "test")
        };
        (Ed25519KeyPair::from_seed_unchecked(&seed).unwrap(), kid)
    };
    cfg.oidc.as_mut().unwrap().mock(move |req| {
        assert_eq!(req.uri().host(), Some("issuer.example"));
        match req.uri().path() {
            "/tenant/.well-known/openid-configuration" => {
                p.discovery.fetch_add(1, Ordering::Relaxed);
                let mut metadata = document();
                if post {
                    metadata["token_endpoint_auth_methods_supported"] =
                        json!(["client_secret_post"]);
                }
                response(metadata)
            }
            "/keys" => {
                p.keys.fetch_add(1, Ordering::Relaxed);
                if p.broken.load(Ordering::Relaxed) {
                    return response(json!({"error":"unavailable"}));
                }
                let (key, kid) = signer(&p);
                response(json!({"keys":[{
                    "kty":"OKP","crv":"Ed25519","x":B64.encode(key.public_key().as_ref()),
                    "alg":"EdDSA","kid":kid,"use":"sig"
                }]}))
            }
            "/token" => {
                p.exchanges.fetch_add(1, Ordering::Relaxed);
                let params: HashMap<_, _> = form_urlencoded::parse(req.body()).collect();
                assert_eq!(params["grant_type"], "authorization_code");
                assert_eq!(params["redirect_uri"], REDIRECT);
                assert_eq!(params["code"], "synthetic");
                if post {
                    assert!(!req.headers().contains_key(header::AUTHORIZATION));
                    assert_eq!(params["client_id"], "viewer");
                    assert_eq!(params["client_secret"], "synthetic");
                } else {
                    assert_eq!(
                        req.headers()[header::AUTHORIZATION],
                        format!("Basic {}", STANDARD.encode("viewer:synthetic"))
                    );
                    assert!(!params.contains_key("client_secret"));
                }
                let auth = p.authorization.lock().unwrap();
                let hash = digest::digest(&digest::SHA256, params["code_verifier"].as_bytes());
                assert_eq!(auth["code_challenge"], B64.encode(hash));
                let now = now() as u64;
                let mut claims = json!({
                    "iss": ISSUER, "sub":"subject", "aud":"viewer", "exp": now+180, "iat": now,
                    "nonce":auth["nonce"], "email":" New@Example.test ", "email_verified":true
                });
                let overrides = p.overrides.lock().unwrap();
                claims
                    .as_object_mut()
                    .unwrap()
                    .extend(overrides.as_object().unwrap().clone());
                if claims["exp"].is_null() {
                    claims.as_object_mut().unwrap().remove("exp");
                }
                let (key, kid) = signer(&p);
                let header = if p.anonymous.load(Ordering::Relaxed) {
                    json!({"alg":"EdDSA"})
                } else {
                    json!({"alg":"EdDSA","kid":kid})
                };
                let body = format!(
                    "{}.{}",
                    B64.encode(serde_json::to_vec(&header).unwrap()),
                    B64.encode(serde_json::to_vec(&claims).unwrap())
                );
                let mut sig = key.sign(body.as_bytes()).as_ref().to_vec();
                if claims["bad_signature"] == true {
                    sig[0] ^= 1;
                }
                response(json!({"access_token":"sample", "token_type":"Bearer",
                    "id_token":format!("{body}.{}", B64.encode(sig))}))
            }
            _ => panic!("unexpected provider endpoint"),
        }
    });
    (app(db, cfg), provider)
}

fn cookies(reply: &Reply) -> Vec<&str> {
    reply
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|h| h.to_str().unwrap())
        .collect()
}

fn failed(reply: &Reply, reason: &str) {
    assert_eq!(
        reply.headers[header::LOCATION],
        format!("/?sso_error={reason}")
    );
    assert_eq!(cookies(reply).len(), 1);
    assert!(cookies(reply)[0].starts_with("oidc_state="));
    assert!(cookies(reply)[0].contains("Max-Age=0; Path=/api/oidc"));
}

async fn start(a: &Router, p: &Provider) -> (String, String) {
    let reply = request(a, START, "", &[], 302).await;
    let location = reply.headers[header::LOCATION].to_str().unwrap();
    let url = Url::parse(location).unwrap();
    assert_eq!(url.path(), "/auth");
    let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(query["ui"], "1");
    assert_eq!(query["client_id"], "viewer");
    assert_eq!(query["redirect_uri"], REDIRECT);
    assert_eq!(query["response_type"], "code");
    assert_eq!(query["code_challenge_method"], "S256");
    assert!(!query["nonce"].is_empty());
    assert!(!query["state"].is_empty());
    let path = format!("/api/oidc/callback?code=synthetic&state={}", query["state"]);
    *p.authorization.lock().unwrap() = query;
    let cookie = cookies(&reply)[0];
    assert!(cookie.starts_with("oidc_state="));
    assert!(cookie.contains("HttpOnly; Max-Age=600; Path=/api/oidc; SameSite=lax; Secure"));
    (path, cookie.split(';').next().unwrap().to_owned())
}

async fn finish(a: &Router, p: &Provider, claims: Value, viewer_only: bool) -> Reply {
    *p.overrides.lock().unwrap() = claims;
    let (path, cookie) = start(a, p).await;
    request(
        a,
        &path,
        "",
        &[
            ("cookie", &cookie),
            ("x-viewer-only", if viewer_only { "true" } else { "false" }),
        ],
        302,
    )
    .await
}

fn session(reply: &Reply) -> String {
    assert_eq!(reply.headers[header::LOCATION], "/");
    let headers = cookies(reply);
    assert_eq!(headers.len(), 3);
    assert!(headers[0].starts_with("viewer_auth="));
    assert!(headers[0].contains("HttpOnly; Max-Age=172800; Path=/; SameSite=lax; Secure"));
    assert_eq!(
        headers[1],
        "oidc_session=1; HttpOnly; Max-Age=172800; Path=/api/logout; SameSite=lax; Secure"
    );
    assert!(headers[2].contains("Max-Age=0; Path=/api/oidc"));
    headers[0].split(';').next().unwrap().to_owned()
}

#[tokio::test]
async fn lifecycle_and_provider_logout() {
    lifecycle(&memory().await).await;
}

// The first single sign-on login creates the account, which claims the name:
// a channel left under it, by a configured principal removed at a restart
// for one, goes with the insert. A later login creates nothing and purges
// nothing.
#[tokio::test]
async fn a_new_sso_account_drops_the_channels_left_under_its_name() {
    let db = memory().await;
    let (a, p) = mock(&db, settings(&[]), false);
    execute!(
        &db,
        "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username)
        VALUES ('https://example.invalid/left','sample','sample','new@example.test')"
    );
    let created = async || {
        let lines = crate::log::capture(async || {
            session(&finish(&a, &p, json!({}), true).await);
        });
        lines.await
    };
    assert_eq!(
        created().await,
        [
            "INFO - Deleted 1 push subscription(s) for a revoked principal",
            "INFO - Auto-created oidc viewer account"
        ]
    );
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM push_subscriptions"), 0);
    execute!(
        &db,
        "INSERT INTO push_subscriptions(endpoint,p256dh,auth,username)
        VALUES ('https://example.invalid/own','sample','sample','new@example.test')"
    );
    assert_eq!(created().await, Vec::<String>::new());
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM push_subscriptions"), 1);
}

pub(super) async fn lifecycle(db: &Database) {
    let (a, p) = mock(db, settings(&[]), false);
    assert_eq!(
        request(&a, CHECK, "", &[], 200).await.body["oidc_enabled"],
        true
    );
    let first = session(&finish(&a, &p, json!({}), true).await);
    let second = session(
        &finish(
            &a,
            &p,
            json!({"aud":["viewer","other"],"azp":"viewer"}),
            false,
        )
        .await,
    );
    assert_eq!(
        p.authorization.lock().unwrap()["scope"],
        "openid email profile"
    );
    let user = request(&a, "/private", "", &[("cookie", &first)], 200).await;
    assert_eq!(
        user.body,
        json!([
            "viewer",
            "new@example.test",
            false,
            false,
            false,
            false,
            false
        ])
    );
    assert_eq!(
        count!(
            db,
            "SELECT COUNT(*) FROM viewer_accounts WHERE created_by='oidc' AND allowed_chat_refs='[]' AND allowed_chat_ids='[]'"
        ),
        1
    );
    assert_eq!(
        count!(
            db,
            "SELECT COUNT(*) FROM viewer_audit_log WHERE endpoint='/api/oidc/callback' AND action='login_success'"
        ),
        2
    );
    let logout = request(
        &a,
        "/api/logout",
        "",
        &[("cookie", &format!("{first}; oidc_session=1"))],
        200,
    )
    .await;
    assert_eq!(logout.headers["clear-site-data"], "\"cache\"");
    assert!(cookies(&logout)[1].contains("Max-Age=0; Path=/api/logout"));
    let url = Url::parse(logout.body["logout_url"].as_str().unwrap()).unwrap();
    assert_eq!(url.path(), "/end");
    let query: HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(
        query["post_logout_redirect_uri"],
        "https://viewer.example/archive/"
    );
    assert_eq!(query["client_id"], "viewer");
    assert_eq!(query["ui"], "1");
    request(&a, "/private", "", &[("cookie", &first)], 401).await;
    request(&a, "/private", "", &[("cookie", &second)], 200).await;
    assert_eq!(
        request(&a, "/api/logout", "", &[("cookie", &second)], 200)
            .await
            .body,
        json!({"success":true})
    );
    assert_eq!(p.discovery.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn rotated_signing_keys_are_fetched_again_at_most_once_a_minute() {
    let db = memory().await;
    for anonymous in [false, true] {
        let (a, p) = mock(&db, settings(&[]), false);
        p.anonymous.store(anonymous, Ordering::Relaxed);
        session(&finish(&a, &p, json!({}), false).await);
        assert_eq!(p.keys.load(Ordering::Relaxed), 1);
        p.rotated.store(true, Ordering::Relaxed);
        session(&finish(&a, &p, json!({}), false).await);
        session(&finish(&a, &p, json!({}), false).await);
        assert_eq!(p.keys.load(Ordering::Relaxed), 2, "anonymous={anonymous}");
        // A second rotation within the minute is not fetched again.
        p.rotated.store(false, Ordering::Relaxed);
        failed(&finish(&a, &p, json!({}), false).await, "invalid_token");
        assert_eq!(p.keys.load(Ordering::Relaxed), 2);
        assert_eq!(p.discovery.load(Ordering::Relaxed), 1);
        assert_eq!(p.exchanges.load(Ordering::Relaxed), 4);
    }
}

/// An error document is not an empty key set. The keys read before stay.
#[tokio::test]
async fn an_error_document_does_not_replace_the_signing_keys() {
    let db = memory().await;
    let (a, p) = mock(&db, settings(&[]), false);
    session(&finish(&a, &p, json!({}), false).await);
    p.broken.store(true, Ordering::Relaxed);
    p.rotated.store(true, Ordering::Relaxed);
    failed(&finish(&a, &p, json!({}), false).await, "invalid_token");
    assert_eq!(p.keys.load(Ordering::Relaxed), 2);
    p.rotated.store(false, Ordering::Relaxed);
    session(&finish(&a, &p, json!({}), false).await);
}

#[tokio::test]
async fn mapped_grants_reserved_names_and_removed_admin() {
    let db = memory().await;
    execute!(&db,"INSERT INTO viewer_accounts(username,password_hash,salt,created_by,allowed_accounts,no_download)
        VALUES ('reader','sample','sample','operator','[2]',1),('password','sample','sample','oidc',NULL,0),('proxy','','proxy-auth','proxy-auth',NULL,0)");
    let (a, p) = mock(&db, settings(&[]), false);
    for name in [
        "Operator",
        "anonymous",
        "token:sample",
        "proxyadmin",
        "reader",
        "password",
        "proxy",
    ] {
        let lines = crate::log::capture(|| async {
            failed(
                &finish(&a, &p, json!({"email":name}), false).await,
                "refused",
            );
        })
        .await;
        assert_eq!(
            lines,
            vec!["WARNING - OIDC login refused for a configured identity"],
            "expected one refusal warning for {name}, got: {lines:?}"
        );
    }
    for name in ["admin", "boss"] {
        let lines = crate::log::capture(|| async {
            failed(
                &finish(&a, &p, json!({"email":name}), true).await,
                "refused",
            );
        })
        .await;
        assert_eq!(
            lines,
            vec!["WARNING - OIDC login refused for a configured identity"],
            "expected one refusal warning for viewer-only master {name}, got: {lines:?}"
        );
    }
    let reader = session(&finish(&a, &p, json!({"email":"Delegate"}), true).await);
    assert_eq!(
        request(&a, "/private", "", &[("cookie", &reader)], 200)
            .await
            .body,
        json!(["viewer", "reader", true, false, true, true, true])
    );
    execute!(
        &db,
        "UPDATE viewer_accounts SET is_active=0 WHERE username='reader'"
    );
    let disabled_lines = crate::log::capture(|| async {
        failed(
            &finish(&a, &p, json!({"email":"delegate"}), false).await,
            "disabled",
        );
    })
    .await;
    assert_eq!(
        disabled_lines,
        vec!["WARNING - OIDC login refused for a configured identity"],
        "expected one refusal warning for disabled account, got: {disabled_lines:?}"
    );
    request(&a, "/private", "", &[("cookie", &reader)], 401).await;
    let boss = session(&finish(&a, &p, json!({"email":"Boss"}), false).await);
    assert_eq!(
        request(&a, "/api/admin/test", "", &[("cookie", &boss)], 200)
            .await
            .body[1],
        "Operator"
    );
    let admin = session(&finish(&a, &p, json!({"email":"ADMIN"}), false).await);
    let cookies = [("cookie", admin.as_str())];
    request(&a, "/api/admin/test", "", &cookies, 200).await;
    let changed = app(&db, settings(&[("OIDC_ADMIN_USERS", "")]));
    request(&changed, "/private", "", &cookies, 401).await;
    request(&a, "/private", "", &cookies, 401).await;
}

#[tokio::test]
async fn custom_claim_and_post_auth() {
    let db = memory().await;
    let (a, p) = mock(
        &db,
        settings(&[
            ("OIDC_USERNAME_CLAIM", "account_name"),
            ("OIDC_SCOPES", "openid account"),
            ("OIDC_DEFAULT_ACCESS", " ALL "),
        ]),
        true,
    );
    let key = session(
        &finish(
            &a,
            &p,
            json!({"account_name":" Member ", "email_verified":false}),
            false,
        )
        .await,
    );
    assert_eq!(p.authorization.lock().unwrap()["scope"], "openid account");
    assert_eq!(
        request(&a, "/private", "", &[("cookie", &key)], 200)
            .await
            .body,
        json!(["viewer", "member", true, true, true, true, false])
    );
    failed(&finish(&a, &p, json!({}), false).await, "invalid_token");
    db.close().await;
    failed(
        &finish(&a, &p, json!({"account_name":"other"}), false).await,
        "unavailable",
    );
}

/// Auth0 sends `updated_at` as a text. The library then reads each time of a
/// token in both forms, so the expiry has to hold in both.
#[tokio::test]
async fn times_of_a_token_count_as_a_number_and_as_a_text() {
    let text = |at: f64| {
        let at = chrono::DateTime::from_timestamp(at as i64, 0).unwrap();
        json!(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    };
    let number = |at: f64| json!(at as i64);
    let db = memory().await;
    let (a, p) = mock(&db, settings(&[]), false);
    for form in [&text as &dyn Fn(f64) -> Value, &number] {
        for claims in [
            json!({"updated_at": form(1_700_000_000.)}),
            json!({"exp": form(now() + 180.), "iat": form(now())}),
            // 9.x does not read "not before", so such a token logs in.
            json!({"nbf": form(now() + 86_400.)}),
        ] {
            session(&finish(&a, &p, claims, false).await);
        }
        let expired = json!({"exp": form(now() - 3600.)});
        failed(&finish(&a, &p, expired, false).await, "invalid_token");
    }
    for exp in [
        json!(null),
        json!(""),
        json!("soon"),
        json!("1"),
        json!(true),
    ] {
        let reply = finish(&a, &p, json!({"exp": exp}), false).await;
        failed(&reply, "invalid_token");
    }
}

#[tokio::test]
async fn invalid_claims_never_create_sessions() {
    let db = memory().await;
    let (a, p) = mock(&db, settings(&[]), false);
    for claims in [
        json!({"iss":"https://other.example"}),
        json!({"aud":"other"}),
        json!({"aud":["viewer","other"]}),
        json!({"aud":["viewer","other"],"azp":"other"}),
        json!({"nonce":"wrong"}),
        json!({"nonce":null}),
        json!({"exp":1}),
        json!({"email_verified":false}),
        json!({"email_verified":"false"}),
        json!({"email":"a\u{200b}b"}),
        json!({"email":"x".repeat(255)}),
        json!({"bad_signature":true}),
    ] {
        failed(&finish(&a, &p, claims, false).await, "invalid_token");
    }
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_sessions"), 0);
    assert_eq!(count!(&db, "SELECT COUNT(*) FROM viewer_accounts"), 0);
    assert_eq!(
        count!(
            &db,
            "SELECT COUNT(*) FROM viewer_audit_log WHERE action='login_failed' AND username='(oidc)'"
        ),
        12
    );
}

#[tokio::test]
async fn state_and_rate_limit_are_checked_before_exchange() {
    let db = memory().await;
    let (a, p) = mock(&db, settings(&[]), false);
    for _ in 0..16 {
        start(&a, &p).await;
    }
    let (path, cookie) = start(&a, &p).await;
    let (next, _) = start(&a, &p).await;
    assert_ne!(path, next);
    for (path, value) in [
        (&path, String::new()),
        (&next, cookie.clone()),
        (&path, format!("{cookie}x")),
    ] {
        failed(
            &request(&a, path, "", &[("cookie", &value)], 302).await,
            "expired",
        );
    }
    for _ in 0..12 {
        failed(
            &request(&a, "/api/oidc/callback?error=private_detail", "", &[], 302).await,
            "cancelled",
        );
    }
    failed(
        &request(&a, &path, "", &[("cookie", &cookie)], 302).await,
        "rate_limited",
    );
    failed(&request(&a, START, "", &[], 302).await, "rate_limited");
    request(&a, "/api/login", MASTER, &[], 429).await;
    assert_eq!(p.exchanges.load(Ordering::Relaxed), 0);
    assert_eq!(p.discovery.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn disabled_and_failed_discovery() {
    let db = memory().await;
    for key in [
        "VIEWER_PASSWORD",
        "VIEWER_USERNAME",
        "OIDC_CLIENT_ID",
        "OIDC_CLIENT_SECRET",
        "OIDC_ISSUER",
        "OIDC_REDIRECT_URI",
    ] {
        let a = app(&db, settings(&[(key, " ")]));
        request(&a, START, "", &[], 404).await;
        request(&a, "/api/oidc/callback", "", &[], 404).await;
    }
    for (field, url) in [
        ("issuer", "https://other.example"),
        ("token_endpoint", "http://issuer.example/token"),
        ("authorization_endpoint", "http://issuer.example/auth"),
        ("jwks_uri", "http://issuer.example/keys"),
    ] {
        let mut cfg = settings(&[]);
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        cfg.oidc.as_mut().unwrap().mock(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
            let mut meta = document();
            meta[field] = json!(url);
            response(meta)
        });
        let a = app(&db, cfg);
        for _ in 0..15 {
            failed(
                &request(&a, START, "", &[], 302).await,
                "provider_unavailable",
            );
        }
        failed(&request(&a, START, "", &[], 302).await, "rate_limited");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn oidc_logging_reports_startup_discovery_and_token_failures_without_secrets() {
    let db = memory().await;
    let secret = "synthetic-client-secret-940";

    // Case 3: building the access layer with OIDC set logs SSO enabled and names the issuer.
    let startup_lines = crate::log::capture(|| async {
        let cfg = settings(&[("OIDC_CLIENT_SECRET", secret)]);
        let _a = app(&db, cfg);
    })
    .await;
    assert!(
        startup_lines
            .iter()
            .any(|l| l.contains("OpenID Connect single sign-on is ENABLED") && l.contains(ISSUER)),
        "expected startup SSO enabled line naming issuer, got: {startup_lines:?}"
    );
    assert!(
        startup_lines.iter().all(|l| !l.contains(secret)),
        "client secret leaked in startup logs: {startup_lines:?}"
    );

    // Case 1: discovery returns 503 -> warning contains "discovery" and "503".
    let discovery_lines = crate::log::capture(|| async {
        let mut cfg = settings(&[("OIDC_CLIENT_SECRET", secret)]);
        cfg.oidc.as_mut().unwrap().mock(|_| {
            http::Response::builder()
                .status(503)
                .body(b"unavailable".to_vec())
                .unwrap()
        });
        let a = app(&db, cfg);
        failed(
            &request(&a, START, "", &[], 302).await,
            "provider_unavailable",
        );
    })
    .await;
    assert!(
        discovery_lines.iter().any(|l| l.contains("WARNING")
            && l.to_ascii_lowercase().contains("discovery")
            && l.contains("503")),
        "expected discovery 503 warning, got: {discovery_lines:?}"
    );
    assert!(
        discovery_lines.iter().all(|l| !l.contains(secret)),
        "client secret leaked in discovery logs: {discovery_lines:?}"
    );

    // Case 2: token endpoint returns 401 -> warning contains "401".
    let token_lines = crate::log::capture(|| async {
        let mut cfg = settings(&[("OIDC_CLIENT_SECRET", secret)]);
        cfg.oidc
            .as_mut()
            .unwrap()
            .mock(|req| match req.uri().path() {
                "/tenant/.well-known/openid-configuration" => response(document()),
                "/keys" => {
                    let key = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
                    response(json!({"keys":[{
                        "kty":"OKP","crv":"Ed25519","x":B64.encode(key.public_key().as_ref()),
                        "alg":"EdDSA","kid":"test","use":"sig"
                    }]}))
                }
                "/token" => http::Response::builder()
                    .status(401)
                    .body(b"{\"error\":\"invalid_client\"}".to_vec())
                    .unwrap(),
                other => panic!("unexpected path {other}"),
            });
        let a = app(&db, cfg);
        let start = request(&a, START, "", &[], 302).await;
        let loc = Url::parse(start.headers[header::LOCATION].to_str().unwrap()).unwrap();
        let state = loc
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let cookie = start.headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let cb = request(
            &a,
            &format!("/api/oidc/callback?code=synthetic&state={state}"),
            "",
            &[("cookie", &cookie)],
            302,
        )
        .await;
        failed(&cb, "invalid_token");
    })
    .await;
    assert!(
        token_lines
            .iter()
            .any(|l| l.contains("WARNING") && l.contains("401")),
        "expected token 401 warning, got: {token_lines:?}"
    );
    assert!(
        token_lines.iter().all(|l| !l.contains(secret)),
        "client secret leaked in token logs: {token_lines:?}"
    );
}

#[tokio::test]
async fn oidc_logs_redact_provider_body_credentials_and_untrusted_forwarded_header() {
    let db = memory().await;
    // 1. Provider URL with embedded credentials and query secret must be stripped in startup log.
    let cred_cfg = settings(&[(
        "OIDC_ISSUER",
        "https://oidcuser:SYNTHETIC_URL_SECRET_777@issuer.example/tenant?token=SYNTHETIC_QS_666",
    )]);
    let startup_lines = crate::log::capture(|| async {
        let _ = build(db.clone(), Router::new(), cred_cfg);
    })
    .await;
    assert_eq!(startup_lines.len(), 2, "{startup_lines:?}");
    assert!(
        startup_lines[1].contains("https://issuer.example/tenant"),
        "expected sanitized issuer host/path, got: {:?}",
        startup_lines[1]
    );
    for forbidden in ["SYNTHETIC_URL_SECRET_777", "oidcuser", "SYNTHETIC_QS_666"] {
        assert!(
            !startup_lines.concat().contains(forbidden),
            "credential {forbidden:?} leaked in OIDC startup log: {startup_lines:?}"
        );
    }

    // 2. Provider error body echoing client secret + auth code + newline, plus forged X-Forwarded-For.
    let mut cfg = settings(&[
        ("OIDC_CLIENT_SECRET", "SYNTHETIC_CLIENT_SECRET_999"),
        ("TRUST_PROXY_HEADERS", "true"),
    ]);
    let body = "invalid_client: SYNTHETIC_CLIENT_SECRET_999 code=SYNTHETIC_AUTH_CODE_888\nERROR - forged second line";
    cfg.oidc
        .as_mut()
        .unwrap()
        .mock(move |req| match req.uri().path() {
            "/tenant/.well-known/openid-configuration" => response(document()),
            "/keys" => {
                let key = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
                response(json!({"keys":[{
                    "kty":"OKP","crv":"Ed25519","x":B64.encode(key.public_key().as_ref()),
                    "alg":"EdDSA","kid":"test","use":"sig"
                }]}))
            }
            "/token" => http::Response::builder()
                .status(400)
                .body(body.as_bytes().to_vec())
                .unwrap(),
            other => panic!("unexpected path {other}"),
        });
    let a = app(&db, cfg);
    let started = request(&a, START, "", &[], 302).await;
    let loc = Url::parse(started.headers[header::LOCATION].to_str().unwrap()).unwrap();
    let state = loc
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let state_cookie = started.headers[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let cb = format!("/api/oidc/callback?code=SYNTHETIC_AUTH_CODE_888&state={state}");
    let lines = crate::log::capture(|| async {
        failed(
            &request(
                &a,
                &cb,
                "",
                &[
                    ("cookie", &state_cookie),
                    ("x-forwarded-for", "SYNTHETIC_HEADER_555"),
                ],
                302,
            )
            .await,
            "invalid_token",
        );
    })
    .await;
    assert_eq!(lines.len(), 1, "expected 1 log line, got: {lines:?}");
    assert!(
        lines[0].contains("OIDC login failed from unknown:") && lines[0].contains("HTTP 400"),
        "expected sanitized failure log, got: {:?}",
        lines[0]
    );
    for forbidden in [
        "SYNTHETIC_CLIENT_SECRET_999",
        "SYNTHETIC_AUTH_CODE_888",
        "SYNTHETIC_HEADER_555",
        "forged second line",
        "\n",
    ] {
        assert!(
            !lines[0].contains(forbidden),
            "forbidden token {forbidden:?} leaked in OIDC log: {:?}",
            lines[0]
        );
    }
}

/// A provider that publishes `keys` and signs its ID token with `secret`. The
/// token names `algorithm` in its header. The override `signature` cuts or
/// fills the signature to that many bytes.
fn shared_secret(
    db: &Database,
    keys: Value,
    algorithm: &str,
    secret: &str,
) -> (Router, Arc<Provider>) {
    let provider = Arc::new(Provider::default());
    let p = provider.clone();
    let digest = match algorithm {
        "HS384" => ring::hmac::HMAC_SHA384,
        "HS512" => ring::hmac::HMAC_SHA512,
        _ => ring::hmac::HMAC_SHA256,
    };
    let secret = ring::hmac::Key::new(digest, secret.as_bytes());
    let header = B64.encode(json!({"alg":algorithm}).to_string());
    let mut cfg = settings(&[("OIDC_CLIENT_SECRET", CLIENT_SECRET)]);
    cfg.oidc.as_mut().unwrap().mock(move |req| {
        response(match req.uri().path() {
            "/tenant/.well-known/openid-configuration" => {
                let mut metadata = document();
                metadata["id_token_signing_alg_values_supported"] =
                    json!(["HS256", "HS384", "HS512", "RS256"]);
                metadata
            }
            "/keys" => keys.clone(),
            "/token" => {
                let now = now() as u64;
                let claims = json!({
                    "iss": ISSUER, "sub":"subject", "aud":"viewer", "exp": now+180, "iat": now,
                    "nonce": p.authorization.lock().unwrap()["nonce"], "email":"new@example.test"
                });
                let body = format!("{header}.{}", B64.encode(claims.to_string()));
                let mut mac = ring::hmac::sign(&secret, body.as_bytes()).as_ref().to_vec();
                if let Some(length) = p.overrides.lock().unwrap()["signature"].as_u64() {
                    mac.resize(length as usize, 0);
                }
                json!({"id_token":format!("{body}.{}", B64.encode(mac))})
            }
            other => panic!("unexpected path {other}"),
        })
    });
    (app(db, cfg), provider)
}

const CLIENT_SECRET: &str = "synthetic-client-secret-of-42-characters-x";

/// A provider without a signing key publishes `{}`. 9.x never reads the
/// document.
#[tokio::test]
async fn a_key_document_without_keys_is_an_empty_key_set() {
    let db = memory().await;
    for keys in [json!({}), json!({"keys":[]})] {
        let (a, p) = shared_secret(&db, keys.clone(), "HS256", CLIENT_SECRET);
        session(&finish(&a, &p, json!({}), false).await);
        for (algorithm, secret) in [
            ("HS256", "another-client-secret-of-42-characters-xxx"),
            ("RS256", CLIENT_SECRET),
            ("none", CLIENT_SECRET),
        ] {
            let (a, p) = shared_secret(&db, keys.clone(), algorithm, secret);
            failed(&finish(&a, &p, json!({}), false).await, "invalid_token");
        }
    }
    for keys in [
        json!([]),
        json!("keys"),
        json!(null),
        json!({"keys":null}),
        json!({"keys":{}}),
        json!({"keys":"none"}),
        json!({"error":"unavailable"}),
    ] {
        let (a, _) = shared_secret(&db, keys.clone(), "HS256", CLIENT_SECRET);
        let reply = request(&a, START, "", &[], 302).await;
        assert_eq!(
            reply.headers[header::LOCATION],
            "/?sso_error=provider_unavailable",
            "{keys}"
        );
    }
}

/// The signature check of the library ends in a panic for these lengths.
#[tokio::test]
async fn a_shared_secret_signature_of_the_wrong_length_is_an_invalid_token() {
    let db = memory().await;
    for (algorithm, full) in [("HS256", 32), ("HS384", 48), ("HS512", 64)] {
        for length in [0, 1, 16, full - 1, full + 1, 2 * full] {
            let (a, p) = shared_secret(&db, json!({}), algorithm, CLIENT_SECRET);
            let reply = finish(&a, &p, json!({"signature":length}), false).await;
            failed(&reply, "invalid_token");
        }
        let (a, p) = shared_secret(&db, json!({}), algorithm, "another-client-secret");
        failed(&finish(&a, &p, json!({}), false).await, "invalid_token");
        let (a, p) = shared_secret(&db, json!({}), algorithm, CLIENT_SECRET);
        session(&finish(&a, &p, json!({}), false).await);
    }
}

#[tokio::test]
async fn a_single_sign_on_waits_once_for_a_locked_database() {
    let (_folder, db, pool) = lockable(WAIT).await;
    let (a, p) = mock(&db, settings(&[]), false);
    let lock = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let begun = Instant::now();
    let lines = logged(async {
        failed(&finish(&a, &p, json!({}), false).await, "unavailable");
    })
    .await;
    let took = begun.elapsed();
    assert!(took >= WAIT / 2 && took < WAIT * 2, "{took:?} {lines:?}");
    starts(
        &lines,
        &[
            "WARNING - OIDC login failed while resolving the account",
            "WARNING - Failed to write audit log for failed OIDC login (DatabaseError (code 5",
        ],
    );
    drop(lock);
    session(&finish(&a, &p, json!({}), false).await);
}
