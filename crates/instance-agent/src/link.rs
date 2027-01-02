//! The link (IA §7.1; spec 016 decision 8): one mTLS WebSocket to the controller, subprotocol
//! `ever-instance.v1`. `hello` / `welcome` (clock offset, replay positions), durable up frames from
//! the SQLite outbox (sent in `seq` order, deleted at `uack`, replayed after a reconnect), non-durable
//! frames (`health`, `task.progress`, `ack`, `pong`) straight through, down frames handed to the
//! supervisor, which acks them once what they caused is committed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use ever_one_instance_proto::link::{
    Body, FRAME_VERSION, Frame, Hello, MAX_FRAME_BYTES, Ping, Pong, SUBPROTOCOL, Welcome,
};
use ever_one_instance_proto::routes::InstanceState;
use futures_util::{SinkExt as _, StreamExt as _};
use time::OffsetDateTime;
use tokio::sync::{Notify, mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use crate::store::Store;

/// What the supervisor puts into `hello`.
#[derive(Debug, Clone)]
pub struct HelloState {
    /// The installed release.
    pub release: Option<String>,
    /// The activity state.
    pub state: InstanceState,
    /// The last down frame handled.
    pub last_down_id: Option<String>,
}

/// What the link tells the supervisor.
#[derive(Debug)]
pub enum LinkEvent {
    /// Connected and greeted.
    Connected(Welcome),
    /// A down frame (the supervisor acks it after handling), with its raw JSON (signatures cover
    /// what was sent, decision 7).
    Down(Box<Frame>, Box<serde_json::Value>),
    /// The connection is gone (the link reconnects by itself).
    Disconnected,
}

/// Shared link status.
#[derive(Debug, Default)]
pub struct LinkStatus {
    /// Connected now.
    pub connected: AtomicBool,
    /// The controller speaks `instance-proto` ≥ 1.1.0.
    pub proto_1_1: AtomicBool,
    /// The last measured clock offset (controller − local), ms.
    pub clock_offset_ms: AtomicI64,
}

/// The supervisor's side of the link.
#[derive(Debug, Clone)]
pub struct LinkHandle {
    nondurable: mpsc::Sender<Body>,
    outbox: Arc<Notify>,
    /// Status.
    pub status: Arc<LinkStatus>,
}

impl LinkHandle {
    /// Sends a non-durable frame (dropped while offline: `health` and `task.progress` are
    /// coalesced, `ack`s are resent by the controller's redelivery).
    pub fn send(&self, body: Body) {
        let _ = self.nondurable.try_send(body);
    }

    /// Wakes the sender: a durable frame was committed to the outbox.
    pub fn outbox_written(&self) {
        self.outbox.notify_one();
    }

    /// A handle whose non-durable frames arrive on the returned receiver (tests).
    #[must_use]
    pub fn channel() -> (Self, mpsc::Receiver<Body>) {
        let (tx, rx) = mpsc::channel(1024);
        (
            Self {
                nondurable: tx,
                outbox: Arc::new(Notify::new()),
                status: Arc::new(LinkStatus::default()),
            },
            rx,
        )
    }

    /// A handle that goes nowhere (tests and `enroll`).
    #[must_use]
    pub fn detached() -> Self {
        let (tx, _rx) = mpsc::channel(1);
        Self {
            nondurable: tx,
            outbox: Arc::new(Notify::new()),
            status: Arc::new(LinkStatus::default()),
        }
    }
}

/// Where and how to connect.
#[derive(Debug, Clone)]
pub struct LinkSettings {
    /// `wss://…/v1/instance/link`.
    pub url: String,
    /// The instance.
    pub instance_id: String,
    /// This process's boot id.
    pub boot_id: String,
    /// Reconnect ceiling.
    pub backoff_max: Duration,
}

/// The oldest controller this runtime works with in full ([`at_least_1_1`]). 1.2.0 adds commands a
/// controller sends, so an older one needs nothing new.
pub const MIN_CONTROLLER: &str = "1.1.0";

/// `major.minor` ≥ 1.1.
#[must_use]
pub fn at_least_1_1(version: &str) -> bool {
    let mut parts = version.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    let (major, minor) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    major > 1 || (major == 1 && minor >= 1)
}

fn frame(body: Body) -> Frame {
    Frame {
        v: FRAME_VERSION,
        id: ulid::Ulid::new().to_string(),
        seq: None,
        ts: OffsetDateTime::now_utc(),
        body,
    }
}

fn offset_ms(t0: OffsetDateTime, server: OffsetDateTime, received: OffsetDateTime) -> i64 {
    let rtt: time::Duration = received - t0;
    let midpoint = t0 + rtt / 2;
    let offset: time::Duration = server - midpoint;
    i64::try_from(offset.whole_milliseconds()).unwrap_or(0)
}

/// Starts the link task. It reconnects forever; `tls` builds the client configuration fresh on every
/// connection, so a renewed certificate is picked up.
pub fn spawn(
    settings: LinkSettings,
    tls: Arc<dyn Fn() -> anyhow::Result<rustls::ClientConfig> + Send + Sync>,
    store: Store,
    hello: watch::Receiver<HelloState>,
    events: mpsc::Sender<LinkEvent>,
) -> LinkHandle {
    let (tx, rx) = mpsc::channel(256);
    let handle = LinkHandle {
        nondurable: tx,
        outbox: Arc::new(Notify::new()),
        status: Arc::new(LinkStatus::default()),
    };
    let task_handle = handle.clone();
    tokio::spawn(async move {
        run(settings, tls, store, hello, events, rx, task_handle).await;
    });
    handle
}

#[allow(
    clippy::too_many_lines,
    reason = "one connection's whole life, step by step"
)]
async fn run(
    settings: LinkSettings,
    tls: Arc<dyn Fn() -> anyhow::Result<rustls::ClientConfig> + Send + Sync>,
    store: Store,
    hello: watch::Receiver<HelloState>,
    events: mpsc::Sender<LinkEvent>,
    mut nondurable: mpsc::Receiver<Body>,
    handle: LinkHandle,
) {
    let mut backoff = Duration::from_millis(500);
    loop {
        match connect_once(
            &settings,
            &tls,
            &store,
            &hello,
            &events,
            &mut nondurable,
            &handle,
        )
        .await
        {
            Ok(()) => backoff = Duration::from_millis(500),
            Err(error) => tracing::debug!(error = %format!("{error:#}"), "link: connection ended"),
        }
        if handle.status.connected.swap(false, Ordering::SeqCst) {
            let _ = events.send(LinkEvent::Disconnected).await;
        }
        if events.is_closed() {
            return;
        }
        let jitter =
            Duration::from_millis(u64::from(ulid::Ulid::new().random().to_le_bytes()[0]) * 4);
        tokio::time::sleep(backoff + jitter).await;
        backoff = (backoff * 2).min(settings.backoff_max);
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "handshake, replay and the frame loop"
)]
async fn connect_once(
    settings: &LinkSettings,
    tls: &Arc<dyn Fn() -> anyhow::Result<rustls::ClientConfig> + Send + Sync>,
    store: &Store,
    hello: &watch::Receiver<HelloState>,
    events: &mpsc::Sender<LinkEvent>,
    nondurable: &mut mpsc::Receiver<Body>,
    handle: &LinkHandle,
) -> anyhow::Result<()> {
    let mut request = settings.url.as_str().into_client_request()?;
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        http::HeaderValue::from_static(SUBPROTOCOL),
    );
    let connector = tokio_tungstenite::Connector::Rustls(Arc::new(tls()?));
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME_BYTES))
        .max_frame_size(Some(MAX_FRAME_BYTES));
    let (mut ws, _) = tokio::time::timeout(
        Duration::from_secs(30),
        tokio_tungstenite::connect_async_tls_with_config(
            request,
            Some(config),
            false,
            Some(connector),
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("connect timed out"))??;
    let (_, head_seq) = store.outbox_state().await?;
    let state = hello.borrow().clone();
    let t0 = OffsetDateTime::now_utc();
    let greeting = frame(Body::Hello(Hello {
        instance_id: settings.instance_id.clone(),
        boot_id: settings.boot_id.clone(),
        agent_version: crate::VERSION.to_owned(),
        instance_proto_version: ever_one_instance_proto::PROTO_VERSION.to_owned(),
        release: state.release.clone(),
        state: state.state,
        outbox_head_seq: head_seq,
        last_down_id: state.last_down_id.clone(),
        t0,
    }));
    ws.send(Message::Text(serde_json::to_string(&greeting)?.into()))
        .await?;
    let welcome = loop {
        let next = tokio::time::timeout(Duration::from_secs(30), ws.next())
            .await
            .map_err(|_| anyhow::anyhow!("no welcome"))?
            .ok_or_else(|| anyhow::anyhow!("closed before welcome"))??;
        if let Message::Text(text) = next {
            let frame: Frame = serde_json::from_str(&text)?;
            if let Body::Welcome(w) = frame.body {
                break w;
            }
        }
    };
    let received = OffsetDateTime::now_utc();
    handle.status.clock_offset_ms.store(
        offset_ms(t0, welcome.server_ts, received),
        Ordering::Relaxed,
    );
    handle.status.proto_1_1.store(
        at_least_1_1(&welcome.instance_proto_version),
        Ordering::Relaxed,
    );
    handle.status.connected.store(true, Ordering::SeqCst);
    store.outbox_ack(welcome.ack_up_to_seq).await?;
    let mut sent_up_to = welcome.ack_up_to_seq;
    events.send(LinkEvent::Connected(welcome)).await.ok();
    let mut ws_ping = tokio::time::interval(Duration::from_secs(20));
    let mut clock_ping = tokio::time::interval(Duration::from_secs(600));
    // The outbox is drained right away (replay), then on every notification.
    handle.outbox.notify_one();
    loop {
        tokio::select! {
            incoming = ws.next() => {
                let Some(message) = incoming else { return Ok(()) };
                match message? {
                    Message::Text(text) => {
                        let raw: serde_json::Value = match serde_json::from_str(&text) {
                            Ok(raw) => raw,
                            Err(error) => {
                                tracing::warn!(%error, "link: an unreadable frame");
                                continue;
                            }
                        };
                        let frame: Frame = match serde_json::from_value(raw.clone()) {
                            Ok(frame) => frame,
                            Err(error) => {
                                tracing::warn!(%error, "link: an unknown or malformed frame");
                                continue;
                            }
                        };
                        match &frame.body {
                            Body::Uack(u) => store.outbox_ack(u.up_to_seq).await?,
                            Body::Ping(p) => {
                                let pong = frame_text(Body::Pong(Pong { t0: p.t0, server_ts: OffsetDateTime::now_utc() }))?;
                                ws.send(Message::Text(pong.into())).await?;
                            }
                            Body::Pong(p) => {
                                handle.status.clock_offset_ms.store(
                                    offset_ms(p.t0, p.server_ts, OffsetDateTime::now_utc()),
                                    Ordering::Relaxed,
                                );
                            }
                            Body::Welcome(_) => {}
                            _ if frame.may_travel(ever_one_instance_proto::link::Direction::Down) => {
                                if events.send(LinkEvent::Down(Box::new(frame), Box::new(raw))).await.is_err() {
                                    return Ok(());
                                }
                            }
                            _ => tracing::warn!(kind = frame.body.kind(), "link: an up frame came down"),
                        }
                    }
                    Message::Close(_) => return Ok(()),
                    _ => {}
                }
            }
            () = handle.outbox.notified() => {
                loop {
                    let frames = store.outbox_after(sent_up_to, 100).await?;
                    if frames.is_empty() {
                        break;
                    }
                    for frame in frames {
                        sent_up_to = frame.seq.unwrap_or(sent_up_to);
                        ws.send(Message::Text(serde_json::to_string(&frame)?.into())).await?;
                    }
                }
            }
            body = nondurable.recv() => {
                let Some(body) = body else { return Ok(()) };
                ws.send(Message::Text(frame_text(body)?.into())).await?;
            }
            _ = ws_ping.tick() => {
                ws.send(Message::Ping(Vec::new().into())).await?;
            }
            _ = clock_ping.tick() => {
                ws.send(Message::Text(frame_text(Body::Ping(Ping { t0: OffsetDateTime::now_utc() }))?.into())).await?;
            }
        }
    }
}

fn frame_text(body: Body) -> anyhow::Result<String> {
    Ok(serde_json::to_string(&frame(body))?)
}

#[cfg(test)]
mod tests {
    use super::{at_least_1_1, offset_ms};

    #[test]
    fn versions_and_offsets() {
        assert!(at_least_1_1("1.1.0") && at_least_1_1("2.0.0") && !at_least_1_1("1.0.9"));
        let t0 = time::OffsetDateTime::UNIX_EPOCH;
        let server = t0 + time::Duration::milliseconds(1_050);
        let received = t0 + time::Duration::milliseconds(100);
        assert_eq!(offset_ms(t0, server, received), 1_000);
    }
}
