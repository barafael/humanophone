use super::*;
use morivar::Part::{Alto, Bass, Soprano, Tenor};
use morivar::{HEARTBEAT_MS, TIMEOUT_MS};
use tokio::time::{Instant, sleep};

const SATB: [Part; 4] = [Soprano, Alto, Tenor, Bass];

pub async fn heartbeat(cx: &mut Ctx) -> Result<()> {
    let mut ch = super::choir(cx, &[Soprano, Alto]).await?;
    ch.singers[1].answer_pings(false);
    let t0 = Instant::now();
    let deaf = ch.singers[1]
        .wait_closed(Duration::from_millis(TIMEOUT_MS + HEARTBEAT_MS + 2000))
        .await;
    let after = deaf.as_ref().map(|at| *at - t0).unwrap_or_default();
    cx.check(
        "a client that stops answering pings is closed",
        deaf.is_ok(),
        format!("{deaf:?}"),
    );
    cx.note(format!(
        "the silent alto was let go {:.2} s after it last spoke",
        after.as_secs_f64()
    ));
    let counts = ch.conductor.expect_counts(SHORT).await;
    cx.check(
        "the conductor sees it go",
        counts
            .as_ref()
            .is_ok_and(|(_, c)| *c == super::counts([Soprano])),
        format!("{counts:?}"),
    );

    sleep(Duration::from_secs(5)).await;
    ch.singers[0].settle(Duration::from_millis(10)).await;
    ch.conductor.settle(Duration::from_millis(10)).await;
    let elapsed = t0.elapsed().as_secs_f64();
    let expected = elapsed / (HEARTBEAT_MS as f64 / 1e3);
    for p in [&ch.conductor, &ch.singers[0]] {
        cx.check(
            format!("{} is pinged every {} s", p.name, HEARTBEAT_MS / 1000),
            (p.pings as f64 - expected).abs() <= 1.5,
            format!("{} pings in {elapsed:.1} s", p.pings),
        );
    }
    cx.check(
        "the others are still connected",
        ch.conductor.closed.is_none() && ch.singers[0].closed.is_none(),
        "",
    );
    Ok(())
}

pub async fn conductor_lost(cx: &mut Ctx) -> Result<()> {
    let mut ch = super::choir(cx, &SATB).await?;
    let chord: &[Pitch] = &[48, 64, 67, 72];
    ch.conductor.press(chord);
    settle(&mut ch.singers, Duration::from_millis(300)).await;

    // The conductor's laptop loses its Wi-Fi: nothing says so.
    cx.net.cut(ch.conductor.ip)?;
    let t0 = Instant::now();
    let rests = join_all(
        ch.singers
            .iter_mut()
            .map(|s| s.expect_note(Duration::from_millis(TIMEOUT_MS + 5000))),
    )
    .await;
    let silenced: Vec<Duration> = rests
        .iter()
        .filter_map(|r| {
            r.as_ref()
                .ok()
                .filter(|(_, n)| n.is_none())
                .map(|(at, _)| *at - t0)
        })
        .collect();
    cx.check(
        "singers are released once the server gives the conductor up",
        silenced.len() == 4,
        format!("{rests:?}"),
    );
    if let Some(d) = silenced.iter().max() {
        cx.note(format!(
            "the singers held the lost conductor's chord for {:.2} s",
            d.as_secs_f64()
        ));
    }
    cx.net.clear(ch.conductor.ip)?;

    // Back online, the conductor's client reconnects with its session and
    // presses what it holds again (client_utils' Link replays it).
    let session = ch.conductor.session;
    let t1 = Instant::now();
    let back = cx
        .join_as("conductor", conductor_ip(1), session, Some(Role::Conductor))
        .await?;
    back.press(chord);
    let got = join_all(ch.singers.iter_mut().map(|s| s.expect_note(SHORT))).await;
    cx.check(
        "the reconnected conductor is heard again",
        got.iter()
            .all(|r| r.as_ref().is_ok_and(|(_, n)| n.is_some())),
        format!("{got:?}"),
    );
    cx.note(format!(
        "reconnect to sounding again: {}",
        ms(Instant::now() - t1)
    ));
    let old = ch.conductor.settle(Duration::from_millis(500)).await;
    cx.note(format!(
        "the old connection, once its network came back, got {old:?}, closed: {:?}",
        ch.conductor.closed.as_ref().map(|c| &c.1)
    ));

    // Now the program dies: the socket closes, the server knows at once.
    drop(back);
    let t2 = Instant::now();
    let rests = join_all(
        ch.singers
            .iter_mut()
            .map(|s| s.expect_note(Duration::from_secs(2))),
    )
    .await;
    let slowest = rests
        .iter()
        .filter_map(|r| r.as_ref().ok().map(|(at, _)| *at - t2))
        .max();
    cx.check(
        "a conductor whose program ends releases the singers at once",
        rests
            .iter()
            .all(|r| r.as_ref().is_ok_and(|(_, n)| n.is_none()))
            && slowest.is_some_and(|d| d < SHORT),
        format!("{rests:?}"),
    );
    if let Some(d) = slowest {
        cx.note(format!(
            "released {} after the conductor's socket closed",
            ms(d)
        ));
    }
    Ok(())
}

pub async fn singer_outage(cx: &mut Ctx) -> Result<()> {
    let mut ch = super::choir(cx, &SATB).await?;
    let chords: [&[Pitch]; 6] = [
        &[48, 64, 67, 72],
        &[45, 64, 69, 72],
        &[41, 65, 69, 72],
        &[43, 62, 67, 71],
        &[48, 64, 67, 72],
        &[41, 65, 69, 72],
    ];
    ch.conductor.press(chords[0]);
    settle(&mut ch.singers, Duration::from_millis(300)).await;

    let alto = 1;
    cx.net.cut(ch.singers[alto].ip)?;
    let t0 = Instant::now();
    let mut held = chords[0];
    let mut counted_out = None;
    // The music goes on, a chord every 4 s.
    for chord in &chords[1..] {
        sleep(Duration::from_secs(4)).await;
        ch.conductor.release(held);
        ch.conductor.press(chord);
        held = chord;
        for m in ch.conductor.settle(Duration::from_millis(50)).await {
            if let ServerMsg::Singers(c) = m {
                counted_out.get_or_insert((t0.elapsed(), c));
            }
        }
    }
    for (i, s) in ch.singers.iter_mut().enumerate() {
        if i != alto {
            s.settle(Duration::from_millis(200)).await;
        }
    }
    match counted_out {
        Some((after, c)) => {
            cx.check(
                "the server counts the unreachable alto out",
                c == super::counts([Soprano, Tenor, Bass]),
                format!("{c:?}"),
            );
            cx.note(format!(
                "counted out {:.1} s after its network went",
                after.as_secs_f64()
            ));
        }
        None => cx.check(
            "the server counts the unreachable alto out",
            false,
            "no new counts within 20 s",
        ),
    }
    let left = ch
        .singers
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != alto)
        .map(|(_, s)| s);
    let problems = voicing(left, held);
    cx.check(
        "the three left sing the chord",
        problems.is_empty(),
        problems.join("; "),
    );

    // The network comes back: what does the old connection get?
    cx.net.clear(ch.singers[alto].ip)?;
    let late = ch.singers[alto].settle(Duration::from_secs(2)).await;
    cx.note(format!(
        "the alto's old connection, back online, got {} messages ({:?}) and then: {:?}",
        late.len(),
        crate::probe::notes(&late),
        ch.singers[alto].closed.as_ref().map(|c| &c.1),
    ));
    let session = ch.singers[alto].session;
    let t1 = Instant::now();
    let mut back = cx
        .join_as("alto", singer_ip(alto), session, Some(Role::Singer(Alto)))
        .await?;
    let (at, n) = back.expect_note(SHORT).await?;
    cx.check(
        "the alto rejoining gets the chord at once",
        n.is_some_and(|p| held.iter().any(|q| q % 12 == p % 12)),
        format!("{n:?}"),
    );
    cx.note(format!(
        "rejoined and sounding {} after reconnecting",
        ms(at - t1)
    ));
    Ok(())
}

/// Mobile links, from fair to awful (delay, its variation, loss).
const LINKS: [(&str, &str); 4] = [
    ("soprano", "delay 40ms 10ms loss 1%"),
    ("alto", "delay 80ms 30ms loss 3%"),
    ("tenor", "delay 150ms 50ms loss 5%"),
    ("bass", "delay 300ms 100ms loss 10%"),
];

pub async fn lossy(cx: &mut Ctx) -> Result<()> {
    let mut ch = super::choir(cx, &SATB).await?;
    cx.net.impair(ch.conductor.ip, "delay 20ms 5ms")?;
    for (s, (_, profile)) in ch.singers.iter().zip(LINKS) {
        cx.net.impair(s.ip, profile)?;
    }
    let chords: [&[Pitch]; 8] = [
        &[48, 64, 67, 72],
        &[45, 64, 69, 72],
        &[41, 65, 69, 72],
        &[43, 62, 67, 71],
        &[40, 64, 67, 72],
        &[45, 60, 64, 69],
        &[50, 65, 69, 72],
        &[43, 59, 65, 67],
    ];
    let mut sent: Vec<(Instant, &[Pitch])> = Vec::new();
    let mut held: &[Pitch] = &[];
    for _ in 0..3 {
        for chord in chords {
            ch.conductor.release(held);
            ch.conductor.press(chord);
            held = chord;
            sent.push((Instant::now(), chord));
            // Keep reading while the next chord waits: as a phone does.
            let deadline = Instant::now() + Duration::from_millis(500);
            join_all(
                ch.singers
                    .iter_mut()
                    .map(|s| async move { while s.next_by(deadline).await.is_some() {} }),
            )
            .await;
        }
    }
    let last = [48, 64, 67, 72];
    ch.conductor.release(held);
    ch.conductor.press(&last);
    sent.push((Instant::now(), &[48, 64, 67, 72]));
    settle(&mut ch.singers, Duration::from_secs(2)).await;
    let problems = voicing(&ch.singers, &last);
    cx.check(
        "in the end every singer sings the last chord",
        problems.is_empty(),
        problems.join("; "),
    );

    for s in &ch.singers {
        // Each update against the chord sent just before it arrived.
        let mut lat = Vec::new();
        for (at, m) in &s.log {
            if let ServerMsg::Note(Some(_)) = m {
                if let Some((t, _)) = sent.iter().rev().find(|(t, _)| t <= at) {
                    lat.push((*at - *t).as_secs_f64() * 1e3);
                }
            }
        }
        let profile = cx.net.profiles.get(&s.ip).cloned().unwrap_or_default();
        if !lat.is_empty() {
            cx.note(format!(
                "{} ({profile}): {}",
                s.name,
                crate::wire::stats_line("chord to note", &lat)
            ));
        }
        let updates =
            crate::probe::notes(&s.log.iter().map(|l| l.1.clone()).collect::<Vec<_>>()).len();
        cx.note(format!(
            "{}: {updates} Note messages for {} chords",
            s.name,
            sent.len()
        ));
    }
    ch.conductor.release(&last);
    // The slowest link may still be catching up: wait for quiet.
    let after = settle(&mut ch.singers, Duration::from_secs(2)).await;
    cx.check(
        "everyone rests at the end",
        ch.singers.iter().all(|s| s.note.is_none()),
        describe(&ch.singers),
    );
    let detours: Vec<String> = ch
        .singers
        .iter()
        .zip(&after)
        .filter_map(|(s, m)| {
            let n = crate::probe::notes(m);
            (n.len() > 1).then(|| format!("{} {n:?}", s.name))
        })
        .collect();
    cx.check(
        "letting go goes straight to rest, with no note on the way",
        detours.is_empty(),
        detours.join("; "),
    );
    Ok(())
}

pub async fn crowd(cx: &mut Ctx) -> Result<()> {
    let parts: Vec<Part> = (0..120).map(|i| SATB[i % 4]).collect();
    let rss0 = cx.server.rss_kib();
    let t0 = Instant::now();
    let mut ch = super::choir(cx, &parts).await?;
    cx.note(format!(
        "120 singers joined in {:.2} s",
        t0.elapsed().as_secs_f64()
    ));
    let chords: [&[Pitch]; 4] = [
        &[48, 64, 67, 72],
        &[45, 64, 69, 72],
        &[41, 65, 69, 72],
        &[43, 62, 67, 71],
    ];
    let mut held: &[Pitch] = &[];
    let mut spreads = Vec::new();
    for chord in chords.iter().cycle().take(8) {
        ch.conductor.release(held);
        ch.conductor.press(chord);
        held = chord;
        let t = Instant::now();
        settle(&mut ch.singers, Duration::from_millis(300)).await;
        let arrivals: Vec<Duration> = ch
            .singers
            .iter()
            .filter_map(|s| s.log.last().map(|l| l.0))
            .filter(|at| *at >= t)
            .map(|at| at - t)
            .collect();
        if let (Some(a), Some(b)) = (arrivals.iter().min(), arrivals.iter().max()) {
            spreads.push((*a, *b, arrivals.len()));
        }
        let problems = voicing(&ch.singers, chord);
        if !problems.is_empty() {
            cx.check("a crowd chord is all sung", false, problems.join("; "));
        }
    }
    cx.check(
        "every crowd chord is sung in range by everyone",
        cx.checks.iter().all(|c| c.passed),
        "",
    );
    for (first, last, n) in &spreads {
        cx.note(format!(
            "{n} singers updated, first after {}, last after {}",
            ms(*first),
            ms(*last)
        ));
    }
    cx.note(format!(
        "server memory: {:?} KiB before, {:?} KiB with 120 singers",
        rss0,
        cx.server.rss_kib()
    ));
    ch.conductor.release(held);
    settle(&mut ch.singers, Duration::from_millis(300)).await;
    cx.check(
        "all 120 rest at the end",
        ch.singers.iter().all(|s| s.note.is_none()),
        "",
    );
    Ok(())
}
