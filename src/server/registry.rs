//! Registry: who is connected, from which session, in which role. Only the
//! conductor's note events get through to the choir.

use super::choir::ChoirMsg;
use super::{ConnId, Outbox};
use morivar::{ClientMsg, Part, Role, ServerMsg};
use std::collections::HashMap;
use tokio::sync::mpsc;

#[derive(Debug)]
pub enum RegistryMsg {
    /// A connection passed the handshake.
    Connect {
        id: ConnId,
        session: u64,
        outbox: Outbox,
    },
    Msg {
        id: ConnId,
        msg: ClientMsg,
    },
    Disconnect {
        id: ConnId,
    },
}

#[derive(Debug)]
struct Conn {
    outbox: Outbox,
    session: u64,
}

#[derive(Debug, Default)]
pub struct Registry {
    conns: HashMap<ConnId, Conn>,
    conductor: Option<ConnId>,
    singers: HashMap<ConnId, Part>,
}

impl Registry {
    /// Runs until every sender of `rx` is gone.
    pub async fn event_loop(
        mut self,
        mut rx: mpsc::Receiver<RegistryMsg>,
        choir: mpsc::Sender<ChoirMsg>,
    ) -> Self {
        let mut out = Vec::new();
        while let Some(msg) = rx.recv().await {
            self.handle(msg, &mut out);
            for msg in out.drain(..) {
                if choir.send(msg).await.is_err() {
                    return self;
                }
            }
        }
        self
    }

    /// Singers per part, in `Part::ALL` order.
    pub fn counts(&self) -> [u8; 4] {
        Part::ALL.map(|p| self.singers.values().filter(|&&s| s == p).count() as u8)
    }

    fn handle(&mut self, msg: RegistryMsg, out: &mut Vec<ChoirMsg>) {
        match msg {
            RegistryMsg::Connect {
                id,
                session,
                outbox,
            } => {
                self.evict_session(session, out);
                self.conns.insert(id, Conn { outbox, session });
            }
            RegistryMsg::Disconnect { id } => {
                self.set_role(id, None, out);
                self.conns.remove(&id);
            }
            RegistryMsg::Msg { id, msg } => match msg {
                ClientMsg::SetRole(role) => self.set_role(id, role, out),
                // The handshake and heartbeat are handled by the connection.
                ClientMsg::Hello { .. } | ClientMsg::Pong => {}
                _ if self.conductor != Some(id) => {}
                ClientMsg::NoteOn(p) => out.push(ChoirMsg::NoteOn(p)),
                ClientMsg::NoteOff(p) => out.push(ChoirMsg::NoteOff(p)),
                ClientMsg::Sustain(on) => out.push(ChoirMsg::Sustain(on)),
            },
        }
    }

    /// An older connection from the same session is a dead one we haven't
    /// noticed yet (or a duplicated tab): free its role and drop it, which
    /// also ends its writer, so a reconnecting conductor gets their slot.
    fn evict_session(&mut self, session: u64, out: &mut Vec<ChoirMsg>) {
        let stale: Vec<ConnId> = self
            .conns
            .iter()
            .filter(|(_, c)| c.session == session)
            .map(|(&id, _)| id)
            .collect();
        for old in stale {
            self.send(old, ServerMsg::Replaced);
            self.set_role(old, None, out);
            self.conns.remove(&old);
        }
    }

    fn send(&self, id: ConnId, msg: ServerMsg) {
        if let Some(c) = self.conns.get(&id) {
            let _ = c.outbox.send(msg);
        }
    }

    fn send_counts(&self) {
        if let Some(c) = self.conductor {
            self.send(c, ServerMsg::Singers(self.counts()));
        }
    }

    fn set_role(&mut self, id: ConnId, role: Option<Role>, out: &mut Vec<ChoirMsg>) {
        if role == Some(Role::Conductor) && self.conductor == Some(id) {
            return;
        }
        let Some(outbox) = self.conns.get(&id).map(|c| c.outbox.clone()) else {
            return;
        };

        // Leave whatever role this connection had.
        let mut counts_changed = false;
        if self.singers.remove(&id).is_some() {
            out.push(ChoirMsg::RemoveSinger { id });
            counts_changed = true;
        }
        if self.conductor == Some(id) {
            self.conductor = None;
            out.push(ChoirMsg::SetConductor(None));
        }

        match role {
            Some(Role::Conductor) if self.conductor.is_some() => {
                self.send(id, ServerMsg::ConductorTaken)
            }
            Some(Role::Conductor) => {
                self.conductor = Some(id);
                out.push(ChoirMsg::SetConductor(Some(outbox)));
                counts_changed = true; // the new conductor needs the current counts
            }
            Some(Role::Singer(part)) => {
                self.singers.insert(id, part);
                out.push(ChoirMsg::AddSinger { id, part, outbox });
                counts_changed = true;
            }
            None => {}
        }
        if counts_changed {
            self.send_counts();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    fn drain(rx: &mut UnboundedReceiver<ServerMsg>) -> Vec<ServerMsg> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    /// Feeds messages through a registry without spawning anything: queue
    /// everything, drop the sender, run the loop to completion.
    async fn run(msgs: Vec<RegistryMsg>) -> (Registry, Vec<ChoirMsg>) {
        let (tx, rx) = mpsc::channel(64);
        let (choir_tx, mut choir_rx) = mpsc::channel(64);
        for m in msgs {
            tx.send(m).await.unwrap();
        }
        drop(tx);
        let registry = Registry::default().event_loop(rx, choir_tx).await;
        let mut choir = Vec::new();
        while let Ok(m) = choir_rx.try_recv() {
            choir.push(m);
        }
        (registry, choir)
    }

    fn connect(id: ConnId, session: u64) -> (RegistryMsg, UnboundedReceiver<ServerMsg>) {
        let (outbox, rx) = unbounded_channel();
        (
            RegistryMsg::Connect {
                id,
                session,
                outbox,
            },
            rx,
        )
    }

    fn set_role(id: ConnId, role: Role) -> RegistryMsg {
        RegistryMsg::Msg {
            id,
            msg: ClientMsg::SetRole(Some(role)),
        }
    }

    #[tokio::test]
    async fn reconnecting_conductor_reclaims_role() {
        let (c1, mut old) = connect(1, 42);
        let (c2, mut new) = connect(2, 42);
        let (registry, choir) = run(vec![
            c1,
            set_role(1, Role::Conductor),
            c2,
            set_role(2, Role::Conductor),
        ])
        .await;

        assert_eq!(registry.conductor, Some(2));
        assert!(!registry.conns.contains_key(&1));
        assert_eq!(drain(&mut old).last(), Some(&ServerMsg::Replaced));
        assert!(!drain(&mut new).contains(&ServerMsg::ConductorTaken));
        // Old conductor released, new one installed.
        assert!(matches!(
            choir[..],
            [
                ChoirMsg::SetConductor(Some(_)),
                ChoirMsg::SetConductor(None),
                ChoirMsg::SetConductor(Some(_)),
            ]
        ));
    }

    #[tokio::test]
    async fn other_session_is_refused() {
        let (a, _a) = connect(1, 42);
        let (b, mut b_rx) = connect(2, 99);
        let (registry, _) = run(vec![
            a,
            set_role(1, Role::Conductor),
            b,
            set_role(2, Role::Conductor),
        ])
        .await;
        assert_eq!(registry.conductor, Some(1));
        assert!(drain(&mut b_rx).contains(&ServerMsg::ConductorTaken));
    }

    #[tokio::test]
    async fn reconnecting_singer_is_counted_once() {
        let (c, mut cond) = connect(1, 1);
        let (s1, _s1) = connect(2, 7);
        let (s2, _s2) = connect(3, 7);
        let alto = Role::Singer(Part::Alto);
        let (registry, _) = run(vec![
            c,
            set_role(1, Role::Conductor),
            s1,
            set_role(2, alto),
            s2,
            set_role(3, alto),
        ])
        .await;
        assert_eq!(registry.counts(), [0, 1, 0, 0]);
        assert_eq!(
            drain(&mut cond).last(),
            Some(&ServerMsg::Singers([0, 1, 0, 0]))
        );
    }

    #[tokio::test]
    async fn only_the_conductor_plays() {
        let (c, _c) = connect(1, 1);
        let (s, _s) = connect(2, 2);
        let note = |id| RegistryMsg::Msg {
            id,
            msg: ClientMsg::NoteOn(60),
        };
        let (_, choir) = run(vec![
            c,
            s,
            set_role(1, Role::Conductor),
            set_role(2, Role::Singer(Part::Bass)),
            note(2),
            note(1),
        ])
        .await;
        let notes = choir
            .iter()
            .filter(|m| matches!(m, ChoirMsg::NoteOn(_)))
            .count();
        assert_eq!(notes, 1);
    }

    #[tokio::test]
    async fn disconnect_frees_everything() {
        let (c, _c) = connect(1, 1);
        let (registry, choir) = run(vec![
            c,
            set_role(1, Role::Conductor),
            RegistryMsg::Disconnect { id: 1 },
        ])
        .await;
        assert_eq!(registry.conductor, None);
        assert!(registry.conns.is_empty());
        assert!(matches!(choir.last(), Some(ChoirMsg::SetConductor(None))));
    }
}
