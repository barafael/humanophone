//! One websocket connection: a handshake, then a reader and a writer.
//!
//! ```text
//! socket ─▶ Reader ─▶ Registry ─▶ Choir ─▶ Writer ─▶ socket
//!                        └────────────────────▲
//! ```
//!
//! Shutdown is natural: the reader ends when the socket does (or goes quiet
//! for [`TIMEOUT_MS`]) and reports `Disconnect`; the registry and choir then
//! drop this connection's outbox, which ends the writer.

use super::registry::RegistryMsg;
use super::{ConnId, Outbox};
use futures::{Sink, SinkExt, Stream, StreamExt};
use morivar::{ClientMsg, HEARTBEAT_MS, PROTOCOL_VERSION, ServerMsg, TIMEOUT_MS};
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::sync::mpsc;
use tokio::time::{Duration, MissedTickBehavior, interval, timeout};

fn next_id() -> ConnId {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Runs a connection to completion. `socket` is any typed duplex
/// (the Dioxus websocket in production, channels in tests).
pub async fn serve<S, E>(socket: S, registry: mpsc::Sender<RegistryMsg>)
where
    S: Stream<Item = Result<ClientMsg, E>> + Sink<ServerMsg> + Unpin,
{
    let (mut sink, mut stream) = socket.split();

    let Some(session) = handshake(&mut stream).await else {
        let incompatible = ServerMsg::Incompatible {
            server_version: PROTOCOL_VERSION,
        };
        let _ = sink.send(incompatible).await;
        let _ = sink.close().await;
        return;
    };

    let id = next_id();
    let (outbox, inbox): (Outbox, _) = mpsc::unbounded_channel();
    if registry
        .send(RegistryMsg::Connect {
            id,
            session,
            outbox,
        })
        .await
        .is_err()
    {
        return;
    }
    tokio::join!(
        Reader { id, received: 0 }.event_loop(stream, registry),
        Writer::default().event_loop(inbox, sink),
    );
}

/// The first message must be a `Hello` of our protocol version.
async fn handshake<S, E>(stream: &mut S) -> Option<u64>
where
    S: Stream<Item = Result<ClientMsg, E>> + Unpin,
{
    match timeout(Duration::from_millis(TIMEOUT_MS), stream.next()).await {
        Ok(Some(Ok(ClientMsg::Hello { version, session }))) if version == PROTOCOL_VERSION => {
            Some(session)
        }
        _ => None,
    }
}

#[derive(Debug)]
pub struct Reader {
    id: ConnId,
    pub received: usize,
}

impl Reader {
    /// Forwards client messages to the registry until the socket ends, errs,
    /// or is silent longer than the client's pongs would allow.
    pub async fn event_loop<S, E>(
        mut self,
        mut stream: S,
        registry: mpsc::Sender<RegistryMsg>,
    ) -> Self
    where
        S: Stream<Item = Result<ClientMsg, E>> + Unpin,
    {
        while let Ok(Some(Ok(msg))) =
            timeout(Duration::from_millis(TIMEOUT_MS), stream.next()).await
        {
            self.received += 1;
            if msg == ClientMsg::Pong {
                continue;
            }
            if registry
                .send(RegistryMsg::Msg { id: self.id, msg })
                .await
                .is_err()
            {
                return self;
            }
        }
        let _ = registry.send(RegistryMsg::Disconnect { id: self.id }).await;
        self
    }
}

#[derive(Debug, Default)]
pub struct Writer {
    pub sent: usize,
}

impl Writer {
    /// Sends everything from the outbox, plus a ping every [`HEARTBEAT_MS`].
    /// Closes the socket once every outbox sender is gone.
    pub async fn event_loop<K>(
        mut self,
        mut inbox: mpsc::UnboundedReceiver<ServerMsg>,
        mut sink: K,
    ) -> Self
    where
        K: Sink<ServerMsg> + Unpin,
    {
        let mut heartbeat = interval(Duration::from_millis(HEARTBEAT_MS));
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // The first tick is immediate: take it, so the first ping comes a heartbeat in.
        heartbeat.tick().await;
        loop {
            let msg = tokio::select! {
                msg = inbox.recv() => match msg {
                    Some(msg) => msg,
                    None => break,
                },
                _ = heartbeat.tick() => ServerMsg::Ping,
            };
            if sink.send(msg).await.is_err() {
                break;
            }
            self.sent += 1;
        }
        let _ = sink.close().await;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::channel::mpsc as fmpsc;
    use std::convert::Infallible;

    #[tokio::test(start_paused = true)]
    async fn wrong_version_is_told_and_dropped() {
        let (registry, mut registry_rx) = mpsc::channel(8);
        let (client_tx, client_rx) = fmpsc::unbounded::<Result<ClientMsg, Infallible>>();
        let (server_tx, mut server_rx) = fmpsc::unbounded::<ServerMsg>();
        client_tx
            .unbounded_send(Ok(ClientMsg::Hello {
                version: PROTOCOL_VERSION + 1,
                session: 1,
            }))
            .unwrap();
        let socket = Duplex {
            stream: client_rx,
            sink: server_tx,
        };
        serve(socket, registry).await;

        assert_eq!(
            server_rx.next().await,
            Some(ServerMsg::Incompatible {
                server_version: PROTOCOL_VERSION
            })
        );
        assert!(registry_rx.try_recv().is_err(), "never registered");
    }

    #[tokio::test(start_paused = true)]
    async fn silent_client_is_disconnected() {
        let (registry, mut registry_rx) = mpsc::channel(8);
        let (_client_tx, client_rx) = fmpsc::unbounded::<Result<ClientMsg, Infallible>>();
        // Never sends anything: the paused clock jumps to the timeout.
        let reader = Reader { id: 5, received: 0 }
            .event_loop(client_rx, registry)
            .await;
        assert_eq!(reader.received, 0);
        assert!(matches!(
            registry_rx.recv().await,
            Some(RegistryMsg::Disconnect { id: 5 })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn pongs_keep_alive_but_are_not_forwarded() {
        let (registry, mut registry_rx) = mpsc::channel(8);
        let (client_tx, client_rx) = fmpsc::unbounded::<Result<ClientMsg, Infallible>>();
        client_tx.unbounded_send(Ok(ClientMsg::Pong)).unwrap();
        client_tx.unbounded_send(Ok(ClientMsg::NoteOn(60))).unwrap();
        drop(client_tx);
        let reader = Reader { id: 1, received: 0 }
            .event_loop(client_rx, registry)
            .await;
        assert_eq!(reader.received, 2);
        assert!(matches!(
            registry_rx.recv().await,
            Some(RegistryMsg::Msg {
                msg: ClientMsg::NoteOn(60),
                ..
            })
        ));
        assert!(matches!(
            registry_rx.recv().await,
            Some(RegistryMsg::Disconnect { .. })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn writer_pings_and_closes_when_outbox_is_gone() {
        let (outbox, inbox) = mpsc::unbounded_channel();
        let (sink, mut sent) = fmpsc::unbounded::<ServerMsg>();
        outbox.send(ServerMsg::Note(Some(60))).unwrap();
        drop(outbox);
        let writer = Writer::default().event_loop(inbox, sink).await;
        // The first heartbeat tick is immediate, then the note, then closed.
        let mut got = Vec::new();
        while let Some(m) = sent.next().await {
            got.push(m);
        }
        assert_eq!(writer.sent, got.len());
        assert!(got.contains(&ServerMsg::Note(Some(60))));
    }

    /// A socket made of two channels.
    struct Duplex<S, K> {
        stream: S,
        sink: K,
    }

    impl<S: Stream + Unpin, K: Unpin> Stream for Duplex<S, K> {
        type Item = S::Item;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            self.stream.poll_next_unpin(cx)
        }
    }

    impl<S: Unpin, K: Sink<ServerMsg> + Unpin> Sink<ServerMsg> for Duplex<S, K> {
        type Error = K::Error;
        fn poll_ready(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            self.sink.poll_ready_unpin(cx)
        }
        fn start_send(
            mut self: std::pin::Pin<&mut Self>,
            item: ServerMsg,
        ) -> Result<(), Self::Error> {
            self.sink.start_send_unpin(item)
        }
        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            self.sink.poll_flush_unpin(cx)
        }
        fn poll_close(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            self.sink.poll_close_unpin(cx)
        }
    }
}
