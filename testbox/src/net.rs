//! The box's network: the loopback of a network namespace of its own (no
//! other interface, so no way out), with `tc netem` per client address.
//!
//! Every client connects from an address of its own (127.0.N.M); a `prio`
//! qdisc on `lo` sends that address's packets, both ways, through a netem
//! band of its own. Unlisted addresses go through band 1, unimpaired.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::process::{Command, ExitStatus};

/// What the box was doing to its network when a command failed. The
/// command's own complaint is on stderr.
#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum Step {
    #[error("bringing lo up")]
    LoopbackUp,
    #[error("making the qdisc tree")]
    Root,
    #[error("adding a netem band for {0}")]
    AddBand(Ipv4Addr),
    #[error("changing {0}'s netem band")]
    ChangeBand(Ipv4Addr),
    #[error("filtering {0} into its band")]
    Filter(Ipv4Addr),
}

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("cannot run `{program}`, {step}")]
    Spawn {
        program: &'static str,
        step: Step,
        #[source]
        source: std::io::Error,
    },
    #[error("`{program}` failed, {step}: {status}")]
    Failed {
        program: &'static str,
        step: Step,
        status: ExitStatus,
    },
    #[error("at most {} impaired addresses", BANDS - 1)]
    TooManyAddresses,
}

const BANDS: u8 = 16;

pub fn up() -> Result<(), NetError> {
    run(Step::LoopbackUp, "ip", &["link", "set", "lo", "up"])
}

#[derive(Debug, Default)]
pub struct Net {
    bands: BTreeMap<Ipv4Addr, u8>,
    /// What each impaired address goes through now, for the record.
    pub profiles: BTreeMap<Ipv4Addr, String>,
}

impl Net {
    /// A fresh tree: everything unimpaired.
    pub fn reset() -> Result<Self, NetError> {
        // There may be no tree yet: that this fails is fine.
        let _ = Command::new("tc")
            .args(["qdisc", "del", "dev", "lo", "root"])
            .stderr(std::process::Stdio::null())
            .status();
        let mut args = vec!["qdisc", "add", "dev", "lo", "root", "handle", "1:", "prio"];
        args.extend(["bands", "16", "priomap"]);
        args.extend(["0"; 16]);
        run(Step::Root, "tc", &args)?;
        Ok(Self::default())
    }

    /// Puts `ip`'s traffic, both ways, through netem `profile`, e.g.
    /// `delay 40ms 10ms loss 2%`. Again for the same address changes it.
    pub fn impair(&mut self, ip: Ipv4Addr, profile: &str) -> Result<(), NetError> {
        let args: Vec<&str> = profile.split_whitespace().collect();
        if let Some(&band) = self.bands.get(&ip) {
            let (parent, handle) = (format!("1:{band:x}"), format!("{:x}:", 0x10 + band));
            let mut cmd = vec!["qdisc", "change", "dev", "lo", "parent", &parent];
            cmd.extend(["handle", &handle, "netem"]);
            cmd.extend(&args);
            run(Step::ChangeBand(ip), "tc", &cmd)?;
        } else {
            let band = self.bands.len() as u8 + 2;
            if band > BANDS {
                return Err(NetError::TooManyAddresses);
            }
            let (parent, handle) = (format!("1:{band:x}"), format!("{:x}:", 0x10 + band));
            let mut cmd = vec!["qdisc", "add", "dev", "lo", "parent", &parent];
            cmd.extend(["handle", &handle, "netem"]);
            cmd.extend(&args);
            run(Step::AddBand(ip), "tc", &cmd)?;
            let net = format!("{ip}/32");
            for way in ["src", "dst"] {
                run(
                    Step::Filter(ip),
                    "tc",
                    &[
                        "filter", "add", "dev", "lo", "parent", "1:", "protocol", "ip", "prio",
                        "1", "u32", "match", "ip", way, &net, "flowid", &parent,
                    ],
                )?;
            }
            self.bands.insert(ip, band);
        }
        self.profiles.insert(ip, profile.to_string());
        Ok(())
    }

    /// Nothing gets through any more, and nothing says so: a phone in a
    /// lift, a laptop whose Wi-Fi went.
    pub fn cut(&mut self, ip: Ipv4Addr) -> Result<(), NetError> {
        self.impair(ip, "loss 100%")
    }

    pub fn clear(&mut self, ip: Ipv4Addr) -> Result<(), NetError> {
        if self.bands.contains_key(&ip) {
            self.impair(ip, "delay 0ms")?;
        }
        self.profiles.remove(&ip);
        Ok(())
    }
}

/// Runs `ip` or `tc`; what they say goes to stderr as it is.
fn run(step: Step, program: &'static str, args: &[&str]) -> Result<(), NetError> {
    let status = Command::new(program)
        .args(args)
        .status()
        .map_err(|source| NetError::Spawn {
            program,
            step,
            source,
        })?;
    if !status.success() {
        return Err(NetError::Failed {
            program,
            step,
            status,
        });
    }
    Ok(())
}
