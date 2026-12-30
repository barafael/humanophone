# Test box: runs and findings

What `cargo testbox` ([testbox/README.md](../testbox/README.md)) showed, and what came of it.
Newest entries go at the end of each section.

## Runs

- 2026-12-30, `dioxus-rewrite` on 3c0b4dc plus the box: first full run, 60 of 61 checks passed.
  The failure was the box's own: `join-leave` took the late alto's counts for the tenor's
  leaving (finding 4).
- 2026-12-30, the same with typed errors throughout: 61 of 62 passed. `lossy` failed "everyone
  rests at the end": the bass was told E3 on its way to rest (finding 1), and the check took the
  first Note it got for the last (finding 6). The decoder lost the bass's stream at a retransmit
  (finding 3).
- 2026-12-30, with findings 1–6 fixed, and the server on Dioxus's own router
  (`dioxus::server::router`, state as an axum `Extension`): **64 of 64 passed**, 14 scenarios in
  2 minutes. The figures below are from this run.
- 2026-12-30, `CHORD_WINDOW` 30 → 50 ms (open item 2): `rolled choir crowd lossy`, 20 of 20
  passed. Key to note is now 51–52 ms median (57 ms max with 120 singers). A roll 40 ms a note
  gives [2, 2, 1, 1] updates per singer instead of [4, 3, 2, 1]: `MAX_CHORD_SPREAD` (80 ms) still
  cuts a 120 ms roll in two. The 15 ms roll and the arpeggio are as before.

## Findings, fixed

1. **A chord let go over a few ms re-voiced the singers on its way out.** Each released note rang
   for its own 80 ms grace. A conductor's NoteOffs arriving 4 ms apart, bass first, as `lossy`'s
   jittery link delivered them, ended the chord note by note. At 80 ms the bass dropped, the
   three notes left were re-voiced (the bass sent to E3), and everyone rested 4 ms later. That is
   a wrong note in one ear for as long as the link is late (here 470 ms). The grace now runs from
   the last release, for all released notes together, as its doc comment always said. Engine test
   `a_chord_let_go_over_a_few_ms_goes_straight_to_rest`; box check in `rolled` ("a chord let go
   over 5 ms goes straight to rest") and `lossy` ("letting go goes straight to rest, with no note
   on the way").

2. **Chord names left out the bass.** kord names F A C D as "Dm7", and E G C as "C": the plainest
   reading, without the slash. The conductor saw "Dm7" for jobbard's F6 and "C" for C/E. The namer
   now writes the bass after a slash when it isn't the root: "Dm7/F", "C/E". (kord's F6 reading is
   "F(add6)"; the plain-name ranking still prefers Dm7/F.)

3. **The box's decoder lost a stream at a collapsed retransmit.** A segment arrived, but its ACK
   was lost on the 10%-loss link; the next segment was lost itself. The server then retransmitted
   both as one segment, starting where the first began. Keeping one segment per offset, the decoder
   kept the short one and saw a hole. It now reassembles byte by byte (each byte's first arrival),
   with tests for both cases.

4. **`join-leave` read the wrong counts** (the box's own): it now waits for the counts it expects.

5. **Error chains repeated themselves.** tungstenite's errors end with their cause and give it
   as `source()` too, so jobbard logged "Connection reset without closing handshake" twice.
   `client_utils::Chain` skips a cause the message already ends with.

6. **`lossy` checked the first Note after the release, not the last** (the box's own). On the
   300 ms ± 100 ms, 10% link, the bass runs up to a second behind; the check now waits for quiet.

## What the wire shows

Clean network (every scenario but `lossy`, `conductor-lost`, `singer-outage`):

- **Key to note: 30–32 ms, of which 30 ms is the chord window** (`CHORD_WINDOW`, 50 ms since). The server's own
  part is under 2 ms; with 120 singers the first is told 33 ms after the key, the last 37–39 ms
  (fan-out 1–7 ms). The rest after a release comes 80 ms after it (`RELEASE_GRACE`), by design.
- **One update per singer per chord**, legato too (release and press within a few ms): nobody is
  told to rest between chords. Voice leading through C Am F G7 Dm7 C: largest leap 7 semitones.
- **Sizes.** The conductor's NoteOn is an 8-byte frame: 2 payload bytes, 2 header bytes and the
  4-byte mask every client frame must carry (RFC 6455). A singer's Note is 5 B, a Ping 3 B, a
  Pong 7 B. Each message is one TCP segment (no Nagle), about 57 B of IP, and most draw a 52 B
  ACK back. The upgrade is 159 B up and 166 B down, once a connection.
- **The heartbeat**: 3 clients idle for 20 s, 101 packets, 6.5 kB.
- **The crowd**: 120 singers joined in 0.19 s; the server's memory went from 8 to 26 MiB.

Bad networks (`lossy`; each singer's link both ways):

| singer | link | chord to note, median | p95 | max |
|---|---|---|---|---|
| soprano | delay 40 ms ± 10, loss 1% | 95 ms | 105 ms | 346 ms |
| alto | delay 80 ms ± 30, loss 3% | 147 ms | 164 ms | 246 ms |
| tenor | delay 150 ms ± 50, loss 5% | 207 ms | 445 ms | 445 ms |
| bass | delay 300 ms ± 100, loss 10% | 350 ms | 1071 ms | 1071 ms |

On the worst link, a loss holds back what follows until its retransmit arrives. Then several Notes
arrive at once (E2, A2 and D3 in one burst at 4.4 s), of which only the last means anything. In
the end everyone sings the last chord and rests when it is let go.

Outages:

- **A conductor whose network goes holds the choir on its last chord for 14.7 s**, until the
  server's 15 s timeout. A conductor whose program ends (the socket closes) releases everyone in
  under 1 ms. Back online, the reconnected conductor is heard again in 33 ms.
- A singer whose network goes is counted out 16.2 s later, and the others are re-voiced. Back, it
  rejoins and sounds in 3 ms.
- The server crashing mid-song: back 1.5 s later; the singers reconnect, and jobbard reconnects by
  itself and replays its keys. Everyone sounds again 0.25 s after the server is back.

## Open: what could be better

In order of how much a singer would notice:

1. **A lost conductor freezes the choir for 15 s.** This is the timeout every connection has
   (`TIMEOUT_MS`, three heartbeats). For singers that is fine. For the conductor it means 15 s of
   a chord nobody is playing. Options:
   - a shorter heartbeat and timeout for everyone (2 s and 6 s triples the idle traffic,
     ~100 B/s a client);
   - a shorter timeout for the conductor only, with its client pinging more often (only one
     connection pays);
   - releasing the singers when the conductor misses one heartbeat, while it may still come
     back.
2. **A chord rolled 40 ms per note is heard as an arpeggio.** The soprano was told 4 notes in
   155 ms: each key over 30 ms after the last was a chord of its own. The window is now 50 ms
   (20 ms more latency on every chord), which halves that. To hold the whole roll together,
   `MAX_CHORD_SPREAD` would have to reach past 120 ms, which only a slow roll ever waits for.
3. **A client that never says hello is told it is `Incompatible`** after 15 s. It is silent, not
   incompatible: closing without a message would say no more than is known.
4. **Every connection is pinged the moment it opens** (tokio's `interval` ticks at once), on top of
   the Note it gets. Harmless; `interval_at(now + HEARTBEAT)` would skip it.
5. **Doubling prefers unison to octaves.** A C triad on six singers: three on G4, and tenor and
   bass both on C3. Octave-shifting costs more than doubling (`OCTAVE_SHIFT` 5 against
   `DOUBLE_OUTER` 2). A choir would rather sing C3 and C4 than C3 twice.
6. **Under the pedal, the bass stays on the old chord's root.** F over a sustained C is sung over
   C3. That is what a piano with the pedal down sounds like, but maybe not what the conductor
   means.

Not worth changing: the protocol is already about as small as a websocket allows. On a bad link,
being up to a second late is TCP holding back what follows a loss, and only datagrams
(WebTransport) would avoid it.
