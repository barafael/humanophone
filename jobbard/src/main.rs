//! Jobbard: plays a song file to the humanophone as its conductor, for
//! rehearsing and load-testing without a keyboard.
//!
//! ```text
//! Player ─▶ Link ─▶ server
//!            └──▶ Printer
//! ```
//!
//! The player starts once the link is connected, and its end (or Ctrl-C)
//! drains the pipeline.

mod player;
mod song;

use clap::Parser;
use client_utils::{
    Chain, ConnectArgs, Link, LinkEvent, Printer, Stop, init_logging, random_session, tls,
};
use morivar::Role;
use player::Player;
use std::path::PathBuf;
use std::process::ExitCode;
use tokio::sync::mpsc;
use tracing::{info, warn};

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("cannot read {}", .path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot play {}", .path.display())]
    Song {
        path: PathBuf,
        #[source]
        source: song::SongError,
    },
    #[error(transparent)]
    Tempo(#[from] player::TempoError),
    #[error(transparent)]
    Tls(#[from] tls::TlsError),
    #[error("a task of ours failed")]
    Join(#[from] tokio::task::JoinError),
    #[error("stopped by the server")]
    Stopped(#[source] Stop),
}

#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    #[command(flatten)]
    connect: ConnectArgs,

    /// Song file: one `<chord symbol | notes | -> [beats]` per line.
    #[arg(default_value = "jobbard/songs/example.txt")]
    song: PathBuf,

    /// Tempo in beats per minute.
    #[arg(long, default_value_t = 60.0)]
    bpm: f64,

    /// Play the song over and over.
    #[arg(long = "loop")]
    repeat: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    init_logging();
    client_utils::exit(run(Args::parse()).await)
}

async fn run(args: Args) -> Result<(), Error> {
    let path = args.song.clone();
    let text = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(source) => return Err(Error::Read { path, source }),
    };
    let steps = match song::parse_song(&text) {
        Ok(steps) => steps,
        Err(source) => return Err(Error::Song { path, source }),
    };
    info!("{} steps from {}", steps.len(), args.song.display());
    // Before connecting: a tempo it cannot play is the user's to fix.
    let player = Player::new(steps, args.bpm, args.repeat)?;

    let session = args.connect.session.unwrap_or_else(random_session);
    let connector = tls::connector(&args.connect.url, args.connect.ca.as_deref())?;
    let link = Link::new(args.connect.url, connector, Role::Conductor, session);
    let (song_tx, song_rx) = mpsc::channel(64);
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let link = tokio::spawn(link.event_loop(song_rx, events_tx));

    // Don't start the song into the void: wait for the first connection.
    loop {
        match events_rx.recv().await {
            Some(LinkEvent::Connected) => break,
            Some(LinkEvent::Disconnected(why)) => warn!("not connected yet: {}", Chain(&why)),
            Some(_) => {}
            // The link ends before connecting only when the server stops it.
            None => {
                return link
                    .await?
                    .stopped
                    .map_or(Ok(()), |s| Err(Error::Stopped(s)));
            }
        }
    }
    info!("connected, playing at {} bpm", args.bpm);
    let printer = tokio::spawn(Printer::default().event_loop(events_rx));

    tokio::select! {
        player = player.event_loop(song_tx) => info!("played {} steps", player.played),
        _ = tokio::signal::ctrl_c() => info!("stopping"), // drops the song sender
    }
    let link = link.await?;
    printer.await?;
    match link.stopped {
        Some(stop) => Err(Error::Stopped(stop)),
        None => Ok(()),
    }
}
