//! Pekisch: conduct the humanophone from a MIDI keyboard, without a browser.
//!
//! ```text
//! MIDI device (midir thread) ─▶ Link ─▶ server
//!                                 └──▶ Printer (chord names, singer counts)
//! ```
//!
//! Ctrl-C closes the MIDI port; the pipeline drains from there.

use anyhow::{Context, bail};
use clap::Parser;
use client_utils::{ConnectArgs, Link, Printer, init_logging, random_session, tls};
use midir::{Ignore, MidiInput, MidiInputPort};
use morivar::{ClientMsg, Role, midi_to_msg};
use tokio::sync::mpsc;
use tracing::{info, warn};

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
    #[arg(long, default_value_t = 256)]
    queue: usize,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_logging();
    let args = Args::parse();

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
        .map_err(|e| anyhow::anyhow!("cannot open MIDI input {port_name}: {e}"))?;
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
        Some(stop) => {
            warn!("stopped by the server: {stop:?}");
            bail!("{stop:?}")
        }
        None => Ok(()),
    }
}

fn choose_port(
    midi: &MidiInput,
    ports: &[MidiInputPort],
    wanted: Option<&str>,
) -> anyhow::Result<MidiInputPort> {
    let names: Vec<String> = ports
        .iter()
        .map(|p| midi.port_name(p).unwrap_or_else(|_| "?".into()))
        .collect();
    let index = match wanted {
        None if ports.len() == 1 => 0,
        None if ports.is_empty() => bail!("no MIDI input found"),
        None => bail!(
            "several MIDI inputs, choose one with --device:\n{}",
            list(&names)
        ),
        Some(w) => match w.parse::<usize>() {
            Ok(i) if i < ports.len() => i,
            _ => names
                .iter()
                .position(|n| n.to_lowercase().contains(&w.to_lowercase()))
                .with_context(|| format!("no MIDI input matches {w:?}:\n{}", list(&names)))?,
        },
    };
    Ok(ports[index].clone())
}

fn list(names: &[String]) -> String {
    names
        .iter()
        .enumerate()
        .map(|(i, n)| format!("  {i}: {n}"))
        .collect::<Vec<_>>()
        .join("\n")
}
