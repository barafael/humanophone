use crate::{Chain, LinkEvent};
use morivar::{Part, ServerMsg};
use tokio::sync::mpsc;
use tracing::{info, warn};

/// Logs what the server tells a native client.
#[derive(Debug, Default)]
pub struct Printer {
    pub chord: Option<String>,
    pub singers: [u8; 4],
}

impl Printer {
    pub async fn event_loop(mut self, mut events: mpsc::Receiver<LinkEvent>) -> Self {
        while let Some(event) = events.recv().await {
            match event {
                LinkEvent::Connected => info!("connected"),
                LinkEvent::Disconnected(why) => warn!("disconnected: {}", Chain(&why)),
                LinkEvent::Server(ServerMsg::Chord(name)) => {
                    if let Some(name) = &name {
                        info!("chord: {name}");
                    }
                    self.chord = name;
                }
                LinkEvent::Server(ServerMsg::Singers(counts)) => {
                    let parts: Vec<String> = Part::ALL
                        .iter()
                        .zip(counts)
                        .map(|(p, n)| format!("{} {n}", p.name()))
                        .collect();
                    info!("singers: {}", parts.join(", "));
                    self.singers = counts;
                }
                LinkEvent::Server(other) => tracing::debug!("{other:?}"),
            }
        }
        self
    }
}
