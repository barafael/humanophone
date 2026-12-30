//! Shared parts of the native humanophone clients (`pekisch`, `jobbard`).
//!
//! A client is a small actor pipeline, a DAG that drains when its source
//! ends:
//!
//! ```text
//! source (MIDI / song) ─▶ Link ─▶ socket
//!                          └────▶ Printer
//! ```

pub mod cli;
pub mod link;
pub mod printer;
pub mod snapshot;
pub mod tls;

pub use cli::ConnectArgs;
pub use link::{Link, LinkEvent, Stop};
pub use printer::Printer;
pub use snapshot::Snapshot;

/// A random session id for this run (see `morivar::ClientMsg::Hello`).
pub fn random_session() -> u64 {
    use std::hash::{BuildHasher, RandomState};
    RandomState::new().hash_one(std::time::SystemTime::now())
}

/// Logging for the binaries: `RUST_LOG=debug` for more.
pub fn init_logging() {
    use tracing_subscriber::EnvFilter;
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
}
