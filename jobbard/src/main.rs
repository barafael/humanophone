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

use anyhow::{Context, bail};
use clap::Parser;
use client_utils::{ConnectArgs, Link, LinkEvent, Printer, init_logging, random_session, tls};
use morivar::Role;
use player::Player;
use std::path::PathBuf;
use tokio::sync::mpsc;
use tracing::{info, warn};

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
async fn main() -> anyhow::Result<()> {
    init_logging();
    let args = Args::parse();
    let text = tokio::fs::read_to_string(&args.song)
        .await
        .with_context(|| format!("cannot read {}", args.song.display()))?;
    let steps = song::parse_song(&text)?;
    info!("{} steps from {}", steps.len(), args.song.display());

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
            Some(LinkEvent::Disconnected(why)) => warn!("not connected yet: {why}"),
            Some(_) => {}
            None => {
                let link = link.await?;
                bail!("gave up before playing: {:?}", link.stopped);
            }
        }
    }
    info!("connected, playing at {} bpm", args.bpm);
    let printer = tokio::spawn(Printer::default().event_loop(events_rx));

    let player = Player::new(steps, args.bpm, args.repeat);
    tokio::select! {
        player = player.event_loop(song_tx) => info!("played {} steps", player.played),
        _ = tokio::signal::ctrl_c() => info!("stopping"), // drops the song sender
    }
    let link = link.await?;
    printer.await?;
    match link.stopped {
        Some(stop) => bail!("stopped by the server: {stop:?}"),
        None => Ok(()),
    }
}
