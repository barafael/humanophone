# testbox

Checks humanophone end to end: the server as it ships (dx's release bundle), scripted clients and
the real `jobbard`, in a network namespace of their own. The namespace has only a loopback, so
nothing in it reaches anything outside. Every client connects from an address of its own
(127.0.N.M), which `tc netem` can slow down, make lossy or cut. Every packet is written down and
decoded, down to the protocol messages.

```sh
cargo testbox list                     # the scenarios
cargo testbox run                      # all of them: builds, then plays the box
cargo testbox run lossy crowd          # some
cargo testbox run --no-build choir     # with the binaries as they are
cargo testbox decode target/testbox-record/latest/lossy   # decode a capture again
```

`cargo testbox` is a Cargo alias (`.cargo/config.toml`) of this crate. A run builds
`dx build --release --platform web` (the server, with its page and wasm in `public/`) and
`jobbard`, then runs itself again under `unshare --user --map-root-user --net`. Inside, it is root
of the namespace and nothing more: it may bring `lo` up, put netem on it and open a packet socket,
but it has no podman, no images and no privileges on the host.

## What the host needs

- Linux with unprivileged user namespaces (`unshare -rn true` works), `ip` and `tc` (iproute2),
  and the `sch_netem` module.
- `dx` (the Dioxus CLI) and the `wasm32-unknown-unknown` target, as for the app itself.

## How a scenario runs

```mermaid
flowchart LR
    subgraph ns["network namespace: lo only"]
        server["humanophone server<br/>127.0.0.1:8080"]
        c["conductor probe<br/>127.0.1.1"]
        s["singer probes<br/>127.0.2.x"]
        j["jobbard<br/>127.0.0.1"]
        cap["packet socket on lo"]
    end
    c -- "netem band" --> server
    s -- "netem band each" --> server
    j --> server
    cap -. "every arrival" .-> rec[("record/&lt;scenario&gt;/")]
```

Each scenario gets a fresh server, a fresh netem tree and a capture of its own. Its checks print
`check <what>: passed` or `FAILED: <why>` as they go. A failed check is recorded and the scenario
goes on; an error (a client that can't connect, a step that times out) ends it as a failed check.

A probe (`src/probe.rs`) is a plain websocket client: it says hello, takes a role, answers pings
(unless told not to), and logs every message with its arrival time. Scenarios wait on typed
expectations (`Want::Sounding`, `Want::CountsOf([1, 1, 1, 1])`, …).

The netem tree (`src/net.rs`) is a `prio` qdisc on `lo` with a band per impaired address, matched
by source and destination, so both directions of that client's traffic pass its netem. Cutting a
client (`loss 100%`) is the phone in the lift: nothing gets through, and nothing says so.

## The record

`target/testbox-record/<when>/` (`latest` points at the newest run):

- `summary.md`: every scenario, its checks, packets and bytes.
- `<scenario>/summary.md`: its checks, what it saw, the clients and their links, and the wire's
  analysis: per connection, packets (and how many carried no data), IP bytes and messages;
  per message kind, count and frame size; and from the conductor's key reaching the server to
  each singer's Note arriving.
- `<scenario>/transcript.txt`: every message on every connection, in order, decoded.
- `<scenario>/events.jsonl`: the same, one JSON object an event.
- `<scenario>/capture.pcap`: the packets, for Wireshark (nanosecond pcap, Ethernet).
- `<scenario>/server.log`, and `jobbard.log` where it ran.

The capture keeps each packet as it *arrives*: after netem, so with a slow link's delay. The
decoder (`src/wire.rs`) puts each TCP stream back together byte by byte. Each byte is readable
from its first arrival, or once every byte before it has arrived, so a retransmit holds back what
follows, as it does for the receiver.

The key-to-singer figure attributes each singer's Note to the conductor's last key before it, and
leaves out each connection's first Note (its state on joining). An update with no key behind it
(a singer counted out, a singer joining) is still put down to the last key: the outliers in
`singer-outage` and `roles` are those.

## Adding a scenario

A variant in `scenarios::Scenario`, its `about` and its `run` arm, and an
`async fn(cx: &mut Ctx) -> Result<()>` in the module it fits. `Ctx::join` connects a probe at an
address and names it in the record; `cx.net` impairs it; `cx.check` records a check; `cx.note`
records what was seen.

Runs, findings and what was done about them: [docs/testbox-runs.md](../docs/testbox-runs.md).
