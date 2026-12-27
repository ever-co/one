//! The link (spec 025 / H04 decisions 9–11): the agent's one persistent outbound connection to
//! Ever One, carrying commands down and results, events, log batches and metric batches up.
//!
//! - **Transport**: a WebSocket (`ws`); when it cannot be established, the same frames over
//!   plain HTTPS (`poll`, decision 10). The agent tries the WebSocket again every few minutes.
//! - **Liveness**: each side sends a frame (a `ping` when idle) at least as often as `welcome`
//!   says (5 s) and takes the link as lost after hearing nothing for the stated time (15 s).
//! - **Bounded**: two lanes ([`outbox`]); the writer and the reader are separate, so a link that
//!   stops taking frames costs old log batches and never keeps a command from being read.
//! - **Reconnects** back off from 1 s to 60 s with jitter (decision 11).
//! - The frame type `pty` does not exist here: an interactive session arrives as the command
//!   `exec.open` and the agent dials the console relay.

pub mod outbox;
mod poll;
pub mod runtime;
pub mod tasks;
mod ws;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_node_proto::frame::{Bye, Hello, Ping};
use ever_one_node_proto::{Direction, Frame, SUPPORTED};
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub use outbox::Outbox;
pub use runtime::{
    ASK_WITHIN, AskError, Asker, CommandHandler, HandlerFn, Handlers, Runtime, TaskContext,
    deadline, signed_under,
};
pub use tasks::Tasks;

/// Which transport the link uses (`ONE_AGENT_LINK`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Transport {
    /// The WebSocket, falling back to long-poll when it cannot be established (the default).
    #[default]
    Auto,
    /// The WebSocket only.
    WebSocket,
    /// Long-poll only.
    LongPoll,
    /// No link: the agent only runs runner jobs, as before spec 025.
    Off,
}

impl Transport {
    /// Reads `auto`, `ws`, `long-poll` or `off`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "" | "auto" => Some(Self::Auto),
            "ws" | "websocket" => Some(Self::WebSocket),
            "long-poll" | "poll" => Some(Self::LongPoll),
            "off" | "none" => Some(Self::Off),
            _ => None,
        }
    }
}

/// How the link behaves over time. The defaults are the spec's; tests shorten them.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// The first wait before a reconnect.
    pub backoff_min: Duration,
    /// The longest wait before a reconnect.
    pub backoff_max: Duration,
    /// How long the agent waits for `welcome`.
    pub welcome_within: Duration,
    /// WebSocket failures in a row before the fallback is tried.
    pub ws_failures_before_fallback: u32,
    /// How long a fallback session lasts before the WebSocket is tried again.
    pub fallback_session: Duration,
    /// A session that lasted this long was healthy: the back-off starts over.
    pub healthy_after: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            welcome_within: Duration::from_secs(10),
            ws_failures_before_fallback: 2,
            fallback_session: Duration::from_secs(300),
            healthy_after: Duration::from_secs(30),
        }
    }
}

/// Where and as what the link connects.
#[derive(Clone)]
pub struct LinkConfig {
    /// The platform's public URL.
    pub url: String,
    /// The server token.
    pub token: String,
    /// This agent process's boot id.
    pub boot: String,
    /// The agent's role (`node`).
    pub role: String,
    /// The transport.
    pub transport: Transport,
    /// Capability keys reported in `hello`.
    pub capabilities: BTreeMap<String, Value>,
    /// The node's facts, read at each `hello`.
    pub facts: Arc<dyn crate::facts::FactsSource>,
    /// Timing.
    pub timing: Timing,
    /// The node's identity: its certificate and a proof of its key go in every `hello`.
    pub identity: Option<crate::identity::Identity>,
}

impl std::fmt::Debug for LinkConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkConfig")
            .field("url", &self.url)
            .field("token", &"<redacted>")
            .field("boot", &self.boot)
            .field("role", &self.role)
            .field("transport", &self.transport)
            .finish_non_exhaustive()
    }
}

/// A transport failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireError(pub String);

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a transport could not be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConnectError {
    /// The platform refused the server token.
    Unauthorized,
    /// The platform (or a proxy in between) answered the upgrade with this status.
    Refused(u16),
    /// No answer.
    Unreachable(String),
}

/// The sending half of a transport.
#[async_trait]
pub trait FrameTx: Send {
    /// Sends the frames, in order.
    async fn send(&mut self, frames: &[Frame]) -> Result<(), WireError>;
    /// Closes the transport.
    async fn close(&mut self);
}

/// The receiving half of a transport.
#[async_trait]
pub trait FrameRx: Send {
    /// The next frame; `None` when the peer closed.
    async fn recv(&mut self) -> Result<Option<Frame>, WireError>;
}

/// How a session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// The agent is stopping.
    Cancelled,
    /// The link was lost (closed, silent, or it stopped taking frames).
    Lost(String),
    /// One closed the link with a reason.
    Closed(Bye),
    /// The peer broke the protocol.
    Protocol(String),
    /// A fallback session ran its time: try the WebSocket again.
    Rotate,
}

async fn hello(cfg: &LinkConfig, runtime: &Runtime) -> Hello {
    let at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let proven = cfg
        .identity
        .as_ref()
        .and_then(|id| id.hello_proof(&cfg.boot, at_ms));
    let proof_at_ms = proven.is_some().then_some(at_ms);
    let (certificate, proof) = proven.map_or((None, None), |(c, p)| (Some(c), Some(p)));
    Hello {
        protocols: SUPPORTED.to_vec(),
        agent_version: env!("CARGO_PKG_VERSION").to_owned(),
        boot: cfg.boot.clone(),
        role: cfg.role.clone(),
        commands: runtime.commands(),
        capabilities: {
            // The policy's hash, for One to reconcile it at `hello` (spec 025).
            let mut capabilities = cfg.capabilities.clone();
            if let Some(hash) = runtime.policy_hash() {
                capabilities.insert(
                    ever_one_node_proto::policy::POLICY_CAPABILITY.to_owned(),
                    serde_json::Value::String(hash),
                );
            }
            capabilities
        },
        facts: cfg.facts.facts().await,
        dropped: runtime.outbox().drops(),
        certificate,
        proof,
        proof_at_ms,
    }
}

/// The writer: control frames first, then one bulk batch at a time, a `ping` when nothing was
/// sent for `ping_every`. A send that fails or stalls ends it and gives the frames back.
async fn write_loop<T: FrameTx>(
    mut tx: T,
    outbox: Arc<Outbox>,
    ping_every: Duration,
    stall_after: Duration,
    stop: CancellationToken,
    farewell: Arc<Mutex<Option<Bye>>>,
) {
    let mut control = outbox.control_rx.lock().await;
    let mut pings = 0u64;
    let mut batch = outbox.take_retry();
    loop {
        if batch.is_empty() {
            batch = tokio::select! {
                biased;
                () = stop.cancelled() => break,
                first = control.recv() => {
                    let Some(first) = first else { break };
                    let mut frames = vec![first];
                    while frames.len() < 32 {
                        match control.try_recv() {
                            Ok(frame) => frames.push(frame),
                            Err(_) => break,
                        }
                    }
                    // Taken: news queued once may be queued again, whatever becomes of this send.
                    outbox.taken(&frames);
                    frames
                }
                frame = outbox.next_bulk() => vec![frame],
                () = tokio::time::sleep(ping_every) => {
                    pings += 1;
                    vec![Frame::Ping(Ping { seq: pings, at_ms: 0 })]
                }
            };
        }
        if let Ok(Ok(())) = tokio::time::timeout(stall_after, tx.send(&batch)).await {
            outbox.sent(&batch);
            batch.clear();
        } else {
            outbox.requeue(std::mem::take(&mut batch));
            tx.close().await;
            return;
        }
    }
    let bye = farewell
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(bye) = bye {
        let _ = tokio::time::timeout(Duration::from_secs(2), tx.send(&[Frame::Bye(bye)])).await;
    }
    tx.close().await;
}

/// One session over an open transport: `hello`, `welcome`, then frames until it ends.
pub async fn session<T, R>(
    mut tx: T,
    mut rx: R,
    cfg: &LinkConfig,
    runtime: &Arc<Runtime>,
    cancel: &CancellationToken,
    lifetime: Option<Duration>,
) -> End
where
    T: FrameTx + 'static,
    R: FrameRx,
{
    let hello = Frame::Hello(Box::new(hello(cfg, runtime).await));
    match tokio::time::timeout(cfg.timing.welcome_within, tx.send(&[hello])).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return End::Lost(e.0),
        Err(_) => return End::Lost("the link did not take `hello`".into()),
    }
    // `welcome` (or a refusal) is the first thing One says.
    let deadline = Instant::now() + cfg.timing.welcome_within;
    let welcome = loop {
        let got = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                goodbye_early(&mut tx, &mut rx).await;
                return End::Cancelled;
            }
            got = tokio::time::timeout_at(deadline, rx.recv()) => got,
        };
        match got {
            Err(_) => return End::Lost("no `welcome` in time".into()),
            Ok(Err(e)) => return End::Lost(e.0),
            Ok(Ok(None)) => return End::Lost("closed before `welcome`".into()),
            Ok(Ok(Some(Frame::Welcome(welcome)))) => break welcome,
            Ok(Ok(Some(Frame::Bye(bye)))) => return End::Closed(bye),
            Ok(Ok(Some(Frame::Ping(_) | Frame::Unknown(_)))) => {}
            Ok(Ok(Some(other))) => {
                tx.close().await;
                return End::Protocol(format!("`{}` before `welcome`", other.kind()));
            }
        }
    };
    if !SUPPORTED.contains(&welcome.protocol) {
        tx.close().await;
        return End::Protocol(format!("One chose protocol {}", welcome.protocol));
    }
    runtime.welcomed(&welcome);
    // One states the intervals; a nonsensical value is brought into a sane range.
    let ping_every = Duration::from_millis(welcome.ping_every_ms.clamp(50, 60_000));
    let silent_after = Duration::from_millis(
        welcome
            .silent_after_ms
            .clamp(welcome.ping_every_ms.saturating_mul(2).max(100), 600_000),
    );
    tracing::info!(server = %welcome.server, protocol = welcome.protocol, "link: up");

    let stop = CancellationToken::new();
    let farewell = Arc::new(Mutex::new(None));
    let mut writer = tokio::spawn(write_loop(
        tx,
        runtime.outbox().clone(),
        ping_every,
        silent_after,
        stop.clone(),
        farewell.clone(),
    ));
    let rotate_at = lifetime.map(|d| Instant::now() + d);
    let say = |bye: Bye| {
        *farewell.lock().unwrap_or_else(PoisonError::into_inner) = Some(bye);
    };
    let end = loop {
        let got = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                say(Bye::new(Bye::SHUTDOWN, "the agent is stopping"));
                break End::Cancelled;
            }
            _ = &mut writer => break End::Lost("the link stopped taking frames".into()),
            () = async {
                match rotate_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                say(Bye::new("rotate", "trying the WebSocket again"));
                break End::Rotate;
            }
            got = tokio::time::timeout(silent_after, rx.recv()) => got,
        };
        let frame = match got {
            Err(_) => break End::Lost("One has been silent".into()),
            Ok(Err(e)) => break End::Lost(e.0),
            Ok(Ok(None)) => break End::Lost("closed".into()),
            Ok(Ok(Some(frame))) => frame,
        };
        if !frame.may_travel(Direction::Down) {
            say(Bye::new(Bye::PROTOCOL, "a frame that does not travel down"));
            break End::Protocol(format!("One sent `{}`", frame.kind()));
        }
        match frame {
            Frame::Command(command) => runtime.accept(command).await,
            Frame::Reply(reply) => runtime.reply(reply),
            Frame::Bye(bye) => break End::Closed(bye),
            // Any frame counts as liveness; a frame type of a newer One is ignored.
            _ => {}
        }
    };
    stop.cancel();
    stop_writer(&mut writer).await;
    drain(&end, &mut rx).await;
    end
}

/// Lets the writer finish what it sends, for at most 3 s, then cuts it off: what it held is lost
/// with it. News queued once that it held was cleared when it took it ([`Outbox::taken`]), so
/// the next of its kind waits in the lane or may be queued.
async fn stop_writer(writer: &mut tokio::task::JoinHandle<()>) {
    if !writer.is_finished()
        && tokio::time::timeout(Duration::from_secs(3), &mut *writer)
            .await
            .is_err()
    {
        writer.abort();
    }
}

/// Stopping before `welcome`: `hello` is out, so One may already count the link; it hears why
/// it ends, as after `welcome`.
async fn goodbye_early<T: FrameTx, R: FrameRx>(tx: &mut T, rx: &mut R) {
    let bye = Frame::Bye(Bye::new(Bye::SHUTDOWN, "the agent is stopping"));
    let _ = tokio::time::timeout(Duration::from_secs(2), tx.send(&[bye])).await;
    tx.close().await;
    drain(&End::Cancelled, rx).await;
}

/// After a goodbye (`end` is the agent stopping or rotating), reads until One closes too, for a
/// second at most: a socket dropped with unread frames is reset, and a reset can discard the
/// goodbye before One reads it.
async fn drain<R: FrameRx>(end: &End, rx: &mut R) {
    if !matches!(end, End::Cancelled | End::Rotate) {
        return;
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while let Ok(Some(_)) = rx.recv().await {}
    })
    .await;
}

/// Reconnect waits: doubling from the minimum to the maximum, each one spread over its upper
/// half so a fleet does not come back in step.
#[derive(Debug)]
pub(crate) struct Backoff {
    min: Duration,
    max: Duration,
    step: u32,
}

impl Backoff {
    pub(crate) const fn new(min: Duration, max: Duration) -> Self {
        Self { min, max, step: 0 }
    }

    pub(crate) const fn reset(&mut self) {
        self.step = 0;
    }

    /// The next wait, given 64 random bits.
    pub(crate) fn next(&mut self, random: u64) -> Duration {
        let ceiling = self
            .min
            .saturating_mul(1u32.checked_shl(self.step).unwrap_or(u32::MAX))
            .min(self.max);
        self.step = (self.step + 1).min(31);
        let half = ceiling / 2;
        let spread = u64::try_from(half.as_millis()).unwrap_or(u64::MAX);
        half + Duration::from_millis(if spread == 0 {
            0
        } else {
            random % (spread + 1)
        })
    }
}

fn random() -> u64 {
    // The low bits of a fresh ULID are random; the agent has no other use for an RNG.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "the low 64 random bits are what is wanted"
    )]
    let bits = ulid::Ulid::new().random() as u64;
    bits
}

async fn pause(cancel: &CancellationToken, wait: Duration) {
    tokio::select! {
        () = tokio::time::sleep(wait) => {}
        () = cancel.cancelled() => {}
    }
}

/// Keeps the link up until `cancel` fires.
pub async fn run(cfg: LinkConfig, runtime: Arc<Runtime>, cancel: CancellationToken) {
    if cfg.transport == Transport::Off {
        return;
    }
    let timing = cfg.timing;
    let mut backoff = Backoff::new(timing.backoff_min, timing.backoff_max);
    let mut ws_failures = 0u32;
    while !cancel.is_cancelled() {
        let fallback = match cfg.transport {
            Transport::LongPoll => true,
            Transport::Auto => ws_failures >= timing.ws_failures_before_fallback,
            _ => false,
        };
        let started = Instant::now();
        let end = if fallback {
            match poll::open(&cfg) {
                Ok((tx, rx)) => {
                    // Under `auto` a fallback session is bounded: the WebSocket is tried again.
                    let lifetime =
                        (cfg.transport == Transport::Auto).then_some(timing.fallback_session);
                    session(tx, rx, &cfg, &runtime, &cancel, lifetime).await
                }
                Err(e) => End::Lost(e.0),
            }
        } else {
            match ws::connect(&cfg).await {
                Ok((tx, rx)) => {
                    ws_failures = 0;
                    session(tx, rx, &cfg, &runtime, &cancel, None).await
                }
                Err(ConnectError::Unauthorized) => {
                    tracing::error!(
                        "link: the platform refused this server's token; retrying in 30 s"
                    );
                    pause(&cancel, Duration::from_secs(30)).await;
                    continue;
                }
                Err(e) => {
                    ws_failures = ws_failures.saturating_add(1);
                    End::Lost(format!("{e:?}"))
                }
            }
        };
        let healthy = started.elapsed() >= timing.healthy_after;
        if healthy {
            backoff.reset();
        }
        let wait = match &end {
            End::Cancelled => break,
            End::Rotate => {
                // Try the WebSocket once; a failure goes straight back to the fallback.
                ws_failures = timing.ws_failures_before_fallback.saturating_sub(1);
                continue;
            }
            End::Closed(bye) => {
                tracing::info!(code = %bye.code, message = %bye.message, "link: closed by One");
                if bye.code == Bye::IDENTITY
                    && let Some(identity) = &cfg.identity
                {
                    identity.refused();
                }
                bye.retry_after_ms
                    .map_or_else(|| backoff.next(random()), Duration::from_millis)
            }
            End::Lost(why) | End::Protocol(why) => {
                tracing::debug!(%why, fallback, "link: down");
                backoff.next(random())
            }
        };
        pause(&cancel, wait.min(timing.backoff_max)).await;
    }
}
