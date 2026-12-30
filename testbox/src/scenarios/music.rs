use super::*;
use morivar::ClientMsg;
use morivar::Part::{Alto, Bass, Soprano, Tenor};
use tokio::time::{Instant, sleep};

const SATB: [Part; 4] = [Soprano, Alto, Tenor, Bass];

pub async fn choir(cx: &mut Ctx) -> Result<()> {
    let mut ch = super::choir(cx, &SATB).await?;
    cx.check("four singers joined, the conductor counts them", true, "");
    let progression: [(&str, &[Pitch]); 6] = [
        ("C", &[48, 64, 67, 72]),
        ("Am", &[45, 60, 64, 69]),
        ("F", &[41, 60, 65, 69]),
        ("G7", &[43, 59, 62, 65]),
        ("Dm7", &[50, 60, 65, 69]),
        ("C", &[48, 64, 67, 72]),
    ];
    let mut held: &[Pitch] = &[];
    let (mut slowest, mut leaps, mut extra) = (Duration::ZERO, Vec::new(), Vec::new());
    for (name, notes) in progression {
        let before: Vec<_> = ch.singers.iter().map(|s| s.note).collect();
        // Legato, as a pianist plays: let go and press within a few ms.
        let t0 = Instant::now();
        ch.conductor.release(held);
        ch.conductor.press(notes);
        held = notes;
        let got = settle(&mut ch.singers, Duration::from_millis(300)).await;
        for (s, msgs) in ch.singers.iter().zip(&got) {
            let n = crate::probe::notes(msgs);
            if n.len() > 1 {
                extra.push(format!("{name}: {} got {n:?}", s.name));
            }
            if n.contains(&None) {
                extra.push(format!(
                    "{name}: {} was told to rest between chords",
                    s.name
                ));
            }
            if let Some((at, _)) = s.log.last() {
                if n.len() == 1 {
                    slowest = slowest.max(*at - t0);
                }
            }
        }
        for (s, b) in ch.singers.iter().zip(before) {
            if let (Some(a), Some(b)) = (s.note, b) {
                leaps.push((a as i16 - b as i16).abs());
            }
        }
        let problems = voicing(&ch.singers, notes);
        cx.check(
            format!("{name} is voiced in range, every note sung"),
            problems.is_empty(),
            problems.join("; "),
        );
        let crossed = crossings(&ch.singers);
        if !crossed.is_empty() {
            cx.note(format!("{name}: voices cross: {}", crossed.join(", ")));
        }
        cx.note(format!("{name}: {}", describe(&ch.singers)));
    }
    cx.check(
        "one update per singer per chord, no rest in between",
        extra.is_empty(),
        extra.join("; "),
    );
    cx.note(format!(
        "slowest singer update after the keys: {}",
        ms(slowest)
    ));
    let max_leap = leaps.iter().max().copied().unwrap_or(0);
    let moves = leaps.iter().filter(|&&l| l > 0).count();
    cx.note(format!(
        "voice leading: largest leap {max_leap} semitones, {moves} moves of {}",
        leaps.len()
    ));

    // The names come from a thread of their own, the latest only: some may
    // be skipped, but the last chord must be named.
    let names: Vec<String> = ch
        .conductor
        .settle(Duration::from_secs(3))
        .await
        .into_iter()
        .filter_map(|m| match m {
            ServerMsg::Chord(Some(n)) => Some(n),
            _ => None,
        })
        .collect();
    cx.note(format!("chord names the conductor got: {names:?}"));
    cx.check(
        "the last chord is named C",
        names.last().is_some_and(|n| n == "C"),
        format!("{names:?}"),
    );

    ch.conductor.release(held);
    let got = settle(&mut ch.singers, Duration::from_millis(400)).await;
    let rests = got
        .iter()
        .filter(|m| crate::probe::notes(m) == [None])
        .count();
    cx.check(
        "letting go silences every singer, once",
        rests == 4,
        format!("{got:?}"),
    );
    Ok(())
}

pub async fn split(cx: &mut Ctx) -> Result<()> {
    let parts = [Soprano, Soprano, Alto, Alto, Tenor, Bass];
    let mut ch = super::choir(cx, &parts).await?;

    let six: &[Pitch] = &[48, 55, 64, 67, 72, 76];
    ch.conductor.press(six);
    settle(&mut ch.singers, Duration::from_millis(300)).await;
    let mut sung: Vec<Pitch> = ch.singers.iter().filter_map(|s| s.note).collect();
    sung.sort();
    cx.check(
        "six notes on six singers: each sung once",
        sung == six,
        format!("sung {sung:?}: {}", describe(&ch.singers)),
    );
    ch.conductor.release(six);

    let three: &[Pitch] = &[48, 64, 67];
    ch.conductor.press(three);
    settle(&mut ch.singers, Duration::from_millis(300)).await;
    let problems = voicing(&ch.singers, three);
    cx.check(
        "three notes on six singers: all sung, nobody silent",
        problems.is_empty(),
        problems.join("; "),
    );
    cx.note(format!("C triad on six: {}", describe(&ch.singers)));
    ch.conductor.release(three);

    let eight: &[Pitch] = &[40, 47, 52, 56, 59, 64, 68, 71];
    ch.conductor.press(eight);
    settle(&mut ch.singers, Duration::from_millis(300)).await;
    let classes: Vec<u8> = ch
        .singers
        .iter()
        .filter_map(|s| s.note.map(|p| p % 12))
        .collect();
    cx.check(
        "eight notes on six singers: the bass note and the top note are kept",
        classes.contains(&(40 % 12)) && classes.contains(&(71 % 12)),
        describe(&ch.singers),
    );
    cx.note(format!(
        "eight-note E chord on six: {}",
        describe(&ch.singers)
    ));
    ch.conductor.release(eight);
    settle(&mut ch.singers, Duration::from_millis(300)).await;
    Ok(())
}

pub async fn rolled(cx: &mut Ctx) -> Result<()> {
    let mut ch = super::choir(cx, &SATB).await?;
    let chord: &[Pitch] = &[48, 64, 67, 72];
    for (gap, label) in [
        (15u64, "rolled, 15 ms apart"),
        (40, "rolled, 40 ms apart"),
        (200, "arpeggio, 200 ms apart"),
    ] {
        let t0 = Instant::now();
        for &n in chord {
            ch.conductor.send(ClientMsg::NoteOn(n));
            sleep(Duration::from_millis(gap)).await;
        }
        let got = settle(&mut ch.singers, Duration::from_millis(300)).await;
        let updates: Vec<usize> = got.iter().map(|m| crate::probe::notes(m).len()).collect();
        let last = ch
            .singers
            .iter()
            .filter_map(|s| s.log.last().map(|l| l.0 - t0))
            .max()
            .unwrap_or_default();
        cx.note(format!(
            "{label}: updates per singer {updates:?}, last {} after the first key",
            ms(last)
        ));
        if gap * 3 <= 80 {
            cx.check(
                format!("{label} is one chord: one update each"),
                updates.iter().all(|&u| u == 1),
                format!("{updates:?}"),
            );
        }
        let problems = voicing(&ch.singers, chord);
        cx.check(
            format!("{label}: the full chord is sung at the end"),
            problems.is_empty(),
            problems.join("; "),
        );
        ch.conductor.release(chord);
        settle(&mut ch.singers, Duration::from_millis(300)).await;
    }

    // Let go as hands do: the bass key a few ms before the rest.
    ch.conductor.press(chord);
    settle(&mut ch.singers, Duration::from_millis(300)).await;
    ch.conductor.release(&chord[..1]);
    sleep(Duration::from_millis(5)).await;
    ch.conductor.release(&chord[1..]);
    let got = settle(&mut ch.singers, Duration::from_millis(400)).await;
    let all: Vec<Vec<Option<Pitch>>> = got.iter().map(|m| crate::probe::notes(m)).collect();
    cx.check(
        "a chord let go over 5 ms goes straight to rest",
        all.iter().all(|n| n == &[None]),
        format!("{all:?}"),
    );
    Ok(())
}

pub async fn sustain(cx: &mut Ctx) -> Result<()> {
    let mut ch = super::choir(cx, &SATB).await?;
    let c: &[Pitch] = &[48, 64, 67, 72];
    ch.conductor.send(ClientMsg::Sustain(true));
    ch.conductor.press(c);
    settle(&mut ch.singers, Duration::from_millis(300)).await;
    ch.conductor.release(c);
    let got = settle(&mut ch.singers, Duration::from_millis(400)).await;
    cx.check(
        "keys let go under the pedal: nobody moves",
        got.iter().all(|m| m.is_empty()),
        format!("{got:?}"),
    );

    // A second chord under the pedal piles onto the first.
    let f: &[Pitch] = &[53, 65, 69, 72];
    ch.conductor.press(f);
    settle(&mut ch.singers, Duration::from_millis(300)).await;
    cx.note(format!("F over a sustained C: {}", describe(&ch.singers)));
    let in_f = voicing(&ch.singers, f);
    cx.check(
        "the newer chord is what is sung (its notes are the most recent)",
        in_f.is_empty(),
        in_f.join("; "),
    );
    ch.conductor.release(f);

    ch.conductor.send(ClientMsg::Sustain(false));
    let got = settle(&mut ch.singers, Duration::from_millis(400)).await;
    cx.check(
        "pedal up with no keys: everybody rests",
        ch.singers.iter().all(|s| s.note.is_none()),
        format!("{got:?}"),
    );

    // Pedal up while keys are held keeps the held ones.
    ch.conductor.send(ClientMsg::Sustain(true));
    ch.conductor.press(c);
    settle(&mut ch.singers, Duration::from_millis(300)).await;
    ch.conductor.send(ClientMsg::Sustain(false));
    let got = settle(&mut ch.singers, Duration::from_millis(400)).await;
    cx.check(
        "pedal up under held keys: nobody moves",
        got.iter().all(|m| m.is_empty()),
        format!("{got:?}"),
    );
    ch.conductor.release(c);
    settle(&mut ch.singers, Duration::from_millis(300)).await;
    Ok(())
}

pub async fn join_leave(cx: &mut Ctx) -> Result<()> {
    let mut ch = super::choir(cx, &SATB).await?;
    let c: &[Pitch] = &[48, 64, 67, 72];
    ch.conductor.press(c);
    settle(&mut ch.singers, Duration::from_millis(300)).await;
    cx.note(format!("C: {}", describe(&ch.singers)));

    let t0 = Instant::now();
    let mut late = cx
        .join("alto2", singer_ip(10), Some(Role::Singer(Alto)))
        .await?;
    let (at, note) = late.expect_note(Duration::from_secs(1)).await?;
    let four = super::counts([Soprano, Alto, Alto, Tenor, Bass]);
    let joined = ch.conductor.expect(SHORT, Want::CountsOf(four)).await;
    cx.check(
        "the conductor counts the late alto",
        joined.is_ok(),
        format!("{joined:?}"),
    );
    cx.check(
        "a singer joining mid-chord gets a note of it at once",
        note.is_some_and(|p| c.iter().any(|q| q % 12 == p % 12)),
        format!("{note:?}"),
    );
    cx.note(format!(
        "the late alto had its note {} after connecting",
        ms(at - t0)
    ));
    let moved = settle(&mut ch.singers, Duration::from_millis(300)).await;
    let movers: Vec<&str> = ch
        .singers
        .iter()
        .zip(&moved)
        .filter(|(_, m)| !m.is_empty())
        .map(|(s, _)| s.name.as_str())
        .collect();
    cx.note(format!(
        "singers who moved when the alto joined: {movers:?}"
    ));
    ch.singers.push(late);

    // The tenor (SATB's third) closes its page.
    let gone = ch.singers.remove(2);
    gone.close();
    let left = ch
        .conductor
        .expect(Duration::from_secs(1), Want::Counts)
        .await;
    let want = ServerMsg::Singers(super::counts([Soprano, Alto, Alto, Bass]));
    cx.check(
        "the conductor sees the tenor go",
        left.as_ref().is_ok_and(|(_, c)| *c == want),
        format!("{left:?}"),
    );
    settle(&mut ch.singers, Duration::from_millis(300)).await;
    let problems = voicing(&ch.singers, c);
    cx.check(
        "without a tenor, the chord is still all sung",
        problems.is_empty(),
        problems.join("; "),
    );
    cx.note(format!("without the tenor: {}", describe(&ch.singers)));
    ch.conductor.release(c);
    settle(&mut ch.singers, Duration::from_millis(300)).await;
    Ok(())
}
