//! What a scenario runs with: the server, the network, the checks, and the
//! names the record gives each client address.

use crate::net::Net;
use crate::probe::{Probe, ProbeError, SERVER};
use morivar::Role;
use std::collections::BTreeMap;
use std::fmt::Display;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::time::Instant;

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("cannot open the server's log {}", .path.display())]
    Log {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot start the server {}", .path.display())]
    Spawn {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the server exited: {0} (see its log)")]
    Exited(ExitStatus),
    #[error("cannot open a socket to see whether the server is up")]
    Knock(#[source] std::io::Error),
    #[error("the server took no connections within {0:?}")]
    NotListening(Duration),
}

#[derive(Debug, Clone)]
pub struct Check {
    pub what: String,
    pub passed: bool,
    pub detail: String,
    pub at: Duration,
}

pub struct Ctx {
    pub dir: PathBuf,
    pub bins: PathBuf,
    pub net: Net,
    pub server: Server,
    pub labels: BTreeMap<Ipv4Addr, String>,
    pub checks: Vec<Check>,
    /// What the scenario saw, for the record.
    pub notes: Vec<String>,
    started: Instant,
    sessions: u64,
}

impl Ctx {
    pub fn new(dir: PathBuf, bins: PathBuf, net: Net, server: Server) -> Self {
        let mut labels = BTreeMap::new();
        labels.insert(READINESS, "readiness".to_string());
        Self {
            dir,
            bins,
            net,
            server,
            labels,
            checks: Vec::new(),
            notes: Vec::new(),
            started: Instant::now(),
            sessions: 0,
        }
    }

    pub fn check(&mut self, what: impl Into<String>, passed: bool, detail: impl Display) {
        let c = Check {
            what: what.into(),
            passed,
            detail: detail.to_string(),
            at: self.started.elapsed(),
        };
        let secs = c.at.as_secs_f64();
        if passed {
            println!("  check {}: passed ({secs:.1} s)", c.what);
        } else {
            println!("  check {}: FAILED ({secs:.1} s): {}", c.what, c.detail);
        }
        self.checks.push(c);
    }

    pub fn note(&mut self, s: impl Into<String>) {
        let s = s.into();
        println!("  note: {s}");
        self.notes.push(s);
    }

    pub fn session(&mut self) -> u64 {
        self.sessions += 1;
        0x7e57_0000 + self.sessions
    }

    /// A client at `ip`, named `name` in the record.
    pub async fn join(
        &mut self,
        name: &str,
        ip: Ipv4Addr,
        role: Option<Role>,
    ) -> Result<Probe, ProbeError> {
        let session = self.session();
        self.join_as(name, ip, session, role).await
    }

    pub async fn join_as(
        &mut self,
        name: &str,
        ip: Ipv4Addr,
        session: u64,
        role: Option<Role>,
    ) -> Result<Probe, ProbeError> {
        self.labels.entry(ip).or_insert_with(|| name.to_string());
        Probe::join(name, ip, session, role).await
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

/// Where the box asks whether the server takes connections yet.
pub const READINESS: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 254);

/// The server under test, a process of the box.
pub struct Server {
    bin: PathBuf,
    log: PathBuf,
    child: Option<Child>,
    pub starts: usize,
}

impl Server {
    pub async fn start(bin: &Path, log: PathBuf) -> Result<Self, ServerError> {
        let mut s = Self {
            bin: bin.into(),
            log,
            child: None,
            starts: 0,
        };
        s.restart().await?;
        Ok(s)
    }

    /// Starts it (again) and waits until it takes connections.
    pub async fn restart(&mut self) -> Result<(), ServerError> {
        self.kill().await;
        let log_error = |source| ServerError::Log {
            path: self.log.clone(),
            source,
        };
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .map_err(log_error)?;
        let stdout = log.try_clone().map_err(log_error)?;
        let child = Command::new(&self.bin)
            .env("IP", SERVER.ip().to_string())
            .env("PORT", SERVER.port().to_string())
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| ServerError::Spawn {
                path: self.bin.clone(),
                source,
            })?;
        self.child = Some(child);
        self.starts += 1;
        let patience = Duration::from_secs(20);
        let deadline = Instant::now() + patience;
        while Instant::now() < deadline {
            if knock().await.map_err(ServerError::Knock)? {
                return Ok(());
            }
            if let Some(Ok(Some(status))) = self.child.as_mut().map(|c| c.try_wait()) {
                return Err(ServerError::Exited(status));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err(ServerError::NotListening(patience))
    }

    /// Gone at once, as a crash would.
    pub async fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill().await;
        }
    }

    /// Resident memory, from /proc.
    pub fn rss_kib(&self) -> Option<u64> {
        let pid = self.child.as_ref()?.id()?;
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
        line.split_whitespace().nth(1)?.parse().ok()
    }
}

/// Whether the server takes a connection, from the readiness address. A
/// refusal is a no; a socket we cannot make is an error.
async fn knock() -> Result<bool, std::io::Error> {
    let sock = tokio::net::TcpSocket::new_v4()?;
    sock.bind(std::net::SocketAddr::new(READINESS.into(), 0))?;
    Ok(sock.connect(SERVER).await.is_ok())
}
