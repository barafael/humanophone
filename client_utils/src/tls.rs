use rustls::pki_types::{CertificateDer, pem, pem::PemObject};
use rustls::{ClientConfig, RootCertStore};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_tungstenite::Connector;

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("cannot read the CA file {}", .path.display())]
    ReadCa {
        path: PathBuf,
        #[source]
        source: pem::Error,
    },
    #[error("rustls refuses a certificate of the CA file {}", .path.display())]
    BadCa {
        path: PathBuf,
        #[source]
        source: rustls::Error,
    },
    #[error("cannot set up TLS")]
    Config(#[source] rustls::Error),
}

/// TLS for `wss://` URLs: the usual web roots, plus `ca` if given.
/// `None` for plain `ws://`.
pub fn connector(url: &str, ca: Option<&Path>) -> Result<Option<Connector>, TlsError> {
    if !url.starts_with("wss://") {
        return Ok(None);
    }
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(ca) = ca {
        let read = |source| TlsError::ReadCa {
            path: ca.into(),
            source,
        };
        for cert in CertificateDer::pem_file_iter(ca).map_err(read)? {
            roots
                .add(cert.map_err(read)?)
                .map_err(|source| TlsError::BadCa {
                    path: ca.into(),
                    source,
                })?;
        }
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(TlsError::Config)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Some(Connector::Rustls(Arc::new(config))))
}
