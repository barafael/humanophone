//! Choir: owns the [`Engine`] and its timer. Turns the conductor's note
//! events into per-singer notes and tells the conductor what chord is held.

use super::{ConnId, Outbox};
use crate::engine::{Engine, Millis};
use morivar::{Part, Pitch, ServerMsg};
use std::collections::HashMap;
use tokio::sync::{mpsc, watch};
use tokio::time::{Duration, Instant, sleep_until};

#[derive(Debug)]
pub enum ChoirMsg {
    AddSinger {
        id: ConnId,
        part: Part,
        outbox: Outbox,
    },
    RemoveSinger {
        id: ConnId,
    },
    /// A new conductor, or `None` when they left (every note is released).
    SetConductor(Option<Outbox>),
    NoteOn(Pitch),
    NoteOff(Pitch),
    Sustain(bool),
}

#[derive(Debug, Default)]
pub struct Choir {
    pub engine: Engine,
    singers: HashMap<ConnId, Outbox>,
    conductor: Option<Outbox>,
}

impl Choir {
    /// Runs until `rx` closes, then finishes any pending reallocation.
    ///
    /// Publishes the sounding pitches on `sounding` for the chord namer and
    /// forwards the names coming back on `names` to the conductor (`watch`
    /// both ways: latest value only, so this pair can never seize).
    pub async fn event_loop(
        mut self,
        mut rx: mpsc::Receiver<ChoirMsg>,
        sounding: watch::Sender<Vec<Pitch>>,
        mut names: watch::Receiver<Option<String>>,
    ) -> Self {
        let start = Instant::now();
        let now = || start.elapsed().as_millis() as Millis;
        loop {
            let deadline = self
                .engine
                .next_deadline()
                .map(|d| start + Duration::from_millis(d));
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(msg) => {
                        let new_conductor = matches!(msg, ChoirMsg::SetConductor(Some(_)));
                        self.handle(msg, now());
                        // Names only come on change: a new conductor (or one
                        // back after leaving) still shows whatever it saw last.
                        if new_conductor {
                            let name = names.borrow().clone();
                            self.tell_conductor(ServerMsg::Chord(name));
                        }
                    }
                    None => break,
                },
                _ = async { sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {}
                Ok(()) = names.changed() => {
                    let name = names.borrow_and_update().clone();
                    self.tell_conductor(ServerMsg::Chord(name));
                }
            }
            self.flush(now(), &sounding);
        }
        // Graceful end: deliver what was still being gathered.
        while let Some(due) = self.engine.next_deadline() {
            self.flush(due.max(now()), &sounding);
        }
        self
    }

    fn handle(&mut self, msg: ChoirMsg, now: Millis) {
        match msg {
            ChoirMsg::AddSinger { id, part, outbox } => {
                self.singers.insert(id, outbox);
                self.engine.add_singer(id, part, now);
            }
            ChoirMsg::RemoveSinger { id } => {
                self.singers.remove(&id);
                self.engine.remove_singer(id, now);
            }
            ChoirMsg::SetConductor(outbox) => {
                if outbox.is_none() {
                    self.engine.release_all(now);
                }
                self.conductor = outbox;
            }
            ChoirMsg::NoteOn(p) => self.engine.note_on(p, now),
            ChoirMsg::NoteOff(p) => self.engine.note_off(p, now),
            ChoirMsg::Sustain(on) => self.engine.sustain(on, now),
        }
    }

    fn tell_conductor(&self, msg: ServerMsg) {
        if let Some(c) = &self.conductor {
            let _ = c.send(msg);
        }
    }

    fn flush(&mut self, now: Millis, sounding: &watch::Sender<Vec<Pitch>>) {
        let changes = self.engine.poll(now);
        if changes.is_empty() && self.engine.sounding() == sounding.borrow().as_slice() {
            return;
        }
        for (id, pitch) in changes {
            if let Some(outbox) = self.singers.get(&id) {
                let _ = outbox.send(ServerMsg::Note(pitch));
            }
        }
        let current = self.engine.sounding();
        sounding.send_if_modified(|s| {
            let changed = s.as_slice() != current;
            if changed {
                *s = current.to_vec();
            }
            changed
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    fn drain(rx: &mut mpsc::UnboundedReceiver<ServerMsg>) -> Vec<ServerMsg> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn chord_reaches_each_singer_and_namer() {
        let (tx, rx) = mpsc::channel(32);
        let (sounding_tx, sounding_rx) = watch::channel(Vec::new());
        let (_names_tx, names_rx) = watch::channel(None);
        let (sop, mut sop_rx) = unbounded_channel();
        let (bass, mut bass_rx) = unbounded_channel();

        for msg in [
            ChoirMsg::AddSinger {
                id: 1,
                part: Part::Soprano,
                outbox: sop,
            },
            ChoirMsg::AddSinger {
                id: 2,
                part: Part::Bass,
                outbox: bass,
            },
            ChoirMsg::NoteOn(48),
            ChoirMsg::NoteOn(55),
            ChoirMsg::NoteOn(64),
            ChoirMsg::NoteOn(72),
        ] {
            tx.send(msg).await.unwrap();
        }
        drop(tx);
        Choir::default().event_loop(rx, sounding_tx, names_rx).await;

        assert_eq!(drain(&mut sop_rx).last(), Some(&ServerMsg::Note(Some(72))));
        assert_eq!(drain(&mut bass_rx).last(), Some(&ServerMsg::Note(Some(48))));
        assert_eq!(*sounding_rx.borrow(), vec![48, 55, 64, 72]);
    }

    #[tokio::test(start_paused = true)]
    async fn conductor_leaving_silences_everyone() {
        let (tx, rx) = mpsc::channel(32);
        let (sounding_tx, _sounding_rx) = watch::channel(Vec::new());
        let (_names_tx, names_rx) = watch::channel(None);
        let (alto, mut alto_rx) = unbounded_channel();
        let (cond, _cond_rx) = unbounded_channel();

        let choir = tokio::spawn(Choir::default().event_loop(rx, sounding_tx, names_rx));
        tx.send(ChoirMsg::SetConductor(Some(cond))).await.unwrap();
        tx.send(ChoirMsg::AddSinger {
            id: 1,
            part: Part::Alto,
            outbox: alto,
        })
        .await
        .unwrap();
        tx.send(ChoirMsg::NoteOn(64)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await; // paused clock: instant
        assert_eq!(drain(&mut alto_rx).last(), Some(&ServerMsg::Note(Some(64))));

        tx.send(ChoirMsg::SetConductor(None)).await.unwrap();
        drop(tx);
        choir.await.unwrap();
        assert_eq!(drain(&mut alto_rx).last(), Some(&ServerMsg::Note(None)));
    }

    #[tokio::test(start_paused = true)]
    async fn chord_names_go_to_the_conductor() {
        let (tx, rx) = mpsc::channel(32);
        let (sounding_tx, _sounding_rx) = watch::channel(Vec::new());
        let (names_tx, names_rx) = watch::channel(None);
        let (cond, mut cond_rx) = unbounded_channel();

        let choir = tokio::spawn(Choir::default().event_loop(rx, sounding_tx, names_rx));
        tx.send(ChoirMsg::SetConductor(Some(cond))).await.unwrap();
        tokio::task::yield_now().await;
        names_tx.send(Some("Cmaj7".into())).unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(tx);
        choir.await.unwrap();
        assert!(drain(&mut cond_rx).contains(&ServerMsg::Chord(Some("Cmaj7".into()))));
    }
}
