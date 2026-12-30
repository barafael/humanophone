//! Chord namer: names whatever the choir is sounding, using kord, off the
//! note path (the choir never waits for it).
//!
//! kord is slow: ~150 ms per chord in release, seconds in debug builds. So
//! the namer runs on its own thread (see `server::serve`), reads only the
//! latest voicing (`watch`), and caches every name it has worked out.

use klib::core::{base::HasName, chord::Chord, note::Note};
use morivar::Pitch;
use std::collections::HashMap;
use tokio::sync::watch;

#[derive(Debug, Default)]
pub struct ChordNamer {
    /// Close voicing → name, for every chord seen so far.
    cache: HashMap<Vec<Pitch>, Option<String>>,
    /// How many names it published (for tests and logs).
    pub published: usize,
}

impl ChordNamer {
    /// Reads sounding pitches (latest only), publishes their chord name.
    /// Ends when the sender of `sounding` is dropped.
    pub async fn event_loop(
        mut self,
        mut sounding: watch::Receiver<Vec<Pitch>>,
        names: watch::Sender<Option<String>>,
    ) -> Self {
        while sounding.changed().await.is_ok() {
            let voicing = close_voicing(&sounding.borrow_and_update());
            let name = self
                .cache
                .entry(voicing)
                .or_insert_with_key(|v| name_close_voicing(v))
                .clone();
            if names.send_if_modified(|current| {
                let changed = *current != name;
                *current = name;
                changed
            }) {
                self.published += 1;
            }
        }
        self
    }
}

/// kord's best guess for these pitches, e.g. "Cmaj7". It needs at least
/// three distinct pitch classes; anything less has no name.
pub fn chord_name(pitches: &[Pitch]) -> Option<String> {
    name_close_voicing(&close_voicing(pitches))
}

fn name_close_voicing(voicing: &[Pitch]) -> Option<String> {
    let notes: Vec<Note> = voicing
        .iter()
        .filter_map(|&p| Note::try_from_midi(p).ok())
        .collect();
    let candidates = Chord::try_from_notes(&notes).ok()?;
    // kord's own order sometimes prefers exotic readings (E G C as
    // "Em(♯5)"): pick the plainest name, kord's order breaking ties.
    candidates
        .iter()
        .map(|c| c.name())
        .enumerate()
        .min_by_key(|(i, name)| (oddness(name), *i))
        .map(|(_, name)| name)
}

/// Alterations in parentheses count double, a slash (inversion) once.
fn oddness(name: &str) -> usize {
    name.matches('(').count() * 2 + name.matches('/').count()
}

/// kord only recognises close voicings: keep the bass note and fold every
/// other pitch class, once, into the octave above it. A choir voicing like
/// C3 G3 E4 C5 becomes C3 E3 G3.
fn close_voicing(pitches: &[Pitch]) -> Vec<Pitch> {
    let Some(&bass) = pitches.iter().min() else {
        return Vec::new();
    };
    let mut voiced: Vec<Pitch> = pitches.iter().map(|&p| bass + (p - bass) % 12).collect();
    voiced.sort_unstable();
    voiced.dedup();
    voiced
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_common_chords() {
        assert_eq!(chord_name(&[48, 52, 55]).as_deref(), Some("C"));
        assert_eq!(chord_name(&[48, 55, 64, 72]).as_deref(), Some("C"));
        assert_eq!(chord_name(&[57, 60, 64]).as_deref(), Some("Am"));
        assert_eq!(chord_name(&[48, 52, 55, 59]).as_deref(), Some("Cmaj7"));
        assert_eq!(chord_name(&[43, 47, 50, 53]).as_deref(), Some("G7"));
    }

    #[test]
    fn spread_and_inverted_voicings() {
        // First inversion: kord names the chord, not the bass.
        assert_eq!(chord_name(&[40, 55, 60, 72]).as_deref(), Some("C"));
        assert_eq!(close_voicing(&[48, 55, 64, 72]), vec![48, 52, 55]);
    }

    #[test]
    fn too_few_notes_have_no_name() {
        assert_eq!(chord_name(&[]), None);
        assert_eq!(chord_name(&[60]), None);
        assert_eq!(chord_name(&[60, 64]), None);
        assert_eq!(chord_name(&[48, 60, 72]), None); // octaves only
    }

    #[tokio::test]
    async fn publishes_latest_name() {
        let (tx, rx) = watch::channel(Vec::new());
        let (names_tx, names_rx) = watch::channel(None);
        tx.send(vec![60, 64]).unwrap(); // overwritten before the namer looks
        tx.send(vec![48, 52, 55]).unwrap();
        drop(tx);
        let namer = ChordNamer::default().event_loop(rx, names_tx).await;
        assert_eq!(names_rx.borrow().as_deref(), Some("C"));
        assert_eq!(namer.published, 1);
    }

    #[tokio::test]
    async fn same_chord_in_another_voicing_comes_from_the_cache() {
        let (tx, rx) = watch::channel(Vec::new());
        let (names_tx, _names_rx) = watch::channel(None);
        let mut namer = ChordNamer::default();
        namer.cache.insert(vec![48, 52, 55], Some("cached".into()));
        tx.send(vec![48, 55, 64, 72]).unwrap(); // folds to 48 52 55
        drop(tx);
        let namer = namer.event_loop(rx, names_tx).await;
        assert_eq!(namer.cache.len(), 1);
        assert_eq!(namer.published, 1);
    }
}
