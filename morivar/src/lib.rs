//! Morivar: the humanophone wire protocol.
//!
//! Messages are encoded with postcard, so each is only a few bytes:
//! `NoteOn(60)` = 2 bytes, `Note(Some(64))` = 3 bytes.
//!
//! **Compatibility rule:** `ClientMsg::Hello` and `ServerMsg::Incompatible`
//! are variant 0 and their fields never change, so a client and a server of
//! different versions can always exchange those two and fail cleanly.
//! Anything else may change, as long as [`PROTOCOL_VERSION`] is bumped.

use serde::{Deserialize, Serialize};

/// Bump on any change to the messages below.
pub const PROTOCOL_VERSION: u16 = 1;

/// The server pings every client this often...
pub const HEARTBEAT_MS: u64 = 5_000;
/// ...and either side treats a connection silent for this long as dead.
pub const TIMEOUT_MS: u64 = 15_000;

/// Path of the websocket endpoint on the server.
pub const WS_PATH: &str = "/api/ws";

/// MIDI note number.
pub type Pitch = u8;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Part {
    Bass,
    Tenor,
    Alto,
    Soprano,
}

impl Part {
    /// Display order, highest voice first.
    pub const ALL: [Part; 4] = [Part::Soprano, Part::Alto, Part::Tenor, Part::Bass];

    /// Inclusive comfortable range in MIDI note numbers.
    pub fn range(self) -> (Pitch, Pitch) {
        match self {
            Part::Soprano => (60, 79), // C4–G5
            Part::Alto => (53, 74),    // F3–D5
            Part::Tenor => (48, 67),   // C3–G4
            Part::Bass => (40, 60),    // E2–C4
        }
    }

    pub fn center(self) -> Pitch {
        let (lo, hi) = self.range();
        (lo + hi) / 2
    }

    pub fn name(self) -> &'static str {
        match self {
            Part::Soprano => "Soprano",
            Part::Alto => "Alto",
            Part::Tenor => "Tenor",
            Part::Bass => "Bass",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum Role {
    Conductor,
    Singer(Part),
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum ClientMsg {
    /// First message on every connection. `session` is a random id kept per
    /// browser tab (it survives reloads) or per native client run: a new
    /// connection with the same id replaces the old one at once, even if the
    /// server hasn't noticed that one is dead yet. Variant 0, frozen.
    Hello {
        version: u16,
        session: u64,
    },
    /// Take a role, or drop it with `None`. Conducting is refused if taken.
    SetRole(Option<Role>),
    NoteOn(Pitch),
    NoteOff(Pitch),
    Sustain(bool),
    /// Answer to `ServerMsg::Ping`.
    Pong,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum ServerMsg {
    /// The client speaks another protocol version (or not even `Hello`).
    /// The server closes the connection after sending this. Variant 0, frozen.
    Incompatible { server_version: u16 },
    /// To a singer: sing this pitch, or rest.
    Note(Option<Pitch>),
    /// To the conductor: number of singers per part, in `Part::ALL` order (S, A, T, B).
    Singers([u8; 4]),
    /// To the conductor: name of the chord being held (e.g. "Cmaj7"), if any.
    Chord(Option<String>),
    /// To a would-be conductor: someone else is conducting.
    ConductorTaken,
    /// Heartbeat; answer with `ClientMsg::Pong`.
    Ping,
    /// A newer connection with this session took over (e.g. a duplicated
    /// tab). Stop reconnecting, or the two would keep evicting each other.
    Replaced,
}

impl ClientMsg {
    pub fn hello(session: u64) -> Self {
        ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            session,
        }
    }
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

const NAMES: [&str; 12] = [
    "C", "C♯", "D", "E♭", "E", "F", "F♯", "G", "A♭", "A", "B♭", "B",
];

/// "C4", "F♯3", …
pub fn note_name(p: Pitch) -> String {
    format!("{}{}", NAMES[(p % 12) as usize], p as i32 / 12 - 1)
}

/// Parse "C4", "F#3", "Bb2", "E♭5" into a MIDI note number.
pub fn parse_note(s: &str) -> Option<Pitch> {
    let mut chars = s.chars();
    let letter = chars.next()?.to_ascii_uppercase();
    let base: i32 = match letter {
        'C' => 0,
        'D' => 2,
        'E' => 4,
        'F' => 5,
        'G' => 7,
        'A' => 9,
        'B' => 11,
        _ => return None,
    };
    let rest = chars.as_str();
    let (shift, octave) = match rest.chars().next()? {
        '#' | '♯' => (1, &rest[rest.chars().next()?.len_utf8()..]),
        'b' | '♭' => (-1, &rest[rest.chars().next()?.len_utf8()..]),
        _ => (0, rest),
    };
    let octave: i32 = octave.parse().ok()?;
    Pitch::try_from(base + shift + (octave + 1) * 12)
        .ok()
        .filter(|p| *p <= 127)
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
    fn names_round_trip() {
        assert_eq!(note_name(60), "C4");
        assert_eq!(note_name(40), "E2");
        assert_eq!(note_name(70), "B♭4");
        for p in 0..=127 {
            assert_eq!(parse_note(&note_name(p)), Some(p), "{p}");
        }
        assert_eq!(parse_note("F#3"), Some(54));
        assert_eq!(parse_note("Bb2"), Some(46));
        assert_eq!(parse_note("H4"), None);
        assert_eq!(parse_note("C"), None);
    }

    /// The frozen handshake: these bytes must never change, so mismatched
    /// versions can still recognise each other.
    #[test]
    fn handshake_encoding_is_frozen() {
        let hello = postcard::to_stdvec(&ClientMsg::Hello {
            version: 7,
            session: 1,
        })
        .unwrap();
        assert_eq!(hello, [0, 7, 1]);
        let nope = postcard::to_stdvec(&ServerMsg::Incompatible { server_version: 7 }).unwrap();
        assert_eq!(nope, [0, 7]);
    }

    #[test]
    fn note_messages_stay_tiny() {
        assert_eq!(
            postcard::to_stdvec(&ClientMsg::NoteOn(60)).unwrap().len(),
            2
        );
        assert_eq!(
            postcard::to_stdvec(&ServerMsg::Note(Some(64)))
                .unwrap()
                .len(),
            3
        );
        assert_eq!(postcard::to_stdvec(&ServerMsg::Ping).unwrap().len(), 1);
    }
}
