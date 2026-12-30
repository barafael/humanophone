//! `cargo testbox`: humanophone's server and scripted clients in a network
//! namespace of their own, with the wire written down (testbox/README.md).

mod capture;
mod cx;
mod net;
mod probe;
mod scenarios;
mod wire;

use clap::Parser;
use clap::ValueEnum;
use client_utils::Chain;
use scenarios::Scenario;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::net::Ipv4Addr;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};
use std::time::{Duration, SystemTime};

/// Checks humanophone end to end: its server and scripted clients in a
/// network namespace of their own (only a loopback, so no way out), each
/// client at an address of its own that netem can slow down or cut, every
/// packet written down and decoded.
#[derive(Debug, Parser)]
#[command(name = "cargo testbox")]
enum Cli {
    /// Runs scenarios (all by default), each on a server of its own, and
    /// writes the record to target/testbox-record/<when>/.
    Run {
        #[arg(value_enum)]
        scenarios: Vec<Scenario>,
        /// Use the server bundle and jobbard as they are built.
        #[arg(long)]
        no_build: bool,
    },
    /// Lists the scenarios.
    List,
    /// Decodes a scenario's capture again, into its directory.
    Decode { dir: PathBuf },
}

/// A program the box runs to get going.
#[derive(Debug, Clone, Copy)]
enum Tool {
    Dx,
    Cargo,
    Unshare,
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("cannot run {tool:?}")]
    Run {
        tool: Tool,
        #[source]
        source: std::io::Error,
    },
    #[error("{tool:?} failed: {status}")]
    Build { tool: Tool, status: ExitStatus },
    #[error("cannot find this program's own path")]
    OwnPath(#[source] std::io::Error),
    #[error("cannot start the async runtime")]
    Runtime(#[source] std::io::Error),
    #[error("cannot write {}", .path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot read {}", .path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot make sense of {}", .path.display())]
    Labels {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("cannot write the events as JSON")]
    Events(#[source] serde_json::Error),
    #[error(transparent)]
    Net(#[from] net::NetError),
    #[error(transparent)]
    Capture(#[from] capture::CaptureError),
    #[error(transparent)]
    Pcap(#[from] capture::PcapError),
    #[error(transparent)]
    Server(#[from] cx::ServerError),
}

const INSIDE: &str = "TESTBOX_RECORD";

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("testbox/ sits in the workspace's root")
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("testbox: {}", Chain(&e));
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> Result<ExitCode, Error> {
    match Cli::parse() {
        Cli::List => {
            for s in Scenario::value_variants() {
                println!("{:<16} {}", s.to_string(), s.about());
            }
            Ok(ExitCode::SUCCESS)
        }
        Cli::Decode { dir } => {
            let packets = capture::read_pcap(&dir.join("capture.pcap"))?;
            let labels = read_labels(&dir.join("labels.json"))?;
            let w = wire::decode(&packets, &labels);
            write_wire(&dir, &w)?;
            println!("{}", w.analysis());
            Ok(ExitCode::SUCCESS)
        }
        Cli::Run {
            scenarios: names,
            no_build,
        } => match std::env::var_os(INSIDE) {
            Some(record) => {
                let all = Scenario::value_variants();
                inside(
                    PathBuf::from(record),
                    if names.is_empty() { all } else { &names },
                )
            }
            None => outside(&names, no_build),
        },
    }
}

/// Builds what the box runs, then runs this again inside a new user and
/// network namespace.
fn outside(names: &[Scenario], no_build: bool) -> Result<ExitCode, Error> {
    let root = root();
    if !no_build {
        // The server as it ships: dx's bundle, its page and wasm in public/.
        let steps: [(Tool, &str, &[&str]); 2] = [
            (Tool::Dx, "dx", &["build", "--release", "--platform", "web"]),
            (
                Tool::Cargo,
                env!("CARGO"),
                &["build", "--release", "-p", "jobbard"],
            ),
        ];
        for (tool, program, args) in steps {
            println!("{tool:?}: {}", args.join(" "));
            let status = Command::new(program)
                .args(args)
                .current_dir(root)
                .status()
                .map_err(|source| Error::Run { tool, source })?;
            if !status.success() {
                return Err(Error::Build { tool, status });
            }
        }
    }
    let records = root.join("target/testbox-record");
    let when = stamp(SystemTime::now());
    let record = records.join(&when);
    std::fs::create_dir_all(&record).map_err(|source| Error::Write {
        path: record.clone(),
        source,
    })?;
    // A convenience: if it can't be made, the record is still there.
    let latest = records.join("latest");
    let _ = std::fs::remove_file(&latest);
    let _ = std::os::unix::fs::symlink(&when, &latest);
    println!("record: {}", record.display());
    let exe = std::env::current_exe().map_err(Error::OwnPath)?;
    let source = Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "--"])
        .arg(exe)
        .arg("run")
        .args(names.iter().map(Scenario::to_string))
        .env(INSIDE, &record)
        .exec();
    Err(Error::Run {
        tool: Tool::Unshare,
        source,
    })
}

/// `2026-12-30-115502`, in UTC.
fn stamp(t: SystemTime) -> String {
    let secs = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil from days (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year}-{month:02}-{day:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

struct Outcome {
    scenario: Scenario,
    passed: usize,
    failed: Vec<String>,
    packets: usize,
    ip_bytes: usize,
    secs: f64,
}

fn inside(record: PathBuf, chosen: &[Scenario]) -> Result<ExitCode, Error> {
    net::up()?;
    let bins = root().join("target/release");
    let server_bin = root().join("target/dx/humanophone/release/web/server");
    let rt = tokio::runtime::Runtime::new().map_err(Error::Runtime)?;
    let mut outcomes = Vec::new();
    for s in chosen {
        println!("scenario {s}: {}", s.about());
        let o = rt.block_on(run_one(*s, &record, &bins, &server_bin))?;
        let verdict = if o.failed.is_empty() {
            "passed"
        } else {
            "FAILED"
        };
        println!(
            "scenario {s}: {verdict}, {} checks, {:.1} s\n",
            o.passed + o.failed.len(),
            o.secs
        );
        outcomes.push(o);
    }
    let summary = summary(&outcomes);
    write(record.join("summary.md"), summary)?;
    let failed: usize = outcomes.iter().map(|o| o.failed.len()).sum();
    let passed: usize = outcomes.iter().map(|o| o.passed).sum();
    println!(
        "{passed} checks passed, {failed} failed; record in {}",
        record.display()
    );
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

async fn run_one(
    s: Scenario,
    record: &Path,
    bins: &Path,
    server_bin: &Path,
) -> Result<Outcome, Error> {
    let dir = record.join(s.to_string());
    std::fs::create_dir_all(&dir).map_err(|source| Error::Write {
        path: dir.clone(),
        source,
    })?;
    let net = net::Net::reset()?;
    let cap = capture::Capture::start()?;
    let server = cx::Server::start(server_bin, dir.join("server.log")).await?;
    let mut cx = cx::Ctx::new(dir.clone(), bins.to_path_buf(), net, server);
    match tokio::time::timeout(Duration::from_secs(150), s.run(&mut cx)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => cx.check("the scenario runs to its end", false, Chain(&e)),
        Err(_) => cx.check("the scenario runs to its end", false, "took over 150 s"),
    }
    let secs = cx.elapsed().as_secs_f64();
    // Let the last FINs through before the capture ends.
    tokio::time::sleep(Duration::from_millis(300)).await;
    cx.server.kill().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let packets = cap.stop()?;
    let pcap = dir.join("capture.pcap");
    capture::write_pcap(&pcap, &packets).map_err(|source| Error::Write { path: pcap, source })?;
    let labels: BTreeMap<String, &String> = cx
        .labels
        .iter()
        .map(|(ip, n)| (ip.to_string(), n))
        .collect();
    write(
        dir.join("labels.json"),
        serde_json::json!(labels).to_string(),
    )?;
    let w = wire::decode(&packets, &cx.labels);
    write_wire(&dir, &w)?;

    let mut md = format!("# {s}\n\n{}\n\n## Checks\n\n", s.about());
    for c in &cx.checks {
        let mark = if c.passed { "passed" } else { "**failed**" };
        let _ = write!(md, "- {mark} ({:.1} s): {}", c.at.as_secs_f64(), c.what);
        if !c.passed {
            let _ = write!(md, ": {}", c.detail);
        }
        md.push('\n');
    }
    if !cx.notes.is_empty() {
        md.push_str("\n## Seen\n\n");
        for n in &cx.notes {
            let _ = writeln!(md, "- {n}");
        }
    }
    if !cx.net.profiles.is_empty() || !cx.labels.is_empty() {
        md.push_str("\n## Clients\n\n| address | name | link at the end |\n|---|---|---|\n");
        for (ip, name) in &cx.labels {
            let link = cx.net.profiles.get(ip).map_or("unimpaired", String::as_str);
            let _ = writeln!(md, "| {ip} | {name} | {link} |");
        }
    }
    let _ = write!(md, "\n## Wire\n\n{}", w.analysis());
    md.push_str("\nFiles: `transcript.txt` (every message, in order), `events.jsonl`, `capture.pcap` (Wireshark), `server.log`.\n");
    write(dir.join("summary.md"), md)?;

    let (passed, failed) = cx.checks.iter().fold((0, Vec::new()), |(p, mut f), c| {
        if c.passed {
            (p + 1, f)
        } else {
            f.push(c.what.clone());
            (p, f)
        }
    });
    Ok(Outcome {
        scenario: s,
        passed,
        failed,
        packets: w.conns.iter().map(|c| c.up.packets + c.down.packets).sum(),
        ip_bytes: w
            .conns
            .iter()
            .map(|c| c.up.ip_bytes + c.down.ip_bytes)
            .sum(),
        secs,
    })
}

fn write(path: PathBuf, contents: String) -> Result<(), Error> {
    std::fs::write(&path, contents).map_err(|source| Error::Write { path, source })
}

fn write_wire(dir: &Path, w: &wire::Wire) -> Result<(), Error> {
    write(dir.join("events.jsonl"), w.jsonl().map_err(Error::Events)?)?;
    write(dir.join("transcript.txt"), w.transcript())
}

fn read_labels(path: &Path) -> Result<BTreeMap<Ipv4Addr, String>, Error> {
    let text = std::fs::read_to_string(path).map_err(|source| Error::Read {
        path: path.into(),
        source,
    })?;
    serde_json::from_str(&text).map_err(|source| Error::Labels {
        path: path.into(),
        source,
    })
}

fn summary(outcomes: &[Outcome]) -> String {
    let mut s = String::from(
        "# Test box run\n\n| scenario | checks | failed | packets | IP bytes | time |\n|---|---|---|---|---|---|\n",
    );
    for o in outcomes {
        let _ = writeln!(
            s,
            "| [{}]({}/summary.md) | {} | {} | {} | {} | {:.1} s |",
            o.scenario,
            o.scenario,
            o.passed + o.failed.len(),
            o.failed.len(),
            o.packets,
            o.ip_bytes,
            o.secs,
        );
    }
    for o in outcomes.iter().filter(|o| !o.failed.is_empty()) {
        let _ = writeln!(
            s,
            "\n**{}** ({}) failed: {}",
            o.scenario,
            o.scenario.about(),
            o.failed.join("; ")
        );
    }
    s
}
