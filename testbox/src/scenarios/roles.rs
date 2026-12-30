use super::*;
use crate::probe::encode;
use morivar::{ClientMsg, PROTOCOL_VERSION};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

pub async fn handshake(cx: &mut Ctx) -> Result<()> {
    // Started first: the 15 s it takes run while the others go.
    let t_silent = Instant::now();
    cx.labels.insert(singer_ip(0), "silent".into());
    let mut silent = Probe::connect("silent", singer_ip(0)).await?;

    let refusals: [(&str, Message); 4] = [
        (
            "an older version",
            encode(&ClientMsg::Hello {
                version: PROTOCOL_VERSION - 1,
                session: 1,
            }),
        ),
        ("a note before hello", encode(&ClientMsg::NoteOn(60))),
        (
            "bytes that decode to nothing",
            Message::binary(vec![0xff, 0xff, 0xff]),
        ),
        ("a text frame", Message::text("hello")),
    ];
    for (i, (what, first)) in refusals.into_iter().enumerate() {
        let name = format!("client{}", i + 1);
        cx.labels.insert(singer_ip(i + 1), name.clone());
        let mut p = Probe::connect(&name, singer_ip(i + 1)).await?;
        p.send_raw(first);
        let t0 = Instant::now();
        let closed = p.wait_closed(Duration::from_secs(2)).await;
        let told: Vec<_> = p.log.iter().map(|(_, m)| m.clone()).collect();
        let incompatible = told.contains(&ServerMsg::Incompatible {
            server_version: PROTOCOL_VERSION,
        });
        cx.check(
            format!("{what}: told Incompatible, then closed"),
            closed.is_ok() && incompatible,
            format!(
                "told {told:?}, closed {:?}",
                p.closed.as_ref().map(|c| &c.1)
            ),
        );
        if let Ok(at) = closed {
            cx.note(format!("{what}: closed {} after it", ms(at - t0)));
        }
    }

    let at = silent.wait_closed(Duration::from_secs(20)).await;
    let after = at.as_ref().map(|at| *at - t_silent).unwrap_or_default();
    cx.check(
        "a client that never says hello is closed after the timeout",
        at.is_ok() && after >= Duration::from_millis(morivar::TIMEOUT_MS - 100),
        format!("after {after:?}"),
    );
    cx.note(format!(
        "the silent client was closed {:.2} s after connecting; told {:?}",
        after.as_secs_f64(),
        silent.log
    ));

    // A good hello still works after all that.
    let mut ok = cx
        .join("singer", singer_ip(9), Some(Role::Singer(Part::Alto)))
        .await?;
    let first = ok.expect_note(SHORT).await;
    cx.check(
        "a good hello still gets a singer its first state",
        first.is_ok(),
        format!("{first:?}"),
    );
    Ok(())
}

pub async fn roles(cx: &mut Ctx) -> Result<()> {
    let mut first = cx
        .join("conductor", conductor_ip(1), Some(Role::Conductor))
        .await?;
    first.expect(SHORT, Want::Counts).await?;
    let mut second = cx
        .join("conductor2", conductor_ip(2), Some(Role::Conductor))
        .await?;
    let taken = second.expect(SHORT, Want::ConductorTaken).await;
    cx.check(
        "a second conductor is refused",
        taken.is_ok(),
        format!("{taken:?}"),
    );
    second.settle(Duration::from_millis(200)).await;
    cx.check(
        "…and stays connected",
        second.closed.is_none(),
        format!("{:?}", second.closed),
    );

    let mut singer = cx
        .join("alto", singer_ip(0), Some(Role::Singer(Part::Alto)))
        .await?;
    singer.expect_note(SHORT).await?;
    second.press(&[60, 64, 67]);
    let moved = singer.settle(Duration::from_millis(300)).await;
    cx.check(
        "the refused conductor's keys are ignored",
        moved.is_empty(),
        format!("{moved:?}"),
    );

    // The page reloads: same session, new connection.
    let t0 = Instant::now();
    let mut reloaded = cx
        .join_as(
            "conductor-reload",
            conductor_ip(3),
            first.session,
            Some(Role::Conductor),
        )
        .await?;
    let replaced = first.expect(SHORT, Want::Replaced).await;
    let closed = first.wait_closed(SHORT).await;
    cx.check(
        "the old tab is told Replaced and closed",
        replaced.is_ok() && closed.is_ok(),
        format!("{replaced:?} {closed:?}"),
    );
    let counts = reloaded.expect(SHORT, Want::Counts).await;
    cx.check(
        "the reloaded page conducts at once (not refused)",
        counts.is_ok(),
        format!("{counts:?} {:?}", reloaded.log),
    );
    cx.note(format!("reload to conducting: {}", ms(Instant::now() - t0)));
    reloaded.press(&[60]);
    let n = singer.expect_note(SHORT).await;
    cx.check(
        "…and its keys reach the singer",
        n.as_ref().is_ok_and(|(_, n)| n.is_some()),
        format!("{n:?}"),
    );

    // Stepping down hands over: the conductor's notes stop, the next may take it.
    reloaded.set_role(None);
    let rest = singer.expect_note(SHORT).await;
    cx.check(
        "a conductor stepping down silences the singers",
        rest.as_ref().is_ok_and(|(_, n)| n.is_none()),
        format!("{rest:?}"),
    );
    second.set_role(Some(Role::Conductor));
    let counts = second.expect(SHORT, Want::Counts).await;
    cx.check(
        "then the other may conduct",
        counts.is_ok(),
        format!("{counts:?}"),
    );

    // A singer reloading, the same way.
    let mut alto2 = cx
        .join_as(
            "alto-reload",
            singer_ip(1),
            singer.session,
            Some(Role::Singer(Part::Alto)),
        )
        .await?;
    let replaced = singer.expect(SHORT, Want::Replaced).await;
    alto2.expect_note(SHORT).await?;
    let counts = second.settle(Duration::from_millis(300)).await;
    let last = counts.iter().rev().find_map(|m| match m {
        ServerMsg::Singers(c) => Some(*c),
        _ => None,
    });
    cx.check(
        "a reloading singer is counted once",
        replaced.is_ok() && last.is_none_or(|c| c == super::counts([Part::Alto])),
        format!("{counts:?}"),
    );
    Ok(())
}
