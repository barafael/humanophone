use anyhow::Context;
use rustls::pki_types::{CertificateDer, pem::PemObject};
use rustls::{ClientConfig, RootCertStore};
use std::{path::Path, sync::Arc};
use tokio_tungstenite::Connector;

/// TLS for `wss://` URLs: the usual web roots, plus `ca` if given.
/// `None` for plain `ws://`.
pub fn connector(url: &str, ca: Option<&Path>) -> anyhow::Result<Option<Connector>> {
    if !url.starts_with("wss://") {
        return Ok(None);
    }
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(ca) = ca {
        let certs = CertificateDer::pem_file_iter(ca)
            .with_context(|| format!("cannot read CA file {}", ca.display()))?;
        for cert in certs {
            roots.add(cert.context("bad certificate in CA file")?)?;
        }
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Some(Connector::Rustls(Arc::new(config))))
}
