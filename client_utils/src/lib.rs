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
pub use link::{Link, LinkEvent, Lost, Stop};
pub use printer::Printer;
pub use snapshot::Snapshot;

/// A random session id for this run (see `morivar::ClientMsg::Hello`).
pub fn random_session() -> u64 {
    use std::hash::{BuildHasher, RandomState};
    RandomState::new().hash_one(std::time::SystemTime::now())
}

/// An error with its causes, `outer: inner: innermost`.
pub struct Chain<'a>(pub &'a dyn std::error::Error);

impl std::fmt::Display for Chain<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut last = self.0.to_string();
        f.write_str(&last)?;
        let mut source = self.0.source();
        while let Some(e) = source {
            let text = e.to_string();
            // Some errors (tungstenite's) already end with their cause.
            if !last.ends_with(&text) {
                write!(f, ": {text}")?;
            }
            last = text;
            source = e.source();
        }
        Ok(())
    }
}

/// For a binary's `main`: says what failed, and how it ends.
pub fn exit(result: Result<(), impl std::error::Error>) -> std::process::ExitCode {
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{}", Chain(&e));
            std::process::ExitCode::FAILURE
        }
    }
}

/// Logging for the binaries: `RUST_LOG=debug` for more.
pub fn init_logging() {
    use tracing_subscriber::EnvFilter;
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
}
