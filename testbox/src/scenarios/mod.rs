//! The scenarios: each runs on a server of its own, with a capture of its own.

mod clients;
mod music;
mod network;
mod roles;

use crate::cx::{Ctx, ServerError};
use crate::net::NetError;
use crate::probe::{Probe, ProbeError, Want};
use futures::future::join_all;
use morivar::{Part, Pitch, Role, ServerMsg};
use std::net::Ipv4Addr;
use std::time::Duration;

/// What ends a scenario early. A check that fails doesn't: it is recorded
/// and the scenario goes on.
#[derive(Debug, thiserror::Error)]
pub enum ScenarioError {
    #[error(transparent)]
    Probe(#[from] ProbeError),
    #[error(transparent)]
    Net(#[from] NetError),
    #[error(transparent)]
    Server(#[from] ServerError),
    #[error("cannot write {}", .path.display())]
    Write {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot read {}", .path.display())]
    Read {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot start jobbard")]
    Jobbard(#[source] std::io::Error),
}

pub type Result<T> = std::result::Result<T, ScenarioError>;

/// One way of playing the box; each runs on a server of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Scenario {
    Handshake,
    Roles,
    Choir,
    Split,
    Rolled,
    Sustain,
    JoinLeave,
    Heartbeat,
    ConductorLost,
    SingerOutage,
    Lossy,
    Crowd,
    Jobbard,
    ServerRestart,
}

impl Scenario {
    pub fn about(self) -> &'static str {
        match self {
            Self::Handshake => "hellos the server must refuse, and one that never comes",
            Self::Roles => {
                "one conductor; a second is refused, a reload takes over, a leaving one hands over"
            }
            Self::Choir => {
                "SATB through a progression, legato: one update per singer per chord, voiced in range, named"
            }
            Self::Split => "more singers than parts, more notes than singers",
            Self::Rolled => {
                "a rolled chord is one chord; an arpeggio is not; a chord let go goes to rest"
            }
            Self::Sustain => "the pedal holds what the keys let go",
            Self::JoinLeave => "singers coming and going while a chord sounds",
            Self::Heartbeat => "pings while idle; a client that stops answering is let go",
            Self::ConductorLost => "the conductor's network goes, then the conductor",
            Self::SingerOutage => "a singer's network goes for 20 s while the music goes on",
            Self::Lossy => "every singer on a bad mobile link, a progression at 2 chords/s",
            Self::Crowd => "120 singers",
            Self::Jobbard => "the real song player as conductor",
            Self::ServerRestart => "the server crashes and comes back mid-song",
        }
    }

    pub async fn run(self, cx: &mut Ctx) -> Result<()> {
        match self {
            Self::Handshake => roles::handshake(cx).await,
            Self::Roles => roles::roles(cx).await,
            Self::Choir => music::choir(cx).await,
            Self::Split => music::split(cx).await,
            Self::Rolled => music::rolled(cx).await,
            Self::Sustain => music::sustain(cx).await,
            Self::JoinLeave => music::join_leave(cx).await,
            Self::Heartbeat => network::heartbeat(cx).await,
            Self::ConductorLost => network::conductor_lost(cx).await,
            Self::SingerOutage => network::singer_outage(cx).await,
            Self::Lossy => network::lossy(cx).await,
            Self::Crowd => network::crowd(cx).await,
            Self::Jobbard => clients::jobbard_scenario(cx).await,
            Self::ServerRestart => clients::server_restart(cx).await,
        }
    }
}

/// Its name on the command line and in the record: `join-leave`.
impl std::fmt::Display for Scenario {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = clap::ValueEnum::to_possible_value(self).expect("no variant is skipped");
        f.write_str(value.get_name())
    }
}

pub fn conductor_ip(n: u8) -> Ipv4Addr {
    Ipv4Addr::new(127, 0, 1, n)
}

pub fn singer_ip(n: usize) -> Ipv4Addr {
    Ipv4Addr::new(127, 0, 2 + (n / 250) as u8, (n % 250 + 1) as u8)
}

pub const SHORT: Duration = Duration::from_millis(500);

pub struct Choir {
    pub conductor: Probe,
    pub singers: Vec<Probe>,
}

pub fn counts(parts: impl IntoIterator<Item = Part> + Clone) -> [u8; 4] {
    Part::ALL.map(|p| parts.clone().into_iter().filter(|&q| q == p).count() as u8)
}

fn part_of(p: &Probe) -> Option<Part> {
    match p.role {
        Some(Role::Singer(part)) => Some(part),
        _ => None,
    }
}

/// A conductor and singers of `parts`, joined, each singer told its first
/// (silent) state, the conductor told the counts.
pub async fn choir(cx: &mut Ctx, parts: &[Part]) -> Result<Choir> {
    let conductor = cx
        .join("conductor", conductor_ip(1), Some(Role::Conductor))
        .await?;
    let singers = join_singers(cx, parts, 0).await?;
    let mut choir = Choir { conductor, singers };
    let want = counts(parts.iter().copied());
    choir
        .conductor
        .expect(Duration::from_secs(2), Want::CountsOf(want))
        .await?;
    Ok(choir)
}

/// Singers named by part (`alto`, or `alto1`, `alto2` … when there are
/// several), at addresses from `first` on; each has had its first Note.
pub async fn join_singers(cx: &mut Ctx, parts: &[Part], first: usize) -> Result<Vec<Probe>> {
    let mut singers = Vec::new();
    for (i, &part) in parts.iter().enumerate() {
        let n = parts.iter().filter(|&&p| p == part).count();
        let k = parts[..=i].iter().filter(|&&p| p == part).count();
        let base = part.name().to_lowercase();
        let name = if n == 1 { base } else { format!("{base}{k}") };
        singers.push(
            cx.join(&name, singer_ip(first + i), Some(Role::Singer(part)))
                .await?,
        );
    }
    let firsts = join_all(
        singers
            .iter_mut()
            .map(|s| s.expect_note(Duration::from_secs(2))),
    )
    .await;
    for f in firsts {
        f?;
    }
    Ok(singers)
}

/// Every singer's messages until it has been quiet for `quiet`.
pub async fn settle(singers: &mut [Probe], quiet: Duration) -> Vec<Vec<ServerMsg>> {
    join_all(singers.iter_mut().map(|s| s.settle(quiet))).await
}

/// What is wrong with how `singers` voice `chord` now.
pub fn voicing<'a>(singers: impl IntoIterator<Item = &'a Probe>, chord: &[Pitch]) -> Vec<String> {
    let singers: Vec<&Probe> = singers.into_iter().collect();
    let classes: Vec<u8> = chord.iter().map(|p| p % 12).collect();
    let mut problems = Vec::new();
    let mut sung = Vec::new();
    for s in &singers {
        let Some(part) = part_of(s) else { continue };
        let (lo, hi) = part.range();
        match s.note {
            None => problems.push(format!("{} is silent", s.name)),
            Some(p) if p < lo || p > hi => problems.push(format!(
                "{} sings {} out of range",
                s.name,
                morivar::note_name(p)
            )),
            Some(p) if !classes.contains(&(p % 12)) => problems.push(format!(
                "{} sings {}, not in the chord",
                s.name,
                morivar::note_name(p)
            )),
            Some(p) => sung.push(p % 12),
        }
    }
    let distinct = {
        let mut c = classes.clone();
        c.sort();
        c.dedup();
        c
    };
    if singers.len() >= distinct.len() {
        for c in &distinct {
            if !sung.contains(c) {
                problems.push(format!(
                    "nobody sings the {}",
                    morivar::note_name(*c + 60).trim_end_matches('4')
                ));
            }
        }
    }
    problems
}

/// Voices crossing: a lower part above a higher one.
pub fn crossings(singers: &[Probe]) -> Vec<String> {
    let mut out = Vec::new();
    for a in singers {
        for b in singers {
            let (Some(pa), Some(pb), Some(na), Some(nb)) = (part_of(a), part_of(b), a.note, b.note)
            else {
                continue;
            };
            // Part's order: Bass < Tenor < Alto < Soprano.
            if pa < pb && na > nb {
                out.push(format!(
                    "{} {} above {} {}",
                    a.name,
                    morivar::note_name(na),
                    b.name,
                    morivar::note_name(nb)
                ));
            }
        }
    }
    out
}

pub fn describe(singers: &[Probe]) -> String {
    singers
        .iter()
        .map(|s| {
            format!(
                "{} {}",
                s.name,
                s.note.map_or("rest".into(), morivar::note_name)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1e3)
}
