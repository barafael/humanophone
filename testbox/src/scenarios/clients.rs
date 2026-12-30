use super::*;
use crate::probe::SERVER;
use morivar::Part::{Alto, Bass, Soprano, Tenor};
use std::net::Ipv4Addr;
use std::process::Stdio;
use tokio::process::{Child, Command};
use tokio::time::{Instant, sleep, timeout};

const SATB: [Part; 4] = [Soprano, Alto, Tenor, Bass];

fn jobbard(cx: &mut Ctx, song: &str, args: &[&str]) -> Result<Child> {
    let path = cx.dir.join("song.txt");
    std::fs::write(&path, song).map_err(|source| ScenarioError::Write {
        path: path.clone(),
        source,
    })?;
    let log_path = cx.dir.join("jobbard.log");
    let log_error = |source| ScenarioError::Write {
        path: log_path.clone(),
        source,
    };
    let log = std::fs::File::create(&log_path).map_err(log_error)?;
    let stdout = log.try_clone().map_err(log_error)?;
    cx.labels.insert(Ipv4Addr::LOCALHOST, "jobbard".into());
    Command::new(cx.bins.join("jobbard"))
        .arg(&path)
        .args(args)
        .env(
            "HUMANOPHONE_URL",
            format!("ws://{SERVER}{}", morivar::WS_PATH),
        )
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .map_err(ScenarioError::Jobbard)
}

fn jobbard_log(cx: &Ctx) -> Result<String> {
    let path = cx.dir.join("jobbard.log");
    std::fs::read_to_string(&path).map_err(|source| ScenarioError::Read { path, source })
}

pub async fn jobbard_scenario(cx: &mut Ctx) -> Result<()> {
    let mut singers = join_singers(cx, &SATB, 0).await?;
    let song = "# ii–V–I and a turnaround\nDm7 1\nG7 1\nCmaj7 2\nC/E 1\nF6 1\nG7 1\n- 1\nC 2\n";
    let t0 = Instant::now();
    let mut player = jobbard(cx, song, &["--bpm", "240"])?;
    let status = timeout(Duration::from_secs(20), player.wait()).await;
    let played = t0.elapsed();
    cx.check(
        "jobbard plays the song and exits cleanly",
        matches!(status, Ok(Ok(s)) if s.success()),
        format!("{status:?}"),
    );
    cx.note(format!(
        "jobbard ran {:.2} s for 10 beats at 240 bpm (2.5 s of music)",
        played.as_secs_f64()
    ));
    settle(&mut singers, Duration::from_millis(300)).await;
    for s in &singers {
        let notes = crate::probe::notes(&s.log.iter().map(|l| l.1.clone()).collect::<Vec<_>>());
        cx.note(format!(
            "{}: {}",
            s.name,
            notes
                .iter()
                .map(|n| n.map_or("rest".into(), morivar::note_name))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    cx.check(
        "every singer moved with the song and rests at the end",
        singers.iter().all(|s| s.note.is_none() && s.log.len() >= 5),
        describe(&singers),
    );
    let log = jobbard_log(cx)?;
    let chords: Vec<&str> = log
        .lines()
        .filter_map(|l| l.split("chord: ").nth(1))
        .collect();
    cx.note(format!("chord names jobbard printed: {chords:?}"));
    cx.check(
        "jobbard heard chord names back",
        !chords.is_empty(),
        "none in jobbard.log",
    );
    Ok(())
}

/// Reconnects as the web page does, until the server is back.
async fn rejoin(cx: &mut Ctx, old: &Probe) -> Result<Probe> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match cx.join_as(&old.name, old.ip, old.session, old.role).await {
            Ok(p) => return Ok(p),
            Err(e) if Instant::now() > deadline => return Err(e.into()),
            Err(_) => sleep(Duration::from_millis(250)).await,
        }
    }
}

pub async fn server_restart(cx: &mut Ctx) -> Result<()> {
    let mut singers = join_singers(cx, &SATB, 0).await?;
    let mut player = jobbard(cx, "C 1\nAm 1\nF 1\nG7 1\n", &["--bpm", "240", "--loop"])?;
    // Until it plays.
    for s in &mut singers {
        s.expect(Duration::from_secs(5), Want::Sounding).await?;
    }
    sleep(Duration::from_secs(2)).await;

    cx.server.kill().await;
    let t0 = Instant::now();
    let closed = join_all(
        singers
            .iter_mut()
            .map(|s| s.wait_closed(Duration::from_secs(2))),
    )
    .await;
    cx.check(
        "the singers notice the server is gone",
        closed.iter().all(|c| c.is_ok()),
        format!("{closed:?}"),
    );
    sleep(Duration::from_millis(1500)).await;
    cx.server.restart().await?;
    let up = t0.elapsed();

    let mut back = Vec::new();
    for s in &singers {
        back.push(rejoin(cx, s).await?);
    }
    let t1 = Instant::now();
    let sounding = join_all(
        back.iter_mut()
            .map(|s| s.expect(Duration::from_secs(8), Want::Sounding)),
    )
    .await;
    let again = t1.elapsed();
    cx.check(
        "jobbard reconnects by itself and the music goes on",
        sounding.iter().all(|r| r.is_ok()),
        format!("{sounding:?}"),
    );
    cx.note(format!(
        "server back {:.2} s after the crash; the singers sounding again {:.2} s after that",
        up.as_secs_f64(),
        again.as_secs_f64()
    ));

    // Ctrl-C: the player stops, the pipeline drains, everyone rests.
    if let Some(pid) = player.id() {
        // SAFETY: a signal to our own child.
        unsafe { libc::kill(pid as i32, libc::SIGINT) };
    }
    let status = timeout(Duration::from_secs(5), player.wait()).await;
    cx.check(
        "Ctrl-C ends jobbard cleanly",
        matches!(status, Ok(Ok(s)) if s.success()),
        format!("{status:?}"),
    );
    settle(&mut back, Duration::from_millis(500)).await;
    cx.check(
        "…and everyone rests",
        back.iter().all(|s| s.note.is_none()),
        describe(&back),
    );
    let log = jobbard_log(cx)?;
    let lines: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("connected") || l.contains("disconnected"))
        .collect();
    cx.note(format!(
        "jobbard's link: {}",
        lines
            .iter()
            .map(|l| l.split_once(": ").map_or(*l, |x| x.1))
            .collect::<Vec<_>>()
            .join(" | ")
    ));
    Ok(())
}
