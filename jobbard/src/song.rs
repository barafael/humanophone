//! Song files: one step per line, `<chord symbol | notes | -> [beats]`.
//!
//! ```text
//! # Autumn-ish
//! Gm9          4
//! C7b9         4
//! C3 G3 E4 C5  2     # explicit notes (two or more; one token is a chord)
//! -            1     # rest
//! ```
//!
//! Chord symbols are parsed by kord and voiced from the root at octave 4,
//! with the root an octave down (or the slash note just below, as in `C/E`)
//! for the basses. kord spells 6/9 chords `C6add9`. Beats default to 4.

use anyhow::{Context, bail};
use klib::core::base::Parsable;
use klib::core::chord::{Chord, HasChord, HasRoot, HasSlash};
use klib::core::note::{HasNoteId, Note};
use morivar::{Pitch, parse_note};

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// Ascending; empty for a rest.
    pub notes: Vec<Pitch>,
    pub beats: f64,
}

pub fn parse_song(text: &str) -> anyhow::Result<Vec<Step>> {
    let mut steps = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if let Some(step) = parse_line(line).with_context(|| format!("line {}: {line:?}", n + 1))? {
            steps.push(step);
        }
    }
    if steps.is_empty() {
        bail!("the song has no steps");
    }
    Ok(steps)
}

fn parse_line(line: &str) -> anyhow::Result<Option<Step>> {
    let line = line.split('#').next().unwrap_or_default();
    let mut tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.is_empty() {
        return Ok(None);
    }
    let beats = match tokens.last().and_then(|t| t.parse::<f64>().ok()) {
        Some(beats) if tokens.len() > 1 => {
            tokens.pop();
            beats
        }
        _ => 4.0,
    };
    if !(beats > 0.0) {
        bail!("beats must be positive");
    }

    let mut notes: Vec<Pitch> = match tokens.as_slice() {
        ["-"] | ["rest"] => Vec::new(),
        // One token is always a chord: "G7" is a G seventh, not the note G7.
        [symbol] => voice_chord(symbol)?,
        _ if tokens.iter().all(|t| parse_note(t).is_some()) => {
            tokens.iter().filter_map(|t| parse_note(t)).collect()
        }
        _ => bail!("expected one chord symbol, or note names like C4 E♭4"),
    };
    notes.sort_unstable();
    notes.dedup();
    Ok(Some(Step { notes, beats }))
}

fn voice_chord(symbol: &str) -> anyhow::Result<Vec<Pitch>> {
    let chord = Chord::parse(symbol).map_err(|e| anyhow::anyhow!("not a chord symbol ({e})"))?;
    let mut notes: Vec<Pitch> = chord
        .chord()
        .into_iter()
        .map(midi)
        .collect::<Option<_>>()
        .context("chord out of MIDI range")?;
    let root = midi(chord.root()).context("chord out of MIDI range")?;
    // `slash()` is the root unless the symbol names another bass note.
    let bass_class = midi(chord.slash()).context("chord out of MIDI range")? % 12;
    // kord puts a slash note just below the root; we place the bass ourselves.
    notes.retain(|&p| p >= root);
    // The bass: the nearest pitch of its class below the root (the root an
    // octave down, for plain chords).
    let bass = (0..root)
        .rev()
        .find(|p| p % 12 == bass_class)
        .context("chord root too low")?;
    notes.push(bass);
    Ok(notes)
}

/// kord numbers notes from C0 = 0; MIDI from C-1 = 0.
fn midi(note: Note) -> Option<Pitch> {
    let p = note.id_index() as u16 + 12;
    Pitch::try_from(p).ok().filter(|&p| p <= 127)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chord_symbols_are_voiced_with_a_bass_root() {
        let steps = parse_song("C 2\nAm\n").unwrap();
        assert_eq!(
            steps[0],
            Step {
                notes: vec![48, 60, 64, 67],
                beats: 2.0
            }
        );
        assert_eq!(steps[1].notes, vec![57, 69, 72, 76]);
        assert_eq!(steps[1].beats, 4.0);
    }

    #[test]
    fn a_lone_token_is_a_chord_even_if_it_looks_like_a_note() {
        let steps = parse_song("G7 1\n").unwrap();
        assert_eq!(steps[0].notes, vec![55, 67, 71, 74, 77]); // G3 bass + G4 B4 D5 F5
    }

    #[test]
    fn explicit_notes_rests_and_comments() {
        let song = "# intro\nC3 G3 E4 C5 1.5  # open voicing\n\n- 1\n";
        let steps = parse_song(song).unwrap();
        assert_eq!(
            steps,
            vec![
                Step {
                    notes: vec![48, 55, 64, 72],
                    beats: 1.5
                },
                Step {
                    notes: vec![],
                    beats: 1.0
                },
            ]
        );
    }

    #[test]
    fn richer_symbols_parse() {
        for symbol in [
            "Gm9", "C7b9", "Fmaj7", "Bb6add9", "Dm7b5", "E7#9", "Csus4", "Cdim7",
        ] {
            let notes = voice_chord(symbol).unwrap_or_else(|e| panic!("{symbol}: {e}"));
            assert!(notes.len() >= 4, "{symbol}: {notes:?}");
        }
    }

    #[test]
    fn slash_chords_put_the_slash_note_in_the_bass() {
        // C/E: E3 under C4 E4 G4, and no C bass.
        assert_eq!(voice_chord("C/E").unwrap(), vec![60, 64, 67, 52]);
        // Am/G: G4 just under A4 C5 E5, no A3.
        assert_eq!(voice_chord("Am/G").unwrap(), vec![69, 72, 76, 67]);
    }

    #[test]
    fn errors_name_the_line() {
        let err = parse_song("C\nNotAChord!!\n").unwrap_err();
        assert!(format!("{err:#}").contains("line 2"), "{err:#}");
        assert!(parse_song("# nothing\n").is_err());
        assert!(parse_song("C 0").is_err());
    }
}
