//! The server: an actor graph behind one websocket endpoint.
//!
//! ```text
//! connections ─▶ Registry ─▶ Choir ⇄ ChordNamer
//!      ▲                       │
//!      └────── outboxes ───────┘
//! ```
//!
//! Every arrow is a bounded `mpsc`, except the outboxes (unbounded, so one
//! slow phone can't stall the choir) and the choir ⇄ namer pair (`watch`,
//! latest value only, which cannot seize).

pub mod choir;
pub mod connection;
pub mod namer;
pub mod registry;

use choir::Choir;
use dioxus::fullstack::axum::Router;
use morivar::ServerMsg;
use namer::ChordNamer;
use registry::{Registry, RegistryMsg};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use tokio::sync::{mpsc, watch};

pub type ConnId = u32;
/// Everything a connection's writer will send to its client.
pub type Outbox = mpsc::UnboundedSender<ServerMsg>;
/// The registry's inbox: where a new connection reports.
pub type RegistryTx = mpsc::Sender<RegistryMsg>;

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("cannot listen on {addr}")]
    Bind {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot load the TLS certificate {} and key {}", .cert.display(), .key.display())]
    Tls {
        cert: PathBuf,
        key: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("serving failed")]
    Serve(#[source] std::io::Error),
}

/// Starts the actors; the registry's inbox is what connections need.
pub fn start() -> RegistryTx {
    let (registry_tx, registry_rx) = mpsc::channel(256);
    let (choir_tx, choir_rx) = mpsc::channel(256);
    let (sounding_tx, sounding_rx) = watch::channel(Vec::new());
    let (names_tx, names_rx) = watch::channel(None);
    tokio::spawn(Registry::default().event_loop(registry_rx, choir_tx));
    tokio::spawn(Choir::default().event_loop(choir_rx, sounding_tx, names_rx));
    tokio::spawn(ChordNamer::default().event_loop(sounding_rx, names_tx));
    registry_tx
}

/// Serves `router` where dx says (`IP`, `PORT`), with TLS if
/// `HUMANOPHONE_TLS_CERT` and `HUMANOPHONE_TLS_KEY` name PEM files.
/// (`dioxus::serve` would do, but sets neither TCP_NODELAY nor TLS.)
pub async fn listen(router: Router) -> Result<(), ServeError> {
    let addr = dioxus::cli_config::fullstack_address_or_localhost();
    match tls_from_env() {
        Some((cert, key)) => serve_tls(addr, router, &cert, &key).await,
        None => serve_plain(addr, router).await,
    }
}

fn tls_from_env() -> Option<(PathBuf, PathBuf)> {
    let cert = std::env::var_os("HUMANOPHONE_TLS_CERT")?;
    let key = std::env::var_os("HUMANOPHONE_TLS_KEY")?;
    Some((cert.into(), key.into()))
}

/// Nagle's algorithm off: otherwise TCP holds back tiny packets (our 2–3
/// byte notes) for up to ~40 ms waiting to batch them.
async fn serve_plain(
    addr: SocketAddr,
    router: dioxus::fullstack::axum::Router,
) -> Result<(), ServeError> {
    use dioxus::fullstack::axum::{self, serve::ListenerExt};

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|source| ServeError::Bind { addr, source })?
        .tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        });
    println!("humanophone listening on http://{addr}");
    axum::serve(listener, router)
        .await
        .map_err(ServeError::Serve)
}

async fn serve_tls(
    addr: SocketAddr,
    router: Router,
    cert: &Path,
    key: &Path,
) -> Result<(), ServeError> {
    use axum_server::accept::NoDelayAcceptor;
    use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};

    let config = RustlsConfig::from_pem_file(cert, key)
        .await
        .map_err(|source| ServeError::Tls {
            cert: cert.into(),
            key: key.into(),
            source,
        })?;
    let acceptor = RustlsAcceptor::new(config).acceptor(NoDelayAcceptor::new());
    println!("humanophone listening on https://{addr}");
    axum_server::bind(addr)
        .acceptor(acceptor)
        .serve(router.into_make_service())
        .await
        .map_err(ServeError::Serve)
}
