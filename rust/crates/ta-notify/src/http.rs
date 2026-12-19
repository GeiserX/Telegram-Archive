use std::time::Duration;

use reqwest::{Client, Method, StatusCode, Url, header::HeaderMap};
use tokio::time::timeout;

use crate::ConfigError;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub(crate) struct Endpoint {
    client: Client,
    method: Method,
    url: Url,
    headers: HeaderMap,
}

impl Endpoint {
    pub(crate) fn new(method: Method, url: &str, headers: HeaderMap) -> Result<Self, ConfigError> {
        Self::build(method, url, headers, false)
    }

    pub(crate) fn webhook(
        method: Method,
        url: &str,
        headers: HeaderMap,
    ) -> Result<Self, ConfigError> {
        Self::build(method, url, headers, true)
    }

    fn build(
        method: Method,
        url: &str,
        headers: HeaderMap,
        webhook: bool,
    ) -> Result<Self, ConfigError> {
        let url = Url::parse(url).map_err(|_| ConfigError::HttpEndpoint)?;
        if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
            return Err(ConfigError::HttpEndpoint);
        }
        let mut ca = None;
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(REQUEST_TIMEOUT)
            .timeout(REQUEST_TIMEOUT);
        // External webhooks follow the deployment's proxy and CA settings.
        // The internal viewer request must always stay on its direct route.
        if webhook {
            // Lowercase first, as in Python's urllib: a set but empty lowercase
            // value means no proxy. Every process value comes before any .env value.
            let setting = |name: &str| {
                ta_config::environment::first_var(&[name.to_ascii_lowercase().as_str(), name])
            };
            let name = if url.scheme() == "https" {
                "HTTPS_PROXY"
            } else {
                "HTTP_PROXY"
            };
            if let Some(proxy) = setting(name).or_else(|| setting("ALL_PROXY")) {
                let proxy = reqwest::Proxy::all(proxy)
                    .map_err(|_| ConfigError::HttpEndpoint)?
                    .no_proxy(
                        // Lowercase first here too, as in Python's urllib.
                        ta_config::environment::first_var(&["no_proxy", "NO_PROXY"])
                            .and_then(|s| reqwest::NoProxy::from_string(&s)),
                    );
                builder = builder.proxy(proxy);
            }
            if url.scheme() == "https" {
                ca = ta_config::environment::var_os("SSL_CERT_FILE").filter(|s| !s.is_empty());
            }
        }
        let tls = ta_http::tls_config(ca.as_deref().map(std::path::Path::new))
            .ok_or(ConfigError::HttpEndpoint)?;
        let client = builder
            .tls_backend_preconfigured(tls)
            .build()
            .map_err(|_| ConfigError::HttpEndpoint)?;
        Ok(Self {
            client,
            method,
            url,
            headers,
        })
    }

    async fn post(&self, body: &str) -> Result<reqwest::Response, ()> {
        self.client
            .request(self.method.clone(), self.url.clone())
            .headers(self.headers.clone())
            .body(body.to_owned())
            .send()
            .await
            .map_err(|_| ())
    }

    // Final headers acknowledge an event. A stalled or truncated response
    // body after acceptance must never cause a duplicate delivery.
    pub(crate) async fn send_headers(&self, body: &str) -> Result<StatusCode, ()> {
        timeout(REQUEST_TIMEOUT, async {
            Ok(self.post(body).await?.status())
        })
        .await
        .map_err(|_| ())?
    }

    pub(crate) async fn send(&self, body: &str) -> Result<StatusCode, ()> {
        timeout(REQUEST_TIMEOUT, async {
            let mut response = self.post(body).await?;
            // Drain without retaining the response. An interrupted read is a transport failure.
            while response.chunk().await.map_err(|_| ())?.is_some() {}
            Ok(response.status())
        })
        .await
        .map_err(|_| ())?
    }
}
