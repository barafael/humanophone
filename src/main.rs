#[cfg_attr(not(feature = "server"), allow(dead_code))]
mod alloc;
#[cfg(any(feature = "server", test))]
mod engine;
#[cfg(feature = "server")]
mod server;

use dioxus::fullstack::{
    PostcardEncoding, UseWebsocket, WebSocketOptions, Websocket, WebsocketState, use_websocket,
};
use dioxus::prelude::*;
use futures::StreamExt;
use morivar::{
    ClientMsg, PROTOCOL_VERSION, Part, Pitch, Role, ServerMsg, TIMEOUT_MS, midi_to_msg, note_name,
};
use std::collections::BTreeSet;

type Socket = UseWebsocket<ClientMsg, ServerMsg, PostcardEncoding>;

#[cfg(not(feature = "server"))]
fn main() {
    dioxus::launch(App);
}

#[cfg(feature = "server")]
#[tokio::main]
async fn main() -> std::process::ExitCode {
    use dioxus::fullstack::axum::Extension;

    dioxus::logger::initialize_default();
    let router = dioxus::server::router(App).layer(Extension(server::start()));
    let Err(e) = server::listen(router).await else {
        return std::process::ExitCode::SUCCESS;
    };
    // What failed, then why, cause by cause.
    let mut line = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(cause) = source {
        line.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    eprintln!("humanophone: {line}");
    std::process::ExitCode::FAILURE
}

/// Websocket endpoint; the server's actors own all state.
#[get("/api/ws", registry: dioxus::fullstack::axum::Extension<server::RegistryTx>)]
async fn connect(
    options: WebSocketOptions,
) -> Result<Websocket<ClientMsg, ServerMsg, PostcardEncoding>> {
    let dioxus::fullstack::axum::Extension(registry) = registry;
    Ok(options.on_upgrade(|socket| server::connection::serve(socket, registry)))
}

/// Shared client state, provided via context.
#[derive(Clone, Copy)]
struct Ctx {
    role: Signal<Option<Role>>,
    note: Signal<Option<Pitch>>,
    counts: Signal<[u8; 4]>,
    /// Name of the chord being held, for the conductor.
    chord: Signal<Option<String>>,
    taken: Signal<bool>,
    /// Bumped after each successful reconnect, so the conductor can re-send
    /// the keys and pedal it holds (the server released them on disconnect).
    reconnects: Signal<u32>,
    /// Ordered outgoing queue (one task sends, so events never reorder).
    out: Coroutine<ClientMsg>,
    /// Long-lived channel into the tone script (see `AUDIO_JS`).
    audio: document::Eval,
}

impl Ctx {
    fn set_note(mut self, p: Option<Pitch>) {
        self.note.set(p);
        let _ = self.audio.send(("note", p));
    }

    fn leave(mut self) {
        self.out.send(ClientMsg::SetRole(None));
        self.role.set(None);
        self.set_note(None);
    }
}

/// This tab's session id (see `ClientMsg::Hello`): kept in `sessionStorage`,
/// so a reload reuses it while other tabs get their own.
fn load_session() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        const KEY: &str = "humanophone-session";
        let storage = web_sys::window().and_then(|w| w.session_storage().ok().flatten());
        let stored = storage
            .as_ref()
            .and_then(|s| s.get_item(KEY).ok().flatten());
        if let Some(id) = stored.and_then(|v| v.parse().ok()) {
            return id;
        }
        let half = || (js_sys::Math::random() * 4_294_967_296.0) as u64;
        let id = (half() << 32) | half();
        if let Some(s) = storage {
            let _ = s.set_item(KEY, &id.to_string());
        }
        id
    }
    #[cfg(not(target_arch = "wasm32"))]
    0
}

async fn sleep_ms(ms: u32) {
    #[cfg(target_arch = "wasm32")]
    gloo_timers::future::TimeoutFuture::new(ms).await;
    #[cfg(not(target_arch = "wasm32"))]
    let _ = ms;
}

#[component]
fn App() -> Element {
    let mut socket: Socket = use_websocket(|| connect(WebSocketOptions::new()));
    // Created during the first render, so `hp` exists before any component uses it.
    let audio = use_hook(|| document::eval(AUDIO_JS));
    let out = use_coroutine(move |mut rx: UnboundedReceiver<ClientMsg>| async move {
        while let Some(msg) = rx.next().await {
            let _ = socket.send(msg).await;
        }
    });
    let session = use_hook(|| {
        let session = load_session();
        // Queued first, so it is the first thing the server hears.
        out.send(ClientMsg::hello(session));
        session
    });
    let ctx = use_context_provider(|| Ctx {
        role: Signal::new(None),
        note: Signal::new(None),
        counts: Signal::new([0; 4]),
        chord: Signal::new(None),
        taken: Signal::new(false),
        reconnects: Signal::new(0),
        out,
        audio,
    });

    // Set when this page must stop for good: another tab took over, or the
    // server speaks another protocol version (this page is out of date).
    let mut stopped = use_signal(|| None::<String>);

    // Receive loop with manual reconnect and backoff (re-announcing our role afterwards).
    use_future(move || async move {
        let Ctx {
            role,
            mut counts,
            mut chord,
            mut taken,
            mut reconnects,
            ..
        } = ctx;
        if !cfg!(target_arch = "wasm32") {
            return;
        }
        let mut backoff = 250;
        loop {
            // Silence longer than the server's ping interval allows means the
            // connection died without telling us: treat it like an error.
            let received = {
                let recv = socket.recv();
                let idle = sleep_ms(TIMEOUT_MS as u32);
                futures::pin_mut!(recv, idle);
                match futures::future::select(recv, idle).await {
                    futures::future::Either::Left((r, _)) => r.ok(),
                    futures::future::Either::Right(_) => None,
                }
            };
            match received {
                Some(msg) => {
                    backoff = 250;
                    match msg {
                        // Straight to audio from here, without waiting for a render.
                        // A note can still be in flight after we stopped singing;
                        // there is no singer view left to show or silence it.
                        ServerMsg::Note(p) => {
                            if matches!(*role.peek(), Some(Role::Singer(_))) {
                                ctx.set_note(p);
                            }
                        }
                        ServerMsg::Singers(c) => counts.set(c),
                        ServerMsg::Chord(name) => chord.set(name),
                        ServerMsg::ConductorTaken => taken.set(true),
                        ServerMsg::Ping => ctx.out.send(ClientMsg::Pong),
                        ServerMsg::Replaced => {
                            ctx.set_note(None);
                            stopped.set(Some(
                                "This page is open in another tab, which has taken over.".into(),
                            ));
                            return;
                        }
                        ServerMsg::Incompatible { server_version } => {
                            ctx.set_note(None);
                            stopped.set(Some(format!(
                                "humanophone was updated: this page speaks protocol \
                                 {PROTOCOL_VERSION}, the server {server_version}."
                            )));
                            return;
                        }
                    }
                }
                None => {
                    ctx.set_note(None);
                    sleep_ms(backoff).await;
                    backoff = (backoff * 2).min(4000);
                    socket.set(connect(WebSocketOptions::new()).await);
                    if socket.send(ClientMsg::hello(session)).await.is_err() {
                        continue;
                    }
                    match *role.peek() {
                        // Refused earlier: reclaiming it now would make us a
                        // conductor hidden behind the "already conducting" screen.
                        Some(Role::Conductor) if *taken.peek() => {}
                        Some(r) => {
                            if socket.send(ClientMsg::SetRole(Some(r))).await.is_ok() {
                                reconnects += 1;
                            }
                        }
                        None => {}
                    }
                }
            }
        }
    });

    let connected = *socket.status().read() == WebsocketState::Open;
    if let Some(why) = stopped() {
        return rsx! {
            document::Style { {STYLE} }
            main {
                h1 { "humanophone" }
                p { "{why}" }
                p { class: "hint", "Reload to continue here." }
            }
        };
    }

    rsx! {
        document::Title { "humanophone" }
        document::Meta { name: "viewport", content: "width=device-width, initial-scale=1" }
        document::Style { {STYLE} }
        main {
            match (ctx.role)() {
                None => rsx! { Landing {} },
                Some(Role::Conductor) => rsx! { Conductor {} },
                Some(Role::Singer(part)) => rsx! { Singer { part } },
            }
            if !connected {
                p { class: "offline", "connecting…" }
            }
        }
    }
}

#[component]
fn Landing() -> Element {
    let mut ctx = use_context::<Ctx>();
    let mut join = move |r: Role| {
        if let Role::Singer(_) = r {
            // Runs inside the click, so the browser lets audio start.
            document::eval("hp.unlock()");
        }
        ctx.taken.set(false);
        ctx.role.set(Some(r));
        ctx.out.send(ClientMsg::SetRole(Some(r)));
    };

    rsx! {
        h1 { "humanophone" }
        p { class: "hint", "Pick your voice. Headphones recommended." }
        div { class: "parts",
            for part in Part::ALL {
                button { class: "part", onclick: move |_| join(Role::Singer(part)),
                    span { class: "big", "{part.name()}" }
                    span { class: "range", "{range_label(part)}" }
                }
            }
        }
        button { class: "conduct", onclick: move |_| join(Role::Conductor), "Conduct" }
    }
}

fn range_label(part: Part) -> String {
    let (lo, hi) = part.range();
    format!("{}–{}", note_name(lo), note_name(hi))
}

#[component]
fn Singer(part: Part) -> Element {
    let ctx = use_context::<Ctx>();
    let mut muted = use_signal(|| false);

    // However this view goes away, the tone stops with it.
    use_drop(move || {
        let _ = ctx.audio.send(("note", None::<Pitch>));
        let _ = ctx.audio.send(("mute", false));
    });

    let note = (ctx.note)();
    rsx! {
        div { class: "singer",
            p { class: "who", "{part.name()}" }
            div { class: if note.is_some() { "note on" } else { "note" },
                {note.map_or("—".to_string(), note_name)}
            }
            div { class: "row",
                button {
                    onclick: move |_| {
                        muted.toggle();
                        let _ = ctx.audio.send(("mute", muted()));
                    },
                    if muted() { "Unmute tone" } else { "Mute tone" }
                }
                button { onclick: move |_| ctx.leave(), "Change voice" }
            }
        }
    }
}

/// Messages from the Web MIDI bridge script.
#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum MidiEvent {
    Midi { data: Vec<u8> },
    Inputs { names: Vec<String> },
    Error { message: String },
}

#[component]
fn Conductor() -> Element {
    let ctx = use_context::<Ctx>();
    let mut inputs = use_signal(Vec::<String>::new);
    let mut midi_error = use_signal(|| None::<String>);
    let mut sustain = use_signal(|| false);
    let mut down = use_signal(BTreeSet::<Pitch>::new);
    // Keys let go while the pedal is down: still sounding.
    let mut sustained = use_signal(BTreeSet::<Pitch>::new);

    let mut send = move |msg: ClientMsg| {
        match msg {
            ClientMsg::NoteOn(p) => {
                down.write().insert(p);
                sustained.write().remove(&p);
            }
            ClientMsg::NoteOff(p) => {
                if down.write().remove(&p) && *sustain.peek() {
                    sustained.write().insert(p);
                }
            }
            ClientMsg::Sustain(on) if on == *sustain.peek() => return,
            ClientMsg::Sustain(on) => {
                sustain.set(on);
                if !on {
                    sustained.write().clear();
                }
            }
            ClientMsg::SetRole(_) | ClientMsg::Hello { .. } | ClientMsg::Pong => {}
        }
        ctx.out.send(msg);
    };

    // After a reconnect the server has released everything: re-send what is
    // held, the notes the pedal holds included.
    use_effect(move || {
        (ctx.reconnects)();
        if *sustain.peek() {
            ctx.out.send(ClientMsg::Sustain(true));
        }
        for &p in sustained.peek().iter() {
            ctx.out.send(ClientMsg::NoteOn(p));
            ctx.out.send(ClientMsg::NoteOff(p));
        }
        for &p in down.peek().iter() {
            ctx.out.send(ClientMsg::NoteOn(p));
        }
    });

    // Web MIDI → protocol messages.
    use_future(move || async move {
        let mut bridge = document::eval(MIDI_JS);
        while let Ok(ev) = bridge.recv::<MidiEvent>().await {
            match ev {
                MidiEvent::Inputs { names } => inputs.set(names),
                MidiEvent::Error { message } => midi_error.set(Some(message)),
                MidiEvent::Midi { data } => {
                    if let Some(msg) = midi_to_msg(&data) {
                        send(msg);
                    }
                }
            }
        }
    });

    if (ctx.taken)() {
        return rsx! {
            p { "Someone else is already conducting." }
            button { onclick: move |_| ctx.leave(), "Back" }
        };
    }

    let counts = (ctx.counts)();
    let inputs = inputs.read();
    rsx! {
        div { class: "conductor",
            div { class: "row",
                for (part, n) in Part::ALL.iter().zip(counts) {
                    span { class: "count", "{part.name()}: {n}" }
                }
            }
            p { class: "hint",
                if let Some(e) = midi_error() {
                    "MIDI unavailable ({e}). Use the keys below."
                } else if inputs.is_empty() {
                    "No MIDI keyboard found yet. Plug one in, or use the keys below."
                } else {
                    "MIDI: {inputs.join(\", \")}"
                }
            }
            div { class: "chord", {(ctx.chord)().unwrap_or_default()} }
            Keyboard {
                down,
                on_note: move |(p, on)| send(if on { ClientMsg::NoteOn(p) } else { ClientMsg::NoteOff(p) }),
            }
            div { class: "row",
                button {
                    class: if sustain() { "active" } else { "" },
                    onclick: move |_| send(ClientMsg::Sustain(!sustain())),
                    "Sustain"
                }
                button { onclick: move |_| ctx.leave(), "Stop conducting" }
            }
        }
    }
}

/// On-screen keyboard, C3–C5, for testing without MIDI hardware.
#[component]
fn Keyboard(down: ReadSignal<BTreeSet<Pitch>>, on_note: EventHandler<(Pitch, bool)>) -> Element {
    let is_black = |p: Pitch| matches!(p % 12, 1 | 3 | 6 | 8 | 10);
    let down = down.read();
    rsx! {
        div { class: "keys",
            for p in 48u8..=72 {
                {let held = down.contains(&p); rsx! {
                div {
                    key: "{p}",
                    class: format!("key {} {}", if is_black(p) { "black" } else { "white" }, if held { "down" } else { "" }),
                    onpointerdown: move |_| on_note.call((p, true)),
                    onpointerup: move |_| on_note.call((p, false)),
                    // Only a drag off the key releases it: merely hovering over a
                    // key held on the MIDI keyboard must not.
                    onpointerleave: move |e: PointerEvent| if held && !e.held_buttons().is_empty() { on_note.call((p, false)) },
                    onpointercancel: move |_| if held { on_note.call((p, false)) },
                    if p % 12 == 0 { span { "{note_name(p)}" } }
                }
                }}
            }
        }
    }
}

/// Forwards only note on/off and sustain-pedal changes (not clock, active
/// sensing, aftertouch, or every intermediate pedal position).
const MIDI_JS: &str = r#"
if (!navigator.requestMIDIAccess) {
  dioxus.send({ kind: "error", message: "this browser has no Web MIDI" });
} else {
  try {
    const access = await navigator.requestMIDIAccess();
    let pedal = false;
    const forward = (e) => {
      const [s, n = 0, v = 0] = e.data;
      const t = s & 0xF0;
      if (t === 0x80 || t === 0x90) {
        dioxus.send({ kind: "midi", data: [s, n, v] });
      } else if (t === 0xB0 && n === 64 && (v >= 64) !== pedal) {
        pedal = v >= 64;
        dioxus.send({ kind: "midi", data: [s, n, v] });
      }
    };
    const report = () => {
      const names = [];
      access.inputs.forEach((i) => { i.onmidimessage = forward; names.push(i.name); });
      dioxus.send({ kind: "inputs", names });
    };
    access.onstatechange = report;
    report();
  } catch (e) {
    dioxus.send({ kind: "error", message: String(e) });
  }
}
await new Promise(() => {});
"#;

/// Sine tone + screen wake lock. Defines `hp.unlock()` (call inside a click),
/// then serves `["note", midi | null]` / `["mute", bool]` sent from Rust.
const AUDIO_JS: &str = r#"
window.hp = window.hp || (() => {
  let ctx, osc, gain, muted = false, current = null, lock = null;
  const ensure = () => {
    if (!ctx) {
      ctx = new (window.AudioContext || window.webkitAudioContext)();
      gain = ctx.createGain();
      gain.gain.value = 0;
      gain.connect(ctx.destination);
      osc = ctx.createOscillator();
      osc.type = "sine";
      osc.connect(gain);
      osc.start();
    }
    if (ctx.state !== "running") ctx.resume();
  };
  const wake = async () => {
    try { if (navigator.wakeLock && !lock) { lock = await navigator.wakeLock.request("screen"); lock.onrelease = () => lock = null; } } catch (_) {}
  };
  document.addEventListener("visibilitychange", () => { if (document.visibilityState === "visible" && ctx) wake(); });
  const apply = () => {
    if (!ctx) return;
    const t = ctx.currentTime;
    const on = current !== null && !muted;
    if (current !== null) {
      const f = 440 * Math.pow(2, (current - 69) / 12);
      osc.frequency.cancelScheduledValues(t);
      if (gain.gain.value < 0.01) osc.frequency.setValueAtTime(f, t);
      else osc.frequency.setTargetAtTime(f, t, 0.008);
    }
    gain.gain.cancelScheduledValues(t);
    gain.gain.setTargetAtTime(on ? 0.25 : 0, t, 0.015);
  };
  return {
    unlock() { ensure(); wake(); },
    note(m) { current = m; apply(); },
    mute(b) { muted = b; apply(); },
  };
})();
while (true) {
  const [cmd, value] = await dioxus.recv();
  if (cmd === "note") hp.note(value);
  else if (cmd === "mute") hp.mute(value);
}
"#;

const STYLE: &str = r#"
* { box-sizing: border-box; }
body { margin: 0; background: #111418; color: #e8e6e3; font-family: system-ui, sans-serif; }
main { max-width: 44rem; margin: 0 auto; padding: 1.5rem; min-height: 100vh; display: flex; flex-direction: column; gap: 1rem; }
h1 { margin: 0; font-weight: 600; letter-spacing: .02em; }
button { font: inherit; color: inherit; background: #22272e; border: 1px solid #3a414a; border-radius: .6rem; padding: .7rem 1rem; cursor: pointer; }
button:active, button.active { background: #3d5a80; border-color: #5b7fb0; }
.hint { color: #9aa3ad; margin: 0; }
.parts { display: grid; grid-template-columns: 1fr 1fr; gap: .75rem; }
.part { display: flex; flex-direction: column; align-items: flex-start; padding: 1.2rem; }
.part .big { font-size: 1.4rem; }
.part .range { color: #9aa3ad; font-size: .9rem; }
.conduct { margin-top: 1rem; }
.singer { display: flex; flex-direction: column; align-items: center; gap: 1.5rem; flex: 1; justify-content: center; }
.who { color: #9aa3ad; text-transform: uppercase; letter-spacing: .15em; margin: 0; }
.note { font-size: min(40vw, 14rem); font-weight: 700; line-height: 1; color: #4a525c; transition: color .08s; }
.note.on { color: #f2f0ed; }
.row { display: flex; gap: .75rem; flex-wrap: wrap; }
.chord { font-size: 3rem; font-weight: 700; min-height: 3.6rem; }
.count { background: #22272e; padding: .4rem .7rem; border-radius: .4rem; }
.keys { display: flex; height: 10rem; user-select: none; touch-action: none; }
.key { position: relative; border: 1px solid #000; border-radius: 0 0 .3rem .3rem; display: flex; align-items: flex-end; justify-content: center; font-size: .7rem; padding-bottom: .3rem; }
.key.white { flex: 1; background: #e8e6e3; color: #555; }
.key.black { width: 0; flex: 0 0 auto; z-index: 1; }
.key.black::before { content: ""; position: absolute; left: -.9rem; top: 0; width: 1.8rem; height: 62%; background: #222; border-radius: 0 0 .25rem .25rem; }
.key.black.down::before { background: #5b7fb0; }
.key.white.down { background: #8fb0d8; }
.offline { position: fixed; bottom: 1rem; left: 50%; transform: translateX(-50%); background: #5a3d3d; padding: .4rem .8rem; border-radius: .4rem; margin: 0; }
"#;
