//! Pekisch: conduct the humanophone from a MIDI keyboard, without a browser.
//!
//! ```text
//! MIDI device (midir thread) ─▶ Link ─▶ server
//!                                 └──▶ Printer (chord names, singer counts)
//! ```
//!
//! Ctrl-C closes the MIDI port; the pipeline drains from there.

use clap::Parser;
use client_utils::{ConnectArgs, Link, Printer, Stop, init_logging, random_session, tls};
use midir::{ConnectError, Ignore, MidiInput, MidiInputPort};
use morivar::{ClientMsg, Role, midi_to_msg};
use std::process::ExitCode;
use tokio::sync::mpsc;
use tracing::info;

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("cannot open MIDI")]
    Init(#[from] midir::InitError),
    #[error("cannot read a MIDI input's name")]
    PortInfo(#[from] midir::PortInfoError),
    #[error("no MIDI input found")]
    NoInput,
    #[error("there are several MIDI inputs: choose one with --device")]
    SeveralInputs,
    #[error("no MIDI input matches --device")]
    NoMatch,
    #[error("cannot open the MIDI input")]
    Connect(#[source] ConnectError<()>),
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

    /// MIDI input to use: its index from `--list`, or part of its name.
    /// Optional if there is only one.
    #[arg(long, short)]
    device: Option<String>,

    /// List MIDI inputs and exit.
    #[arg(long)]
    list: bool,

    /// Capacity of the MIDI event queue.
    #[arg(
        long,
        default_value_t = 256,
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..)
    )]
    queue: usize,
}

#[tokio::main]
async fn main() -> ExitCode {
    init_logging();
    client_utils::exit(run(Args::parse()).await)
}

async fn run(args: Args) -> Result<(), Error> {
    let mut midi = MidiInput::new("pekisch")?;
    midi.ignore(Ignore::All); // no sysex, clock, active sensing
    let ports = midi.ports();
    if args.list {
        for (i, port) in ports.iter().enumerate() {
            println!("{i}: {}", midi.port_name(port)?);
        }
        return Ok(());
    }
    let port = choose_port(&midi, &ports, args.device.as_deref())?;
    let port_name = midi.port_name(&port)?;

    let (notes_tx, notes_rx) = mpsc::channel::<ClientMsg>(args.queue);
    // midir calls back on its own thread: blocking_send is right there, and
    // applies backpressure instead of dropping notes.
    let connection = midi
        .connect(
            &port,
            "pekisch-in",
            move |_stamp, bytes, tx| {
                if let Some(msg) = midi_to_msg(bytes) {
                    let _ = tx.blocking_send(msg);
                }
            },
            notes_tx,
        )
        .map_err(|e| Error::Connect(ConnectError::new(e.kind(), ())))?;
    info!("reading MIDI from {port_name}");

    let session = args.connect.session.unwrap_or_else(random_session);
    let connector = tls::connector(&args.connect.url, args.connect.ca.as_deref())?;
    let link = Link::new(args.connect.url, connector, Role::Conductor, session);
    let (events_tx, events_rx) = mpsc::channel(64);
    let mut link = tokio::spawn(link.event_loop(notes_rx, events_tx));
    let printer = tokio::spawn(Printer::default().event_loop(events_rx));

    let link = tokio::select! {
        link = &mut link => link?,
        _ = tokio::signal::ctrl_c() => {
            info!("closing MIDI input");
            connection.close(); // drops the sender: the link drains and ends
            link.await?
        }
    };
    printer.await?;
    match link.stopped {
        Some(stop) => Err(Error::Stopped(stop)),
        None => Ok(()),
    }
}

fn choose_port(
    midi: &MidiInput,
    ports: &[MidiInputPort],
    wanted: Option<&str>,
) -> Result<MidiInputPort, Error> {
    let names = ports
        .iter()
        .map(|p| midi.port_name(p))
        .collect::<Result<Vec<String>, _>>()?;
    let index = match wanted {
        None if ports.len() == 1 => Some(0),
        None if ports.is_empty() => return Err(Error::NoInput),
        None => {
            list(&names);
            return Err(Error::SeveralInputs);
        }
        Some(w) => match w.parse::<usize>() {
            Ok(i) if i < ports.len() => Some(i),
            _ => names
                .iter()
                .position(|n| n.to_lowercase().contains(&w.to_lowercase())),
        },
    };
    let Some(index) = index else {
        list(&names);
        return Err(Error::NoMatch);
    };
    Ok(ports[index].clone())
}

/// The inputs to choose from, for when the choice failed.
fn list(names: &[String]) {
    eprintln!("MIDI inputs:");
    for (i, n) in names.iter().enumerate() {
        eprintln!("  {i}: {n}");
    }
}
