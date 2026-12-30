use clap::Args;
use std::path::PathBuf;

/// How to reach the server.
#[derive(Debug, Clone, Args)]
pub struct ConnectArgs {
    /// Websocket URL of the server; `wss://` for TLS.
    #[arg(
        long,
        env = "HUMANOPHONE_URL",
        default_value = "ws://localhost:8080/api/ws"
    )]
    pub url: String,

    /// Extra CA certificate (PEM) to trust, e.g. for a self-signed server.
    #[arg(long, env = "HUMANOPHONE_CA")]
    pub ca: Option<PathBuf>,

    /// Session id; reuse it after a restart to take your role back at once.
    /// Random by default.
    #[arg(long)]
    pub session: Option<u64>,
}
