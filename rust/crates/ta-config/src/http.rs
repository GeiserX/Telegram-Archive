// SPDX-License-Identifier: GPL-3.0-or-later
//! Proxy and certificate settings for outgoing HTTP clients. Every client
//! that leaves the deployment builds its route here, from the resolved
//! settings, so the webhook and the transcription client route the same way.
use crate::environment::{first_var, var_os};
use reqwest::{ClientBuilder, Url};

/// What stops the settings from configuring a client. It never holds the
/// value, because a proxy URL can carry credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// The proxy chosen for the URL is not a valid proxy URL.
    Proxy,
    /// `SSL_CERT_FILE` cannot be read or holds no PEM certificate.
    Certificates,
}

/// Route `builder` to `url` as the proxy settings say, lowercase spelling
/// first, and trust only the certificates in `SSL_CERT_FILE` when it is set.
pub fn transport(builder: ClientBuilder, url: &Url) -> Result<ClientBuilder, Problem> {
    let mut builder = builder.no_proxy();
    let setting = |name: &str| first_var(&[name.to_ascii_lowercase().as_str(), name]);
    let name = if url.scheme() == "https" {
        "HTTPS_PROXY"
    } else {
        "HTTP_PROXY"
    };
    if let Some(proxy) = setting(name).or_else(|| setting("ALL_PROXY")) {
        let proxy = reqwest::Proxy::all(proxy)
            .map_err(|_| Problem::Proxy)?
            .no_proxy(
                // The same order as reqwest's NoProxy::from_env.
                first_var(&["NO_PROXY", "no_proxy"])
                    .and_then(|s| reqwest::NoProxy::from_string(&s)),
            );
        builder = builder.proxy(proxy);
    }
    if url.scheme() == "https"
        && let Some(ca) = var_os("SSL_CERT_FILE").filter(|s| !s.is_empty())
    {
        let pem = std::fs::read(ca).map_err(|_| Problem::Certificates)?;
        let certs =
            reqwest::Certificate::from_pem_bundle(&pem).map_err(|_| Problem::Certificates)?;
        if certs.is_empty() {
            return Err(Problem::Certificates);
        }
        builder = builder.tls_built_in_root_certs(false);
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    Ok(builder)
}
