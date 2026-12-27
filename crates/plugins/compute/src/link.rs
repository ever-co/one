//! The node link, One's side (spec 025 / H04 decisions 9–12a).
//!
//! - `GET /v1/compute/link`: the WebSocket a node agent keeps open (bearer = the server token,
//!   subprotocol `ever-node.v1`).
//! - `POST` / `GET /v1/compute/agent/frames`: the same frames over plain HTTPS, the fallback for
//!   hosts whose proxy blocks the `WebSocket` upgrade (decision 10).
//! - [`Hub`]: the links this process holds. [`Dispatcher`] fills the `NodeCommands` slot: a
//!   command goes down the link of its server and its result comes back to the caller.
//!
//! Both transports feed one session logic ([`serve`], [`Hub::up`]): `hello` → the one-live-agent
//! rule and the facts ([`LinkStore`]) → `welcome` → frames. Each side sends a frame at least
//! every 5 s; a link that says nothing for 15 s is closed and its node is offline at once
//! (A-H04-16). The queue of frames to a node is bounded: when it is full a command is refused
//! as `busy`, never queued without limit.
//!
//! Routing a command to **another replica** that holds the link (`p_compute.links` and
//! `LISTEN/NOTIFY`, decision 12a) is not built: a command for a node whose link is on another
//! process answers `Unreachable`, which callers already wait on.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::{Json, Router};
use ever_one_http_api::{ApiError, ApiResult};
use ever_one_node_proto::command::{Command, CommandResult, ErrorCode, Outcome};
use ever_one_node_proto::frame::{Bye, Hello, MODE_LONG_POLL, MODE_WS, Ping, Welcome};
use ever_one_node_proto::{
    Answer, CommandError, CommandRequest, Direction, Frame, LinkInfo, MAX_FRAME_BYTES,
    NodeDispatcher, NodeSinks, PING_EVERY_MS, SILENT_AFTER_MS, SUBPROTOCOL, SUPPORTED,
};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt as _, StreamExt as _};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::Deps;

/// Frames waiting to go down one link at most.
const DOWN_CAPACITY: usize = 64;
/// Commands waiting for their result on one link at most.
const PENDING_CAPACITY: usize = 256;
/// Frames in one fallback request at most.
const MAX_BATCH: usize = 64;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// How a link behaves over time. The defaults are the spec's; tests shorten nothing (they
/// pause the clock) but may.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    /// Send a frame at least this often.
    pub(crate) ping_every: Duration,
    /// A link that says nothing for this long is closed.
    pub(crate) silent_after: Duration,
    /// How long One waits for `hello`.
    pub(crate) hello_within: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            ping_every: Duration::from_millis(PING_EVERY_MS),
            silent_after: Duration::from_millis(SILENT_AFTER_MS),
            hello_within: Duration::from_secs(10),
        }
    }
}

/// What the link needs from storage: the one-live-agent rule, the facts, the link's state.
#[async_trait]
pub(crate) trait LinkStore: Send + Sync {
    /// The agent of `server` said `hello` over `mode`. Refuses a second live agent process
    /// (decision 11); otherwise records the boot id, the facts and the link.
    /// Answers how the agent is known (`certificate` or `token`).
    async fn admit(&self, server: &str, hello: &Hello, mode: &str) -> Result<&'static str, Bye>;
    /// The link is up and was heard from (called at most every 15 s). Answers the goodbye to close
    /// the link with when it must close: the node was revoked meanwhile (decision 8a), or the
    /// server's token is no longer the one the link was opened with (a rotate). A replica that did
    /// not take the change closes its link within 15 s.
    async fn seen(&self, server: &str) -> Option<Bye>;
    /// The link is gone. `clean`: the agent said goodbye, so its process has ended.
    /// `reason` says why for the link's history (`bye: shutdown`, `silent`, `lost`, `revoked`).
    async fn closed(&self, server: &str, boot: &str, clean: bool, reason: &str);
    /// The link is up in this process (other replicas route its commands here).
    async fn linked(&self, server: &str, boot: &str, info: &LinkInfo) {
        let _ = (server, boot, info);
    }
    /// A `hello` was refused (written to the link's history).
    async fn refused(&self, server: &str, bye: &Bye) {
        let _ = (server, bye);
    }
}

/// One link this process holds.
pub(crate) struct Live {
    server: String,
    boot: String,
    info: Mutex<LinkInfo>,
    down_tx: mpsc::Sender<Frame>,
    down_rx: tokio::sync::Mutex<mpsc::Receiver<Frame>>,
    pending: Mutex<HashMap<String, oneshot::Sender<CommandResult>>>,
    /// Fired when the link is closed (replaced, silent, said goodbye).
    closed: CancellationToken,
    /// What to tell the agent when the link is closed from this side.
    farewell: Mutex<Option<Bye>>,
    /// The code this side closed the link with, for its history.
    ended_by: Mutex<Option<String>>,
    /// When the agent was last heard from (the fallback's liveness).
    heard: Mutex<Instant>,
    /// Its asks being answered now (at most [`ASKS_AT_ONCE`]).
    asking: std::sync::atomic::AtomicUsize,
}

/// The asks one link may have answered at once: more are refused as busy.
const ASKS_AT_ONCE: usize = 8;

impl Live {
    fn info(&self) -> LinkInfo {
        self.info
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn is(&self, mode: &str) -> bool {
        self.info
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .mode
            == mode
    }

    fn touch(&self) {
        *self.heard.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    fn heard(&self) -> Instant {
        *self.heard.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pending(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, oneshot::Sender<CommandResult>>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Closes the link from this side, telling the agent why.
    fn close(&self, bye: Option<Bye>) {
        if let Some(bye) = &bye {
            *self.ended_by.lock().unwrap_or_else(PoisonError::into_inner) = Some(bye.code.clone());
        }
        if let Some(bye) = bye {
            *self.farewell.lock().unwrap_or_else(PoisonError::into_inner) = Some(bye);
        }
        self.closed.cancel();
        // Whoever waits for a result learns the node is unreachable (their sender is dropped).
        self.pending().clear();
    }

    /// Why this side closed the link, when it did.
    fn ended_by(&self) -> Option<String> {
        self.ended_by
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn take_farewell(&self) -> Option<Bye> {
        self.farewell
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// What to do after an up frame.
#[derive(Debug, PartialEq, Eq)]
enum Flow {
    /// Keep going.
    Continue,
    /// The agent said goodbye, with this code (`shutdown`: its process ended).
    Bye(String),
    /// The agent broke the protocol.
    Violation,
}

/// Signs a command for a node (the `compute` plugin's command key, decision 14).
#[async_trait]
pub(crate) trait CommandSigner: Send + Sync {
    /// The signature (base64) over the command's message, or `None` when no key is available.
    async fn sign(&self, server: &str, command: &Command) -> Option<String>;
}

/// The links this process holds.
pub(crate) struct Hub {
    links: Mutex<HashMap<String, Arc<Live>>>,
    sinks: NodeSinks,
    /// This process, as `welcome.replica` names it.
    replica: String,
    pub(crate) timing: Timing,
    /// Signs every command sent (decision 14), once the plugin has started.
    signer: std::sync::OnceLock<Arc<dyn CommandSigner>>,
    /// Routes commands for links other replicas hold, once the plugin has started.
    relay: std::sync::OnceLock<Arc<crate::relay::Relay>>,
    /// What One answers when a node asks, once the plugin has started.
    asks: std::sync::OnceLock<ever_one_node_proto::NodeAsks>,
}

impl Hub {
    pub(crate) fn new(sinks: NodeSinks) -> Arc<Self> {
        Self::with_timing(sinks, Timing::default())
    }

    pub(crate) fn with_timing(sinks: NodeSinks, timing: Timing) -> Arc<Self> {
        Arc::new(Self {
            links: Mutex::new(HashMap::new()),
            sinks,
            replica: format!("rpl_{}", ulid::Ulid::new().to_string().to_lowercase()),
            timing,
            signer: std::sync::OnceLock::new(),
            relay: std::sync::OnceLock::new(),
            asks: std::sync::OnceLock::new(),
        })
    }

    fn links(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Live>>> {
        self.links.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a sink for what nodes push.
    pub(crate) fn add_sink(&self, sink: Arc<dyn ever_one_node_proto::NodeSink>) {
        self.sinks.add(sink);
    }

    /// This process's replica id.
    pub(crate) fn replica(&self) -> &str {
        &self.replica
    }

    /// Routes commands for links other replicas hold through `relay` from now on.
    /// Answers nodes' asks from `asks`.
    pub(crate) fn set_asks(&self, asks: ever_one_node_proto::NodeAsks) {
        let _ = self.asks.set(asks);
    }

    fn asks(&self) -> ever_one_node_proto::NodeAsks {
        self.asks.get().cloned().unwrap_or_default()
    }

    pub(crate) fn set_relay(&self, relay: Arc<crate::relay::Relay>) {
        let _ = self.relay.set(relay);
    }

    /// The relay, once the plugin has started.
    pub(crate) fn relay(&self) -> Option<&Arc<crate::relay::Relay>> {
        self.relay.get()
    }

    /// Signs every command from now on.
    pub(crate) fn set_signer(&self, signer: Arc<dyn CommandSigner>) {
        let _ = self.signer.set(signer);
    }

    /// Closes `server`'s link, telling the agent it was revoked.
    pub(crate) fn revoke(&self, server: &str) {
        self.close_with(server, Bye::new(Bye::REVOKED, "this node was revoked"));
    }

    /// The server's token was replaced (`compute.servers.token.rotate`, or its REST route): the
    /// link this process holds, opened with the old token, closes now. A link another replica holds
    /// closes at that replica's next look at the server, within 15 seconds ([`LinkStore::seen`]).
    pub(crate) fn token_replaced(&self, server: &str) {
        self.close_with(server, token_replaced());
    }

    /// Closes `server`'s link, when this process holds one, saying `bye`.
    fn close_with(&self, server: &str, bye: Bye) {
        if let Some(live) = self.get(server) {
            live.close(Some(bye));
        }
    }

    /// The link of `server`, when this process holds one.
    pub(crate) fn get(&self, server: &str) -> Option<Arc<Live>> {
        self.links()
            .get(server)
            .filter(|l| !l.closed.is_cancelled())
            .cloned()
    }

    /// Registers a link after its `hello` was admitted. A previous link of the same server is
    /// closed: the agent process that holds the boot id reconnected (or moved transport).
    fn open(
        &self,
        server: &str,
        hello: &Hello,
        mode: &str,
        protocol: u16,
        identity: &str,
    ) -> Arc<Live> {
        let (down_tx, down_rx) = mpsc::channel(DOWN_CAPACITY);
        let live = Arc::new(Live {
            server: server.to_owned(),
            boot: hello.boot.clone(),
            info: Mutex::new(LinkInfo {
                mode: mode.to_owned(),
                role: hello.role.clone(),
                agent_version: hello.agent_version.clone(),
                protocol,
                commands: hello.commands.clone(),
                capabilities: hello.capabilities.clone(),
                connected_at_ms: now_ms(),
                dropped_logs: hello.dropped.logs,
                dropped_metrics: hello.dropped.metrics,
                identity: identity.to_owned(),
            }),
            down_tx,
            down_rx: tokio::sync::Mutex::new(down_rx),
            pending: Mutex::new(HashMap::new()),
            closed: CancellationToken::new(),
            farewell: Mutex::new(None),
            ended_by: Mutex::new(None),
            heard: Mutex::new(Instant::now()),
            asking: std::sync::atomic::AtomicUsize::new(0),
        });
        // Over the fallback `welcome` is the first frame the agent's poll takes: it is queued
        // before the link is visible, so no command another task sends can come first.
        if mode == MODE_LONG_POLL {
            let _ = live.down_tx.try_send(self.welcome(&live));
        }
        let previous = self.links().insert(server.to_owned(), live.clone());
        if let Some(previous) = previous {
            previous.close(Some(Bye::new(
                Bye::REPLACED,
                "this server's agent opened a new link",
            )));
        }
        live
    }

    /// Forgets a link. `true` when it was still the server's current one.
    fn forget(&self, live: &Arc<Live>) -> bool {
        live.close(None);
        let mut links = self.links();
        let current = links
            .get(&live.server)
            .is_some_and(|l| Arc::ptr_eq(l, live));
        if current {
            links.remove(&live.server);
        }
        current
    }

    fn welcome(&self, live: &Live) -> Frame {
        Frame::Welcome(Welcome {
            protocol: live.info().protocol,
            server: live.server.clone(),
            replica: Some(self.replica.clone()),
            ping_every_ms: u64::try_from(self.timing.ping_every.as_millis())
                .unwrap_or(PING_EVERY_MS),
            silent_after_ms: u64::try_from(self.timing.silent_after.as_millis())
                .unwrap_or(SILENT_AFTER_MS),
            now_ms: now_ms(),
            identity: Some(live.info().identity),
            asks: self.asks().kinds(),
        })
    }

    /// Answers `ask` in the background and sends the reply down this link only: it is
    /// never relayed nor kept. An ask of a kind One does not answer, or beyond
    /// [`ASKS_AT_ONCE`] at once, is refused.
    fn ask(&self, live: &Arc<Live>, ask: ever_one_node_proto::Ask) {
        use std::sync::atomic::Ordering;
        let handler = self.asks().get(&ask.kind);
        let live = live.clone();
        if live.asking.fetch_add(1, Ordering::SeqCst) >= ASKS_AT_ONCE {
            live.asking.fetch_sub(1, Ordering::SeqCst);
            let _ = live
                .down_tx
                .try_send(Frame::Reply(ever_one_node_proto::Reply {
                    id: ask.id,
                    outcome: ever_one_node_proto::Outcome::error(
                        ever_one_node_proto::ErrorCode::BUSY,
                        "too many asks at once",
                    ),
                }));
            return;
        }
        tokio::spawn(async move {
            let outcome = match handler {
                Some(handler) => handler.answer(&live.server, &ask.payload).await,
                None => ever_one_node_proto::Outcome::error(
                    ever_one_node_proto::ErrorCode::UNSUPPORTED,
                    format!("One does not answer `{}`", ask.kind),
                ),
            };
            live.asking.fetch_sub(1, Ordering::SeqCst);
            let _ = live
                .down_tx
                .send(Frame::Reply(ever_one_node_proto::Reply {
                    id: ask.id,
                    outcome,
                }))
                .await;
        });
    }

    /// One frame from the agent, after `hello`.
    async fn up(&self, live: &Arc<Live>, store: &dyn LinkStore, frame: Frame) -> Flow {
        live.touch();
        if !frame.may_travel(Direction::Up) {
            return Flow::Violation;
        }
        match frame {
            Frame::Result(result) => {
                let waiter = live.pending().remove(&result.id);
                if let Some(waiter) = waiter {
                    // The caller may have stopped waiting; its result is then dropped here.
                    let _ = waiter.send(result);
                }
            }
            Frame::Event(event) => self.sinks.event(&live.server, &event),
            Frame::Ask(ask) => self.ask(live, ask),
            Frame::Logs(batch) => {
                if batch.dropped > 0 {
                    let mut info = live.info.lock().unwrap_or_else(PoisonError::into_inner);
                    info.dropped_logs = info.dropped_logs.saturating_add(batch.dropped);
                }
                self.sinks.logs(&live.server, &batch);
            }
            Frame::Metrics(batch) => {
                if batch.dropped > 0 {
                    let mut info = live.info.lock().unwrap_or_else(PoisonError::into_inner);
                    info.dropped_metrics = info.dropped_metrics.saturating_add(batch.dropped);
                }
                self.sinks.metrics(&live.server, &batch);
            }
            // The agent sends its facts again (a changed host): the same process only.
            Frame::Hello(hello) => {
                if hello.boot != live.boot {
                    return Flow::Violation;
                }
                let mode = live.info().mode;
                if store.admit(&live.server, &hello, &mode).await.is_err() {
                    return Flow::Violation;
                }
                let mut info = live.info.lock().unwrap_or_else(PoisonError::into_inner);
                info.commands.clone_from(&hello.commands);
                info.capabilities.clone_from(&hello.capabilities);
                info.agent_version.clone_from(&hello.agent_version);
            }
            Frame::Bye(bye) => return Flow::Bye(bye.code),
            // A ping is liveness; a frame type of a newer agent is ignored.
            _ => {}
        }
        Flow::Continue
    }
}

// ── the transport seam (a WebSocket in production, channels in tests) ───────────────────────

/// The half of a transport that sends to the agent.
#[async_trait]
pub(crate) trait DownTx: Send {
    async fn send(&mut self, frame: &Frame) -> Result<(), String>;
    async fn close(&mut self);
}

/// The half of a transport that receives from the agent.
#[async_trait]
pub(crate) trait UpRx: Send {
    /// The next frame; `None` when the agent closed.
    async fn recv(&mut self) -> Result<Option<Frame>, String>;
}

struct WsDown(SplitSink<WebSocket, Message>);
struct WsUp(SplitStream<WebSocket>);

#[async_trait]
impl DownTx for WsDown {
    async fn send(&mut self, frame: &Frame) -> Result<(), String> {
        let bytes = frame.encode().map_err(|e| e.to_string())?;
        self.0
            .send(Message::Binary(bytes.into()))
            .await
            .map_err(|e| e.to_string())
    }

    async fn close(&mut self) {
        let _ = self.0.close().await;
    }
}

#[async_trait]
impl UpRx for WsUp {
    async fn recv(&mut self) -> Result<Option<Frame>, String> {
        loop {
            return match self.0.next().await {
                None | Some(Ok(Message::Close(_))) => Ok(None),
                Some(Ok(Message::Binary(bytes))) => {
                    Frame::decode(&bytes).map(Some).map_err(|e| e.to_string())
                }
                Some(Ok(Message::Text(text))) => serde_json::from_str::<Value>(text.as_str())
                    .map_err(|e| e.to_string())
                    .and_then(|v| Frame::from_json(v).map_err(|e| e.to_string()))
                    .map(Some),
                Some(Ok(_)) => continue,
                Some(Err(e)) => Err(e.to_string()),
            };
        }
    }
}

/// The writer of a WebSocket link: what is queued for the agent, a `ping` when nothing was
/// sent for the liveness interval, the farewell when the link is closed from this side.
async fn write_loop<T: DownTx>(mut tx: T, live: Arc<Live>, timing: Timing) {
    let mut down = live.down_rx.lock().await;
    let mut pings = 0u64;
    loop {
        let frame = tokio::select! {
            biased;
            () = live.closed.cancelled() => break,
            frame = down.recv() => match frame {
                Some(frame) => frame,
                None => break,
            },
            () = tokio::time::sleep(timing.ping_every) => {
                pings += 1;
                Frame::Ping(Ping { seq: pings, at_ms: now_ms() })
            }
        };
        let sent = tokio::time::timeout(timing.silent_after, tx.send(&frame)).await;
        if !matches!(sent, Ok(Ok(()))) {
            // The agent stopped reading: the reader's silence check ends the link.
            tx.close().await;
            return;
        }
    }
    if let Some(bye) = live.take_farewell() {
        let _ = tokio::time::timeout(Duration::from_secs(2), tx.send(&Frame::Bye(bye))).await;
    }
    tx.close().await;
}

/// Ends a transport that gets no link, saying why.
async fn refuse<T: DownTx>(mut tx: T, bye: Bye) {
    let _ = tokio::time::timeout(Duration::from_secs(2), tx.send(&Frame::Bye(bye))).await;
    tx.close().await;
}

/// One link over an open transport, from `hello` to its end.
pub(crate) async fn serve<T, R>(
    hub: Arc<Hub>,
    store: Arc<dyn LinkStore>,
    server: String,
    mut tx: T,
    mut rx: R,
) where
    T: DownTx + 'static,
    R: UpRx,
{
    let timing = hub.timing;
    let Ok(Ok(Some(Frame::Hello(hello)))) =
        tokio::time::timeout(timing.hello_within, rx.recv()).await
    else {
        tx.close().await;
        return;
    };
    let hello = *hello;
    let Some(protocol) = ever_one_node_proto::negotiate::negotiate(&hello.protocols, SUPPORTED)
    else {
        let bye = Bye::new(Bye::VERSION, "no protocol version in common");
        store.refused(&server, &bye).await;
        return refuse(tx, bye).await;
    };
    let identity = match store.admit(&server, &hello, MODE_WS).await {
        Ok(identity) => identity,
        Err(bye) => {
            store.refused(&server, &bye).await;
            return refuse(tx, bye).await;
        }
    };
    let live = hub.open(&server, &hello, MODE_WS, protocol, identity);
    store.linked(&server, &live.boot, &live.info()).await;
    if tx.send(&hub.welcome(&live)).await.is_err() {
        if hub.forget(&live) {
            store.closed(&server, &live.boot, false, "lost").await;
        }
        return;
    }
    tracing::info!(%server, protocol, agent = %hello.agent_version, "compute: node link up");
    let mut writer = tokio::spawn(write_loop(tx, live.clone(), timing));
    let mut seen = Instant::now();
    let mut clean = false;
    let mut reason = String::from("lost");
    loop {
        let got = tokio::select! {
            biased;
            () = live.closed.cancelled() => {
                reason = live.ended_by().unwrap_or_else(|| "closed".to_owned());
                break;
            }
            // The socket closed under the writer: what the agent sent just before may still be
            // waiting to be read (a result, then its goodbye, which says whether its process
            // ended). Read it, for half a second at most.
            _ = &mut writer => {
                if let Some(code) = read_to_goodbye(&hub, &live, store.as_ref(), &mut rx).await {
                    clean = code == Bye::SHUTDOWN;
                    reason = format!("bye: {code}");
                }
                break;
            }
            got = tokio::time::timeout(timing.silent_after, rx.recv()) => got,
        };
        let frame = match got {
            Err(_) => {
                tracing::info!(%server, "compute: node link silent; closing");
                "silent".clone_into(&mut reason);
                break;
            }
            Ok(Err(_) | Ok(None)) => break,
            Ok(Ok(Some(frame))) => frame,
        };
        match hub.up(&live, store.as_ref(), frame).await {
            Flow::Continue => {}
            Flow::Bye(code) => {
                clean = code == Bye::SHUTDOWN;
                reason = format!("bye: {code}");
                break;
            }
            Flow::Violation => {
                live.close(Some(Bye::new(
                    Bye::PROTOCOL,
                    "a frame that does not travel up",
                )));
                Bye::PROTOCOL.clone_into(&mut reason);
                break;
            }
        }
        if seen.elapsed() >= Duration::from_secs(15) {
            if let Some(bye) = store.seen(&server).await {
                live.close(Some(bye));
            }
            seen = Instant::now();
        }
    }
    let current = hub.forget(&live);
    if !writer.is_finished() {
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut writer).await;
        writer.abort();
    }
    if current {
        store.closed(&server, &live.boot, clean, &reason).await;
    }
}

/// After the writer ended: takes the frames still waiting, for half a second at most, until the
/// agent's goodbye (its code) or the end of the stream.
async fn read_to_goodbye<R: UpRx>(
    hub: &Hub,
    live: &Arc<Live>,
    store: &dyn LinkStore,
    rx: &mut R,
) -> Option<String> {
    let until = tokio::time::Instant::now() + Duration::from_millis(500);
    loop {
        let Ok(Ok(Some(frame))) = tokio::time::timeout_at(until, rx.recv()).await else {
            return None;
        };
        match hub.up(live, store, frame).await {
            Flow::Continue => {}
            Flow::Bye(code) => return Some(code),
            Flow::Violation => return None,
        }
    }
}

/// Closes a fallback link that stopped sending: over HTTP nothing else notices.
async fn reap(hub: Arc<Hub>, store: Arc<dyn LinkStore>, live: Arc<Live>) {
    let silent_after = hub.timing.silent_after;
    loop {
        let due = live.heard() + silent_after;
        tokio::select! {
            () = live.closed.cancelled() => return,
            () = tokio::time::sleep_until(due) => {}
        }
        if live.heard().elapsed() >= silent_after {
            tracing::info!(server = %live.server, "compute: node link (long-poll) silent; closing");
            if hub.forget(&live) {
                store
                    .closed(&live.server, &live.boot, false, "silent")
                    .await;
            }
            return;
        }
    }
}

// ── the dispatcher ──────────────────────────────────────────────────────────────────────────

/// Fills the `NodeCommands` slot.
pub(crate) struct Dispatcher(pub(crate) Arc<Hub>);

#[async_trait]
impl NodeDispatcher for Dispatcher {
    async fn send(&self, server: &str, request: CommandRequest) -> Result<Answer, CommandError> {
        let Some(live) = self.0.get(server) else {
            // Another replica may hold the link.
            if let Some(relay) = self.0.relay()
                && let Some(holder) = relay.holder(server).await?
            {
                return relay.send(&holder, server, request).await;
            }
            return Err(CommandError::Unreachable(server.to_owned()));
        };
        if !live.info().supports(&request.name) {
            return Err(CommandError::Unsupported(request.name));
        }
        let id = format!("cmd_{}", ulid::Ulid::new().to_string().to_lowercase());
        let timeout_ms = u64::try_from(request.timeout.as_millis()).unwrap_or(u64::MAX);
        let (answer_tx, answer_rx) = oneshot::channel();
        let busy = |what: &str| CommandError::Refused {
            command: request.name.clone(),
            code: ErrorCode::BUSY.to_owned(),
            message: what.to_owned(),
        };
        {
            let mut pending = live.pending();
            if pending.len() >= PENDING_CAPACITY {
                return Err(busy("too many commands are waiting for this node"));
            }
            pending.insert(id.clone(), answer_tx);
        }
        let command = Command {
            id: id.clone(),
            key: request.key.clone(),
            name: request.name.clone(),
            payload: request.payload.clone(),
            expires_at_ms: Some(now_ms().saturating_add(timeout_ms)),
            principal: request.principal.clone(),
            plan: request.plan.clone(),
            sig: None,
        };
        let mut command = command;
        if let Some(signer) = self.0.signer.get() {
            command.sig = signer.sign(server, &command).await;
        }
        let frame = Frame::Command(command);
        if live.down_tx.try_send(frame).is_err() {
            live.pending().remove(&id);
            return Err(busy("the queue to this node is full"));
        }
        let result = match tokio::time::timeout(request.timeout, answer_rx).await {
            Ok(Ok(result)) => result,
            // The link closed while the command was out.
            Ok(Err(_)) => return Err(CommandError::Unreachable(server.to_owned())),
            Err(_) => {
                live.pending().remove(&id);
                return Err(CommandError::TimedOut(server.to_owned()));
            }
        };
        match result.outcome {
            Outcome::Ok { value } => Ok(Answer::Done {
                value,
                replayed: result.replayed,
            }),
            Outcome::Accepted { task } => Ok(Answer::Running(Box::new(task))),
            Outcome::Error { code, .. } if code.as_str() == ErrorCode::UNSUPPORTED => {
                Err(CommandError::Unsupported(request.name))
            }
            Outcome::Error { code, message, .. } => Err(CommandError::Refused {
                command: request.name,
                code: code.0,
                message,
            }),
        }
    }

    async fn link(&self, server: &str) -> Result<Option<LinkInfo>, CommandError> {
        if let Some(live) = self.0.get(server) {
            return Ok(Some(live.info()));
        }
        match self.0.relay() {
            Some(relay) => relay.info(server).await,
            None => Ok(None),
        }
    }
}

/// The deploy contract's view of a node's link (spec 024): one command, one answer.
pub(crate) struct Channel {
    pub(crate) hub: Arc<Hub>,
    pub(crate) server: String,
}

impl Channel {
    /// Sends `request` down the server's link; a command still running on the node is a
    /// transient failure (the same key asks again).
    async fn send(
        &self,
        request: CommandRequest,
    ) -> Result<Value, ever_one_deploy_api::workload_target::TargetError> {
        let command = request.name.clone();
        match Dispatcher(self.hub.clone())
            .send(&self.server, request)
            .await
        {
            Ok(Answer::Done { value, .. }) => Ok(value),
            Ok(Answer::Running(task)) => Err(
                ever_one_deploy_api::workload_target::TargetError::Transient(format!(
                    "`{command}` is still running on the node ({:?})",
                    task.state
                )),
            ),
            Err(e) => Err(target_error(e)),
        }
    }
}

/// A dispatch error as the deploy contract's target error.
fn target_error(e: CommandError) -> ever_one_deploy_api::workload_target::TargetError {
    use ever_one_deploy_api::workload_target::TargetError;
    match e {
        e @ (CommandError::Unreachable(_) | CommandError::NotConfigured) => {
            TargetError::Unreachable(e.to_string())
        }
        CommandError::Unsupported(name) => TargetError::Unsupported(name),
        e @ CommandError::Invalid(_) => TargetError::Invalid(e.to_string()),
        e if e.retryable() => TargetError::Transient(e.to_string()),
        // Too late on the node (a slow link, a clock): the same key may be sent again.
        e if matches!(&e, CommandError::Refused { code, .. } if code == ErrorCode::EXPIRED) => {
            TargetError::Transient(e.to_string())
        }
        e @ CommandError::Refused { .. } => TargetError::Invalid(e.to_string()),
        e => TargetError::Transient(e.to_string()),
    }
}

#[async_trait]
impl ever_one_deploy_api::workload_target::AgentChannel for Channel {
    fn connected(&self) -> bool {
        self.hub.get(&self.server).is_some()
    }

    async fn call(
        &self,
        command: &str,
        payload: Value,
        key: ever_one_deploy_api::workload_target::IdempotencyKey,
    ) -> Result<Value, ever_one_deploy_api::workload_target::TargetError> {
        self.send(CommandRequest::new(command, payload, key.as_str()))
            .await
    }

    async fn call_for(
        &self,
        command: &str,
        payload: Value,
        key: ever_one_deploy_api::workload_target::IdempotencyKey,
        cx: &ever_one_deploy_api::workload_target::CallContext,
    ) -> Result<Value, ever_one_deploy_api::workload_target::AgentCallError> {
        use ever_one_deploy_api::workload_target::AgentCallError;
        let mut request = CommandRequest::new(command, payload, key.as_str());
        if let Some(principal) = &cx.principal {
            request = request.on_behalf_of(principal.clone());
        }
        if let Some(plan) = &cx.plan {
            request = request.under_plan(plan.clone());
        }
        if let Some(timeout) = cx.timeout {
            request = request.with_timeout(timeout);
        }
        let name = request.name.clone();
        // A command the agent does not advertise is the target's `unsupported` (an agent too old,
        // or one whose owner turned the command off); one it advertises and answers
        // `unsupported` is the agent's own refusal (it cannot do this to this object here).
        let live = self.hub.get(&self.server);
        if live
            .as_ref()
            .is_some_and(|live| !live.info().supports(&name))
        {
            return Err(AgentCallError::Target(
                ever_one_deploy_api::workload_target::TargetError::Unsupported(name),
            ));
        }
        match Dispatcher(self.hub.clone())
            .send(&self.server, request)
            .await
        {
            Ok(Answer::Done { value, .. }) => Ok(value),
            // Sent, and no answer in time; or the link went while it was out: it may have run.
            Err(e @ CommandError::TimedOut(_)) => Err(AgentCallError::Unconfirmed(e.to_string())),
            Err(e @ CommandError::Unreachable(_)) if live.is_some() => {
                Err(AgentCallError::Unconfirmed(e.to_string()))
            }
            Ok(Answer::Running(task)) => Err(AgentCallError::Target(
                ever_one_deploy_api::workload_target::TargetError::Transient(format!(
                    "`{name}` is still running on the node ({:?})",
                    task.state
                )),
            )),
            Err(CommandError::Unsupported(_)) => Err(AgentCallError::Refused {
                code: ErrorCode::UNSUPPORTED.to_owned(),
                message: format!("the node cannot carry out `{name}` for this object here"),
            }),
            // The agent's own refusal keeps its code; `busy` and `expired` may pass when sent
            // again, so they stay the link's (transient) errors.
            Err(CommandError::Refused { code, message, .. })
                if code != ErrorCode::BUSY && code != ErrorCode::EXPIRED =>
            {
                Err(AgentCallError::Refused { code, message })
            }
            Err(e) => Err(AgentCallError::Target(target_error(e))),
        }
    }
}

// ── storage ─────────────────────────────────────────────────────────────────────────────────

/// The link's storage on `p_compute.servers`. The second field is the hash of the token a
/// WebSocket link was opened with: once the server's token is another, the link is closed
/// ([`LinkStore::seen`]). `None` where every request is authenticated anew (the long-poll
/// fallback, whose next request with an old token is refused).
pub(crate) struct PgStore(pub(crate) Deps, pub(crate) Option<String>);

/// The goodbye for a link whose token was replaced. The agent comes back no sooner than its
/// back-off allows; its old token opens no link.
fn token_replaced() -> Bye {
    let mut bye = Bye::new(
        Bye::TOKEN_REPLACED,
        "this server's token was replaced: run the agent with the new one",
    );
    bye.retry_after_ms = Some(3_600_000);
    bye
}

/// The event a node's agent link coming up publishes, on the server's workspace topic
/// `compute:<workspace>`, in the transaction that admits the link: `{ "target", "server",
/// "workspace", "boot" }`. `target` is the server's node target and `workspace` the target's own
/// (`null` for a platform target); `boot` is the agent process's boot id, which names the link
/// session: an agent that says `hello` again in the same process publishes the same `boot`, so a
/// consumer that keys on it acts once per agent process. Other plugins react to it without
/// depending on this one (spec 080 / H59 decision 13: what runs on a server is scanned when its
/// agent first links).
pub(crate) const NODE_LINKED: &str = "compute.node_linked";

/// Appends [`NODE_LINKED`] for `server` in the admitting transaction (nothing when the server
/// has no live node target).
async fn announce_linked(
    tx: &mut sqlx::PgConnection,
    workspace: &str,
    server: &str,
    boot: &str,
) -> Result<(), ever_one_core::OneError> {
    let target: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, workspace_id FROM p_compute.targets
          WHERE server_id = $1 AND deleted_at IS NULL",
    )
    .bind(server)
    .fetch_optional(&mut *tx)
    .await
    .map_err(crate::pg)?;
    let Some((target, owner)) = target else {
        return Ok(());
    };
    ever_one_db::OutboxWriter::append(
        &mut *tx,
        &ever_one_core::PendingEvent::new(
            format!("compute:{workspace}"),
            NODE_LINKED,
            json!({ "target": target, "server": server, "workspace": owner, "boot": boot }),
        ),
    )
    .await
    .map(|_| ())
    .map_err(ever_one_core::OneError::from)
}

/// The facts a node sent, bounded: a document over 32 KiB is not kept.
/// Raises `compute.server_ref_mismatch` in the admission's transaction when [`ref_mismatch`]
/// names one (spec 025).
async fn announce_mismatch(
    tx: &mut sqlx::PgConnection,
    workspace: &str,
    server: &str,
    provider_ref: Option<&str>,
    facts: &ever_one_node_proto::Facts,
) -> Result<(), Bye> {
    let Some(event) = ref_mismatch(server, provider_ref, facts) else {
        return Ok(());
    };
    ever_one_db::OutboxWriter::append(
        tx,
        &ever_one_core::PendingEvent::new(
            format!("compute:{workspace}"),
            "compute.server_ref_mismatch",
            event,
        ),
    )
    .await
    .map(|_| ())
    .map_err(|e| {
        tracing::warn!(error = %e, "compute: link admission could not announce a mismatch");
        Bye::new("unavailable", "try again shortly")
    })
}

/// The `compute.server_ref_mismatch` event's data, when a server adopted as one machine
/// (`provider_ref`) links from another one (its cloud metadata's instance id, spec 025); `None`
/// when either is unknown or they agree.
fn ref_mismatch(
    server: &str,
    provider_ref: Option<&str>,
    facts: &ever_one_node_proto::Facts,
) -> Option<Value> {
    let cloud = facts.cloud.as_ref()?;
    let seen = cloud.instance_id.as_deref()?;
    let expected = provider_ref?;
    (seen != expected).then(|| {
        json!({ "server": server, "provider_ref": expected, "instance_id": seen,
                "provider": cloud.provider })
    })
}

fn bounded_facts(facts: &ever_one_node_proto::Facts) -> Value {
    let facts = serde_json::to_value(facts).unwrap_or_else(|_| json!({}));
    if facts.to_string().len() > 32 * 1024 {
        tracing::warn!("compute: a node's facts are over 32 KiB and were not kept");
        return json!({});
    }
    facts
}

/// Facts a linked agent sends when they change: the server's facts, and with them its
/// node target's capabilities, follow within one probe interval.
pub(crate) struct FactsRefresh(pub(crate) Deps);

impl ever_one_node_proto::NodeSink for FactsRefresh {
    fn event(&self, server: &str, event: &ever_one_node_proto::frame::Event) {
        if event.kind != ever_one_node_proto::frame::Event::FACTS {
            return;
        }
        let Ok(facts) = serde_json::from_value::<ever_one_node_proto::Facts>(event.data.clone())
        else {
            return;
        };
        let (deps, server) = (self.0.clone(), server.to_owned());
        tokio::spawn(async move {
            let done = async {
                let mut tx = deps.pool.begin().await.map_err(crate::pg)?;
                let workspace: Option<String> = sqlx::query_scalar(
                    "UPDATE p_compute.servers SET facts = $2
                      WHERE id = $1 AND deleted_at IS NULL RETURNING workspace_id",
                )
                .bind(&server)
                .bind(bounded_facts(&facts))
                .fetch_optional(&mut *tx)
                .await
                .map_err(crate::pg)?;
                if let Some(workspace) = workspace {
                    crate::servers::announce(&mut tx, &workspace, &server).await?;
                }
                tx.commit().await.map_err(crate::pg)
            };
            if let Err(e) = done.await {
                tracing::warn!(%server, error = %e, "compute: a node's new facts were not kept");
            }
        });
    }
}

/// How many link events a server keeps.
pub(crate) const HISTORY_KEPT: i64 = 200;

/// Writes one event to `server`'s link history and trims it to the newest [`HISTORY_KEPT`].
/// A failure is logged: the history never stops a link.
async fn history(
    deps: &Deps,
    server: &str,
    event: &str,
    mode: Option<&str>,
    reason: &str,
    boot: Option<&str>,
    version: Option<&str>,
) {
    let done = async {
        let mut tx = deps.pool.begin().await?;
        sqlx::query(
            "INSERT INTO p_compute.server_link_events
                 (server_id, event, mode, reason, boot_id, agent_version, replica_id)
             VALUES ($1, $2, $3, left($4, 300), left($5, 64), left($6, 64), $7)",
        )
        .bind(server)
        .bind(event)
        .bind(mode)
        .bind(reason)
        .bind(boot)
        .bind(version)
        .bind(deps.links.replica())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM p_compute.server_link_events
              WHERE server_id = $1 AND id <= (
                    SELECT id FROM p_compute.server_link_events WHERE server_id = $1
                     ORDER BY id DESC OFFSET $2 LIMIT 1)",
        )
        .bind(server)
        .bind(HISTORY_KEPT)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    };
    if let Err(e) = done.await {
        tracing::warn!(%server, %event, error = %e, "compute: the link history was not written");
    }
}

#[async_trait]
impl LinkStore for PgStore {
    async fn admit(&self, server: &str, hello: &Hello, mode: &str) -> Result<&'static str, Bye> {
        let identity = crate::identity::check_hello(&self.0, server, hello)
            .await
            .map_err(|refused| match refused {
                crate::identity::Refused::Revoked => {
                    let mut bye = Bye::new(Bye::REVOKED, "this node was revoked");
                    bye.retry_after_ms = Some(3_600_000);
                    bye
                }
                crate::identity::Refused::Identity(why) => {
                    tracing::info!(%server, %why, "compute: a node's identity was refused");
                    let mut bye = Bye::new(Bye::IDENTITY, why);
                    bye.retry_after_ms = Some(60_000);
                    bye
                }
                crate::identity::Refused::Unavailable(why) => {
                    tracing::warn!(%server, %why, "compute: a node's identity could not be checked");
                    Bye::new("unavailable", "try again shortly")
                }
            })?;
        let storage = |e: sqlx::Error| {
            tracing::warn!(error = %e, "compute: link admission could not reach the database");
            let mut bye = Bye::new("unavailable", "try again shortly");
            bye.retry_after_ms = Some(5_000);
            bye
        };
        if hello.boot.is_empty() || hello.boot.len() > 64 {
            return Err(Bye::new(Bye::PROTOCOL, "a boot id is 1 to 64 characters"));
        }
        let admitted = crate::servers::register_boot(&self.0, server, &hello.boot)
            .await
            .map_err(storage)?;
        if !admitted {
            tracing::info!(%server, boot = %hello.boot, "compute: a second agent process was refused");
            let mut bye = Bye::new(
                Bye::REPLACED,
                "another agent is connected with this server's token",
            );
            bye.retry_after_ms = Some(30_000);
            return Err(bye);
        }
        let facts = &hello.facts;
        let info = json!({
            "version": hello.agent_version,
            "os": facts.os,
            "arch": facts.arch,
            "cpus": facts.cpus,
            "memory_mib": facts.memory_mib,
            "hostname": facts.hostname,
        });
        crate::servers::record_seen(&self.0, server, &info)
            .await
            .map_err(storage)?;
        let mut tx = self.0.pool.begin().await.map_err(storage)?;
        let linked: Option<(String, Option<String>)> = sqlx::query_as(
            "UPDATE p_compute.servers
                SET facts = $2, agent_version = $3, link_mode = $4, link_at = now()
              WHERE id = $1 AND deleted_at IS NULL
              RETURNING workspace_id, provider_ref",
        )
        .bind(server)
        .bind(bounded_facts(&hello.facts))
        .bind(hello.agent_version.chars().take(64).collect::<String>())
        .bind(mode)
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?;
        let Some((workspace, provider_ref)) = linked else {
            return Err(Bye::new(Bye::REVOKED, "this server no longer exists"));
        };
        // The machine's own instance id against the one the server was adopted as.
        announce_mismatch(
            &mut tx,
            &workspace,
            server,
            provider_ref.as_deref(),
            &hello.facts,
        )
        .await?;
        crate::servers::announce(&mut tx, &workspace, server)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "compute: link admission could not announce");
                Bye::new("unavailable", "try again shortly")
            })?;
        announce_linked(&mut tx, &workspace, server, &hello.boot)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "compute: link admission could not announce the link");
                Bye::new("unavailable", "try again shortly")
            })?;
        tx.commit().await.map_err(storage)?;
        // The node's policy is reconciled at `hello` (pushed when its hash differs).
        crate::policy::reconcile_at_hello(
            &self.0,
            server,
            hello
                .capabilities
                .get(ever_one_node_proto::policy::POLICY_CAPABILITY)
                .and_then(Value::as_str)
                .map(str::to_owned),
        );
        Ok(identity)
    }

    async fn seen(&self, server: &str) -> Option<Bye> {
        let state: Result<Option<(bool, bool)>, _> = sqlx::query_as(
            "WITH touched AS (
                 UPDATE p_compute.servers SET last_seen_at = now()
                  WHERE id = $1
                    AND (last_seen_at IS NULL OR last_seen_at < now() - interval '15 seconds'))
             SELECT revoked_at IS NOT NULL,
                    ($2::text IS NOT NULL AND token_hash IS DISTINCT FROM $2)
               FROM p_compute.servers WHERE id = $1",
        )
        .bind(server)
        .bind(self.1.as_deref())
        .fetch_optional(&self.0.pool)
        .await;
        match state {
            Ok(Some((true, _))) => Some(Bye::new(Bye::REVOKED, "this node was revoked")),
            Ok(Some((false, true))) => Some(token_replaced()),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!(error = %e, "compute: could not record a node's liveness");
                None
            }
        }
    }

    async fn linked(&self, server: &str, boot: &str, info: &LinkInfo) {
        if let Some(relay) = self.0.links.relay() {
            relay.linked(server, info).await;
        }
        history(
            &self.0,
            server,
            "up",
            Some(&info.mode),
            &info.identity,
            Some(boot),
            Some(&info.agent_version),
        )
        .await;
    }

    async fn refused(&self, server: &str, bye: &Bye) {
        let reason = format!("{}: {}", bye.code, bye.message);
        history(&self.0, server, "refused", None, &reason, None, None).await;
    }

    async fn closed(&self, server: &str, boot: &str, clean: bool, reason: &str) {
        if let Some(relay) = self.0.links.relay() {
            relay.unlinked(server).await;
        }
        history(&self.0, server, "down", None, reason, Some(boot), None).await;
        let done = async {
            let mut tx = self.0.pool.begin().await?;
            // A clean goodbye means the agent process ended: its boot id no longer holds the
            // server, so the next process is admitted at once instead of after the 90 s rule.
            // Nor can it hold it again: a heartbeat of it may still be on its way.
            let workspace: Option<String> = sqlx::query_scalar(
                "UPDATE p_compute.servers
                    SET link_mode = NULL, link_at = now(),
                        boot_id = CASE WHEN $3 AND boot_id = $2 THEN NULL ELSE boot_id END,
                        ended_boot_id = CASE WHEN $3 THEN $2 ELSE ended_boot_id END
                  WHERE id = $1
                  RETURNING workspace_id",
            )
            .bind(server)
            .bind(boot)
            .bind(clean)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(workspace) = workspace
                && let Err(e) = crate::servers::announce(&mut tx, &workspace, server).await
            {
                tracing::warn!(error = %e, "compute: could not announce a closed node link");
            }
            tx.commit().await
        };
        if let Err(e) = done.await {
            tracing::warn!(error = %e, "compute: could not record a closed node link");
        }
    }
}

// ── the routes ──────────────────────────────────────────────────────────────────────────────

/// `GET /v1/compute/link`: the WebSocket.
pub(crate) async fn link(
    State(deps): State<Deps>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> ApiResult<Response> {
    let server = crate::servers::server_of(&deps, &headers).await?;
    // The token this link is opened with: once a rotate replaces it, the link closes.
    let token = crate::servers::bearer(&headers).map(ever_one_auth::tokens::hash);
    let (hub, store) = (
        deps.links.clone(),
        Arc::new(PgStore(deps, token)) as Arc<dyn LinkStore>,
    );
    Ok(upgrade
        .protocols([SUBPROTOCOL])
        .max_message_size(MAX_FRAME_BYTES)
        .max_frame_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let (tx, rx) = socket.split();
            serve(hub, store, server, WsDown(tx), WsUp(rx)).await;
        }))
}

#[derive(Debug, Deserialize)]
pub(crate) struct UpBatch {
    /// The agent process's boot id.
    boot: String,
    /// Frames as JSON envelopes.
    frames: Vec<Value>,
}

fn no_link() -> ApiError {
    ApiError::conflict("no link is open for this agent: send `hello` first")
}

/// `POST /v1/compute/agent/frames`: up frames over the fallback.
pub(crate) async fn frames_up(
    State(deps): State<Deps>,
    headers: HeaderMap,
    Json(body): Json<UpBatch>,
) -> ApiResult<Json<Value>> {
    let server = crate::servers::server_of(&deps, &headers).await?;
    if body.frames.len() > MAX_BATCH {
        return Err(ApiError::invalid("at most 64 frames in one request"));
    }
    let hub = deps.links.clone();
    let store: Arc<dyn LinkStore> = Arc::new(PgStore(deps, None));
    for value in body.frames {
        let frame = Frame::from_json(value).map_err(|e| ApiError::invalid(e.to_string()))?;
        if let Frame::Hello(hello) = &frame
            && hub
                .get(&server)
                .is_none_or(|l| l.boot != hello.boot || !l.is(MODE_LONG_POLL))
        {
            if hello.boot != body.boot {
                return Err(ApiError::invalid(
                    "`hello.boot` is not this request's boot id",
                ));
            }
            let protocol = ever_one_node_proto::negotiate::negotiate(&hello.protocols, SUPPORTED)
                .ok_or_else(|| ApiError::conflict("no protocol version in common"))?;
            let identity = store.admit(&server, hello, MODE_LONG_POLL).await;
            let identity = match identity {
                Ok(identity) => identity,
                Err(bye) => {
                    store.refused(&server, &bye).await;
                    return Err(ApiError::conflict(format!("{}: {}", bye.code, bye.message)));
                }
            };
            let live = hub.open(&server, hello, MODE_LONG_POLL, protocol, identity);
            store.linked(&server, &live.boot, &live.info()).await;
            tokio::spawn(reap(hub.clone(), store.clone(), live));
            continue;
        }
        let live = hub
            .get(&server)
            .filter(|l| l.boot == body.boot && l.is(MODE_LONG_POLL))
            .ok_or_else(no_link)?;
        match hub.up(&live, store.as_ref(), frame).await {
            Flow::Continue => {}
            Flow::Bye(code) => {
                if hub.forget(&live) {
                    let clean = code == Bye::SHUTDOWN;
                    store
                        .closed(&server, &live.boot, clean, &format!("bye: {code}"))
                        .await;
                }
                break;
            }
            Flow::Violation => {
                if hub.forget(&live) {
                    store
                        .closed(&server, &live.boot, false, Bye::PROTOCOL)
                        .await;
                }
                return Err(ApiError::invalid("a frame that does not travel up"));
            }
        }
    }
    Ok(Json(json!({})))
}

#[derive(Debug, Deserialize)]
pub(crate) struct DownQuery {
    /// The agent process's boot id.
    boot: String,
}

/// `GET /v1/compute/agent/frames`: down frames over the fallback. Answers within the liveness
/// interval, with a `ping` when nothing waits.
pub(crate) async fn frames_down(
    State(deps): State<Deps>,
    headers: HeaderMap,
    Query(q): Query<DownQuery>,
) -> ApiResult<Json<Value>> {
    let server = crate::servers::server_of(&deps, &headers).await?;
    let hub = deps.links.clone();
    let live = hub
        .get(&server)
        .filter(|l| l.boot == q.boot && l.is(MODE_LONG_POLL))
        .ok_or_else(no_link)?;
    // One poll at a time per link: a second one would split the frames between two readers.
    let Ok(mut down) = live.down_rx.try_lock() else {
        return Err(ApiError::conflict("another poll is open for this link"));
    };
    live.touch();
    let mut frames = Vec::new();
    tokio::select! {
        biased;
        () = live.closed.cancelled() => {
            if let Some(bye) = live.take_farewell() {
                frames.push(Frame::Bye(bye));
            }
        }
        first = tokio::time::timeout(hub.timing.ping_every, down.recv()) => {
            match first {
                Ok(Some(frame)) => {
                    frames.push(frame);
                    while frames.len() < MAX_BATCH {
                        match down.try_recv() {
                            Ok(frame) => frames.push(frame),
                            Err(_) => break,
                        }
                    }
                }
                Ok(None) => {}
                Err(_) => frames.push(Frame::Ping(Ping { seq: 0, at_ms: now_ms() })),
            }
        }
    }
    drop(down);
    let store = PgStore(deps, None);
    if let Some(bye) = store.seen(&server).await {
        // The next poll takes the goodbye.
        hub.close_with(&server, bye);
    }
    let frames = frames
        .iter()
        .map(Frame::to_json)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| ApiError::from(ever_one_core::OneError::internal(e.to_string())))?;
    Ok(Json(json!({ "frames": frames })))
}

pub(crate) fn routes(router: Router<Deps>) -> Router<Deps> {
    use axum::routing::get;
    router
        .route("/link", get(link))
        .route(
            "/agent/certificate",
            axum::routing::post(crate::identity::certificate),
        )
        .route("/agent/frames", get(frames_down).post(frames_up))
}

#[cfg(test)]
mod tests;
