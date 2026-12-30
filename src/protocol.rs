//! Wire messages. Encoded with postcard, so each is only a few bytes:
//! e.g. `NoteOn(60)` = 2 bytes, `Note(Some(64))` = 3 bytes.

use crate::alloc::{Part, Pitch};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum Role {
    Conductor,
    Singer(Part),
}

#[cfg_attr(not(feature = "server"), allow(dead_code))]
/// The server pings every client this often...
pub const HEARTBEAT_MS: u64 = 5_000;
/// ...and either side treats a connection silent for this long as dead.
pub const TIMEOUT_MS: u64 = 15_000;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum ClientMsg {
    /// Take a role, or drop it with `None`. Conducting is refused if taken.
    SetRole(Option<Role>),
    NoteOn(Pitch),
    NoteOff(Pitch),
    Sustain(bool),
    /// First message on every connection: a random id kept per browser tab
    /// (it survives reloads). A connection with the same id replaces the old
    /// one at once, even if the server hasn't noticed that one is dead yet.
    Hello(u64),
    /// Answer to `ServerMsg::Ping`.
    Pong,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum ServerMsg {
    /// To a singer: sing this pitch, or rest.
    Note(Option<Pitch>),
    /// To the conductor: number of singers per part, in `Part::ALL` order (S, A, T, B).
    Singers([u8; 4]),
    /// To a would-be conductor: someone else is conducting.
    ConductorTaken,
    /// Heartbeat; answer with `ClientMsg::Pong`.
    Ping,
    /// A newer connection with this session took over (e.g. a duplicated
    /// tab). Stop reconnecting, or the two would keep evicting each other.
    Replaced,
}

/// Translate a raw MIDI message (any channel) into a protocol message.
/// Only note on/off and the sustain pedal (CC 64) matter.
pub fn midi_to_msg(data: &[u8]) -> Option<ClientMsg> {
    let &[status, d1, d2, ..] = data else {
        return None;
    };
    match (status & 0xF0, d1, d2) {
        (0x90, n, v) if v > 0 => Some(ClientMsg::NoteOn(n)),
        (0x80, n, _) | (0x90, n, 0) => Some(ClientMsg::NoteOff(n)),
        (0xB0, 64, v) => Some(ClientMsg::Sustain(v >= 64)),
        _ => None,
    }
}

/// "C4", "F♯3", …
pub fn note_name(p: Pitch) -> String {
    const NAMES: [&str; 12] = [
        "C", "C♯", "D", "E♭", "E", "F", "F♯", "G", "A♭", "A", "B♭", "B",
    ];
    format!("{}{}", NAMES[(p % 12) as usize], p as i32 / 12 - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midi_parsing() {
        assert_eq!(midi_to_msg(&[0x90, 60, 100]), Some(ClientMsg::NoteOn(60)));
        assert_eq!(midi_to_msg(&[0x93, 60, 100]), Some(ClientMsg::NoteOn(60))); // channel 4
        assert_eq!(midi_to_msg(&[0x90, 60, 0]), Some(ClientMsg::NoteOff(60))); // running-status off
        assert_eq!(midi_to_msg(&[0x80, 60, 64]), Some(ClientMsg::NoteOff(60)));
        assert_eq!(
            midi_to_msg(&[0xB0, 64, 127]),
            Some(ClientMsg::Sustain(true))
        );
        assert_eq!(
            midi_to_msg(&[0xB0, 64, 10]),
            Some(ClientMsg::Sustain(false))
        );
        assert_eq!(midi_to_msg(&[0xB0, 1, 127]), None); // mod wheel
        assert_eq!(midi_to_msg(&[0xF8]), None); // clock
    }

    #[test]
    fn names() {
        assert_eq!(note_name(60), "C4");
        assert_eq!(note_name(40), "E2");
        assert_eq!(note_name(70), "B♭4");
    }
}
