//! Server-side hub: one task owns the engine; each websocket talks to it via channels.

use crate::engine::Engine;
use crate::protocol::{ClientMsg, HEARTBEAT_MS, Role, ServerMsg, TIMEOUT_MS};
use dioxus::fullstack::{PostcardEncoding, TypedWebsocket};
use futures::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::{Duration, Instant, MissedTickBehavior, interval, sleep_until};

type ConnId = u32;

enum Event {
    Connect {
        id: ConnId,
        tx: UnboundedSender<ServerMsg>,
    },
    Msg {
        id: ConnId,
        msg: ClientMsg,
    },
    Disconnect {
        id: ConnId,
    },
}

/// Runs one client connection: registers it with the hub and shuttles
/// messages between the socket and the hub until either side closes, the
/// hub drops it, or the client stops answering pings.
pub async fn serve_socket(socket: TypedWebsocket<ClientMsg, ServerMsg, PostcardEncoding>) {
    static NEXT_ID: AtomicU32 = AtomicU32::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let hub = handle();
    let (tx, mut outbox) = unbounded_channel();
    let _ = hub.send(Event::Connect { id, tx });

    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut heartbeat = interval(Duration::from_millis(HEARTBEAT_MS));
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_seen = Instant::now();
    loop {
        tokio::select! {
            incoming = ws_rx.next() => match incoming {
                Some(Ok(msg)) => {
                    last_seen = Instant::now();
                    if msg != ClientMsg::Pong {
                        let _ = hub.send(Event::Msg { id, msg });
                    }
                }
                _ => break,
            },
            _ = heartbeat.tick() => {
                // A silently dropped network never errors on read: notice it here.
                if last_seen.elapsed() > Duration::from_millis(TIMEOUT_MS) {
                    break;
                }
                if ws_tx.send(ServerMsg::Ping).await.is_err() {
                    break;
                }
            },
            out = outbox.recv() => match out {
                Some(msg) => if ws_tx.send(msg).await.is_err() { break },
                None => break,
            },
        }
    }
    let _ = hub.send(Event::Disconnect { id });
}

/// The hub's inbox; the hub task is started on first use.
fn handle() -> UnboundedSender<Event> {
    static HUB: OnceLock<UnboundedSender<Event>> = OnceLock::new();
    HUB.get_or_init(|| {
        let (tx, rx) = unbounded_channel();
        tokio::spawn(run(rx));
        tx
    })
    .clone()
}

struct Hub {
    start: Instant,
    /// Who sings what lives in the engine; who conducts lives in `conductor`.
    engine: Engine,
    conns: HashMap<ConnId, Conn>,
    conductor: Option<ConnId>,
}

struct Conn {
    tx: UnboundedSender<ServerMsg>,
    session: Option<u64>,
}

impl Hub {
    fn now(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn send(&self, id: ConnId, msg: ServerMsg) {
        if let Some(c) = self.conns.get(&id) {
            let _ = c.tx.send(msg);
        }
    }

    fn send_counts(&self) {
        if let Some(c) = self.conductor {
            self.send(c, ServerMsg::Singers(self.engine.counts()));
        }
    }

    fn set_role(&mut self, id: ConnId, role: Option<Role>) {
        let now = self.now();
        if role == Some(Role::Conductor) && self.conductor == Some(id) {
            return;
        }

        // Leave whatever role this connection had.
        let mut counts_changed = self.engine.remove_singer(id, now);
        if self.conductor == Some(id) {
            self.conductor = None;
            self.engine.release_all(now);
        }

        match role {
            Some(Role::Conductor) if self.conductor.is_some() => {
                self.send(id, ServerMsg::ConductorTaken)
            }
            Some(Role::Conductor) => {
                self.conductor = Some(id);
                counts_changed = true; // the new conductor needs the current counts
            }
            Some(Role::Singer(part)) => {
                self.engine.add_singer(id, part, now);
                counts_changed = true;
            }
            None => {}
        }
        if counts_changed {
            self.send_counts();
        }
    }

    /// A connection identified itself. Any older connection from the same page
    /// is a dead one we haven't noticed yet: free its role and drop it (which
    /// also ends its socket task), so a reconnecting conductor gets their slot.
    fn hello(&mut self, id: ConnId, session: u64) {
        let stale: Vec<ConnId> = self
            .conns
            .iter()
            .filter(|&(&other, c)| other != id && c.session == Some(session))
            .map(|(&other, _)| other)
            .collect();
        for old in stale {
            self.send(old, ServerMsg::Replaced);
            self.set_role(old, None);
            self.conns.remove(&old);
        }
        if let Some(c) = self.conns.get_mut(&id) {
            c.session = Some(session);
        }
    }

    fn handle(&mut self, ev: Event) {
        let now = self.now();
        match ev {
            Event::Connect { id, tx } => {
                self.conns.insert(id, Conn { tx, session: None });
            }
            Event::Disconnect { id } => {
                self.set_role(id, None);
                self.conns.remove(&id);
            }
            Event::Msg { id, msg } => match msg {
                ClientMsg::SetRole(role) => self.set_role(id, role),
                ClientMsg::Hello(session) => self.hello(id, session),
                // Answered in `serve_socket`; never forwarded.
                ClientMsg::Pong => {}
                // Note events from non-conductors are ignored.
                _ if self.conductor != Some(id) => {}
                ClientMsg::NoteOn(p) => self.engine.note_on(p, now),
                ClientMsg::NoteOff(p) => self.engine.note_off(p, now),
                ClientMsg::Sustain(on) => self.engine.sustain(on, now),
            },
        }
    }

    fn flush(&mut self) {
        let now = self.now();
        for (id, pitch) in self.engine.poll(now) {
            self.send(id, ServerMsg::Note(pitch));
        }
    }
}

async fn run(mut rx: UnboundedReceiver<Event>) {
    let mut hub = Hub {
        start: Instant::now(),
        engine: Engine::new(),
        conns: HashMap::new(),
        conductor: None,
    };

    loop {
        let deadline = hub
            .engine
            .next_deadline()
            .map(|d| hub.start + Duration::from_millis(d));
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(ev) => hub.handle(ev),
                None => return,
            },
            _ = async { sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {}
        }
        hub.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::Part;

    fn hub() -> Hub {
        Hub {
            start: Instant::now(),
            engine: Engine::new(),
            conns: HashMap::new(),
            conductor: None,
        }
    }

    fn connect(h: &mut Hub, id: ConnId, session: u64) -> UnboundedReceiver<ServerMsg> {
        let (tx, rx) = unbounded_channel();
        h.handle(Event::Connect { id, tx });
        h.handle(Event::Msg {
            id,
            msg: ClientMsg::Hello(session),
        });
        rx
    }

    fn drain(rx: &mut UnboundedReceiver<ServerMsg>) -> Vec<ServerMsg> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[test]
    fn reconnecting_conductor_reclaims_role() {
        let mut h = hub();
        let mut old = connect(&mut h, 1, 42);
        h.handle(Event::Msg {
            id: 1,
            msg: ClientMsg::SetRole(Some(Role::Conductor)),
        });
        // Old connection silently died; the same page reconnects (or reloads).
        let mut new = connect(&mut h, 2, 42);
        h.handle(Event::Msg {
            id: 2,
            msg: ClientMsg::SetRole(Some(Role::Conductor)),
        });
        assert_eq!(h.conductor, Some(2));
        assert!(!h.conns.contains_key(&1));
        assert!(!drain(&mut new).contains(&ServerMsg::ConductorTaken));
        assert_eq!(drain(&mut old).last(), Some(&ServerMsg::Replaced));
    }

    #[test]
    fn other_page_is_still_refused() {
        let mut h = hub();
        let _a = connect(&mut h, 1, 42);
        h.handle(Event::Msg {
            id: 1,
            msg: ClientMsg::SetRole(Some(Role::Conductor)),
        });
        let mut b = connect(&mut h, 2, 99);
        h.handle(Event::Msg {
            id: 2,
            msg: ClientMsg::SetRole(Some(Role::Conductor)),
        });
        assert_eq!(h.conductor, Some(1));
        assert!(drain(&mut b).contains(&ServerMsg::ConductorTaken));
    }

    #[test]
    fn reconnecting_singer_is_not_counted_twice() {
        let mut h = hub();
        let mut cond = connect(&mut h, 1, 1);
        h.handle(Event::Msg {
            id: 1,
            msg: ClientMsg::SetRole(Some(Role::Conductor)),
        });
        let _old = connect(&mut h, 2, 7);
        h.handle(Event::Msg {
            id: 2,
            msg: ClientMsg::SetRole(Some(Role::Singer(Part::Alto))),
        });
        let _new = connect(&mut h, 3, 7);
        h.handle(Event::Msg {
            id: 3,
            msg: ClientMsg::SetRole(Some(Role::Singer(Part::Alto))),
        });
        assert_eq!(h.engine.counts(), [0, 1, 0, 0]);
        assert_eq!(
            drain(&mut cond).last(),
            Some(&ServerMsg::Singers([0, 1, 0, 0]))
        );
    }
}
