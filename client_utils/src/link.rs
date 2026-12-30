//! The connection actor: keeps one websocket to the server alive.

use crate::Snapshot;
use futures::{SinkExt, StreamExt};
use morivar::{ClientMsg, PROTOCOL_VERSION, Role, ServerMsg, TIMEOUT_MS};
use std::future::Future;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// What a [`Link`] tells its consumer.
#[derive(Debug)]
pub enum LinkEvent {
    Connected,
    Disconnected(Lost),
    Server(ServerMsg),
}

/// Why a connection ended; the link tries again.
#[derive(Debug, thiserror::Error)]
pub enum Lost {
    #[error("cannot connect")]
    Dial(#[source] WsError),
    #[error("the connection failed")]
    Socket(#[source] WsError),
    #[error("the server said nothing for {0:?}")]
    Silent(Duration),
    #[error("the server closed the connection")]
    Closed,
    #[error("the server sent a message we cannot decode")]
    Undecodable(#[source] postcard::Error),
}

/// Why a [`Link`] gave up for good.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
pub enum Stop {
    #[error("the server speaks protocol version {server_version}, we speak {PROTOCOL_VERSION}")]
    Incompatible { server_version: u16 },
    #[error("another client with our session took over")]
    Replaced,
    #[error("someone else is conducting")]
    ConductorTaken,
}

/// One client's connection: hello, role, and on every reconnect a replay of
/// what it holds. Absorbs outgoing messages into its snapshot while offline.
pub struct Link {
    url: String,
    connector: Option<Connector>,
    role: Role,
    session: u64,
    pub snapshot: Snapshot,
    /// Set when the link stopped because of the server, not its input.
    pub stopped: Option<Stop>,
    pub connects: usize,
}

enum Session {
    /// Our input ended: we are done.
    Finished,
    /// The connection broke: reconnect.
    Lost(Lost),
    Stopped(Stop),
}

impl Link {
    pub fn new(url: String, connector: Option<Connector>, role: Role, session: u64) -> Self {
        Self {
            url,
            connector,
            role,
            session,
            snapshot: Snapshot::default(),
            stopped: None,
            connects: 0,
        }
    }

    /// Runs until `outgoing` closes (or the server stops us). Reconnects
    /// with backoff from 250 ms up to 4 s.
    pub async fn event_loop(
        mut self,
        mut outgoing: mpsc::Receiver<ClientMsg>,
        events: mpsc::Sender<LinkEvent>,
    ) -> Self {
        let mut backoff = Duration::from_millis(250);
        loop {
            let dial = dial(self.url.clone(), self.connector.clone());
            let Some(dialed) = self.absorb_while(&mut outgoing, dial).await else {
                return self;
            };
            match dialed {
                Ok(ws) => {
                    backoff = Duration::from_millis(250);
                    match self.session(ws, &mut outgoing, &events).await {
                        Session::Finished => return self,
                        Session::Stopped(stop) => {
                            self.stopped = Some(stop);
                            return self;
                        }
                        Session::Lost(why) => {
                            let _ = events.send(LinkEvent::Disconnected(why)).await;
                        }
                    }
                }
                Err(e) => {
                    let _ = events.send(LinkEvent::Disconnected(Lost::Dial(e))).await;
                }
            }
            if self
                .absorb_while(&mut outgoing, sleep(backoff))
                .await
                .is_none()
            {
                return self;
            }
            backoff = (backoff * 2).min(Duration::from_secs(4));
        }
    }

    /// Waits for `fut`, meanwhile folding outgoing messages into the
    /// snapshot (they are replayed on connect). `None` if `outgoing` closed.
    async fn absorb_while<F: Future>(
        &mut self,
        outgoing: &mut mpsc::Receiver<ClientMsg>,
        fut: F,
    ) -> Option<F::Output> {
        tokio::pin!(fut);
        loop {
            tokio::select! {
                out = &mut fut => return Some(out),
                msg = outgoing.recv() => self.snapshot.apply(&msg?),
            }
        }
    }

    async fn session(
        &mut self,
        mut ws: Ws,
        outgoing: &mut mpsc::Receiver<ClientMsg>,
        events: &mpsc::Sender<LinkEvent>,
    ) -> Session {
        let intro = [
            ClientMsg::hello(self.session),
            ClientMsg::SetRole(Some(self.role)),
        ];
        let replay: Vec<ClientMsg> = self.snapshot.replay().collect();
        for msg in intro.into_iter().chain(replay) {
            if let Err(e) = ws.send(encode(&msg)).await {
                return Session::Lost(Lost::Socket(e));
            }
        }
        self.connects += 1;
        let _ = events.send(LinkEvent::Connected).await;

        // Only what the server sends counts as a sign of life: our own
        // outgoing notes must not keep a dead connection looking alive.
        let silence = sleep(SILENCE);
        tokio::pin!(silence);
        loop {
            tokio::select! {
                () = &mut silence => return Session::Lost(Lost::Silent(SILENCE)),
                msg = outgoing.recv() => {
                    let Some(msg) = msg else {
                        let _ = ws.close(None).await;
                        return Session::Finished;
                    };
                    self.snapshot.apply(&msg);
                    if let Err(e) = ws.send(encode(&msg)).await {
                        return Session::Lost(Lost::Socket(e));
                    }
                }
                frame = ws.next() => {
                    silence.as_mut().reset(Instant::now() + SILENCE);
                    let msg = match frame {
                        None | Some(Ok(Message::Close(_))) => return Session::Lost(Lost::Closed),
                        Some(Err(e)) => return Session::Lost(Lost::Socket(e)),
                        Some(Ok(Message::Binary(bytes))) => {
                            match postcard::from_bytes::<ServerMsg>(&bytes) {
                                Ok(msg) => msg,
                                Err(e) => return Session::Lost(Lost::Undecodable(e)),
                            }
                        }
                        Some(Ok(_)) => continue, // native ping/pong, text: not ours
                    };
                    match msg {
                        ServerMsg::Ping => {
                            if let Err(e) = ws.send(encode(&ClientMsg::Pong)).await {
                                return Session::Lost(Lost::Socket(e));
                            }
                        }
                        ServerMsg::Incompatible { server_version } => {
                            return Session::Stopped(Stop::Incompatible { server_version });
                        }
                        ServerMsg::Replaced => return Session::Stopped(Stop::Replaced),
                        ServerMsg::ConductorTaken => return Session::Stopped(Stop::ConductorTaken),
                        other => {
                            if events.send(LinkEvent::Server(other)).await.is_err() {
                                // Nobody listens any more; keep playing regardless.
                            }
                        }
                    }
                }
            }
        }
    }
}

const SILENCE: Duration = Duration::from_millis(TIMEOUT_MS);

async fn dial(url: String, connector: Option<Connector>) -> Result<Ws, WsError> {
    // `true`: Nagle off, or tiny note messages wait up to ~40 ms to batch.
    let (ws, _) =
        tokio_tungstenite::connect_async_tls_with_config(url, None, true, connector).await?;
    Ok(ws)
}

fn encode(msg: &ClientMsg) -> Message {
    Message::binary(postcard::to_stdvec(msg).expect("protocol messages always encode"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn offline_link_keeps_state_and_ends_with_its_input() {
        // Nothing listens on port 9: every dial fails, the link keeps
        // absorbing input, and ends once the input is gone.
        let link = Link::new("ws://127.0.0.1:9/api/ws".into(), None, Role::Conductor, 1);
        let (tx, rx) = mpsc::channel(8);
        let (events_tx, mut events_rx) = mpsc::channel(64);
        tx.send(ClientMsg::NoteOn(60)).await.unwrap();
        tx.send(ClientMsg::Sustain(true)).await.unwrap();
        drop(tx);
        let link = link.event_loop(rx, events_tx).await;
        assert_eq!(link.snapshot.held.len(), 1);
        assert!(link.snapshot.sustain);
        assert_eq!(link.connects, 0);
        assert!(link.stopped.is_none());
        while let Ok(e) = events_rx.try_recv() {
            assert!(matches!(e, LinkEvent::Disconnected(_)));
        }
    }
}
