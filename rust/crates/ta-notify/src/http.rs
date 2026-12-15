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
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(5));
        // External webhooks follow the deployment's proxy and CA settings.
        // The internal viewer request must always stay on its direct route.
        if webhook {
            let setting = |name: &str| {
                ta_config::environment::var(&name.to_ascii_lowercase())
                    .or_else(|_| ta_config::environment::var(name))
                    .ok()
                    .filter(|s| !s.is_empty())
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
                        // The same order as reqwest's NoProxy::from_env.
                        ta_config::environment::var("NO_PROXY")
                            .or_else(|_| ta_config::environment::var("no_proxy"))
                            .ok()
                            .and_then(|s| reqwest::NoProxy::from_string(&s)),
                    );
                builder = builder.proxy(proxy);
            }
            if url.scheme() == "https"
                && let Some(ca) =
                    ta_config::environment::var_os("SSL_CERT_FILE").filter(|s| !s.is_empty())
            {
                let pem = std::fs::read(ca).map_err(|_| ConfigError::HttpEndpoint)?;
                let certs = reqwest::Certificate::from_pem_bundle(&pem)
                    .map_err(|_| ConfigError::HttpEndpoint)?;
                if certs.is_empty() {
                    return Err(ConfigError::HttpEndpoint);
                }
                builder = builder.tls_built_in_root_certs(false);
                for cert in certs {
                    builder = builder.add_root_certificate(cert);
                }
            }
        }
        let client = builder.build().map_err(|_| ConfigError::HttpEndpoint)?;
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
        Ok(self.post(body).await?.status())
    }

    pub(crate) async fn send(&self, body: &str) -> Result<StatusCode, ()> {
        let mut response = self.post(body).await?;
        // Drain without retaining the response. An interrupted read is a transport failure.
        while response.chunk().await.map_err(|_| ())?.is_some() {}
        Ok(response.status())
    }
}
