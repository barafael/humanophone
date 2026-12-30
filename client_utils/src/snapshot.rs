use morivar::{ClientMsg, Pitch};
use std::collections::BTreeSet;

/// What a conductor is holding right now, so a reconnect can restore it:
/// the server released everything when the old connection went away.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Snapshot {
    pub held: BTreeSet<Pitch>,
    pub sustain: bool,
}

impl Snapshot {
    pub fn apply(&mut self, msg: &ClientMsg) {
        match *msg {
            ClientMsg::NoteOn(p) => {
                self.held.insert(p);
            }
            ClientMsg::NoteOff(p) => {
                self.held.remove(&p);
            }
            ClientMsg::Sustain(on) => self.sustain = on,
            _ => {}
        }
    }

    /// Messages that bring a fresh connection to this state.
    pub fn replay(&self) -> impl Iterator<Item = ClientMsg> + '_ {
        self.sustain
            .then_some(ClientMsg::Sustain(true))
            .into_iter()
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
                ClientMsg::NoteOn(64),
                ClientMsg::NoteOn(67)
            ]
        );
    }

    #[test]
    fn empty_replays_nothing() {
        assert_eq!(Snapshot::default().replay().count(), 0);
    }
}
