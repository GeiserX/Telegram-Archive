//! Keep reqwest 0.12's ring provider, WebPKI roots and HTTP/1.1 ALPN.
use rustls::{
    ClientConfig, RootCertStore,
    crypto::ring,
    pki_types::{CertificateDer, pem::PemObject},
};
use std::path::Path;
/// Many servers refuse a request that names no client.
pub use ta_export::USER_AGENT;

fn roots(pem: Option<&[u8]>) -> Option<RootCertStore> {
    let Some(pem) = pem else {
        return Some(webpki_roots::TLS_SERVER_ROOTS.iter().cloned().collect());
    };
    // SSL_CERT_FILE replaces the bundled roots. Reject the entire bundle on error.
    let mut store = RootCertStore::empty();
    for cert in CertificateDer::pem_reader_iter(pem) {
        store.add(cert.ok()?).ok()?;
    }
    (!store.is_empty()).then_some(store)
}

/// Supply this config to reqwest before building the client, including for HTTPS proxies.
pub fn tls_config(ca: Option<&Path>) -> Option<ClientConfig> {
    let pem = ca.map(std::fs::read).transpose().ok()?;
    #[allow(deprecated, reason = "Keep the existing ring-only TLS provider")]
    let provider = ring::default_provider();
    let mut config = ClientConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .ok()?
        .with_root_certificates(roots(pem.as_deref())?)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Some(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};

    #[test]
    fn https_client_builds_with_ring() {
        let config = tls_config(None).unwrap();
        let groups = &config.crypto_provider().kx_groups;
        assert_eq!(groups.len(), ring::DEFAULT_KX_GROUPS.len());
        for (actual, expected) in groups.iter().zip(ring::DEFAULT_KX_GROUPS) {
            assert!(std::ptr::addr_eq(*actual, *expected));
        }
        assert_eq!(config.alpn_protocols, [b"http/1.1"]);
        let client = reqwest::Client::builder()
            .tls_backend_preconfigured(config)
            .https_only(true)
            .build()
            .unwrap();
        client.get("https://example.invalid/").build().unwrap();
    }

    #[test]
    fn custom_bundle_replaces_webpki_and_fails_closed() {
        assert_eq!(roots(None).unwrap().roots, webpki_roots::TLS_SERVER_ROOTS);
        let cert = STANDARD.encode(&webpki_root_certs::TLS_SERVER_ROOT_CERTS[0]);
        let pem = format!("-----BEGIN CERTIFICATE-----\n{cert}\n-----END CERTIFICATE-----\n");
        assert_eq!(roots(Some(pem.as_bytes())).unwrap().len(), 1);
        assert!(roots(Some(b"")).is_none());
        let bad = format!("{pem}-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n");
        assert!(roots(Some(bad.as_bytes())).is_none());
    }
}
