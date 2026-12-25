use std::time::Duration;

use reqwest::{Client, Method, StatusCode, Url, header::HeaderMap};

use crate::ConfigError;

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
            .timeout(Duration::from_secs(5));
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

    async fn post(&self, body: &str) -> Result<reqwest::Response, &'static str> {
        self.client
            .request(self.method.clone(), self.url.clone())
            .headers(self.headers.clone())
            .body(body.to_owned())
            .send()
            .await
            .map_err(|e| match e {
                e if e.is_timeout() => "Timeout",
                e if e.is_connect() => "ConnectError",
                _ => "TransportError",
            })
    }

    // Final headers acknowledge an event. A stalled or truncated response
    // body after acceptance must never cause a duplicate delivery.
    pub(crate) async fn send_headers(&self, body: &str) -> Result<StatusCode, &'static str> {
        Ok(self.post(body).await?.status())
    }

    pub(crate) async fn send(&self, body: &str) -> Result<StatusCode, ()> {
        let mut response = self.post(body).await.map_err(|_| ())?;
        // Drain without retaining the response. An interrupted read is a transport failure.
        while response.chunk().await.map_err(|_| ())?.is_some() {}
        Ok(response.status())
    }
}
