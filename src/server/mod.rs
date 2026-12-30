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
use morivar::ServerMsg;
use namer::ChordNamer;
use registry::{Registry, RegistryMsg};
use std::net::SocketAddr;
use std::sync::OnceLock;
use tokio::sync::{mpsc, watch};

pub type ConnId = u32;
/// Everything a connection's writer will send to its client.
pub type Outbox = mpsc::UnboundedSender<ServerMsg>;

static REGISTRY: OnceLock<mpsc::Sender<RegistryMsg>> = OnceLock::new();

/// The registry's inbox, for new connections. Set up by [`serve`].
pub fn registry() -> mpsc::Sender<RegistryMsg> {
    REGISTRY
        .get()
        .expect("server::serve starts the actors first")
        .clone()
}

/// Starts the actors, then serves the app (with TLS if
/// `HUMANOPHONE_TLS_CERT` and `HUMANOPHONE_TLS_KEY` name PEM files).
pub async fn serve(app: fn() -> dioxus::prelude::Element) {
    use dioxus::fullstack::axum::Router;
    use dioxus::server::{DioxusRouterExt, ServeConfig};

    let (registry_tx, registry_rx) = mpsc::channel(256);
    let (choir_tx, choir_rx) = mpsc::channel(256);
    let (sounding_tx, sounding_rx) = watch::channel(Vec::new());
    let (names_tx, names_rx) = watch::channel(None);
    tokio::spawn(Registry::default().event_loop(registry_rx, choir_tx));
    tokio::spawn(Choir::default().event_loop(choir_rx, sounding_tx, names_rx));
    // CPU-bound (kord): its own thread, so it never stalls a tokio worker.
    std::thread::spawn(move || {
        futures::executor::block_on(ChordNamer::default().event_loop(sounding_rx, names_tx))
    });
    REGISTRY.set(registry_tx).expect("serve runs once");

    let addr = dioxus::cli_config::fullstack_address_or_localhost();
    let router = Router::new().serve_dioxus_application(ServeConfig::new(), app);

    match tls_from_env() {
        Some((cert, key)) => serve_tls(addr, router, &cert, &key).await,
        None => serve_plain(addr, router).await,
    }
}

fn tls_from_env() -> Option<(String, String)> {
    let cert = std::env::var("HUMANOPHONE_TLS_CERT").ok()?;
    let key = std::env::var("HUMANOPHONE_TLS_KEY").ok()?;
    Some((cert, key))
}

/// Nagle's algorithm off: otherwise TCP holds back tiny packets (our 2–3
/// byte notes) for up to ~40 ms waiting to batch them.
async fn serve_plain(addr: SocketAddr, router: dioxus::fullstack::axum::Router) {
    use dioxus::fullstack::axum::{self, serve::ListenerExt};

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|e| panic!("cannot bind {addr}: {e}"))
        .tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        });
    println!("humanophone listening on http://{addr}");
    axum::serve(listener, router).await.unwrap();
}

async fn serve_tls(
    addr: SocketAddr,
    router: dioxus::fullstack::axum::Router,
    cert: &str,
    key: &str,
) {
    use axum_server::accept::NoDelayAcceptor;
    use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};

    let config = RustlsConfig::from_pem_file(cert, key)
        .await
        .unwrap_or_else(|e| panic!("cannot load TLS cert {cert} / key {key}: {e}"));
    let acceptor = RustlsAcceptor::new(config).acceptor(NoDelayAcceptor::new());
    println!("humanophone listening on https://{addr}");
    axum_server::bind(addr)
        .acceptor(acceptor)
        .serve(router.into_make_service())
        .await
        .unwrap();
}
