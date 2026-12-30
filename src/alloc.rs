//! Pure note allocation: given the currently held notes and the singers,
//! decide which pitch each singer should sing. No I/O, no clocks.

use serde::{Deserialize, Serialize};

/// MIDI note number.
pub type Pitch = u8;
pub type SingerId = u32;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Part {
    Bass,
    Tenor,
    Alto,
    Soprano,
}

impl Part {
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

    pub fn name(self) -> &'static str {
        match self {
            Part::Soprano => "Soprano",
            Part::Alto => "Alto",
            Part::Tenor => "Tenor",
            Part::Bass => "Bass",
        }
    }

    fn center(self) -> Pitch {
        let (lo, hi) = self.range();
        (lo + hi) / 2
    }
}

/// A note that is currently sounding. `order` increases with each key press,
/// so a higher value means more recently pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    pub pitch: Pitch,
    pub order: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SingerIn {
    pub id: SingerId,
    pub part: Part,
    /// What this singer is singing right now (for voice-leading continuity).
    pub prev: Option<Pitch>,
}

/// Cost weights (in "semitones of movement" units).
const OCTAVE_SHIFT_COST: u32 = 5;
const DOUBLE_OUTER_COST: u32 = 2;
const DOUBLE_INNER_COST: u32 = 4;
/// Movement from a singer's previous note costs 1 per semitone, capped so that a
/// singer coming from far away doesn't dominate the whole allocation.
const MAX_MOVE_COST: u32 = 12;

/// Move `pitch` by octaves until it lies within `part`'s range.
/// Returns the folded pitch and how many octaves it was shifted.
pub fn fold_into_range(pitch: Pitch, part: Part) -> (Pitch, u32) {
    let (lo, hi) = part.range();
    let mut p = pitch as i32;
    let mut shifts = 0;
    while p > hi as i32 {
        p -= 12;
        shifts += 1;
    }
    while p < lo as i32 {
        p += 12;
        shifts += 1;
    }
    (p as Pitch, shifts)
}

/// Pick at most `max` notes: always keep the lowest and highest, then the most
/// recently pressed inner notes. Returned sorted ascending, deduplicated.
pub fn select_notes(held: &[Held], max: usize) -> Vec<Pitch> {
    let mut notes: Vec<Held> = held.to_vec();
    notes.sort_by_key(|h| (h.pitch, std::cmp::Reverse(h.order)));
    notes.dedup_by_key(|h| h.pitch);

    if notes.len() <= max {
        return notes.into_iter().map(|h| h.pitch).collect();
    }
    if max == 0 {
        return Vec::new();
    }

    let (bottom, top) = (notes[0], *notes.last().unwrap());
    let mut chosen = vec![top.pitch];
    if max >= 2 {
        chosen.push(bottom.pitch);
        let mut inner: Vec<Held> = notes[1..notes.len() - 1].to_vec();
        inner.sort_by_key(|h| std::cmp::Reverse(h.order));
        chosen.extend(inner.into_iter().take(max - 2).map(|h| h.pitch));
    }
    chosen.sort_unstable();
    chosen
}

fn assign_cost(singer: &SingerIn, note: Pitch) -> u32 {
    let (folded, shifts) = fold_into_range(note, singer.part);
    let movement = match singer.prev {
        Some(prev) => (folded as i32 - prev as i32)
            .unsigned_abs()
            .min(MAX_MOVE_COST),
        // A new singer: mild preference for the middle of their range.
        None => (folded as i32 - singer.part.center() as i32).unsigned_abs() / 4,
    };
    shifts * OCTAVE_SHIFT_COST + movement
}

/// Allocate pitches to singers. Every returned pitch is already folded into
/// the singer's range. With no held notes every singer rests (`None`).
pub fn allocate(held: &[Held], singers: &[SingerIn]) -> Vec<(SingerId, Option<Pitch>)> {
    let notes = select_notes(held, singers.len());
    if notes.is_empty() {
        return singers.iter().map(|s| (s.id, None)).collect();
    }

    // Singers ordered low to high: by part, then by where they currently are.
    let mut order: Vec<&SingerIn> = singers.iter().collect();
    order.sort_by_key(|s| (s.part, s.prev.unwrap_or(s.part.center()), s.id));

    let m = order.len();
    let n = notes.len();
    debug_assert!(m >= n);

    // dp[i][j]: min cost with singers 0..=i assigned, singer i on note j,
    // and notes 0..=j all covered. Order-preserving (no voice crossing).
    const INF: u32 = u32::MAX / 2;
    let mut dp = vec![vec![INF; n]; m];
    let mut from_double = vec![vec![false; n]; m];
    dp[0][0] = assign_cost(order[0], notes[0]);
    for i in 1..m {
        for j in 0..n {
            let c = assign_cost(order[i], notes[j]);
            let double_cost = if j == 0 || j == n - 1 {
                DOUBLE_OUTER_COST
            } else {
                DOUBLE_INNER_COST
            };
            let stay = dp[i - 1][j].saturating_add(double_cost);
            let advance = if j > 0 { dp[i - 1][j - 1] } else { INF };
            if stay < advance {
                dp[i][j] = stay.saturating_add(c);
                from_double[i][j] = true;
            } else {
                dp[i][j] = advance.saturating_add(c);
            }
        }
    }

    // Backtrack from (m-1, n-1).
    let mut result = vec![(0, None); m];
    let mut j = n - 1;
    for i in (0..m).rev() {
        let s = order[i];
        result[i] = (s.id, Some(fold_into_range(notes[j], s.part).0));
        if i > 0 && !from_double[i][j] {
            j -= 1;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use Part::*;

    fn held(pitches: &[Pitch]) -> Vec<Held> {
        pitches
            .iter()
            .enumerate()
            .map(|(i, &p)| Held {
                pitch: p,
                order: i as u64,
            })
            .collect()
    }

    fn singers(parts: &[Part]) -> Vec<SingerIn> {
        parts
            .iter()
            .enumerate()
            .map(|(i, &part)| SingerIn {
                id: i as u32,
                part,
                prev: None,
            })
            .collect()
    }

    fn pitch_of(res: &[(SingerId, Option<Pitch>)], id: SingerId) -> Option<Pitch> {
        res.iter().find(|(i, _)| *i == id).unwrap().1
    }

    #[test]
    fn satb_block_chord() {
        // C3 G3 E4 C5 → B, T, A, S
        let s = singers(&[Soprano, Alto, Tenor, Bass]);
        let r = allocate(&held(&[48, 55, 64, 72]), &s);
        assert_eq!(pitch_of(&r, 3), Some(48));
        assert_eq!(pitch_of(&r, 2), Some(55));
        assert_eq!(pitch_of(&r, 1), Some(64));
        assert_eq!(pitch_of(&r, 0), Some(72));
    }

    #[test]
    fn no_notes_means_rest() {
        let s = singers(&[Soprano, Bass]);
        let r = allocate(&[], &s);
        assert!(r.iter().all(|(_, p)| p.is_none()));
    }

    #[test]
    fn every_note_covered_when_enough_singers() {
        // 2 bass, 1 tenor, 2 alto, 2 soprano; C3 G3 E4 G4 C5
        let s = singers(&[Bass, Bass, Tenor, Alto, Alto, Soprano, Soprano]);
        let chord = [48, 55, 64, 67, 72];
        let r = allocate(&held(&chord), &s);
        for p in chord {
            assert!(
                r.iter().any(|(_, q)| *q == Some(p)),
                "{p} not covered: {r:?}"
            );
        }
    }

    #[test]
    fn same_part_singers_split_notes() {
        let s = singers(&[Soprano, Soprano]);
        let r = allocate(&held(&[67, 72]), &s);
        let mut got: Vec<_> = r.iter().map(|(_, p)| p.unwrap()).collect();
        got.sort();
        assert_eq!(got, vec![67, 72]);
    }

    #[test]
    fn more_singers_than_notes_doubles() {
        let s = singers(&[Soprano, Alto, Tenor, Bass]);
        let r = allocate(&held(&[48, 64, 67]), &s);
        assert!(r.iter().all(|(_, p)| p.is_some()));
        assert_eq!(pitch_of(&r, 3), Some(48)); // bass on root
    }

    #[test]
    fn results_fit_ranges() {
        let s = singers(&[Soprano, Alto, Tenor, Bass]);
        // Very high chord: everything must be folded down into range.
        let r = allocate(&held(&[84, 88, 91, 96]), &s);
        for (id, p) in r {
            let part = s[id as usize].part;
            let (lo, hi) = part.range();
            let p = p.unwrap();
            assert!((lo..=hi).contains(&p), "{part:?} got {p}");
        }
    }

    #[test]
    fn pedal_pileup_keeps_outer_and_recent() {
        // Old notes pressed first, newest last.
        let h = vec![
            Held {
                pitch: 48,
                order: 0,
            }, // lowest
            Held {
                pitch: 52,
                order: 1,
            },
            Held {
                pitch: 55,
                order: 2,
            },
            Held {
                pitch: 60,
                order: 3,
            },
            Held {
                pitch: 65,
                order: 4,
            },
            Held {
                pitch: 69,
                order: 5,
            },
            Held {
                pitch: 77,
                order: 6,
            }, // highest
        ];
        assert_eq!(select_notes(&h, 4), vec![48, 65, 69, 77]);
    }

    #[test]
    fn voice_leading_prefers_small_steps() {
        // Two altos singing E4 and G4; chord moves to F4 + A4.
        let s = vec![
            SingerIn {
                id: 0,
                part: Alto,
                prev: Some(64),
            },
            SingerIn {
                id: 1,
                part: Alto,
                prev: Some(67),
            },
        ];
        let r = allocate(&held(&[65, 69]), &s);
        assert_eq!(pitch_of(&r, 0), Some(65));
        assert_eq!(pitch_of(&r, 1), Some(69));
    }

    #[test]
    fn single_singer_gets_top_note() {
        let s = singers(&[Soprano]);
        let r = allocate(&held(&[48, 64, 72]), &s);
        assert_eq!(pitch_of(&r, 0), Some(72));
    }
}
