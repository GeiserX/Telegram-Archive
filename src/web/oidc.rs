//! Optional OpenID Connect single sign-on (authorization code flow with PKCE).
//!
//! Mirrors `telegram_archive/web/oidc.py` and the `_resolve_oidc_user` mapping
//! from `main.py`. The ID token is read straight from the token endpoint over
//! TLS, so its signature is not verified (OpenID Connect Core 3.1.3.7 step 6
//! allows this); every claim that binds it to this login — issuer, audience,
//! expiry and nonce — is checked.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use rand::Rng;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::Mutex;

use super::state::{self, AppState, UserContext};
use crate::config::Config;
use crate::db::{self, Bind};
use crate::util;

const STATE_COOKIE: &str = "oidc_state";
const SESSION_COOKIE: &str = "oidc_session";
const STATE_TTL_SECONDS: i64 = 600;
const DISCOVERY_TTL_SECONDS: f64 = 3600.0;
const DISCOVERY_RETRY_SECONDS: f64 = 30.0;
const HTTP_TIMEOUT_SECONDS: u64 = 10;
const CLOCK_SKEW_SECONDS: f64 = 60.0;
const MAX_IDENTITY_CHARS: usize = 254;
const MAX_RESPONSE_BYTES: usize = 1_000_000;

#[derive(Debug)]
struct OidcError(String);

impl OidcError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for OidcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

// ---------------------------------------------------------------------------
// Configuration and provider discovery
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct OidcSettings {
    issuer: String,
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    scopes: String,
    username_claim: String,
    admin_users: HashSet<String>,
    user_map: HashMap<String, String>,
    default_access: String,
}

fn env_csv_lower(name: &str) -> HashSet<String> {
    std::env::var(name)
        .unwrap_or_default()
        .split(',')
        .map(|item| item.trim().to_lowercase())
        .filter(|item| !item.is_empty())
        .collect()
}

fn user_map_from_env() -> HashMap<String, String> {
    let mut mapping = HashMap::new();
    for item in std::env::var("OIDC_USER_MAP")
        .unwrap_or_default()
        .split(',')
    {
        let Some((identity, username)) = item.split_once('=') else {
            continue;
        };
        let identity = identity.trim().to_lowercase();
        let username = username.trim();
        if !identity.is_empty() && !username.is_empty() {
            mapping.insert(identity, username.to_string());
        }
    }
    mapping
}

fn settings(cfg: &Config) -> Option<OidcSettings> {
    let issuer = cfg.oidc_issuer.trim().trim_end_matches('/').to_string();
    let client_id = cfg.oidc_client_id.trim().to_string();
    let client_secret = cfg.oidc_client_secret.trim().to_string();
    let redirect_uri = if cfg.oidc_redirect_url.trim().is_empty() {
        util::env_str("OIDC_REDIRECT_URI", "").trim().to_string()
    } else {
        cfg.oidc_redirect_url.trim().to_string()
    };
    if issuer.is_empty()
        || client_id.is_empty()
        || client_secret.is_empty()
        || redirect_uri.is_empty()
    {
        return None;
    }
    Some(OidcSettings {
        issuer,
        client_id,
        client_secret,
        redirect_uri,
        scopes: {
            let scopes = cfg.oidc_scopes.trim();
            if scopes.is_empty() {
                "openid email profile".to_string()
            } else {
                scopes.to_string()
            }
        },
        username_claim: {
            let claim = cfg.oidc_username_claim.trim();
            if claim.is_empty() {
                "email".to_string()
            } else {
                claim.to_string()
            }
        },
        admin_users: env_csv_lower("OIDC_ADMIN_USERS"),
        user_map: user_map_from_env(),
        default_access: {
            let access = std::env::var("OIDC_DEFAULT_ACCESS")
                .unwrap_or_default()
                .trim()
                .to_lowercase();
            if access.is_empty() {
                "none".to_string()
            } else {
                access
            }
        },
    })
}

fn active_settings(state: &AppState) -> Option<OidcSettings> {
    if !state.cfg.auth_enabled() {
        return None;
    }
    settings(&state.cfg)
}

#[derive(Clone)]
struct DiscoveryEntry {
    document: Option<Value>,
    fetched_at: f64,
    failed_at: Option<f64>,
}

static DISCOVERY: OnceLock<Mutex<HashMap<String, DiscoveryEntry>>> = OnceLock::new();
static HTTP_CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();

fn http_client() -> std::result::Result<&'static reqwest::Client, OidcError> {
    let cell = HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(HTTP_TIMEOUT_SECONDS))
            .build()
            .ok()
    });
    cell.as_ref()
        .ok_or_else(|| OidcError::new("Single sign-on provider request failed"))
}

async fn json_response(response: reqwest::Response) -> std::result::Result<Value, OidcError> {
    let status = response.status();
    if !status.is_success() {
        return Err(OidcError::new(format!(
            "Single sign-on provider request failed (HTTP {})",
            status.as_u16()
        )));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|_| OidcError::new("Single sign-on provider request failed"))?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(OidcError::new("Single sign-on provider request failed"));
    }
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| OidcError::new("Single sign-on provider request failed"))?;
    if !value.is_object() {
        return Err(OidcError::new("Single sign-on provider request failed"));
    }
    Ok(value)
}

fn require_https(url: &str) -> std::result::Result<(), OidcError> {
    if !url.trim().to_lowercase().starts_with("https://") {
        return Err(OidcError::new("Single sign-on endpoints must use https"));
    }
    Ok(())
}

async fn discover(settings: &OidcSettings) -> std::result::Result<Value, OidcError> {
    let now = util::epoch_now();
    let (fresh, failed_recent) = {
        let cache = DISCOVERY
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .await;
        match cache.get(&settings.issuer) {
            Some(entry) => (
                entry
                    .document
                    .clone()
                    .filter(|_| now - entry.fetched_at < DISCOVERY_TTL_SECONDS),
                entry
                    .failed_at
                    .map(|stamp| now - stamp < DISCOVERY_RETRY_SECONDS)
                    .unwrap_or(false),
            ),
            None => (None, false),
        }
    };
    if let Some(document) = fresh {
        return Ok(document);
    }
    if failed_recent {
        return Err(OidcError::new(
            "Single sign-on provider is unavailable, try again shortly",
        ));
    }

    let result = fetch_discovery(settings).await;
    {
        let mut cache = DISCOVERY
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .await;
        let entry = cache
            .entry(settings.issuer.clone())
            .or_insert_with(|| DiscoveryEntry {
                document: None,
                fetched_at: 0.0,
                failed_at: None,
            });
        match &result {
            Ok(document) => {
                entry.document = Some(document.clone());
                entry.fetched_at = now;
                entry.failed_at = None;
            }
            Err(_) => {
                entry.failed_at = Some(now);
            }
        }
    }
    result
}

async fn fetch_discovery(settings: &OidcSettings) -> std::result::Result<Value, OidcError> {
    let url = format!("{}/.well-known/openid-configuration", settings.issuer);
    require_https(&url)?;
    let client = http_client()?;
    let response = client
        .get(url)
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|_| OidcError::new("Single sign-on provider request failed"))?;
    let document = json_response(response).await?;

    let authorization_endpoint = document
        .get("authorization_endpoint")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            OidcError::new("Single sign-on provider returned an incomplete configuration")
        })?;
    let token_endpoint = document
        .get("token_endpoint")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            OidcError::new("Single sign-on provider returned an incomplete configuration")
        })?;
    require_https(authorization_endpoint)?;
    require_https(token_endpoint)?;
    let issuer = document
        .get("issuer")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_end_matches('/');
    if issuer != settings.issuer.as_str() {
        return Err(OidcError::new(
            "Single sign-on provider issuer does not match OIDC_ISSUER",
        ));
    }
    Ok(document)
}

// ---------------------------------------------------------------------------
// Login state cookie and PKCE
// ---------------------------------------------------------------------------

struct LoginState {
    state: String,
    nonce: String,
    verifier: String,
    challenge: String,
}

fn b64_encode(raw: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(raw)
}

fn b64_decode(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(text)
        .ok()
        .or_else(|| URL_SAFE.decode(text).ok())
}

fn random_urlsafe(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    rand::rng().fill(&mut bytes[..]);
    b64_encode(&bytes)
}

fn new_login_state() -> LoginState {
    let verifier = random_urlsafe(48);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = b64_encode(digest.as_slice());
    LoginState {
        state: random_urlsafe(24),
        nonce: random_urlsafe(24),
        verifier,
        challenge,
    }
}

fn sign_state(secret: &str, login: &LoginState, now: f64) -> Option<String> {
    let payload = json!({
        "s": login.state,
        "n": login.nonce,
        "v": login.verifier,
        "e": (now + STATE_TTL_SECONDS as f64) as i64,
    });
    let body = b64_encode(&serde_json::to_vec(&payload).ok()?);
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(body.as_bytes());
    let tag = mac.finalize().into_bytes();
    Some(format!("{body}.{}", b64_encode(tag.as_slice())))
}

fn verify_state(secret: &str, cookie: Option<&str>, now: f64) -> Option<LoginState> {
    let cookie = cookie?;
    let (body, tag) = cookie.split_once('.')?;
    if tag.contains('.') {
        return None;
    }
    let expected = {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).ok()?;
        mac.update(body.as_bytes());
        mac.finalize().into_bytes()
    };
    let provided = b64_decode(tag)?;
    if provided.len() != expected.len() {
        return None;
    }
    use subtle::ConstantTimeEq;
    let equal: bool = provided.ct_eq(expected.as_slice()).into();
    if !equal {
        return None;
    }
    let raw = b64_decode(body)?;
    let value: Value = serde_json::from_slice(&raw).ok()?;
    let expires = value.get("e").and_then(Value::as_i64)?;
    if expires < now as i64 {
        return None;
    }
    Some(LoginState {
        state: value.get("s")?.as_str()?.to_string(),
        nonce: value.get("n")?.as_str()?.to_string(),
        verifier: value.get("v")?.as_str()?.to_string(),
        challenge: String::new(),
    })
}

fn authorized_url(document: &Value, settings: &OidcSettings, login: &LoginState) -> Option<String> {
    let endpoint = document.get("authorization_endpoint")?.as_str()?;
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair("response_type", "code");
    serializer.append_pair("client_id", &settings.client_id);
    serializer.append_pair("redirect_uri", &settings.redirect_uri);
    serializer.append_pair("scope", &settings.scopes);
    serializer.append_pair("state", &login.state);
    serializer.append_pair("nonce", &login.nonce);
    serializer.append_pair("code_challenge", &login.challenge);
    serializer.append_pair("code_challenge_method", "S256");
    let query = serializer.finish();
    let separator = if endpoint.contains('?') { '&' } else { '?' };
    Some(format!("{endpoint}{separator}{query}"))
}

// ---------------------------------------------------------------------------
// Token exchange and ID token checks
// ---------------------------------------------------------------------------

fn uses_basic_auth(document: &Value) -> bool {
    let Some(methods) = document
        .get("token_endpoint_auth_methods_supported")
        .and_then(Value::as_array)
    else {
        return true;
    };
    if methods.is_empty() {
        return true;
    }
    let has = |name: &str| {
        methods
            .iter()
            .filter_map(Value::as_str)
            .any(|method| method == name)
    };
    has("client_secret_basic") || !has("client_secret_post")
}

fn form_encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>()
}

async fn exchange_code(
    document: &Value,
    settings: &OidcSettings,
    code: &str,
    verifier: &str,
) -> std::result::Result<String, OidcError> {
    let endpoint = document
        .get("token_endpoint")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            OidcError::new("Single sign-on provider returned an incomplete configuration")
        })?;
    require_https(endpoint)?;
    let client = http_client()?;

    let mut fields: Vec<(String, String)> = vec![
        ("grant_type".to_string(), "authorization_code".to_string()),
        ("code".to_string(), code.to_string()),
        ("redirect_uri".to_string(), settings.redirect_uri.clone()),
        ("code_verifier".to_string(), verifier.to_string()),
    ];
    let basic = uses_basic_auth(document);
    if !basic {
        fields.push(("client_id".to_string(), settings.client_id.clone()));
        fields.push(("client_secret".to_string(), settings.client_secret.clone()));
    }

    let mut request = client
        .post(endpoint)
        .header(header::ACCEPT, "application/json")
        .form(&fields);
    if basic {
        let pair = format!(
            "{}:{}",
            form_encode(&settings.client_id),
            form_encode(&settings.client_secret)
        );
        let encoded = STANDARD.encode(pair.as_bytes());
        request = request.header(header::AUTHORIZATION, format!("Basic {encoded}"));
    }

    let response = request
        .send()
        .await
        .map_err(|_| OidcError::new("Single sign-on provider request failed"))?;
    let body = json_response(response).await?;
    let id_token = body
        .get("id_token")
        .and_then(Value::as_str)
        .ok_or_else(|| OidcError::new("Single sign-on provider returned no ID token"))?;
    Ok(id_token.to_string())
}

fn validate_id_token(
    id_token: &str,
    settings: &OidcSettings,
    nonce: &str,
) -> std::result::Result<Value, OidcError> {
    let mut validation = Validation::new(Algorithm::RS256);
    // The token arrived over TLS directly from the issuer's token endpoint;
    // OpenID Connect Core 3.1.3.7 step 6 permits skipping the signature.
    validation.insecure_disable_signature_validation();
    validation.validate_aud = false;
    validation.validate_exp = false;
    validation.validate_nbf = false;
    validation.required_spec_claims.clear();
    let key = DecodingKey::from_secret(b"oidc-id-token-unverified");
    let token = decode::<Value>(id_token, &key, &validation)
        .map_err(|_| OidcError::new("Malformed ID token"))?;
    let claims = token.claims;
    let Some(object) = claims.as_object() else {
        return Err(OidcError::new("Malformed ID token"));
    };

    let issuer = object
        .get("iss")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_end_matches('/');
    if issuer != settings.issuer.as_str() {
        return Err(OidcError::new("ID token issuer mismatch"));
    }

    let audiences: Vec<String> = match object.get("aud") {
        Some(Value::String(audience)) => vec![audience.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect(),
        _ => Vec::new(),
    };
    if !audiences
        .iter()
        .any(|audience| audience == &settings.client_id)
    {
        return Err(OidcError::new("ID token audience mismatch"));
    }
    if audiences.len() > 1 {
        let authorized_party = object.get("azp").and_then(Value::as_str).unwrap_or("");
        if authorized_party != settings.client_id.as_str() {
            return Err(OidcError::new("ID token audience mismatch"));
        }
    }

    let expires = object
        .get("exp")
        .and_then(|value| value.as_f64().or_else(|| value.as_i64().map(|n| n as f64)))
        .ok_or_else(|| OidcError::new("ID token has no valid expiry"))?;
    if !expires.is_finite() {
        return Err(OidcError::new("ID token has no valid expiry"));
    }
    if expires < util::epoch_now() - CLOCK_SKEW_SECONDS {
        return Err(OidcError::new("ID token expired"));
    }

    let token_nonce = object.get("nonce").and_then(Value::as_str).unwrap_or("");
    if token_nonce.is_empty() || !util::constant_time_eq(token_nonce, nonce) {
        return Err(OidcError::new("ID token nonce mismatch"));
    }
    Ok(claims)
}

fn identity_from_claims(
    claims: &Value,
    settings: &OidcSettings,
) -> std::result::Result<String, OidcError> {
    if settings.username_claim == "email" {
        let unverified = match claims.get("email_verified") {
            None => false,
            Some(Value::Bool(boolean)) => !*boolean,
            Some(Value::String(text)) => {
                let lowered = text.trim().to_lowercase();
                lowered == "false" || lowered == "0"
            }
            Some(Value::Number(number)) => number.as_i64() == Some(0),
            Some(_) => false,
        };
        if unverified {
            return Err(OidcError::new(
                "The provider has not verified this email address",
            ));
        }
    }
    let value = claims
        .get(settings.username_claim.as_str())
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if value.is_empty() {
        return Err(OidcError::new(format!(
            "ID token has no '{}' claim",
            settings.username_claim
        )));
    }
    let identity = value.to_lowercase();
    if identity.chars().count() > MAX_IDENTITY_CHARS
        || identity.chars().any(|character| character.is_control())
    {
        return Err(OidcError::new(format!(
            "ID token '{}' claim is not a usable username",
            settings.username_claim
        )));
    }
    Ok(identity)
}

// ---------------------------------------------------------------------------
// Identity -> viewer account
// ---------------------------------------------------------------------------

enum ResolveFailure {
    Refused,
    Disabled,
    Unavailable,
}

async fn resolve_identity(
    state: &AppState,
    settings: &OidcSettings,
    identity: &str,
) -> std::result::Result<UserContext, ResolveFailure> {
    let mapped = settings.user_map.get(identity).cloned();
    if let Some(mapped) = &mapped {
        if mapped.eq_ignore_ascii_case(&state.cfg.viewer_username)
            && !state.cfg.viewer_username.is_empty()
        {
            // Keep the configured spelling so push liveness recognises it.
            return Ok(UserContext::master(state.cfg.viewer_username.clone()));
        }
    }
    if settings.admin_users.contains(identity) {
        return Ok(UserContext::master(identity.to_string()));
    }

    let name = mapped.clone().unwrap_or_else(|| identity.to_string());
    if mapped.is_none() {
        let mut reserved: HashSet<String> = HashSet::new();
        if !state.cfg.viewer_username.is_empty() {
            reserved.insert(state.cfg.viewer_username.to_lowercase());
        }
        reserved.insert("anonymous".to_string());
        for admin in std::env::var("AUTH_PROXY_ADMIN_USERS")
            .unwrap_or_default()
            .split(',')
        {
            let admin = admin.trim().to_lowercase();
            if !admin.is_empty() {
                reserved.insert(admin);
            }
        }
        for value in settings.user_map.values() {
            reserved.insert(value.to_lowercase());
        }
        let lowered = name.to_lowercase();
        if reserved.contains(&lowered) || lowered.starts_with("token:") {
            return Err(ResolveFailure::Refused);
        }
        let existing = state
            .db
            .fetch_one(
                "SELECT * FROM viewer_accounts WHERE username = ? LIMIT 1",
                &[Bind::text(&name)],
            )
            .await
            .map_err(|_| ResolveFailure::Unavailable)?;
        if let Some(row) = existing {
            // A password account (or one not created by OIDC) can never be
            // adopted just by spelling its name.
            let created_by = row.get("created_by").and_then(Value::as_str).unwrap_or("");
            let password_hash = row
                .get("password_hash")
                .and_then(Value::as_str)
                .unwrap_or("");
            if created_by != "oidc" || !password_hash.is_empty() {
                return Err(ResolveFailure::Refused);
            }
        }
    }

    let existing = state
        .db
        .fetch_one(
            "SELECT * FROM viewer_accounts WHERE username = ? LIMIT 1",
            &[Bind::text(&name)],
        )
        .await
        .map_err(|_| ResolveFailure::Unavailable)?;
    if let Some(row) = existing {
        if !db::json_bool(&row, "is_active") {
            return Err(ResolveFailure::Disabled);
        }
        let (accounts, refs) = super::auth::grants_from_row(&row);
        return Ok(UserContext {
            username: name,
            role: "viewer".to_string(),
            allowed_accounts: accounts,
            allowed_chat_refs: refs,
            no_download: db::json_bool(&row, "no_download"),
        });
    }

    // Auto-create with the configured default access. The grant lives in
    // allowed_chat_refs; allowed_chat_ids carries the matching tombstone.
    let refs_json = if settings.default_access == "all" {
        None
    } else {
        Some("[]".to_string())
    };
    let now = util::now_naive();
    state
        .db
        .execute(
            "INSERT INTO viewer_accounts (username, password_hash, salt, allowed_chat_ids, allowed_accounts, allowed_chat_refs, is_active, no_download, created_by, created_at, updated_at)
             VALUES (?, '', 'oidc', ?, ?, ?, 1, 0, 'oidc', ?, ?)",
            &[
                Bind::text(&name),
                Bind::opt_text(refs_json.clone()),
                Bind::NullText,
                Bind::opt_text(refs_json),
                Bind::Date(now),
                Bind::Date(now),
            ],
        )
        .await
        .map_err(|_| ResolveFailure::Unavailable)?;
    tracing::info!("Auto-created oidc viewer account");

    Ok(UserContext {
        username: name,
        role: "viewer".to_string(),
        allowed_accounts: None,
        allowed_chat_refs: if settings.default_access == "all" {
            None
        } else {
            Some(HashSet::new())
        },
        no_download: false,
    })
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

pub async fn login(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(settings) = active_settings(&state) else {
        return super::json_error(StatusCode::NOT_FOUND, "Single sign-on is not configured");
    };
    let ip = state::client_ip(&headers);
    if !state.check_rate_limit(&ip).await {
        return redirect_response("/?sso_error=rate_limited");
    }

    let document = match discover(&settings).await {
        Ok(document) => document,
        Err(error) => {
            state.record_login_attempt(&ip).await;
            tracing::warn!("OIDC discovery failed: {error}");
            return redirect_response("/?sso_error=provider_unavailable");
        }
    };

    let login_state = new_login_state();
    let Some(cookie_value) = sign_state(&settings.client_secret, &login_state, util::epoch_now())
    else {
        return super::json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Single sign-on unavailable",
        );
    };
    let Some(url) = authorized_url(&document, &settings, &login_state) else {
        return super::json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Single sign-on provider returned an incomplete configuration",
        );
    };

    let mut response = redirect_response(&url);
    append_cookie(
        &mut response,
        format!(
            "{STATE_COOKIE}={cookie_value}; Path=/api/oidc; HttpOnly; SameSite=Lax; Max-Age={STATE_TTL_SECONDS}{}",
            secure_suffix(state::secure_cookies(&headers))
        ),
    );
    response
}

pub async fn callback(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(settings) = active_settings(&state) else {
        return super::json_error(StatusCode::NOT_FOUND, "Single sign-on is not configured");
    };
    let ip = state::client_ip(&headers);
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .map(|value| util::truncate_chars(value, 500))
        .unwrap_or_default();
    if !state.check_rate_limit(&ip).await {
        return redirect_response("/?sso_error=rate_limited");
    }

    if query
        .get("error")
        .map(|value| !value.is_empty())
        .unwrap_or(false)
    {
        return refuse(&state, &headers, &ip, &user_agent, "cancelled", "(oidc)").await;
    }

    let cookie = state::cookie_value(&headers, STATE_COOKIE);
    let pending = verify_state(
        &settings.client_secret,
        cookie.as_deref(),
        util::epoch_now(),
    );
    let (Some(pending), Some(code), Some(returned_state)) = (
        pending,
        query.get("code").filter(|value| !value.is_empty()),
        query.get("state").filter(|value| !value.is_empty()),
    ) else {
        return refuse(&state, &headers, &ip, &user_agent, "expired", "(oidc)").await;
    };
    if !util::constant_time_eq(returned_state, &pending.state) {
        return refuse(&state, &headers, &ip, &user_agent, "expired", "(oidc)").await;
    }

    let identity = match discover(&settings).await {
        Ok(document) => match exchange_code(&document, &settings, code, &pending.verifier).await {
            Ok(id_token) => match validate_id_token(&id_token, &settings, &pending.nonce) {
                Ok(claims) => match identity_from_claims(&claims, &settings) {
                    Ok(identity) => identity,
                    Err(error) => {
                        tracing::warn!("OIDC login failed from {ip}: {error}");
                        return refuse(
                            &state,
                            &headers,
                            &ip,
                            &user_agent,
                            "invalid_token",
                            "(oidc)",
                        )
                        .await;
                    }
                },
                Err(error) => {
                    tracing::warn!("OIDC login failed from {ip}: {error}");
                    return refuse(
                        &state,
                        &headers,
                        &ip,
                        &user_agent,
                        "invalid_token",
                        "(oidc)",
                    )
                    .await;
                }
            },
            Err(error) => {
                tracing::warn!("OIDC login failed from {ip}: {error}");
                return refuse(
                    &state,
                    &headers,
                    &ip,
                    &user_agent,
                    "invalid_token",
                    "(oidc)",
                )
                .await;
            }
        },
        Err(error) => {
            tracing::warn!("OIDC login failed from {ip}: {error}");
            return refuse(
                &state,
                &headers,
                &ip,
                &user_agent,
                "invalid_token",
                "(oidc)",
            )
            .await;
        }
    };

    let user = match resolve_identity(&state, &settings, &identity).await {
        Ok(user) => user,
        Err(ResolveFailure::Disabled) => {
            tracing::warn!("OIDC login refused for a disabled identity");
            return refuse(&state, &headers, &ip, &user_agent, "disabled", &identity).await;
        }
        Err(ResolveFailure::Refused) => {
            tracing::warn!("OIDC login refused for a configured identity");
            return refuse(&state, &headers, &ip, &user_agent, "refused", &identity).await;
        }
        Err(ResolveFailure::Unavailable) => {
            tracing::warn!("OIDC login failed while resolving the account");
            return refuse(&state, &headers, &ip, &user_agent, "unavailable", &identity).await;
        }
    };

    // Same rule as the password login: a viewer-only route never mints a
    // master session.
    if user.role == "master"
        && headers
            .get("x-viewer-only")
            .and_then(|value| value.to_str().ok())
            .map(|value| value.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    {
        return refuse(&state, &headers, &ip, &user_agent, "refused", &identity).await;
    }

    let token = match state
        .create_session(
            &user.username,
            &user.role,
            user.allowed_accounts,
            user.allowed_chat_refs,
            user.no_download,
            None,
        )
        .await
    {
        Ok(token) => token,
        Err(error) => {
            tracing::warn!("OIDC login failed while creating a session: {error}");
            return refuse(&state, &headers, &ip, &user_agent, "unavailable", &identity).await;
        }
    };

    let mut response = redirect_response("/");
    let max_age = state.cfg.auth_session_days * 86400;
    append_cookie(
        &mut response,
        format!(
            "viewer_auth={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{}",
            secure_suffix(state::secure_cookies(&headers))
        ),
    );
    append_cookie(
        &mut response,
        format!(
            "{SESSION_COOKIE}=1; Path=/api/logout; HttpOnly; SameSite=Lax; Max-Age={max_age}{}",
            secure_suffix(state::secure_cookies(&headers))
        ),
    );
    append_cookie(
        &mut response,
        format!(
            "{STATE_COOKIE}=; Path=/api/oidc; HttpOnly; SameSite=Lax; Max-Age=0{}",
            secure_suffix(state::secure_cookies(&headers))
        ),
    );
    state
        .audit(
            &user.username,
            &user.role,
            "login_success",
            "/api/oidc/callback",
            Some(&ip),
            Some(&user_agent),
        )
        .await;
    response
}

async fn refuse(
    state: &AppState,
    headers: &HeaderMap,
    ip: &str,
    user_agent: &str,
    code: &str,
    who: &str,
) -> Response {
    state.record_login_attempt(ip).await;
    state
        .audit(
            who,
            "unknown",
            "login_failed",
            "/api/oidc/callback",
            Some(ip),
            Some(user_agent),
        )
        .await;
    let mut response = redirect_response(&format!("/?sso_error={code}"));
    append_cookie(
        &mut response,
        format!(
            "{STATE_COOKIE}=; Path=/api/oidc; HttpOnly; SameSite=Lax; Max-Age=0{}",
            secure_suffix(state::secure_cookies(headers))
        ),
    );
    response
}

fn secure_suffix(secure: bool) -> &'static str {
    if secure { "; Secure" } else { "" }
}

fn redirect_response(location: &str) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    if let Ok(value) = HeaderValue::from_str(location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

fn append_cookie(response: &mut Response, cookie: String) {
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
}
