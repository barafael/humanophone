//! Conductor state machine: turns a stream of MIDI-ish events into per-singer
//! pitch changes. Time is passed in explicitly (milliseconds), so this is pure
//! and testable; the server drives it with a real clock.

use crate::alloc::{Held, Part, Pitch, SingerId, SingerIn, allocate};
use std::collections::{BTreeMap, HashMap};

pub type Millis = u64;

/// Key events this close together are treated as one chord: the window
/// restarts with every event...
pub const CHORD_WINDOW: Millis = 30;
/// ...but never stretches further than this past the first event, so a slow
/// arpeggio can't hold everyone back.
pub const MAX_CHORD_SPREAD: Millis = 80;
/// When releasing leaves nothing held, keep the old notes sounding this long,
/// so a gap between chords doesn't flash "rest".
pub const RELEASE_GRACE: Millis = 80;

#[derive(Debug, Clone, Copy)]
struct Singer {
    part: Part,
    /// Last pitch sent to this singer; `None` until their first update, so a
    /// new singer always receives their initial state (a note or a rest).
    sent: Option<Option<Pitch>>,
}

#[derive(Debug, Default)]
pub struct Engine {
    seq: u64,
    /// Keys physically down: pitch → press order.
    pressed: HashMap<Pitch, u64>,
    sustain: bool,
    /// Released while the pedal was down: pitch → press order.
    sustained: HashMap<Pitch, u64>,
    /// Released (and not sustained): pitch → (press order, release time).
    releasing: HashMap<Pitch, (u64, Millis)>,
    singers: BTreeMap<SingerId, Singer>,
    /// When the next reallocation is due.
    due: Option<Millis>,
    /// First key event of the chord currently being gathered.
    window_start: Option<Millis>,
    /// Pitches of the last allocation, ascending (for naming the chord).
    sounding: Vec<Pitch>,
}

impl Engine {
    fn schedule(&mut self, at: Millis) {
        self.due = Some(self.due.map_or(at, |d| d.min(at)));
    }

    /// A key event: (re)start the chord-gathering window.
    fn gather(&mut self, now: Millis) {
        let start = *self.window_start.get_or_insert(now);
        self.due = Some((now + CHORD_WINDOW).min(start + MAX_CHORD_SPREAD));
    }

    pub fn note_on(&mut self, pitch: Pitch, now: Millis) {
        self.seq += 1;
        self.pressed.insert(pitch, self.seq);
        self.sustained.remove(&pitch);
        // A new chord starts: anything in its release grace is over.
        self.releasing.clear();
        self.gather(now);
    }

    pub fn note_off(&mut self, pitch: Pitch, now: Millis) {
        let Some(order) = self.pressed.remove(&pitch) else {
            return;
        };
        if self.sustain {
            self.sustained.insert(pitch, order);
        } else {
            self.releasing.insert(pitch, (order, now));
            self.gather(now);
        }
    }

    pub fn sustain(&mut self, on: bool, now: Millis) {
        if self.sustain == on {
            return;
        }
        self.sustain = on;
        if !on {
            for (pitch, order) in self.sustained.drain() {
                self.releasing.insert(pitch, (order, now));
            }
            self.schedule(now + CHORD_WINDOW);
        }
    }

    /// Drop every note immediately (e.g. the conductor disconnected).
    pub fn release_all(&mut self, now: Millis) {
        self.pressed.clear();
        self.sustained.clear();
        self.releasing.clear();
        self.sustain = false;
        self.schedule(now);
    }

    /// The singers changed: reallocate now, unless a chord is still being
    /// gathered, whose update will include them anyway (firing early would
    /// split the chord into two updates for everyone).
    fn singers_changed(&mut self, now: Millis) {
        if self.window_start.is_none() {
            self.schedule(now);
        }
    }

    pub fn add_singer(&mut self, id: SingerId, part: Part, now: Millis) {
        self.singers.insert(id, Singer { part, sent: None });
        self.singers_changed(now);
    }

    /// Returns whether `id` was a singer.
    pub fn remove_singer(&mut self, id: SingerId, now: Millis) -> bool {
        let removed = self.singers.remove(&id).is_some();
        if removed {
            self.singers_changed(now);
        }
        removed
    }

    #[cfg(test)]
    pub fn current(&self, id: SingerId) -> Option<Pitch> {
        self.singers.get(&id).and_then(|s| s.sent.flatten())
    }

    /// Pitches sounding as of the last `poll` that reallocated, ascending.
    pub fn sounding(&self) -> &[Pitch] {
        &self.sounding
    }

    /// When `poll` next needs to be called, if at all.
    pub fn next_deadline(&self) -> Option<Millis> {
        self.due
    }

    /// Notes that should sound right now.
    fn held(&mut self, now: Millis) -> Vec<Held> {
        let mut held: Vec<Held> = self
            .pressed
            .iter()
            .chain(self.sustained.iter())
            .map(|(&pitch, &order)| Held { pitch, order })
            .collect();

        if held.is_empty() {
            // Nothing else sounds: the released notes ring on together until
            // the grace after the last of them is over. (Each by its own
            // release would end a chord let go over a few ms note by note,
            // re-voicing the singers on the way out.)
            let last = self.releasing.values().map(|&(_, at)| at).max();
            match last.map(|at| at + RELEASE_GRACE) {
                Some(end) if now < end => {
                    held.extend(
                        self.releasing
                            .iter()
                            .map(|(&pitch, &(order, _))| Held { pitch, order }),
                    );
                    self.schedule(end);
                }
                _ => self.releasing.clear(),
            }
        } else {
            self.releasing.clear();
        }
        held
    }

    /// Run any due reallocation. Returns singers whose pitch changed.
    pub fn poll(&mut self, now: Millis) -> Vec<(SingerId, Option<Pitch>)> {
        match self.due {
            Some(d) if d <= now => {
                self.due = None;
                self.window_start = None;
            }
            _ => return Vec::new(),
        }

        let held = self.held(now);
        self.sounding = held.iter().map(|h| h.pitch).collect();
        self.sounding.sort_unstable();
        self.sounding.dedup();
        let singers: Vec<SingerIn> = self
            .singers
            .iter()
            .map(|(&id, s)| SingerIn {
                id,
                part: s.part,
                prev: s.sent.flatten(),
            })
            .collect();

        let mut changes = Vec::new();
        for (id, pitch) in allocate(&held, &singers) {
            let s = self.singers.get_mut(&id).unwrap();
            if s.sent != Some(pitch) {
                s.sent = Some(pitch);
                changes.push((id, pitch));
            }
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Part::*;

    fn satb() -> Engine {
        let mut e = Engine::default();
        for (id, part) in [(0, Soprano), (1, Alto), (2, Tenor), (3, Bass)] {
            e.add_singer(id, part, 0);
        }
        e.poll(0);
        e
    }

    fn play(e: &mut Engine, notes: &[Pitch], t: Millis) {
        for (i, &n) in notes.iter().enumerate() {
            e.note_on(n, t + i as Millis * 5);
        }
    }

    /// Every poll the server would make from `from` to `to`: what changed.
    fn drive(e: &mut Engine, from: Millis, to: Millis) -> Vec<(Millis, SingerId, Option<Pitch>)> {
        let mut out = Vec::new();
        while let Some(due) = e.next_deadline().filter(|&d| d <= to) {
            let now = due.max(from);
            out.extend(e.poll(now).into_iter().map(|(id, p)| (now, id, p)));
        }
        out
    }

    #[test]
    fn a_chord_let_go_over_a_few_ms_goes_straight_to_rest() {
        let mut e = satb();
        play(&mut e, &[48, 64, 67, 72], 100);
        drive(&mut e, 100, 300);
        // The bass key first, the others 4 ms later: as the testbox's
        // lossy scenario saw a conductor's NoteOffs arrive.
        e.note_off(48, 1000);
        for n in [64, 67, 72] {
            e.note_off(n, 1004);
        }
        let changes = drive(&mut e, 1000, 2000);
        assert!(
            changes.iter().all(|&(_, _, p)| p.is_none()),
            "re-voiced on the way out: {changes:?}"
        );
        assert_eq!(changes.len(), 4);
        assert!(
            changes.iter().all(|&(t, _, _)| t == 1004 + RELEASE_GRACE),
            "{changes:?}"
        );
    }

    #[test]
    fn rolled_chord_is_one_update() {
        let mut e = satb();
        play(&mut e, &[48, 55, 64, 72], 100);
        // Within the window nothing is sent yet.
        assert!(e.poll(110).is_empty());
        let changes = e.poll(115 + CHORD_WINDOW);
        assert_eq!(changes.len(), 4);
        assert_eq!(e.current(0), Some(72));
        assert_eq!(e.current(3), Some(48));
    }

    #[test]
    fn slow_roll_is_still_one_update() {
        let mut e = satb();
        // 20 ms between keys: 60 ms total spread, beyond a fixed 30 ms window.
        for (i, n) in [48, 55, 64, 72].into_iter().enumerate() {
            let t = 100 + i as Millis * 20;
            e.note_on(n, t);
            assert!(e.poll(t).is_empty(), "updated mid-roll at {t}");
        }
        assert_eq!(e.poll(160 + CHORD_WINDOW).len(), 4);
    }

    #[test]
    fn arpeggio_is_capped() {
        let mut e = satb();
        for (i, n) in [48, 55, 64, 72, 76].into_iter().enumerate() {
            e.note_on(n, i as Millis * 25);
        }
        // Started at 0: must have fired by MAX_CHORD_SPREAD despite ongoing keys.
        assert!(e.next_deadline().unwrap() <= MAX_CHORD_SPREAD);
    }

    #[test]
    fn gap_between_chords_does_not_rest() {
        let mut e = satb();
        play(&mut e, &[48, 55, 64, 72], 0);
        e.poll(100);
        for n in [48, 55, 64, 72] {
            e.note_off(n, 200);
        }
        // Release window passes, but grace keeps the notes.
        assert!(e.poll(200 + CHORD_WINDOW).is_empty());
        assert_eq!(e.current(0), Some(72));
        // New chord arrives within grace → straight to new notes.
        play(&mut e, &[53, 57, 65, 72], 250);
        let changes = e.poll(250 + CHORD_WINDOW + 20);
        assert!(changes.iter().all(|(_, p)| p.is_some()));
        assert_eq!(e.current(3), Some(53));
    }

    #[test]
    fn release_without_new_chord_rests_after_grace() {
        let mut e = satb();
        play(&mut e, &[48, 55, 64, 72], 0);
        e.poll(100);
        for n in [48, 55, 64, 72] {
            e.note_off(n, 200);
        }
        e.poll(200 + CHORD_WINDOW);
        let deadline = e.next_deadline().unwrap();
        assert_eq!(deadline, 200 + RELEASE_GRACE);
        e.poll(deadline);
        assert_eq!(e.current(0), None);
        assert_eq!(e.current(3), None);
    }

    #[test]
    fn sustain_holds_released_notes() {
        let mut e = satb();
        e.sustain(true, 0);
        play(&mut e, &[48, 55, 64, 72], 0);
        e.poll(100);
        for n in [48, 55, 64, 72] {
            e.note_off(n, 200);
        }
        assert!(e.poll(1000).is_empty());
        assert_eq!(e.current(3), Some(48));
        e.sustain(false, 2000);
        e.poll(2000 + CHORD_WINDOW);
        e.poll(2000 + RELEASE_GRACE);
        assert_eq!(e.current(3), None);
    }

    #[test]
    fn passing_note_only_changes_affected_singer() {
        let mut e = satb();
        play(&mut e, &[48, 55, 64, 72], 0);
        e.poll(100);
        // Soprano moves C5 → D5, others held.
        e.note_off(72, 200);
        e.note_on(74, 202);
        let changes = e.poll(300);
        assert_eq!(changes, vec![(0, Some(74))]);
    }

    #[test]
    fn joining_mid_roll_does_not_split_chord() {
        let mut e = satb();
        e.note_on(48, 100);
        e.note_on(55, 110);
        e.add_singer(9, Alto, 115);
        assert!(e.poll(115).is_empty(), "chord fired early");
        e.note_on(64, 120);
        e.note_on(72, 130);
        assert_eq!(e.poll(130 + CHORD_WINDOW).len(), 5);
        assert!(e.next_deadline().is_none());
    }

    #[test]
    fn new_singer_gets_initial_rest() {
        let mut e = Engine::default();
        e.add_singer(1, Soprano, 0);
        assert_eq!(e.poll(0), vec![(1, None)]);
    }

    #[test]
    fn late_joiner_gets_current_chord() {
        let mut e = satb();
        play(&mut e, &[48, 55, 64, 72], 0);
        e.poll(100);
        e.add_singer(9, Alto, 500);
        let changes = e.poll(500);
        assert!(changes.iter().any(|(id, p)| *id == 9 && p.is_some()));
    }
}
