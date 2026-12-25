//! Provider transport, discovery and verification. Only the selected identity
//! leaves this module. The viewer never stores provider tokens.
use super::Oidc;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use chrono::TimeDelta;
use openidconnect::{
    AdditionalClaims, ClaimsVerificationError, ClientId, ClientSecret, CsrfToken,
    EmptyExtraTokenFields, EndSessionUrl, HttpRequest, HttpResponse, IdTokenFields,
    IdTokenVerifier, IssuerUrl, JsonWebKeySetUrl, LogoutRequest, Nonce, PkceCodeChallenge,
    PostLogoutRedirectUrl, RedirectUrl,
    core::{
        CoreClientAuthMethod, CoreGenderClaim, CoreJsonWebKeySet,
        CoreJweContentEncryptionAlgorithm, CoreJwsSigningAlgorithm,
    },
    http,
    url::Url,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    io,
    path::Path,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use unicode_general_category::{GeneralCategory as Category, get_general_category};

// CoreClient drops unknown claims. Keep them for OIDC_USERNAME_CLAIM, using
// the same typed token parser and signature verifier for every claim.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct ExtraClaims(HashMap<String, Value>);
impl AdditionalClaims for ExtraClaims {}
type Fields = IdTokenFields<
    ExtraClaims,
    EmptyExtraTokenFields,
    CoreGenderClaim,
    CoreJweContentEncryptionAlgorithm,
    CoreJwsSigningAlgorithm,
>;
// The viewer needs only these discovery fields. Some providers return
// just an ID token from the code exchange, with no OAuth access token.
#[derive(Deserialize)]
struct Document {
    issuer: IssuerUrl,
    authorization_endpoint: Url,
    token_endpoint: Url,
    end_session_endpoint: Option<EndSessionUrl>,
    token_endpoint_auth_methods_supported: Option<Vec<CoreClientAuthMethod>>,
    jwks_uri: Option<JsonWebKeySetUrl>,
    id_token_signing_alg_values_supported: Option<Vec<CoreJwsSigningAlgorithm>>,
}

#[derive(Clone)]
pub(super) struct Provider {
    issuer: IssuerUrl,
    keys: CoreJsonWebKeySet,
    jwks: Option<JsonWebKeySetUrl>,
    algorithms: Vec<CoreJwsSigningAlgorithm>,
    authorize: Url,
    token: Url,
    post: bool,
    logout: Option<Url>,
}

struct Cached {
    until: Instant,
    provider: Option<Arc<Provider>>,
}

#[derive(Default)]
pub(super) struct Discovery {
    cached: Mutex<Option<Cached>>,
    // Last forced key refresh. Lock only while holding `cached`.
    refreshed: Mutex<Option<Instant>>,
    http: OnceLock<Option<reqwest::Client>>,
    #[cfg(test)]
    pub(crate) mock: Option<Arc<dyn Fn(HttpRequest) -> HttpResponse + Send + Sync>>,
}

pub(crate) fn client(ca: Option<&Path>) -> Option<reqwest::ClientBuilder> {
    let client = reqwest::Client::builder()
        .tls_backend_preconfigured(ta_http::tls_config(ca)?)
        .user_agent(ta_http::USER_AGENT)
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10));
    Some(client)
}

impl<'a> openidconnect::AsyncHttpClient<'a> for Discovery {
    type Error = io::Error;
    type Future = std::pin::Pin<Box<dyn Future<Output = io::Result<HttpResponse>> + Send + 'a>>;

    fn call(&'a self, request: HttpRequest) -> Self::Future {
        // Only the signing keys come through here. A provider that signs with
        // the client secret can publish `{}`: that is an empty key set. Any
        // other document without `keys`, such as an error page, stays an
        // error and does not replace the keys read before.
        Box::pin(async move {
            let mut response = self.send(request).await?;
            if response.status() == http::StatusCode::OK
                && serde_json::from_slice::<HashMap<String, Value>>(response.body())
                    .is_ok_and(|set| set.is_empty())
            {
                *response.body_mut() = br#"{"keys":[]}"#.to_vec();
            }
            Ok(response)
        })
    }
}

impl Discovery {
    async fn send(&self, request: HttpRequest) -> io::Result<HttpResponse> {
        if request.uri().scheme_str() != Some("https") {
            return Err(io::Error::other("HTTPS required"));
        }
        #[cfg(test)]
        if let Some(mock) = &self.mock {
            return Ok(mock(request));
        }
        let client = self
            .http
            .get_or_init(|| {
                let ca = ta_config::environment::var_os("SSL_CERT_FILE").filter(|v| !v.is_empty());
                client(ca.as_deref().map(Path::new))?.build().ok()
            })
            .as_ref()
            .ok_or_else(|| io::Error::other("HTTP client unavailable"))?;
        let mut response = client
            .execute(request.try_into().map_err(io::Error::other)?)
            .await
            .map_err(io::Error::other)?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(io::Error::other)? {
            if bytes.len() + chunk.len() > 1_000_000 {
                return Err(io::Error::other("oversized response"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let mut result = HttpResponse::new(bytes);
        *result.status_mut() = response.status();
        *result.headers_mut() = std::mem::take(response.headers_mut());
        Ok(result)
    }
}

impl Oidc {
    async fn discover(&self) -> Result<Arc<Provider>, String> {
        // Share one in-flight lookup, including during the outage backoff.
        let mut cached = self.discovery.cached.lock().await;
        if let Some(entry) = &*cached
            && Instant::now() < entry.until
        {
            return entry.provider.clone().ok_or_else(|| {
                "Single sign-on provider is unavailable, try again shortly".to_owned()
            });
        }
        let result = self.fetch().await.map(Arc::new);
        let (ttl, provider) = match &result {
            Ok(provider) => (3600, Some(provider.clone())),
            Err(_) => (30, None),
        };
        *cached = Some(Cached {
            until: Instant::now() + Duration::from_secs(ttl),
            provider,
        });
        result
    }

    async fn fetch(&self) -> Result<Provider, String> {
        let issuer = IssuerUrl::new(self.issuer.clone())
            .map_err(|_| "Single sign-on OIDC_ISSUER is not a valid URL".to_owned())?;
        if issuer.url().scheme() != "https" {
            return Err("Single sign-on endpoints must use https".to_owned());
        }
        let redirect = RedirectUrl::new(self.redirect.clone())
            .map_err(|_| "Single sign-on OIDC_REDIRECT_URI is not a valid URL".to_owned())?;
        let url = issuer
            .join(".well-known/openid-configuration")
            .map_err(|_| "Single sign-on discovery URL is invalid".to_owned())?;
        let request = http::Request::get(url.as_str())
            .header("Accept", "application/json")
            .body(Vec::new())
            .map_err(|_| "Single sign-on discovery request could not be built".to_owned())?;
        let response = self.discovery.send(request).await.map_err(|e| {
            if e.to_string().contains("HTTPS required") {
                "Single sign-on endpoints must use https".to_owned()
            } else {
                "Single sign-on provider request failed".to_owned()
            }
        })?;
        if response.status() != http::StatusCode::OK {
            return Err(format!(
                "Single sign-on provider request failed (HTTP {})",
                response.status().as_u16()
            ));
        }
        let metadata: Document = serde_json::from_slice(response.body()).map_err(|_| {
            "Single sign-on provider returned an incomplete configuration".to_owned()
        })?;
        // Python strips the configured trailing slash. Preserve the provider's
        // exact spelling for the subsequent signed ID token issuer check.
        if metadata.issuer.as_str().trim_end_matches('/') != self.issuer {
            return Err("Single sign-on provider issuer does not match OIDC_ISSUER".to_owned());
        }
        if metadata.authorization_endpoint.scheme() != "https"
            || metadata.token_endpoint.scheme() != "https"
        {
            return Err("Single sign-on endpoints must use https".to_owned());
        }
        // A provider without a key set may only sign with the shared secret.
        // Never accept an unsigned ID token or use public keys for HMAC.
        let jwks = metadata.jwks_uri.clone();
        let (keys, algorithms) = match metadata.jwks_uri {
            Some(uri) => {
                if uri.url().scheme() != "https" {
                    return Err("Single sign-on endpoints must use https".to_owned());
                }
                let keys = CoreJsonWebKeySet::fetch_async(&uri, &self.discovery)
                    .await
                    .map_err(|_| "Single sign-on signing key fetch failed".to_owned())?;
                let algs = metadata
                    .id_token_signing_alg_values_supported
                    .ok_or_else(|| {
                        "Single sign-on provider returned an incomplete configuration".to_owned()
                    })?;
                (keys, algs)
            }
            None => {
                let hs = CoreJwsSigningAlgorithm::HmacSha256;
                if self.secret.len() < 32
                    || metadata
                        .id_token_signing_alg_values_supported
                        .as_ref()
                        .is_some_and(|v| !v.contains(&hs))
                {
                    return Err(
                        "Single sign-on provider returned an incomplete configuration".to_owned(),
                    );
                }
                (CoreJsonWebKeySet::default(), vec![hs])
            }
        };
        let id = ClientId::new(self.client_id.clone());
        let logout = metadata
            .end_session_endpoint
            .clone()
            .filter(|u| u.url().scheme() == "https")
            .and_then(|endpoint| {
                let mut back = redirect.url().clone();
                let path = back
                    .path()
                    .strip_suffix(super::CALLBACK)
                    .unwrap_or(back.path());
                back.set_path(&format!("{}/", path.trim_end_matches('/')));
                back.set_query(None);
                back.set_fragment(None);
                Some(
                    LogoutRequest::from(endpoint)
                        .set_client_id(id.clone())
                        .set_post_logout_redirect_uri(PostLogoutRedirectUrl::new(back.into()).ok()?)
                        .http_get_url(),
                )
            });
        let post = metadata
            .token_endpoint_auth_methods_supported
            .is_some_and(|methods| {
                methods.contains(&CoreClientAuthMethod::ClientSecretPost)
                    && !methods.contains(&CoreClientAuthMethod::ClientSecretBasic)
            });
        Ok(Provider {
            issuer: metadata.issuer,
            keys,
            jwks,
            algorithms,
            authorize: metadata.authorization_endpoint,
            token: metadata.token_endpoint,
            post,
            logout,
        })
    }

    /// Fetch the signing keys again after a provider rotates them, without
    /// waiting for the hourly discovery. At most one forced fetch a minute,
    /// so tokens with unknown keys cannot drive traffic to the provider.
    async fn refresh_keys(&self, stale: &Arc<Provider>) -> Option<Arc<Provider>> {
        let uri = stale.jwks.as_ref()?;
        let mut cached = self.discovery.cached.lock().await;
        if let Some(entry) = &*cached
            && Instant::now() < entry.until
            && let Some(current) = &entry.provider
            && !Arc::ptr_eq(current, stale)
        {
            // Another login refreshed or rediscovered in the meantime.
            return Some(current.clone());
        }
        let mut last = self.discovery.refreshed.lock().await;
        if last.is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
            return None;
        }
        *last = Some(Instant::now());
        let keys = CoreJsonWebKeySet::fetch_async(uri, &self.discovery)
            .await
            .ok()?;
        let fresh = Arc::new(Provider {
            keys,
            ..Provider::clone(stale)
        });
        if let Some(entry) = cached.as_mut()
            && entry
                .provider
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, stale))
        {
            entry.provider = Some(fresh.clone());
        }
        Some(fresh)
    }

    pub(crate) async fn logout_url(&self) -> Option<String> {
        match self.discover().await {
            Ok(provider) => Some(provider.logout.as_ref()?.to_string()),
            Err(err) => {
                crate::log::warn(format!("OIDC discovery failed at logout: {err}"));
                None
            }
        }
    }

    pub(super) async fn authorize(&self) -> Result<(Url, super::Pending), String> {
        let provider = self.discover().await?;
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256_len(48);
        let state = CsrfToken::new_random_len(24);
        let nonce = Nonce::new_random_len(24);
        let mut url = provider.authorize.clone();
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", &self.redirect)
            .append_pair("scope", &self.scopes)
            .append_pair("state", state.secret())
            .append_pair("nonce", nonce.secret())
            .append_pair("code_challenge", challenge.as_str())
            .append_pair("code_challenge_method", "S256");
        Ok((
            url,
            super::Pending {
                s: state.into_secret(),
                n: nonce.into_secret(),
                v: verifier.into_secret(),
                e: crate::now() as u64 + super::TTL,
            },
        ))
    }

    pub(super) async fn exchange(
        &self,
        pending: super::Pending,
        code: String,
    ) -> Result<String, String> {
        let provider = self.discover().await?;
        let request = {
            let mut fields = form_urlencoded::Serializer::new(String::new());
            fields
                .append_pair("grant_type", "authorization_code")
                .append_pair("code", &code)
                .append_pair("redirect_uri", &self.redirect)
                .append_pair("code_verifier", &pending.v);
            let mut req = http::Request::post(provider.token.as_str())
                .header("Content-Type", "application/x-www-form-urlencoded")
                .header("Accept", "application/json");
            if provider.post {
                fields
                    .append_pair("client_id", &self.client_id)
                    .append_pair("client_secret", &self.secret);
            } else {
                let encode = |value: &str| {
                    form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>()
                };
                let pair = format!("{}:{}", encode(&self.client_id), encode(&self.secret));
                req = req.header("Authorization", format!("Basic {}", STANDARD.encode(pair)));
            }
            req.body(fields.finish().into_bytes())
                .map_err(|_| "Single sign-on token request could not be built".to_owned())?
        };
        let response = self
            .discovery
            .send(request)
            .await
            .map_err(|_| "Single sign-on provider request failed".to_owned())?;
        if response.status() != http::StatusCode::OK {
            return Err(format!(
                "Single sign-on provider request failed (HTTP {})",
                response.status().as_u16()
            ));
        }
        let token: Fields = serde_json::from_slice(response.body())
            .map_err(|_| "Single sign-on provider returned no ID token".to_owned())?;
        let verifier = |provider: &Provider| {
            IdTokenVerifier::new_confidential_client(
                ClientId::new(self.client_id.clone()),
                ClientSecret::new(self.secret.clone()),
                provider.issuer.clone(),
                provider.keys.clone(),
            )
            .set_allowed_algs(provider.algorithms.clone())
            .set_time_fn(|| ta_clock::now() - TimeDelta::seconds(60))
            // The verifier always requires our client ID. Accept additional
            // audiences only with the authorized party check immediately below.
            .set_other_audience_verifier_fn(|_| true)
        };
        let id_token = token
            .id_token()
            .ok_or_else(|| "Single sign-on provider returned no ID token".to_owned())?;
        // The verifier panics on an HMAC signature of another length.
        let hmac = match id_token.signing_alg() {
            Ok(CoreJwsSigningAlgorithm::HmacSha256) => Some(32),
            Ok(CoreJwsSigningAlgorithm::HmacSha384) => Some(48),
            Ok(CoreJwsSigningAlgorithm::HmacSha512) => Some(64),
            _ => None,
        };
        if let Some(length) = hmac {
            let token = id_token.to_string();
            let signature = token.rsplit('.').next().unwrap_or_default();
            if URL_SAFE_NO_PAD.decode(signature).map(|s| s.len()) != Ok(length) {
                return Err("ID token signature verification failed".to_owned());
            }
        }
        let nonce = Nonce::new(pending.n);
        let first = verifier(&provider);
        let claims = match id_token.claims(&first, &nonce) {
            Ok(claims) => claims,
            // The provider may have rotated its keys, with or without a key
            // ID. Verify the same token once more against a fresh key set.
            // Every claim check still applies, and the code is not reused.
            Err(ClaimsVerificationError::SignatureVerification(_)) => {
                let fresh = self
                    .refresh_keys(&provider)
                    .await
                    .ok_or_else(|| "ID token signature verification failed".to_owned())?;
                id_token
                    .claims(&verifier(&fresh), &nonce)
                    .map_err(|_| "ID token verification failed".to_owned())?
            }
            Err(ClaimsVerificationError::Expired(_)) => {
                return Err("ID token expired".to_owned());
            }
            Err(ClaimsVerificationError::InvalidNonce(_)) => {
                return Err("ID token nonce mismatch".to_owned());
            }
            Err(ClaimsVerificationError::InvalidIssuer(_)) => {
                return Err("ID token issuer mismatch".to_owned());
            }
            Err(ClaimsVerificationError::InvalidAudience(_)) => {
                return Err("ID token audience mismatch".to_owned());
            }
            Err(_) => return Err("ID token verification failed".to_owned()),
        };
        if (claims.audiences().len() > 1 || claims.authorized_party().is_some())
            && claims.authorized_party().map(|p| p.as_str()) != Some(&self.client_id)
        {
            return Err("ID token audience mismatch".to_owned());
        }
        if self.claim == "email" && claims.email_verified() == Some(false) {
            return Err("The provider has not verified this email address".to_owned());
        }
        let values = serde_json::to_value(claims).map_err(|_| "Malformed ID token".to_owned())?;
        let name = values
            .get(&self.claim)
            .and_then(Value::as_str)
            .ok_or_else(|| "Single sign-on provider returned no usable username claim".to_owned())?
            .trim()
            .to_lowercase();
        if name.is_empty()
            || name.chars().count() > 254
            || name.chars().any(|c| {
                c != ' '
                    && matches!(
                        get_general_category(c),
                        Category::Control
                            | Category::Format
                            | Category::PrivateUse
                            | Category::Unassigned
                            | Category::SpaceSeparator
                            | Category::LineSeparator
                            | Category::ParagraphSeparator
                    )
            })
        {
            return Err("Single sign-on provider returned no usable username claim".to_owned());
        }
        Ok(name)
    }
}
