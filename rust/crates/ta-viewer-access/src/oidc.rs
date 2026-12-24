pub(crate) mod provider;

use super::{
    Access, Config, Failure, RequestInfo,
    config::cookie,
    now, routes,
    store::{self, Login},
};
use axum::{
    extract::{Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ring::hmac;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub(super) const CALLBACK: &str = "/api/oidc/callback";
const TTL: u64 = 600;
const DISABLED: Failure = Failure::fixed(404, "Single sign-on is not configured");

pub(super) struct Oidc {
    issuer: String,
    client_id: String,
    secret: String,
    redirect: String,
    scopes: String,
    claim: String,
    pub admins: HashSet<String>,
    mapping: HashMap<String, String>,
    all: bool,
    discovery: provider::Discovery,
}

// Match the Python viewer's signed cookie, including the short JSON keys.
#[derive(Deserialize, Serialize)]
struct Pending {
    s: String,
    n: String,
    v: String,
    e: u64,
}

impl Oidc {
    pub(crate) fn issuer_for_log(&self) -> String {
        match reqwest::Url::parse(&self.issuer) {
            Ok(mut url) => {
                let _ = url.set_username("");
                let _ = url.set_password(None);
                url.set_query(None);
                url.set_fragment(None);
                url.as_str().trim_end_matches('/').to_owned()
            }
            Err(_) => "(invalid issuer URL)".to_owned(),
        }
    }

    pub(super) fn from_vars(get: impl Fn(&str) -> String) -> Option<Self> {
        let issuer = get("OIDC_ISSUER").trim_end_matches('/').to_owned();
        let client_id = get("OIDC_CLIENT_ID");
        let secret = get("OIDC_CLIENT_SECRET");
        let redirect = get("OIDC_REDIRECT_URI");
        if issuer.is_empty() || client_id.is_empty() || secret.is_empty() || redirect.is_empty() {
            return None;
        }
        let defaulted = |key, default: &str| {
            let value = get(key);
            if value.is_empty() {
                default.to_owned()
            } else {
                value
            }
        };
        Some(Self {
            issuer,
            client_id,
            secret,
            redirect,
            scopes: defaulted("OIDC_SCOPES", "openid email profile"),
            claim: defaulted("OIDC_USERNAME_CLAIM", "email"),
            admins: get("OIDC_ADMIN_USERS")
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_lowercase)
                .collect(),
            mapping: get("OIDC_USER_MAP")
                .split(',')
                .filter_map(|s| s.split_once('='))
                .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_owned()))
                .filter(|(k, v)| !k.is_empty() && !v.is_empty())
                .collect(),
            all: get("OIDC_DEFAULT_ACCESS").eq_ignore_ascii_case("all"),
            discovery: provider::Discovery::default(),
        })
    }

    #[cfg(test)]
    pub(crate) fn mock(
        &mut self,
        mock: impl Fn(openidconnect::HttpRequest) -> openidconnect::HttpResponse + Send + Sync + 'static,
    ) {
        self.discovery.mock = Some(std::sync::Arc::new(mock));
    }

    fn signing_key(&self) -> hmac::Key {
        hmac::Key::new(hmac::HMAC_SHA256, self.secret.as_bytes())
    }

    fn sign(&self, pending: &Pending) -> String {
        // Match json.dumps separators in existing pending-login cookies.
        let quote = |value: &str| serde_json::to_string(value).expect("serializable string");
        let body = B64.encode(format!(
            r#"{{"s": {}, "n": {}, "v": {}, "e": {}}}"#,
            quote(&pending.s),
            quote(&pending.n),
            quote(&pending.v),
            pending.e
        ));
        let tag = hmac::sign(&self.signing_key(), body.as_bytes());
        format!("{body}.{}", B64.encode(tag))
    }

    fn pending(&self, value: &str, state: &str) -> Option<Pending> {
        let (body, mac) = value.split_once('.')?;
        hmac::verify(&self.signing_key(), body.as_bytes(), &B64.decode(mac).ok()?).ok()?;
        let pending: Pending = serde_json::from_slice(&B64.decode(body).ok()?).ok()?;
        (pending.e as f64 > now() && !state.is_empty() && routes::same(state, &pending.s))
            .then_some(pending)
    }

    fn account<'a>(
        &'a self,
        cfg: &'a Config,
        identity: &'a str,
        viewer_only: bool,
    ) -> Option<Login<'a>> {
        let mapped = self.mapping.get(identity);
        let master = cfg.master.to_lowercase();
        if mapped.is_some_and(|name| name.to_lowercase() == master) {
            return (!viewer_only).then_some(Login::Master(&cfg.master));
        }
        if self.admins.contains(identity) {
            return (!viewer_only).then_some(Login::Master(identity));
        }
        if mapped.is_none()
            && (identity == master
                || identity == "anonymous"
                || identity.starts_with("token:")
                || cfg
                    .admins
                    .iter()
                    .chain(self.mapping.values())
                    .any(|name| name.to_lowercase() == identity))
        {
            return None;
        }
        Some(Login::Oidc {
            username: mapped.map_or(identity, String::as_str),
            mapped: mapped.is_some(),
            all: self.all,
        })
    }
}

fn redirect(location: &str) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
}

fn clear_state(response: &mut Response) {
    response.headers_mut().append(
        header::SET_COOKIE,
        routes::expire("oidc_state", "/api/oidc"),
    );
}

fn failure(code: &'static str) -> Response {
    let mut response = redirect(&format!("/?sso_error={code}"));
    clear_state(&mut response);
    response
}

pub(super) async fn login(State(auth): State<Access>, req: Request) -> Result<Response, Failure> {
    let oidc = auth.cfg.oidc.as_ref().ok_or(DISABLED)?;
    let meta = RequestInfo::read(&req, &auth.cfg);
    if auth.attempt(&meta.ip, false, false).is_err() {
        return Ok(failure("rate_limited"));
    }
    let (url, pending) = match oidc.authorize().await {
        Ok(result) => result,
        Err(err) => {
            crate::log::warn(format!("OIDC discovery failed: {err}"));
            let _ = auth.attempt(&meta.ip, true, false);
            return Ok(failure("provider_unavailable"));
        }
    };
    let mut response = redirect(url.as_str());
    routes::set_cookie(
        &mut response,
        "oidc_state",
        &oidc.sign(&pending),
        "/api/oidc",
        TTL,
        meta.secure,
    );
    Ok(response)
}

pub(super) async fn callback(
    State(auth): State<Access>,
    req: Request,
) -> Result<Response, Failure> {
    let oidc = auth.cfg.oidc.as_ref().ok_or(DISABLED)?;
    let meta = RequestInfo::read(&req, &auth.cfg);
    if auth.attempt(&meta.ip, false, false).is_err() {
        return Ok(failure("rate_limited"));
    }
    let refuse_after = async |waits: &mut store::Waits, code: &'static str, name: &str| {
        let _ = auth.attempt(&meta.ip, true, false);
        waits
            .audit(&auth.db, &meta, name, "unknown", "login_failed", CALLBACK)
            .await;
        Ok(failure(code))
    };
    let refuse = async |code: &'static str, name: &str| {
        refuse_after(&mut store::Waits::new(&auth.db), code, name).await
    };
    let params: HashMap<_, _> =
        form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes()).collect();
    if params.get("error").is_some_and(|s| !s.is_empty()) {
        return refuse("cancelled", "(oidc)").await;
    }
    let pending =
        cookie(req.headers(), "oidc_state").and_then(|s| oidc.pending(&s, params.get("state")?));
    let (Some(pending), Some(code)) = (pending, params.get("code").filter(|s| !s.is_empty()))
    else {
        return refuse("expired", "(oidc)").await;
    };
    let identity = match oidc.exchange(pending, code.to_string()).await {
        Ok(identity) => identity,
        Err(err) => {
            let ip = meta
                .ip
                .parse::<std::net::IpAddr>()
                .map_or_else(|_| "unknown".to_owned(), |addr| addr.to_string());
            crate::log::warn(format!("OIDC login failed from {ip}: {err}"));
            return refuse("invalid_token", "(oidc)").await;
        }
    };
    let Some(login) = oidc.account(&auth.cfg, &identity, meta.viewer_only) else {
        crate::log::warn("OIDC login refused for a configured identity");
        return refuse("refused", &identity).await;
    };
    let Ok(key) = routes::session_key() else {
        return refuse("unavailable", &identity).await;
    };
    let mut waits = store::Waits::new(&auth.db);
    let user = match auth.issue(&key, login, &mut waits).await {
        Ok(user) => user,
        Err(Failure(403, "Account disabled", _)) => {
            crate::log::warn("OIDC login refused for a configured identity");
            return refuse("disabled", &identity).await;
        }
        Err(Failure::DENIED) => {
            crate::log::warn("OIDC login refused for a configured identity");
            return refuse("refused", &identity).await;
        }
        Err(_) => {
            crate::log::warn("OIDC login failed while resolving the account");
            return refuse_after(&mut waits, "unavailable", &identity).await;
        }
    };
    let mut response = redirect("/");
    routes::set_session(&mut response, &auth, &meta, &key);
    routes::set_cookie(
        &mut response,
        "oidc_session",
        "1",
        "/api/logout",
        auth.cfg.lifetime,
        meta.secure,
    );
    clear_state(&mut response);
    let (name, role) = (&user.username, user.role);
    waits
        .audit(&auth.db, &meta, name, role, "login_success", CALLBACK)
        .await;
    Ok(response)
}

#[test]
fn expired_login_state_is_rejected_even_with_a_valid_signature() {
    let oidc = Oidc::from_vars(|_| "sample".into()).unwrap();
    let value = oidc.sign(&Pending {
        s: "state".into(),
        n: "nonce".into(),
        v: "verifier".into(),
        e: now() as u64 - 1,
    });
    assert!(oidc.pending(&value, "state").is_none());
}
