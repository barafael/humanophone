use morivar::{ClientMsg, Pitch};
use std::collections::BTreeSet;

/// What a conductor is holding right now, so a reconnect can restore it:
/// the server released everything when the old connection went away.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Snapshot {
    /// Keys down.
    pub held: BTreeSet<Pitch>,
    pub sustain: bool,
    /// Keys let go while the pedal is down: still sounding.
    pub sustained: BTreeSet<Pitch>,
}

impl Snapshot {
    pub fn apply(&mut self, msg: &ClientMsg) {
        match *msg {
            ClientMsg::NoteOn(p) => {
                self.held.insert(p);
                self.sustained.remove(&p);
            }
            ClientMsg::NoteOff(p) => {
                if self.held.remove(&p) && self.sustain {
                    self.sustained.insert(p);
                }
            }
            ClientMsg::Sustain(on) => {
                self.sustain = on;
                if !on {
                    self.sustained.clear();
                }
            }
            _ => {}
        }
    }

    /// Messages that bring a fresh connection to this state: the pedal,
    /// the notes it holds (pressed and let go again under it), the keys down.
    pub fn replay(&self) -> impl Iterator<Item = ClientMsg> + '_ {
        self.sustain
            .then_some(ClientMsg::Sustain(true))
            .into_iter()
            .chain(
                self.sustained
                    .iter()
                    .flat_map(|&p| [ClientMsg::NoteOn(p), ClientMsg::NoteOff(p)]),
            )
            .chain(self.held.iter().map(|&p| ClientMsg::NoteOn(p)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_pedal_then_keys() {
        let mut s = Snapshot::default();
        for m in [
            ClientMsg::NoteOn(60),
            ClientMsg::NoteOn(64),
            ClientMsg::Sustain(true),
            ClientMsg::NoteOff(60),
            ClientMsg::NoteOn(67),
        ] {
            s.apply(&m);
        }
        let replay: Vec<_> = s.replay().collect();
        assert_eq!(
            replay,
            [
                ClientMsg::Sustain(true),
                ClientMsg::NoteOn(60), // let go under the pedal: still sounding
                ClientMsg::NoteOff(60),
                ClientMsg::NoteOn(64),
                ClientMsg::NoteOn(67)
            ]
        );
    }

    #[test]
    fn pedal_up_lets_sustained_notes_go() {
        let mut s = Snapshot::default();
        for m in [
            ClientMsg::Sustain(true),
            ClientMsg::NoteOn(60),
            ClientMsg::NoteOff(60),
            ClientMsg::Sustain(false),
        ] {
            s.apply(&m);
        }
        assert_eq!(s.replay().count(), 0);
    }

    #[test]
    fn empty_replays_nothing() {
        assert_eq!(Snapshot::default().replay().count(), 0);
    }
}
