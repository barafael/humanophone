//! Decodes a capture: TCP put back together per connection, the websocket
//! upgrade, its frames, and the protocol messages in them. Then a
//! transcript and an analysis: what each message costs on the wire, and how
//! long a key takes to reach the singers.

use crate::capture::Packet;
use morivar::{ClientMsg, Role, ServerMsg, note_name};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::net::Ipv4Addr;

pub const SERVER_PORT: u16 = 8080;

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    /// Nanoseconds since the Unix epoch: when the receiver had it all.
    pub t: u64,
    pub conn: String,
    pub from_client: bool,
    pub kind: Kind,
    /// Bytes of the websocket frame (header, mask, payload), or of the TCP
    /// segment for SYN/FIN/RST, or of the HTTP head.
    pub bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientMsg>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerMsg>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Syn,
    Http,
    Message,
    Undecodable,
    WsPing,
    WsPong,
    WsClose,
    WsText,
    Fin,
    Rst,
    /// The capture misses bytes of this stream (lost from the capture, not
    /// from the connection).
    Gap,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct DirStats {
    pub packets: usize,
    /// Packets carrying no data: ACKs, mostly.
    pub empty: usize,
    /// IP bytes, headers included: what the radio sends.
    pub ip_bytes: usize,
    /// TCP payload bytes: HTTP upgrade and websocket frames.
    pub tcp_bytes: usize,
    pub messages: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Conn {
    pub label: String,
    pub client: String,
    pub role: Option<String>,
    pub opened: u64,
    pub closed: Option<u64>,
    pub up: DirStats,
    pub down: DirStats,
}

#[derive(Debug, Default)]
pub struct Wire {
    pub events: Vec<Event>,
    pub conns: Vec<Conn>,
    pub start: u64,
}

struct Seg {
    ts: u64,
    src: (Ipv4Addr, u16),
    dst: (Ipv4Addr, u16),
    seq: u32,
    flags: u8,
    ip_len: usize,
    payload: Vec<u8>,
}

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;

fn parse(p: &Packet) -> Option<Seg> {
    let d = &p.data;
    if d.len() < 34 || d[12..14] != [0x08, 0x00] {
        return None;
    }
    let ip = &d[14..];
    let ihl = (ip[0] & 0x0f) as usize * 4;
    let total = u16::from_be_bytes([ip[2], ip[3]]) as usize;
    if ip[9] != 6 || total > ip.len() || total < ihl + 20 {
        return None;
    }
    let addr = |o: usize| Ipv4Addr::new(ip[o], ip[o + 1], ip[o + 2], ip[o + 3]);
    let tcp = &ip[ihl..total];
    let port = |o: usize| u16::from_be_bytes([tcp[o], tcp[o + 1]]);
    let doff = (tcp[12] >> 4) as usize * 4;
    Some(Seg {
        ts: p.ts,
        src: (addr(12), port(0)),
        dst: (addr(16), port(2)),
        seq: u32::from_be_bytes(tcp[4..8].try_into().ok()?),
        flags: tcp[13],
        ip_len: total,
        payload: tcp.get(doff..)?.to_vec(),
    })
}

#[derive(Default)]
struct Dir {
    isn: Option<u32>,
    /// Every segment's data: (offset in the stream, arrival, bytes).
    /// Retransmits stay: one may carry more than what it repeats.
    chunks: Vec<(u32, u64, Vec<u8>)>,
    stats: DirStats,
    fin: Option<(u64, usize)>,
    rst: Option<(u64, usize)>,
}

impl Dir {
    fn add(&mut self, s: &Seg) {
        self.stats.packets += 1;
        self.stats.ip_bytes += s.ip_len;
        if s.flags & SYN != 0 {
            self.isn = Some(s.seq.wrapping_add(1));
        }
        if s.flags & FIN != 0 {
            self.fin.get_or_insert((s.ts, s.ip_len));
        }
        if s.flags & RST != 0 {
            self.rst.get_or_insert((s.ts, s.ip_len));
        }
        if s.payload.is_empty() {
            self.stats.empty += 1;
            return;
        }
        let isn = *self.isn.get_or_insert(s.seq);
        let off = s.seq.wrapping_sub(isn);
        self.chunks.push((off, s.ts, s.payload.clone()));
    }

    /// The stream's bytes, with the time the receiver could read each (its
    /// first arrival, or that of a byte before it still missing), and
    /// whether the capture has a hole: then the bytes up to it.
    fn assemble(&self) -> (Vec<u8>, Vec<u64>, bool) {
        let len = self
            .chunks
            .iter()
            .map(|(off, _, d)| *off as usize + d.len())
            .max()
            .unwrap_or(0);
        let (mut buf, mut first) = (vec![0u8; len], vec![u64::MAX; len]);
        for (off, ts, data) in &self.chunks {
            for (i, &byte) in data.iter().enumerate() {
                let at = *off as usize + i;
                if *ts < first[at] {
                    (first[at], buf[at]) = (*ts, byte);
                }
            }
        }
        let have = first.iter().position(|&t| t == u64::MAX).unwrap_or(len);
        buf.truncate(have);
        let mut latest = 0;
        let readable = first[..have]
            .iter()
            .map(|&t| {
                latest = latest.max(t);
                latest
            })
            .collect();
        (buf, readable, have < len)
    }
}

/// When the receiver could read the bytes up to `end`.
fn ts_at(readable: &[u64], end: usize) -> u64 {
    readable[end.clamp(1, readable.len()) - 1]
}

/// Turns packets into events. `labels` names client addresses; a second
/// connection from one address is `name#2`.
pub fn decode(packets: &[Packet], labels: &BTreeMap<Ipv4Addr, String>) -> Wire {
    struct Raw {
        client: (Ipv4Addr, u16),
        opened: u64,
        up: Dir,
        down: Dir,
    }
    let mut raw: Vec<Raw> = Vec::new();
    let mut index: BTreeMap<(Ipv4Addr, u16), usize> = BTreeMap::new();
    for seg in packets.iter().filter_map(parse) {
        let (client, up) = if seg.dst.1 == SERVER_PORT {
            (seg.src, true)
        } else if seg.src.1 == SERVER_PORT {
            (seg.dst, false)
        } else {
            continue;
        };
        // A SYN from a port we know starts a new connection (ports get reused).
        let fresh = up && seg.flags & SYN != 0;
        let i = match index.get(&client) {
            Some(&i) if !fresh => i,
            _ => {
                raw.push(Raw {
                    client,
                    opened: seg.ts,
                    up: Dir::default(),
                    down: Dir::default(),
                });
                index.insert(client, raw.len() - 1);
                raw.len() - 1
            }
        };
        let r = &mut raw[i];
        if up { r.up.add(&seg) } else { r.down.add(&seg) }
    }

    let mut wire = Wire {
        start: packets.first().map_or(0, |p| p.ts),
        ..Wire::default()
    };
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for r in raw {
        let base = labels
            .get(&r.client.0)
            .cloned()
            .unwrap_or_else(|| r.client.0.to_string());
        let n = seen
            .entry(base.clone())
            .and_modify(|n| *n += 1)
            .or_insert(1);
        let label = if *n == 1 { base } else { format!("{base}#{n}") };
        let mut conn = Conn {
            label: label.clone(),
            client: format!("{}:{}", r.client.0, r.client.1),
            role: None,
            opened: r.opened,
            closed: None,
            up: r.up.stats.clone(),
            down: r.down.stats.clone(),
        };
        let mut push = |t, from_client, kind, bytes, text: String| {
            wire.events.push(Event {
                t,
                conn: label.clone(),
                from_client,
                kind,
                bytes,
                client: None,
                server: None,
                text,
            });
        };
        push(r.opened, true, Kind::Syn, 0, String::new());
        for (dir, from_client) in [(&r.up, true), (&r.down, false)] {
            let (buf, marks, gap) = dir.assemble();
            let stats = if from_client {
                &mut conn.up
            } else {
                &mut conn.down
            };
            stats.tcp_bytes = buf.len();
            let Some(head) = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4) else {
                continue;
            };
            let first = String::from_utf8_lossy(&buf[..head])
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            wire.events.push(Event {
                t: ts_at(&marks, head),
                conn: label.clone(),
                from_client,
                kind: Kind::Http,
                bytes: head,
                client: None,
                server: None,
                text: first,
            });
            let mut i = head;
            while let Some((len, opcode, payload)) = frame(&buf[i..]) {
                i += len;
                stats.messages += 1;
                let mut e = Event {
                    t: ts_at(&marks, i),
                    conn: label.clone(),
                    from_client,
                    kind: Kind::Message,
                    bytes: len,
                    client: None,
                    server: None,
                    text: String::new(),
                };
                match opcode {
                    2 if from_client => match postcard::from_bytes::<ClientMsg>(&payload) {
                        Ok(m) => {
                            if let ClientMsg::SetRole(role) = m {
                                conn.role = role.map(role_name);
                            }
                            e.text = client_text(&m);
                            e.client = Some(m);
                        }
                        Err(_) => (e.kind, e.text) = (Kind::Undecodable, hex(&payload)),
                    },
                    2 => match postcard::from_bytes::<ServerMsg>(&payload) {
                        Ok(m) => {
                            e.text = server_text(&m);
                            e.server = Some(m);
                        }
                        Err(_) => (e.kind, e.text) = (Kind::Undecodable, hex(&payload)),
                    },
                    1 => {
                        (e.kind, e.text) = (Kind::WsText, String::from_utf8_lossy(&payload).into())
                    }
                    8 => (e.kind, e.text) = (Kind::WsClose, close_text(&payload)),
                    9 => e.kind = Kind::WsPing,
                    10 => e.kind = Kind::WsPong,
                    o => (e.kind, e.text) = (Kind::Undecodable, format!("opcode {o}")),
                }
                wire.events.push(e);
            }
            if gap {
                wire.events.push(Event {
                    t: marks.last().copied().unwrap_or(r.opened),
                    conn: label.clone(),
                    from_client,
                    kind: Kind::Gap,
                    bytes: 0,
                    client: None,
                    server: None,
                    text: String::new(),
                });
            }
            for (end, kind) in [(dir.fin, Kind::Fin), (dir.rst, Kind::Rst)] {
                if let Some((t, bytes)) = end {
                    conn.closed = Some(conn.closed.map_or(t, |c: u64| c.min(t)));
                    wire.events.push(Event {
                        t,
                        conn: label.clone(),
                        from_client,
                        kind,
                        bytes,
                        client: None,
                        server: None,
                        text: String::new(),
                    });
                }
            }
        }
        wire.conns.push(conn);
    }
    wire.events.sort_by_key(|e| e.t);
    wire
}

/// One websocket frame at the start of `b`: (its length, opcode, payload).
fn frame(b: &[u8]) -> Option<(usize, u8, Vec<u8>)> {
    let (b0, b1) = (*b.first()?, *b.get(1)?);
    let masked = b1 & 0x80 != 0;
    let (len, mut at) = match b1 & 0x7f {
        126 => (
            u16::from_be_bytes(b.get(2..4)?.try_into().ok()?) as usize,
            4,
        ),
        127 => (
            u64::from_be_bytes(b.get(2..10)?.try_into().ok()?) as usize,
            10,
        ),
        n => (n as usize, 2),
    };
    let mask = if masked {
        let m: [u8; 4] = b.get(at..at + 4)?.try_into().ok()?;
        at += 4;
        Some(m)
    } else {
        None
    };
    let mut payload = b.get(at..at + len)?.to_vec();
    if let Some(m) = mask {
        payload
            .iter_mut()
            .enumerate()
            .for_each(|(i, x)| *x ^= m[i % 4]);
    }
    Some((at + len, b0 & 0x0f, payload))
}

fn role_name(r: Role) -> String {
    match r {
        Role::Conductor => "conductor".into(),
        Role::Singer(p) => p.name().to_lowercase(),
    }
}

pub fn client_text(m: &ClientMsg) -> String {
    match *m {
        ClientMsg::NoteOn(p) => format!("NoteOn {}", note_name(p)),
        ClientMsg::NoteOff(p) => format!("NoteOff {}", note_name(p)),
        _ => format!("{m:?}"),
    }
}

pub fn server_text(m: &ServerMsg) -> String {
    match m {
        ServerMsg::Note(Some(p)) => format!("Note {}", note_name(*p)),
        ServerMsg::Note(None) => "Note rest".into(),
        _ => format!("{m:?}"),
    }
}

fn close_text(p: &[u8]) -> String {
    match p {
        [a, b, reason @ ..] => format!(
            "{} {}",
            u16::from_be_bytes([*a, *b]),
            String::from_utf8_lossy(reason)
        ),
        _ => String::new(),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn variant(e: &Event) -> String {
    match e.kind {
        Kind::Message => {
            let t = e.text.as_str();
            let end = t.find(|c: char| !c.is_alphanumeric()).unwrap_or(t.len());
            t[..end].to_string()
        }
        k => format!("{k:?}"),
    }
}

impl Wire {
    pub fn jsonl(&self) -> Result<String, serde_json::Error> {
        let mut s = String::new();
        for e in &self.events {
            s.push_str(&serde_json::to_string(e)?);
            s.push('\n');
        }
        Ok(s)
    }

    /// One line an event, times in ms from the first packet.
    pub fn transcript(&self) -> String {
        let width = self
            .conns
            .iter()
            .map(|c| c.label.len())
            .max()
            .unwrap_or(6)
            .max(6);
        let mut s = String::new();
        for e in &self.events {
            let t = (e.t.saturating_sub(self.start)) as f64 / 1e6;
            let arrow = if e.from_client {
                "→ server"
            } else {
                "← server"
            };
            let what = match e.kind {
                Kind::Message | Kind::Undecodable | Kind::Http | Kind::WsText | Kind::WsClose
                    if !e.text.is_empty() =>
                {
                    e.text.clone()
                }
                k => format!("[{k:?}]"),
            };
            let _ = writeln!(
                s,
                "{t:>10.3}  {:<width$}  {arrow}  {what:<28} {:>4} B",
                e.conn, e.bytes
            );
        }
        s
    }

    fn role_of(&self, conn: &str) -> Option<&str> {
        self.conns
            .iter()
            .find(|c| c.label == conn)
            .and_then(|c| c.role.as_deref())
    }

    /// From each key the conductor's connection delivers to each singer's
    /// Note it brings: (ms per Note, ms from the first to the last singer
    /// of one update).
    /// (ms to each sung Note, ms to each rest, ms from the first to the
    /// last singer of one update).
    pub fn latencies(&self) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
        let mut input: Option<u64> = None;
        // A connection's first Note is its state on joining, not an update.
        let mut joined = std::collections::BTreeSet::new();
        let (mut notes, mut rests, mut spread) = (Vec::new(), Vec::new(), Vec::new());
        let mut batch: Option<(u64, u64, u64)> = None; // (input, first, last)
        for e in &self.events {
            if e.from_client && self.role_of(&e.conn) == Some("conductor") {
                if let Some(ClientMsg::NoteOn(_) | ClientMsg::NoteOff(_) | ClientMsg::Sustain(_)) =
                    e.client
                {
                    input = Some(e.t);
                }
            }
            let to_singer = !e.from_client
                && matches!(e.server, Some(ServerMsg::Note(_)))
                && self.role_of(&e.conn).is_some_and(|r| r != "conductor")
                && !joined.insert(e.conn.as_str());
            if let (true, Some(t_in)) = (to_singer, input) {
                let ms = (e.t - t_in) as f64 / 1e6;
                if matches!(e.server, Some(ServerMsg::Note(Some(_)))) {
                    notes.push(ms);
                } else {
                    rests.push(ms);
                }
                match &mut batch {
                    Some((i, _, last)) if *i == t_in => *last = e.t,
                    _ => {
                        if let Some((_, first, last)) = batch.take() {
                            spread.push((last - first) as f64 / 1e6);
                        }
                        batch = Some((t_in, e.t, e.t));
                    }
                }
            }
        }
        if let Some((_, first, last)) = batch {
            spread.push((last - first) as f64 / 1e6);
        }
        (notes, rests, spread)
    }

    /// The record's account of this capture, as markdown.
    pub fn analysis(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "### Connections\n");
        let _ = writeln!(
            s,
            "| connection | role | up: pkts (empty) / IP B / msgs | down: pkts (empty) / IP B / msgs | open for |"
        );
        let _ = writeln!(s, "|---|---|---|---|---|");
        for c in &self.conns {
            let open = c.closed.map_or("to the end".into(), |e| {
                format!("{:.2} s", (e - c.opened) as f64 / 1e9)
            });
            let _ = writeln!(
                s,
                "| {} | {} | {} ({}) / {} / {} | {} ({}) / {} / {} | {open} |",
                c.label,
                c.role.as_deref().unwrap_or("-"),
                c.up.packets,
                c.up.empty,
                c.up.ip_bytes,
                c.up.messages,
                c.down.packets,
                c.down.empty,
                c.down.ip_bytes,
                c.down.messages,
            );
        }
        let (packets, ip): (usize, usize) = self.conns.iter().fold((0, 0), |(p, b), c| {
            (
                p + c.up.packets + c.down.packets,
                b + c.up.ip_bytes + c.down.ip_bytes,
            )
        });
        let frames: usize = self
            .events
            .iter()
            .filter(|e| e.kind == Kind::Message)
            .map(|e| e.bytes)
            .sum();
        let _ = writeln!(
            s,
            "\n{packets} packets, {ip} IP bytes; of those {frames} B are protocol frames.\n"
        );

        let mut kinds: BTreeMap<(bool, String), (usize, usize)> = BTreeMap::new();
        for e in &self.events {
            if matches!(
                e.kind,
                Kind::Message | Kind::WsPing | Kind::WsPong | Kind::WsClose | Kind::Undecodable
            ) {
                let k = kinds.entry((e.from_client, variant(e))).or_default();
                k.0 += 1;
                k.1 += e.bytes;
            }
        }
        let _ = writeln!(
            s,
            "### Messages\n\n| way | message | count | frame bytes each |\n|---|---|---|---|"
        );
        for ((up, name), (n, bytes)) in &kinds {
            let way = if *up { "→ server" } else { "← server" };
            let _ = writeln!(
                s,
                "| {way} | {name} | {n} | {:.1} |",
                *bytes as f64 / *n as f64
            );
        }

        let (each, rests, spread) = self.latencies();
        if !each.is_empty() || !rests.is_empty() {
            let _ = writeln!(s, "\n### Key to singer\n");
            let _ = writeln!(
                s,
                "From the conductor's last key reaching the server to a singer's Note arriving (the chord window included):\n"
            );
            if !each.is_empty() {
                let _ = writeln!(s, "{}\n", stats_line("to a note", &each));
            }
            if !rests.is_empty() {
                let _ = writeln!(
                    s,
                    "{}  (the release grace included)\n",
                    stats_line("to a rest", &rests)
                );
            }
            if spread.iter().any(|&x| x > 0.0) {
                let _ = writeln!(
                    s,
                    "{}",
                    stats_line("first to last singer of an update", &spread)
                );
            }
        }
        s
    }
}

pub fn stats_line(what: &str, xs: &[f64]) -> String {
    let mut v = xs.to_vec();
    v.sort_by(f64::total_cmp);
    let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
    format!(
        "{what}: n={}, min {:.1} ms, median {:.1} ms, p95 {:.1} ms, max {:.1} ms",
        v.len(),
        v[0],
        q(0.5),
        q(0.95),
        v[v.len() - 1],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_unmask_and_split() {
        // Client frame: binary, masked, payload [2, 60] (NoteOn C4).
        let mask = [1, 2, 3, 4];
        let mut b = vec![0x82, 0x82];
        b.extend(mask);
        b.extend([2 ^ 1, 60 ^ 2]);
        b.extend([0x82, 0x01, 5]); // server Ping, unmasked
        let (len, op, payload) = frame(&b).unwrap();
        assert_eq!((len, op, payload.as_slice()), (8, 2, &[2u8, 60][..]));
        let (len, _, payload) = frame(&b[8..]).unwrap();
        assert_eq!((len, payload), (3, vec![5]));
        assert!(frame(&b[8..10]).is_none());
    }

    fn dir(chunks: &[(u32, u64, &[u8])]) -> Dir {
        Dir {
            isn: Some(0),
            chunks: chunks.iter().map(|&(o, t, d)| (o, t, d.to_vec())).collect(),
            ..Dir::default()
        }
    }

    #[test]
    fn a_late_retransmit_holds_back_what_follows() {
        let d = dir(&[(3, 20, b"def"), (0, 30, b"abc"), (6, 10, b"g")]);
        let (buf, readable, gap) = d.assemble();
        assert_eq!((buf.as_slice(), gap), (&b"abcdefg"[..], false));
        assert_eq!(readable, vec![30; 7]);
    }

    #[test]
    fn a_retransmit_may_carry_more_than_it_repeats() {
        // "abc" arrived but its ACK was lost; "def" itself was lost; the
        // sender retransmits both as one.
        let d = dir(&[(0, 10, b"abc"), (0, 50, b"abcdef")]);
        let (buf, readable, gap) = d.assemble();
        assert_eq!((buf.as_slice(), gap), (&b"abcdef"[..], false));
        assert_eq!(readable, vec![10, 10, 10, 50, 50, 50]);
    }

    #[test]
    fn a_hole_is_reported() {
        let (buf, _, gap) = dir(&[(0, 10, b"ab"), (4, 20, b"ef")]).assemble();
        assert_eq!((buf.as_slice(), gap), (&b"ab"[..], true));
    }
}
