//! A scripted client: one websocket from an address of its own, every
//! message it gets logged with its arrival time.

use futures::{SinkExt, StreamExt};
use morivar::{ClientMsg, Pitch, Role, ServerMsg};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::net::TcpSocket;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

/// What a scenario waits for a client to be told.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Want {
    /// Any Note, a rest too.
    Note,
    /// A Note to sing, not a rest.
    Sounding,
    /// Any singer counts.
    Counts,
    CountsOf([u8; 4]),
    Replaced,
    ConductorTaken,
}

impl Want {
    pub fn matches(self, m: &ServerMsg) -> bool {
        match self {
            Want::Note => matches!(m, ServerMsg::Note(_)),
            Want::Sounding => matches!(m, ServerMsg::Note(Some(_))),
            Want::Counts => matches!(m, ServerMsg::Singers(_)),
            Want::CountsOf(c) => *m == ServerMsg::Singers(c),
            Want::Replaced => *m == ServerMsg::Replaced,
            Want::ConductorTaken => *m == ServerMsg::ConductorTaken,
        }
    }
}

/// Why a probe's connection ended.
#[derive(Debug, thiserror::Error)]
pub enum Closed {
    #[error("the server sent a close frame {0:?}")]
    Frame(Option<CloseFrame>),
    #[error("the stream ended")]
    EndOfStream,
    #[error("the socket failed")]
    Socket(#[source] WsError),
    #[error("the server sent a message we cannot decode")]
    Undecodable(#[source] postcard::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    #[error("{ip}: cannot connect")]
    Connect {
        ip: Ipv4Addr,
        #[source]
        source: std::io::Error,
    },
    #[error("{ip}: the websocket upgrade failed")]
    Upgrade {
        ip: Ipv4Addr,
        #[source]
        source: WsError,
    },
    #[error("{ip}: no {want:?} within {within:?}; got {got:?}{}", if *.closed { ", then closed" } else { "" })]
    Missing {
        ip: Ipv4Addr,
        want: Want,
        within: Duration,
        got: Vec<ServerMsg>,
        closed: bool,
    },
    #[error("{ip}: still connected after {within:?}")]
    StillOpen { ip: Ipv4Addr, within: Duration },
}

pub const SERVER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);

#[derive(Debug)]
enum Inbound {
    Msg(ServerMsg),
    Closed(Closed),
}

enum Cmd {
    Send(Message),
    Close,
}

pub struct Probe {
    pub name: String,
    pub ip: Ipv4Addr,
    pub session: u64,
    pub role: Option<Role>,
    out: mpsc::UnboundedSender<Cmd>,
    inbox: mpsc::UnboundedReceiver<(Instant, Inbound)>,
    pong: Arc<AtomicBool>,
    /// Everything but pings, as it came.
    pub log: Vec<(Instant, ServerMsg)>,
    pub pings: usize,
    pub note: Option<Pitch>,
    pub closed: Option<(Instant, Closed)>,
}

impl Probe {
    /// Connects, and nothing more: no hello.
    pub async fn connect(name: &str, ip: Ipv4Addr) -> Result<Self, ProbeError> {
        let connect = |source| ProbeError::Connect { ip, source };
        let sock = TcpSocket::new_v4().map_err(connect)?;
        sock.bind(SocketAddr::new(ip.into(), 0)).map_err(connect)?;
        let stream = sock.connect(SERVER).await.map_err(connect)?;
        stream.set_nodelay(true).map_err(connect)?;
        let url = format!("ws://{SERVER}{}", morivar::WS_PATH);
        let (mut ws, _) = tokio_tungstenite::client_async(url, stream)
            .await
            .map_err(|source| ProbeError::Upgrade { ip, source })?;
        let (out, mut cmds) = mpsc::unbounded_channel();
        let (tx, inbox) = mpsc::unbounded_channel();
        let pong = Arc::new(AtomicBool::new(true));
        let answer = pong.clone();
        tokio::spawn(async move {
            let closed = loop {
                tokio::select! {
                    cmd = cmds.recv() => match cmd {
                        Some(Cmd::Send(m)) => if let Err(e) = ws.send(m).await { break Closed::Socket(e) },
                        Some(Cmd::Close) => { let _ = ws.close(None).await; }
                        // The probe is gone: so is its socket, without a word.
                        None => return,
                    },
                    frame = ws.next() => {
                        let at = Instant::now();
                        match frame {
                            Some(Ok(Message::Binary(b))) => match postcard::from_bytes::<ServerMsg>(&b) {
                                Ok(msg) => {
                                    if msg == ServerMsg::Ping && answer.load(Ordering::Relaxed) {
                                        let _ = ws.send(encode(&ClientMsg::Pong)).await;
                                    }
                                    let _ = tx.send((at, Inbound::Msg(msg)));
                                }
                                Err(e) => break Closed::Undecodable(e),
                            },
                            Some(Ok(Message::Close(f))) => break Closed::Frame(f),
                            Some(Ok(_)) => {}
                            Some(Err(e)) => break Closed::Socket(e),
                            None => break Closed::EndOfStream,
                        }
                    }
                }
            };
            let _ = tx.send((Instant::now(), Inbound::Closed(closed)));
        });
        Ok(Self {
            name: name.into(),
            ip,
            session: 0,
            role: None,
            out,
            inbox,
            pong,
            log: Vec::new(),
            pings: 0,
            note: None,
            closed: None,
        })
    }

    /// Connects, says hello, and takes `role`.
    pub async fn join(
        name: &str,
        ip: Ipv4Addr,
        session: u64,
        role: Option<Role>,
    ) -> Result<Self, ProbeError> {
        let mut p = Self::connect(name, ip).await?;
        p.session = session;
        p.send(ClientMsg::hello(session));
        if role.is_some() {
            p.set_role(role);
        }
        Ok(p)
    }

    pub fn set_role(&mut self, role: Option<Role>) {
        self.role = role;
        self.send(ClientMsg::SetRole(role));
    }

    pub fn send(&self, msg: ClientMsg) {
        self.send_raw(encode(&msg));
    }

    pub fn send_raw(&self, msg: Message) {
        let _ = self.out.send(Cmd::Send(msg));
    }

    pub fn press(&self, notes: &[Pitch]) {
        notes.iter().for_each(|&n| self.send(ClientMsg::NoteOn(n)));
    }

    pub fn release(&self, notes: &[Pitch]) {
        notes.iter().for_each(|&n| self.send(ClientMsg::NoteOff(n)));
    }

    /// A close frame, as a page being closed sends.
    pub fn close(&self) {
        let _ = self.out.send(Cmd::Close);
    }

    pub fn answer_pings(&self, on: bool) {
        self.pong.store(on, Ordering::Relaxed);
    }

    fn take(&mut self, at: Instant, inbound: Inbound) -> Option<ServerMsg> {
        match inbound {
            Inbound::Msg(ServerMsg::Ping) => {
                self.pings += 1;
                None
            }
            Inbound::Msg(m) => {
                if let ServerMsg::Note(n) = m {
                    self.note = n;
                }
                self.log.push((at, m.clone()));
                Some(m)
            }
            Inbound::Closed(why) => {
                self.closed = Some((at, why));
                None
            }
        }
    }

    /// The next message but a ping, by `deadline`.
    pub async fn next_by(&mut self, deadline: Instant) -> Option<(Instant, ServerMsg)> {
        while self.closed.is_none() {
            let (at, inbound) = timeout_at(deadline, self.inbox.recv()).await.ok()??;
            if let Some(m) = self.take(at, inbound) {
                return Some((at, m));
            }
        }
        None
    }

    /// Reads until a message `want` matches, within `within`.
    pub async fn expect(
        &mut self,
        within: Duration,
        want: Want,
    ) -> Result<(Instant, ServerMsg), ProbeError> {
        let deadline = Instant::now() + within;
        let mut got = Vec::new();
        while let Some((at, m)) = self.next_by(deadline).await {
            if want.matches(&m) {
                return Ok((at, m));
            }
            got.push(m);
        }
        Err(ProbeError::Missing {
            ip: self.ip,
            want,
            within,
            got,
            closed: self.closed.is_some(),
        })
    }

    pub async fn expect_note(
        &mut self,
        within: Duration,
    ) -> Result<(Instant, Option<Pitch>), ProbeError> {
        let (at, m) = self.expect(within, Want::Note).await?;
        let ServerMsg::Note(n) = m else {
            unreachable!("Want::Note matches only Notes")
        };
        Ok((at, n))
    }

    pub async fn expect_counts(
        &mut self,
        within: Duration,
    ) -> Result<(Instant, [u8; 4]), ProbeError> {
        let (at, m) = self.expect(within, Want::Counts).await?;
        let ServerMsg::Singers(c) = m else {
            unreachable!("Want::Counts matches only Singers")
        };
        Ok((at, c))
    }

    /// Everything that comes until nothing has for `quiet`.
    pub async fn settle(&mut self, quiet: Duration) -> Vec<ServerMsg> {
        let mut got = Vec::new();
        while let Some((_, m)) = self.next_by(Instant::now() + quiet).await {
            got.push(m);
        }
        got
    }

    /// Waits for the connection to end; when it did.
    pub async fn wait_closed(&mut self, within: Duration) -> Result<Instant, ProbeError> {
        let deadline = Instant::now() + within;
        loop {
            if let Some((at, _)) = &self.closed {
                return Ok(*at);
            }
            let Ok(Some((at, inbound))) = timeout_at(deadline, self.inbox.recv()).await else {
                return Err(ProbeError::StillOpen {
                    ip: self.ip,
                    within,
                });
            };
            self.take(at, inbound);
        }
    }
}

pub fn encode(msg: &ClientMsg) -> Message {
    Message::binary(postcard::to_stdvec(msg).expect("protocol messages encode"))
}

pub fn notes(msgs: &[ServerMsg]) -> Vec<Option<Pitch>> {
    msgs.iter()
        .filter_map(|m| match m {
            ServerMsg::Note(n) => Some(*n),
            _ => None,
        })
        .collect()
}
