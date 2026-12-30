use crate::song::Step;
use morivar::{ClientMsg, Pitch};
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::sleep;

/// Plays a song as a conductor would: notes common to two chords are held
/// over, the rest released and pressed.
#[derive(Debug)]
pub struct Player {
    /// Each step with how long it lasts.
    steps: Vec<(Step, Duration)>,
    repeat: bool,
    pub played: usize,
}

/// A tempo (or step length) no clock can wait for: zero, negative, or huge.
#[derive(Debug, thiserror::Error)]
#[error("cannot play {beats} beats at {bpm} bpm")]
pub struct TempoError {
    pub bpm: f64,
    pub beats: f64,
}

impl Player {
    pub fn new(steps: Vec<Step>, bpm: f64, repeat: bool) -> Result<Self, TempoError> {
        let steps = steps
            .into_iter()
            .map(|step| {
                let beats = step.beats;
                Duration::try_from_secs_f64(60.0 / bpm * beats)
                    .map(|d| (step, d))
                    .map_err(|_| TempoError { bpm, beats })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            steps,
            repeat,
            played: 0,
        })
    }

    /// Plays through (forever with `repeat`), releases everything, and
    /// returns. Stops early if nobody receives any more.
    pub async fn event_loop(mut self, tx: mpsc::Sender<ClientMsg>) -> Self {
        let mut held = BTreeSet::<Pitch>::new();
        'song: loop {
            for (step, length) in self.steps.clone() {
                let next: BTreeSet<Pitch> = step.notes.iter().copied().collect();
                let offs = held.difference(&next).map(|&p| ClientMsg::NoteOff(p));
                let ons = next.difference(&held).map(|&p| ClientMsg::NoteOn(p));
                for msg in offs.chain(ons).collect::<Vec<_>>() {
                    if tx.send(msg).await.is_err() {
                        break 'song;
                    }
                }
                held = next;
                self.played += 1;
                tracing::info!("step {}: {:?}", self.played, step.notes);
                sleep(length).await;
            }
            if !self.repeat {
                break;
            }
        }
        for p in held {
            let _ = tx.send(ClientMsg::NoteOff(p)).await;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn holds_common_tones_and_releases_at_the_end() {
        let steps = vec![
            Step {
                notes: vec![48, 52, 55],
                beats: 1.0,
            },
            Step {
                notes: vec![48, 53, 57],
                beats: 1.0,
            },
        ];
        let (tx, mut rx) = mpsc::channel(64);
        let player = Player::new(steps, 120.0, false)
            .unwrap()
            .event_loop(tx)
            .await;
        assert_eq!(player.played, 2);

        let mut sent = Vec::new();
        while let Ok(m) = rx.try_recv() {
            sent.push(m);
        }
        use ClientMsg::*;
        assert_eq!(
            sent,
            vec![
                NoteOn(48),
                NoteOn(52),
                NoteOn(55),
                NoteOff(52),
                NoteOff(55),
                NoteOn(53),
                NoteOn(57), // 48 held over
                NoteOff(48),
                NoteOff(53),
                NoteOff(57),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stops_when_nobody_listens() {
        let steps = vec![Step {
            notes: vec![60],
            beats: 1.0,
        }];
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let player = Player::new(steps, 60.0, true).unwrap().event_loop(tx).await;
        assert_eq!(player.played, 0);
    }

    #[test]
    fn impossible_tempos_are_refused() {
        let steps = || {
            vec![Step {
                notes: vec![60],
                beats: 1.0,
            }]
        };
        for bpm in [0.0, -60.0, f64::NAN] {
            assert!(Player::new(steps(), bpm, false).is_err(), "{bpm}");
        }
    }
}
