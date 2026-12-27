//! The console relay: browsers ⇄ one runner agent per session, over `WebSockets`.
//!
//! Lossless while connected and never persisted (plan §3.2): stdout goes into a bounded
//! scrollback ring (replayed to every attaching browser, so re-attach shows what happened) and to
//! every attached browser; stdin and resize come only from browsers allowed to write. The relay
//! lives in the serving process; with several `serve` replicas, route `/rt/console/<id>` with
//! consistent hashing on the path so a session's browsers and runner meet on one pod.
//!
//! Frames are JSON text, the `relay-frame` shape: `stdout`/`stdin` carry base64 `data`,
//! `resize` carries `cols`/`rows` (≤ 1000), `exit` carries `code` + `reason`, `error` a `message`,
//! `log` a structured `entry` or a string `data` (R60: a log line, or a job event such as the
//! push-back result, R64), and the relay adds `presence` (who is watching) and `state`.
//!
//! Console v2 (spec 008): `op` carries a typed op from a writable browser to the runner, and
//! `control` a structured message from the runner to the browsers. The relay governs both
//! ([`crate::v2`]): strict shapes, no content keys, one direction per kind, and an op's
//! idempotency key so a redelivered op reaches the runner once. The latest control state (plan,
//! profile, MCP prompts, validate report, checkpoints, workers) is replayed to browsers that
//! attach later.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};

/// Scrollback kept per session by default (bytes of stdout): 64 KiB (R62). The console's
/// `scrollback_kib` setting changes it (R127).
pub const SCROLLBACK_BYTES: usize = 64 * 1024;
/// `log` frames kept per session for browsers that attach later (the newest win).
pub const KEPT_LOGS: usize = 8;
/// Largest frame accepted from either side.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// Largest terminal grid a resize may ask for.
pub const MAX_GRID: u16 = 1000;
/// How long an op's idempotency key holds: the same op again within it is a redelivery.
pub const OP_WINDOW: Duration = Duration::from_secs(30);
/// Checkpoints and workers kept per session for replay.
pub const KEPT_V2: usize = 32;

/// Ops a session remembers within [`OP_WINDOW`]: past it, new ops are refused until older keys
/// age out (a client sending ops as fast as it can never grows the relay's state).
pub const MAX_RECENT_OPS: usize = 256;

/// What became of a browser's frame ([`Relay::deliver`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Sent on to the runner.
    Taken,
    /// An op already delivered under the same key: it takes effect once.
    Redelivered,
    /// Not sent on. For an op, why (the browser is told); `None` for any other frame.
    Refused(Option<&'static str>),
}

/// One relay frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Frame {
    /// Terminal output (base64).
    Stdout {
        /// Base64 bytes.
        data: String,
    },
    /// Keyboard input (base64).
    Stdin {
        /// Base64 bytes.
        data: String,
    },
    /// The browser's terminal size.
    Resize {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// The program ended.
    Exit {
        /// Exit code.
        code: i32,
        /// `completed`, `crashed`, `closed`.
        reason: String,
    },
    /// Something went wrong (shown in the terminal).
    Error {
        /// What.
        message: String,
    },
    /// A console v2 op was not taken (relay → the browser that sent it; spec 008): its id and
    /// why, never what it said. The page shows it beside the terminal, not in it.
    Refused {
        /// The op's id, as the browser sent it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// Why.
        message: String,
    },
    /// Push the session's content and `.ever/` changes back now, without ending it (R64; browser
    /// → runner, writable viewers only). The runner answers with a `save` log.
    Save,
    /// A log line or a job event (R60; a `LogFrame`), runner or platform →
    /// browsers. `entry` is a structured `LogEntry`, passed on exactly as it came once
    /// its shape is checked (a string `timestamp`, a known `level` and `source`). `data` is a
    /// string: a job event `{"name","data"}` as JSON (the channel binding; the names are
    /// [`ever_one_runner_api::relay_events`]), or a `LogEntry`, written as JSON or, by the
    /// framework's codec, as base64 over JSON (the page reads both). The relay never parses `data`.
    Log {
        /// The structured line, inline.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry: Option<serde_json::Value>,
        /// The encoded line or event.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
    },
    /// Who is attached (relay → browsers).
    Presence {
        /// Viewers.
        viewers: Vec<Viewer>,
    },
    /// A typed console v2 op (browser → runner, writable viewers only; spec 008).
    Op {
        /// The op, as [`crate::v2::Op`] parses it.
        op: serde_json::Value,
        /// The browser's own id for this op (content-free): a redelivery of it collapses, two
        /// different ops never do.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// A console v2 control message (runner → browsers; spec 008).
    Control {
        /// The message, as [`crate::v2::Control`] parses it.
        message: serde_json::Value,
    },
    /// The session's state (relay → browsers): `waiting` (no runner yet), `running`, `ended`.
    State {
        /// State.
        state: String,
        /// Whether *this* browser may type — only in the frame sent to one browser on attach;
        /// broadcast state changes leave it out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        writable: Option<bool>,
    },
}

/// The `log` frame agents send until every relay reads the R60 shape
/// (`{"kind":"log","entry":"<name>","data":{…}}`): readers change before writers, since BYO
/// servers and runner images can be newer or older than the platform. It is read as the event it
/// is, so browsers only ever see the R60 shape. Remove one release after agents send that shape.
#[derive(Deserialize)]
struct LegacyLog {
    kind: String,
    entry: String,
    #[serde(default)]
    data: serde_json::Value,
}

impl Frame {
    /// A job event on the `data` carrier: `{"name": name, "data": data}`.
    #[must_use]
    pub fn event(name: &str, data: serde_json::Value) -> Self {
        let mut event = serde_json::Map::new();
        event.insert("name".into(), name.into());
        event.insert("data".into(), data);
        Self::Log {
            entry: None,
            data: Some(serde_json::Value::Object(event).to_string()),
        }
    }

    /// Parses a frame, refusing oversized or out-of-range ones, and a `log` with neither carrier
    /// or an `entry` that is not a log line. An agent's `{entry: <name>}` note
    /// is read as the event it is.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > MAX_FRAME_BYTES {
            return None;
        }
        let Ok(frame) = serde_json::from_str::<Self>(text) else {
            return Self::legacy_log(text);
        };
        match &frame {
            Self::Resize { cols, rows }
                if *cols == 0 || *rows == 0 || *cols > MAX_GRID || *rows > MAX_GRID =>
            {
                None
            }
            Self::Log {
                entry: None,
                data: None,
            } => None,
            Self::Log {
                entry: Some(entry), ..
            } if !is_log_entry(entry) => Self::legacy_log(text),
            _ => Some(frame),
        }
    }

    /// An agent's `log{entry: <name>, data: {…}}`, as [`Frame::event`].
    fn legacy_log(text: &str) -> Option<Self> {
        let old: LegacyLog = serde_json::from_str(text).ok()?;
        let data = match old.data {
            serde_json::Value::Null => serde_json::json!({}),
            data @ serde_json::Value::Object(_) => data,
            _ => return None,
        };
        (old.kind == "log" && !old.entry.is_empty()).then(|| Self::event(&old.entry, data))
    }

    /// The wire form.
    #[must_use]
    pub fn to_text(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// Whether an inline `entry` has the shape of a log line, as the page reads it: an object with a
/// string `timestamp`, and a `level` and a `source` the logs contract
/// names. Nothing else is checked or rebuilt, so a `sessionId` and fields newer than this
/// relay pass through, and no default is filled in.
fn is_log_entry(entry: &serde_json::Value) -> bool {
    entry
        .get("timestamp")
        .is_some_and(serde_json::Value::is_string)
        && entry
            .get("level")
            .is_some_and(|l| ever_one_logs_api::Level::deserialize(l).is_ok())
        && entry
            .get("source")
            .is_some_and(|s| ever_one_logs_api::Source::deserialize(s).is_ok())
}

/// An attached person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Viewer {
    /// Account id.
    pub account: String,
    /// Display name.
    pub name: String,
    /// Avatar.
    pub avatar_url: Option<String>,
    /// Typing allowed.
    pub writable: bool,
}

struct Session {
    scrollback: VecDeque<u8>,
    to_browsers: broadcast::Sender<Frame>,
    to_runner: Option<mpsc::Sender<Frame>>,
    viewers: HashMap<u64, Viewer>,
    /// The latest size a writer's terminal asked for: a runner that attaches later starts with it
    /// rather than the PTY's default 80×24 (R102).
    size: Option<(u16, u16)>,
    ended: Option<Frame>,
    /// The newest `log` frames, replayed to browsers that attach later.
    logs: VecDeque<Frame>,
    runner_seen: bool,
    /// Which runner connection is current: a replaced connection must not detach its successor.
    runner_generation: u64,
    /// Ops seen lately, by idempotency key, and the same keys oldest first (for pruning).
    recent_ops: HashMap<String, Instant>,
    op_order: VecDeque<(Instant, String)>,
    /// The latest control message of each single-state kind (plan, profile, mcp, validate).
    controls: HashMap<&'static str, Frame>,
    /// Checkpoints (newest last, one per id) and workers (in the order they first reported),
    /// by id.
    checkpoints: VecDeque<(String, Frame)>,
    workers: VecDeque<(String, Frame)>,
}

impl Session {
    fn new() -> Self {
        Self {
            scrollback: VecDeque::new(),
            to_browsers: broadcast::channel(1024).0,
            to_runner: None,
            viewers: HashMap::new(),
            size: None,
            ended: None,
            logs: VecDeque::new(),
            runner_seen: false,
            runner_generation: 0,
            recent_ops: HashMap::new(),
            op_order: VecDeque::new(),
            controls: HashMap::new(),
            checkpoints: VecDeque::new(),
            workers: VecDeque::new(),
        }
    }

    /// The control state a browser attaching now should see.
    fn control_replay(&self) -> Vec<Frame> {
        let mut out: Vec<Frame> = ["profile", "mcp", "plan", "validate"]
            .iter()
            .filter_map(|k| self.controls.get(k).cloned())
            .collect();
        out.extend(self.checkpoints.iter().map(|(_, f)| f.clone()));
        out.extend(self.workers.iter().map(|(_, f)| f.clone()));
        out
    }

    fn presence(&self) -> Frame {
        let mut viewers: Vec<Viewer> = self.viewers.values().cloned().collect();
        viewers.sort_by(|a, b| a.account.cmp(&b.account));
        viewers.dedup_by(|a, b| a.account == b.account);
        Frame::Presence { viewers }
    }
}

/// All sessions in this process.
#[derive(Clone)]
pub struct Relay {
    sessions: Arc<Mutex<HashMap<String, Session>>>,
    next_client: Arc<std::sync::atomic::AtomicU64>,
    scrollback: usize,
}

impl Default for Relay {
    fn default() -> Self {
        Self::with_scrollback(SCROLLBACK_BYTES)
    }
}

/// A browser's attachment.
pub struct BrowserLink {
    /// Replay first: scrollback (base64 stdout) and, if over, the exit frame.
    pub replay: Vec<Frame>,
    /// Then live frames.
    pub live: broadcast::Receiver<Frame>,
    /// Where this browser's input goes (when writable and a runner is connected).
    pub client: u64,
}

impl Relay {
    /// A fresh relay.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A fresh relay keeping `bytes` of scrollback per session.
    #[must_use]
    pub fn with_scrollback(bytes: usize) -> Self {
        Self {
            sessions: Arc::default(),
            next_client: Arc::default(),
            scrollback: bytes.max(1),
        }
    }

    fn with<T>(&self, f: impl FnOnce(&mut HashMap<String, Session>) -> T) -> T {
        f(&mut self.sessions.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Attaches a browser.
    #[must_use]
    pub fn attach_browser(&self, session: &str, viewer: Viewer) -> BrowserLink {
        use base64::Engine as _;
        let client = self
            .next_client
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.with(|map| {
            let s = map.entry(session.to_owned()).or_insert_with(Session::new);
            let writable = viewer.writable;
            s.viewers.insert(client, viewer);
            let mut replay = Vec::new();
            replay.push(Frame::State {
                state: if s.ended.is_some() {
                    "ended"
                } else if s.to_runner.is_some() {
                    "running"
                } else {
                    "waiting"
                }
                .into(),
                writable: Some(writable),
            });
            if !s.scrollback.is_empty() {
                let (a, b) = s.scrollback.as_slices();
                let mut bytes = a.to_vec();
                bytes.extend_from_slice(b);
                replay.push(Frame::Stdout {
                    data: base64::engine::general_purpose::STANDARD.encode(bytes),
                });
            }
            replay.extend(s.logs.iter().cloned());
            replay.extend(s.control_replay());
            if let Some(end) = &s.ended {
                replay.push(end.clone());
            }
            let live = s.to_browsers.subscribe();
            let _ = s.to_browsers.send(s.presence());
            BrowserLink {
                replay,
                live,
                client,
            }
        })
    }

    /// Detaches a browser.
    pub fn detach_browser(&self, session: &str, client: u64) {
        self.with(|map| {
            if let Some(s) = map.get_mut(session) {
                s.viewers.remove(&client);
                let _ = s.to_browsers.send(s.presence());
            }
        });
    }

    /// How many browsers are attached.
    #[must_use]
    pub fn viewers(&self, session: &str) -> usize {
        self.with(|map| map.get(session).map_or(0, |s| s.viewers.len()))
    }

    /// Forwards a browser frame to the runner if that browser may write. Returns false when the
    /// frame was not sent on (see [`Relay::deliver`]).
    #[must_use]
    pub fn from_browser(&self, session: &str, client: u64, frame: Frame) -> bool {
        self.deliver(session, client, frame) == Delivery::Taken
    }

    /// Forwards a browser frame to the runner if that browser may write, and says what became of
    /// it. An op is parsed strictly and sent on in its normal form; it needs a running session and
    /// a connected runner, and counts as delivered (its idempotency key is kept) only once the
    /// runner's queue took it, so a refused op can be sent again. A browser never sends
    /// `control`: those come from the runner only.
    ///
    /// Readiness gates the rest (055 FR-005, R102): until the runner is connected, input and
    /// `save` are refused, never dropped as if taken, and the browser has been told `waiting`. A
    /// resize is always taken: it is kept and sent to the runner when it attaches.
    #[must_use]
    pub fn deliver(&self, session: &str, client: u64, frame: Frame) -> Delivery {
        let (frame, key) = match frame {
            Frame::Stdin { .. } | Frame::Resize { .. } | Frame::Save => (frame, None),
            Frame::Op { op, id } => {
                let Some(parsed) = crate::v2::Op::parse(&op) else {
                    tracing::info!(session, "console: an op was refused at the boundary");
                    return Delivery::Refused(Some("that console action is not valid"));
                };
                // The browser's id keeps two ops apart: without one, distinct ops would merge.
                if !id.as_deref().is_some_and(crate::v2::valid_op_id) {
                    return Delivery::Refused(Some("that console action has no valid id"));
                }
                let key = parsed.idempotency_key_for(session, id.as_deref());
                let op = serde_json::to_value(&parsed).unwrap_or_default();
                (Frame::Op { op, id: None }, Some(key))
            }
            _ => return Delivery::Refused(None),
        };
        let op = key.is_some();
        let refused = |why: &'static str| Delivery::Refused(op.then_some(why));
        self.with(|map| {
            let Some(s) = map.get_mut(session) else {
                return refused("the session is not running here");
            };
            if !s.viewers.get(&client).is_some_and(|v| v.writable) {
                return refused("only the session's writers can act on it");
            }
            let Some(key) = key else {
                if let Frame::Resize { cols, rows } = &frame {
                    s.size = Some((*cols, *rows));
                }
                return match &s.to_runner {
                    Some(tx) => {
                        let _ = tx.try_send(frame);
                        Delivery::Taken
                    }
                    None if matches!(frame, Frame::Resize { .. }) => Delivery::Taken,
                    None => Delivery::Refused(None),
                };
            };
            if s.ended.is_some() {
                return refused("the session has ended");
            }
            let now = Instant::now();
            while let Some((at, _)) = s.op_order.front() {
                if now.duration_since(*at) < OP_WINDOW {
                    break;
                }
                if let Some((_, old)) = s.op_order.pop_front() {
                    s.recent_ops.remove(&old);
                }
            }
            if s.recent_ops.contains_key(&key) {
                return Delivery::Redelivered;
            }
            if s.recent_ops.len() >= MAX_RECENT_OPS {
                return refused("too many console actions at once; try again shortly");
            }
            let Some(tx) = &s.to_runner else {
                return refused("the console is not connected yet; try again");
            };
            if tx.try_send(frame).is_err() {
                return refused("the console is busy; try again");
            }
            s.op_order.push_back((now, key.clone()));
            s.recent_ops.insert(key, now);
            Delivery::Taken
        })
    }

    /// Connects the runner; returns its connection's generation and where its input arrives. A
    /// second runner connection replaces the first (whose input channel then closes). The
    /// terminal's size, when a writer already sent one, is the first thing the runner hears.
    #[must_use]
    pub fn attach_runner(&self, session: &str) -> (u64, mpsc::Receiver<Frame>) {
        let (tx, rx) = mpsc::channel(1024);
        let generation = self.with(|map| {
            let s = map.entry(session.to_owned()).or_insert_with(Session::new);
            if let Some((cols, rows)) = s.size {
                let _ = tx.try_send(Frame::Resize { cols, rows });
            }
            s.to_runner = Some(tx);
            s.runner_seen = true;
            s.runner_generation += 1;
            // A runner back within the grace of an ended session reports only; the page keeps
            // showing the end.
            if s.ended.is_none() {
                let _ = s.to_browsers.send(Frame::State {
                    state: "running".into(),
                    writable: None,
                });
            }
            s.runner_generation
        });
        (generation, rx)
    }

    /// The runner connection `generation` went away (it may come back). A connection that was
    /// already replaced changes nothing.
    pub fn detach_runner(&self, session: &str, generation: u64) {
        self.with(|map| {
            if let Some(s) = map.get_mut(session) {
                if s.runner_generation != generation {
                    return;
                }
                s.to_runner = None;
                if s.ended.is_none() {
                    let _ = s.to_browsers.send(Frame::State {
                        state: "waiting".into(),
                        writable: None,
                    });
                }
            }
        });
    }

    /// A frame from the runner: stdout is recorded and fanned out; exit is pinned. A control
    /// message is governed ([`crate::v2::Control::parse`]); the accepted one is returned, for the
    /// session's primitive state (R66), and a refused one is dropped.
    pub fn from_runner(&self, session: &str, frame: Frame) -> Option<crate::v2::Control> {
        use base64::Engine as _;
        let keep = self.scrollback;
        let (frame, accepted) = match frame {
            Frame::Control { message } => {
                let Some(control) = crate::v2::Control::parse(&message) else {
                    tracing::info!(
                        session,
                        "console: a control message was refused at the boundary"
                    );
                    return None;
                };
                let message = serde_json::to_value(&control).unwrap_or_default();
                (Frame::Control { message }, Some(control))
            }
            other => (other, None),
        };
        self.with(|map| {
            let s = map.entry(session.to_owned()).or_insert_with(Session::new);
            match &frame {
                Frame::Stdout { data } => {
                    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) {
                        s.scrollback.extend(bytes);
                        let over = s.scrollback.len().saturating_sub(keep);
                        s.scrollback.drain(..over);
                    }
                }
                // The first exit wins: a session the platform ended stays `closed` when the
                // runner's own exit arrives afterwards.
                Frame::Exit { .. } => {
                    if s.ended.is_some() {
                        return;
                    }
                    s.ended = Some(frame.clone());
                }
                Frame::Log { .. } => {
                    s.logs.push_back(frame.clone());
                    while s.logs.len() > KEPT_LOGS {
                        s.logs.pop_front();
                    }
                }
                Frame::Error { .. } => {}
                Frame::Control { .. } => match accepted.as_ref() {
                    Some(crate::v2::Control::Checkpoint(c)) => {
                        s.checkpoints.retain(|(id, _)| id != &c.checkpoint_id);
                        s.checkpoints
                            .push_back((c.checkpoint_id.clone(), frame.clone()));
                        while s.checkpoints.len() > KEPT_V2 {
                            s.checkpoints.pop_front();
                        }
                    }
                    // A worker's update keeps its place.
                    Some(crate::v2::Control::Worker(w)) => {
                        if let Some(slot) = s.workers.iter_mut().find(|(id, _)| id == &w.worker_id)
                        {
                            slot.1 = frame.clone();
                        } else {
                            s.workers.push_back((w.worker_id.clone(), frame.clone()));
                            while s.workers.len() > KEPT_V2 {
                                s.workers.pop_front();
                            }
                        }
                    }
                    Some(
                        c @ (crate::v2::Control::Plan(_)
                        | crate::v2::Control::Profile(_)
                        | crate::v2::Control::Mcp(_)
                        | crate::v2::Control::Validate(_)),
                    ) => {
                        s.controls.insert(c.kind(), frame.clone());
                    }
                    _ => {}
                },
                _ => return,
            }
            let _ = s.to_browsers.send(frame);
        });
        accepted
    }

    /// A `log` frame from the platform side (R60: why the platform ended a session), kept and
    /// fanned out like the runner's own notes. Any other frame is ignored. Best effort: with
    /// several replicas it reaches the browsers attached to this one.
    pub fn note(&self, session: &str, frame: Frame) {
        if matches!(frame, Frame::Log { .. }) {
            let _ = self.from_runner(session, frame);
        }
    }

    /// Ends a session from the platform side (kill): browsers see `exit closed`, the runner is
    /// told to stop. A session that already ended keeps its real exit (`completed`, `crashed`):
    /// the first exit wins.
    pub fn end(&self, session: &str) {
        self.with(|map| {
            let s = map.entry(session.to_owned()).or_insert_with(Session::new);
            if s.ended.is_some() {
                return;
            }
            let exit = Frame::Exit {
                code: 0,
                reason: "closed".into(),
            };
            if let Some(tx) = &s.to_runner {
                let _ = tx.try_send(exit.clone());
            }
            s.ended = Some(exit.clone());
            let _ = s.to_browsers.send(exit);
        });
    }

    /// Forgets ended sessions nobody is watching.
    #[must_use]
    pub fn sweep(&self) -> usize {
        self.with(|map| {
            let before = map.len();
            map.retain(|_, s| s.ended.is_none() || !s.viewers.is_empty() || s.to_runner.is_some());
            before - map.len()
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use base64::Engine as _;

    use super::{Delivery, Frame, Relay, SCROLLBACK_BYTES, Viewer};

    fn viewer(writable: bool) -> Viewer {
        Viewer {
            account: "a".into(),
            name: "Ana".into(),
            avatar_url: None,
            writable,
        }
    }

    fn b64(s: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    #[tokio::test]
    async fn reattach_replays_scrollback_and_the_exit() {
        let relay = Relay::new();
        let _runner = relay.attach_runner("s");
        relay.from_runner(
            "s",
            Frame::Stdout {
                data: b64(b"hello "),
            },
        );
        relay.from_runner(
            "s",
            Frame::Stdout {
                data: b64(b"world"),
            },
        );
        relay.from_runner(
            "s",
            Frame::Exit {
                code: 0,
                reason: "completed".into(),
            },
        );
        let link = relay.attach_browser("s", viewer(true));
        assert!(matches!(&link.replay[0], Frame::State { state, .. } if state == "ended"));
        assert_eq!(
            link.replay[1],
            Frame::Stdout {
                data: b64(b"hello world")
            }
        );
        assert!(matches!(link.replay[2], Frame::Exit { .. }));
    }

    #[tokio::test]
    async fn read_only_viewers_cannot_type() {
        let relay = Relay::new();
        let (_, mut runner) = relay.attach_runner("s");
        let reader = relay.attach_browser("s", viewer(false));
        let writer = relay.attach_browser("s", viewer(true));
        assert!(!relay.from_browser(
            "s",
            reader.client,
            Frame::Stdin {
                data: b64(b"rm -rf /")
            }
        ));
        assert!(relay.from_browser("s", writer.client, Frame::Stdin { data: b64(b"ls\r") }));
        assert_eq!(
            runner.recv().await.unwrap(),
            Frame::Stdin { data: b64(b"ls\r") }
        );
        assert!(!relay.from_browser(
            "s",
            writer.client,
            Frame::Exit {
                code: 0,
                reason: "x".into()
            }
        ));
        // R64: saving mid-session is the writers' too.
        assert!(!relay.from_browser("s", reader.client, Frame::Save));
        assert!(relay.from_browser("s", writer.client, Frame::Save));
        assert_eq!(runner.recv().await.unwrap(), Frame::Save);
        assert_eq!(Frame::Save.to_text(), r#"{"kind":"save"}"#);
        assert_eq!(Frame::parse(r#"{"kind":"save"}"#), Some(Frame::Save));
    }

    #[tokio::test]
    async fn an_op_counts_only_once_a_running_runner_takes_it() {
        let relay = Relay::new();
        let writer = relay.attach_browser("s", viewer(true));
        let validate = || Frame::Op {
            op: serde_json::json!({ "kind": "teach", "verb": "validate" }),
            id: Some("v1".into()),
        };
        assert!(matches!(
            relay.deliver("s", writer.client, validate()),
            Delivery::Refused(Some(_))
        ));
        let (_, mut runner) = relay.attach_runner("s");
        assert_eq!(
            relay.deliver("s", writer.client, validate()),
            Delivery::Taken,
            "an op no runner took can be sent again"
        );
        assert!(matches!(runner.recv().await.unwrap(), Frame::Op { .. }));
        // A client sending ops as fast as it can is held at the cap.
        for n in 0..super::MAX_RECENT_OPS {
            let op = Frame::Op {
                op: serde_json::json!({ "kind": "teach", "verb": "validate" }),
                id: Some(format!("burst-{n}")),
            };
            let _ = relay.deliver("s", writer.client, op);
            let _ = runner.try_recv();
        }
        let over = Frame::Op {
            op: serde_json::json!({ "kind": "teach", "verb": "validate" }),
            id: Some("one-too-many".into()),
        };
        assert!(matches!(
            relay.deliver("s", writer.client, over),
            Delivery::Refused(Some(_))
        ));
        relay.end("s");
        let again = Frame::Op {
            op: serde_json::json!({ "kind": "teach", "verb": "validate" }),
            id: Some("v2".into()),
        };
        assert_eq!(
            relay.deliver("s", writer.client, again),
            Delivery::Refused(Some("the session has ended"))
        );
    }

    #[tokio::test]
    async fn the_v2_channel_is_governed_both_ways() {
        let relay = Relay::new();
        let (_, mut runner) = relay.attach_runner("s");
        let reader = relay.attach_browser("s", viewer(false));
        let writer = relay.attach_browser("s", viewer(true));
        let plan = || Frame::Op {
            op: serde_json::json!({ "kind": "plan", "intent": "a careers page" }),
            id: Some("op1".into()),
        };
        // Ops: writers only, strict, and once per idempotency key.
        assert!(!relay.from_browser("s", reader.client, plan()));
        assert!(relay.from_browser("s", writer.client, plan()));
        assert!(matches!(runner.recv().await.unwrap(), Frame::Op { .. }));
        assert_eq!(
            relay.deliver("s", writer.client, plan()),
            Delivery::Redelivered,
            "a redelivered plan takes effect once"
        );
        let another = Frame::Op {
            op: serde_json::json!({ "kind": "plan", "intent": "a blog" }),
            id: Some("op2".into()),
        };
        assert!(
            relay.from_browser("s", writer.client, another),
            "a different plan is not a redelivery"
        );
        assert!(matches!(runner.recv().await.unwrap(), Frame::Op { .. }));
        let unnamed = Frame::Op {
            op: serde_json::json!({ "kind": "plan", "intent": "x" }),
            id: None,
        };
        assert_eq!(
            relay.deliver("s", writer.client, unnamed),
            Delivery::Refused(Some("that console action has no valid id"))
        );
        let leaky = Frame::Op {
            op: serde_json::json!({ "kind": "plan", "intent": "x", "html": "<p>" }),
            id: Some("op3".into()),
        };
        assert_eq!(
            relay.deliver("s", writer.client, leaky),
            Delivery::Refused(Some("that console action is not valid"))
        );
        // A browser never sends control messages: a hook decision is the job's.
        let hook = Frame::Control {
            message: serde_json::json!({ "kind": "hook", "payload": {
                "sessionId": "s", "event": "PreToolUse", "decision": "allow" } }),
        };
        assert!(!relay.from_browser("s", writer.client, hook.clone()));

        // Control messages from the runner: governed, fanned out, kept for replay.
        let mut live = relay.attach_browser("s", viewer(true)).live;
        assert!(
            relay.from_runner("s", hook).is_some(),
            "the runner may report a hook"
        );
        let profile = Frame::Control {
            message: serde_json::json!({ "kind": "profile", "payload": {
                "sessionId": "s", "profileName": "staging" } }),
        };
        assert!(relay.from_runner("s", profile).is_some());
        let leak = Frame::Control {
            message: serde_json::json!({ "kind": "validate", "payload": {
                "schemaErrors": [], "staleFacts": [], "contradictions": [], "mutated": false,
                "fileContents": "secret" } }),
        };
        assert!(
            relay.from_runner("s", leak).is_none(),
            "content never crosses"
        );
        let mut kinds = Vec::new();
        while let Ok(f) = live.try_recv() {
            if let Frame::Control { message } = f {
                kinds.push(message["kind"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(kinds, ["hook", "profile"]);
        let late = relay.attach_browser("s", viewer(false));
        assert!(
            late.replay
                .iter()
                .any(|f| matches!(f, Frame::Control { message } if message["kind"] == "profile")),
            "a browser attaching later sees the active profile"
        );
    }

    #[test]
    fn scrollback_is_bounded_and_frames_are_checked() {
        let relay = Relay::new();
        let big = vec![b'x'; SCROLLBACK_BYTES + 10];
        relay.from_runner("s", Frame::Stdout { data: b64(&big) });
        let link = relay.attach_browser("s", viewer(true));
        let Frame::Stdout { data } = &link.replay[1] else {
            panic!()
        };
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap()
                .len(),
            SCROLLBACK_BYTES
        );
        assert!(Frame::parse(r#"{"kind":"resize","cols":5000,"rows":20}"#).is_none());
        assert!(Frame::parse(r#"{"kind":"resize","cols":80,"rows":24}"#).is_some());
        assert!(Frame::parse("not json").is_none());
    }

    #[test]
    fn scrollback_is_64_kib_and_logs_replay_before_the_exit() {
        assert_eq!(SCROLLBACK_BYTES, 64 * 1024, "R62");
        let relay = Relay::new();
        for n in 0..12 {
            relay.from_runner(
                "s",
                Frame::event("push-back", serde_json::json!({ "ok": true, "n": n })),
            );
        }
        relay.from_runner(
            "s",
            Frame::Exit {
                code: 0,
                reason: "completed".into(),
            },
        );
        let link = relay.attach_browser("s", viewer(false));
        let logs: Vec<&Frame> = link
            .replay
            .iter()
            .filter(|f| matches!(f, Frame::Log { .. }))
            .collect();
        assert_eq!(logs.len(), super::KEPT_LOGS, "bounded");
        let Frame::Log {
            data: Some(data), ..
        } = logs[logs.len() - 1]
        else {
            panic!()
        };
        let event: serde_json::Value = serde_json::from_str(data).unwrap();
        assert_eq!(event["data"]["n"], 11, "the newest are kept");
        assert!(
            matches!(link.replay.last(), Some(Frame::Exit { .. })),
            "logs come before the end"
        );
    }

    #[test]
    fn log_frames_take_both_carriers() {
        // The structured entry inline.
        let inline = r#"{"kind":"log","entry":{"requestId":"r1","route":"/jobs","tier":"cached",
            "cacheHit":true,"provenance":{},"timestamp":"2026-10-21T10:00:00Z","level":"info",
            "source":"runtime","message":"warm"}}"#;
        let Some(Frame::Log {
            entry: Some(entry),
            data: None,
        }) = Frame::parse(inline)
        else {
            panic!("an inline entry parses")
        };
        assert_eq!(entry["message"], "warm");
        // A JSON string, never parsed by the relay.
        assert_eq!(
            Frame::parse(r#"{"kind":"log","data":"{\"name\":\"save\",\"data\":{}}"}"#),
            Some(Frame::Log {
                entry: None,
                data: Some(r#"{"name":"save","data":{}}"#.into())
            })
        );
        assert!(
            Frame::parse(r#"{"kind":"log","data":"not json either"}"#).is_some(),
            "the relay never interprets payloads"
        );
        for refused in [
            r#"{"kind":"log"}"#,
            r#"{"kind":"log","entry":null,"data":null}"#,
            r#"{"kind":"log","data":{"ok":true}}"#,
            r#"{"kind":"log","data":7}"#,
            r#"{"kind":"log","entry":{"level":"info"}}"#,
            r#"{"kind":"log","entry":{"timestamp":"x","level":"loud","source":"runtime"}}"#,
            r#"{"kind":"log","entry":{"timestamp":7,"level":"info","source":"runtime"}}"#,
            r#"{"kind":"log","entry":["info"]}"#,
        ] {
            assert_eq!(Frame::parse(refused), None, "{refused}");
        }
    }

    #[test]
    fn an_inline_entry_passes_through_as_sent() {
        // A `sessionId`, a timestamp in any string form, no request fields: browsers get
        // what the runner sent, with nothing dropped and no default filled in.
        let sent = serde_json::json!({ "kind": "log", "entry": {
            "timestamp": "2026-10-21 10:00:00", "level": "warn", "source": "console",
            "message": "slow", "sessionId": "s1", "newerField": { "x": 1 } } });
        let frame = Frame::parse(&sent.to_string()).expect("a valid entry");
        let wire: serde_json::Value = serde_json::from_str(&frame.to_text()).unwrap();
        assert_eq!(wire, sent);
        assert!(wire["entry"].get("tier").is_none(), "{wire}");
    }

    #[test]
    fn agent_notes_are_normalized() {
        assert_eq!(
            Frame::parse(
                r#"{"kind":"log","entry":"push-back","data":{"ok":true,"result":"pushed"}}"#
            ),
            Some(Frame::event(
                "push-back",
                serde_json::json!({ "ok": true, "result": "pushed" })
            ))
        );
        assert_eq!(
            Frame::parse(r#"{"kind":"log","entry":"save"}"#),
            Some(Frame::event("save", serde_json::json!({})))
        );
        assert_eq!(
            Frame::parse(r#"{"kind":"log","entry":"save","data":[1]}"#),
            None,
            "an event's facts are an object"
        );
        assert_eq!(Frame::parse(r#"{"kind":"stdout","entry":"save"}"#), None);
    }

    #[test]
    fn absent_carriers_are_not_serialized() {
        let event = Frame::event("ended", serde_json::json!({ "why": "idle" }));
        let wire: serde_json::Value = serde_json::from_str(&event.to_text()).unwrap();
        assert_eq!(wire["kind"], "log");
        assert!(wire.get("entry").is_none(), "{wire}");
        let inner: serde_json::Value =
            serde_json::from_str(wire["data"].as_str().expect("a JSON string")).unwrap();
        assert_eq!(
            inner,
            serde_json::json!({ "name": "ended", "data": { "why": "idle" } })
        );
        assert_eq!(Frame::parse(&event.to_text()), Some(event));
    }

    #[tokio::test]
    async fn platform_notes_are_kept_and_fanned_out() {
        let relay = Relay::new();
        let mut live = relay.attach_browser("s", viewer(false)).live;
        relay.note(
            "s",
            Frame::event("ended", serde_json::json!({ "why": "idle" })),
        );
        relay.note("s", Frame::Stdout { data: b64(b"no") });
        relay.end("s");
        assert!(matches!(live.try_recv(), Ok(Frame::Presence { .. })));
        assert!(matches!(live.try_recv(), Ok(Frame::Log { .. })));
        assert!(
            matches!(live.try_recv(), Ok(Frame::Exit { .. })),
            "a note is a log, nothing else"
        );
        let late = relay.attach_browser("s", viewer(false));
        let kinds: Vec<&str> = late
            .replay
            .iter()
            .map(|f| match f {
                Frame::Log { .. } => "log",
                Frame::Exit { .. } => "exit",
                Frame::State { .. } => "state",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["state", "log", "exit"], "why, then the end");
    }

    #[tokio::test]
    async fn a_browser_cannot_type_before_the_runner_is_ready() {
        let relay = Relay::new();
        let writer = relay.attach_browser("s", viewer(true));
        assert!(
            matches!(&writer.replay[0], Frame::State { state, .. } if state == "waiting"),
            "not ready is said, distinctly"
        );
        // Refused, not swallowed as if taken (055: never a dead channel).
        assert_eq!(
            relay.deliver(
                "s",
                writer.client,
                Frame::Stdin {
                    data: b64(b"early")
                }
            ),
            Delivery::Refused(None)
        );
        assert_eq!(
            relay.deliver("s", writer.client, Frame::Save),
            Delivery::Refused(None)
        );
        let (generation, mut runner) = relay.attach_runner("s");
        assert!(relay.from_browser("s", writer.client, Frame::Stdin { data: b64(b"late") }));
        assert_eq!(
            runner.recv().await.unwrap(),
            Frame::Stdin { data: b64(b"late") },
            "nothing typed before ready reaches the program later"
        );
        assert!(
            runner.try_recv().is_err(),
            "nor after it: `early` and the save are gone"
        );
        relay.detach_runner("s", generation);
        assert!(!relay.from_browser("s", writer.client, Frame::Stdin { data: b64(b"x") }));
    }

    #[tokio::test]
    async fn the_size_reaches_a_runner_that_attaches_later() {
        let relay = Relay::new();
        let reader = relay.attach_browser("s", viewer(false));
        let writer = relay.attach_browser("s", viewer(true));
        assert!(!relay.from_browser("s", reader.client, Frame::Resize { cols: 50, rows: 10 }));
        assert!(
            relay.from_browser(
                "s",
                writer.client,
                Frame::Resize {
                    cols: 120,
                    rows: 40
                }
            ),
            "kept for the runner"
        );
        let (_, mut runner) = relay.attach_runner("s");
        assert_eq!(
            runner.try_recv().unwrap(),
            Frame::Resize {
                cols: 120,
                rows: 40
            },
            "the PTY starts at the writer's size, not 80×24"
        );
        // A reconnecting runner hears the latest size again.
        assert!(relay.from_browser("s", writer.client, Frame::Resize { cols: 90, rows: 30 }));
        let _ = runner.try_recv();
        let (_, mut again) = relay.attach_runner("s");
        assert_eq!(
            again.try_recv().unwrap(),
            Frame::Resize { cols: 90, rows: 30 }
        );
    }

    #[tokio::test]
    async fn a_replaced_runner_does_not_detach_its_successor() {
        let relay = Relay::new();
        let (first, _old) = relay.attach_runner("s");
        let (_second, mut new) = relay.attach_runner("s");
        relay.detach_runner("s", first);
        let writer = relay.attach_browser("s", viewer(true));
        assert!(relay.from_browser("s", writer.client, Frame::Stdin { data: b64(b"x") }));
        assert!(matches!(new.try_recv(), Ok(Frame::Stdin { .. })));
    }

    #[tokio::test]
    async fn a_platform_end_never_overwrites_the_programs_exit() {
        let relay = Relay::new();
        let _runner = relay.attach_runner("s");
        relay.from_runner(
            "s",
            Frame::Exit {
                code: 0,
                reason: "completed".into(),
            },
        );
        relay.end("s");
        let link = relay.attach_browser("s", viewer(true));
        assert!(
            link.replay
                .iter()
                .any(|f| matches!(f, Frame::Exit { reason, .. } if reason == "completed"))
        );
    }

    #[test]
    fn scrollback_size_is_configurable() {
        use base64::Engine as _;
        let relay = Relay::with_scrollback(1024);
        let big = vec![b'y'; 4096];
        relay.from_runner(
            "s",
            Frame::Stdout {
                data: base64::engine::general_purpose::STANDARD.encode(&big),
            },
        );
        let link = relay.attach_browser("s", viewer(true));
        let kept: usize = link
            .replay
            .iter()
            .filter_map(|f| match f {
                Frame::Stdout { data } => base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .ok()
                    .map(|b| b.len()),
                _ => None,
            })
            .sum();
        assert_eq!(kept, 1024, "R127");
    }

    #[tokio::test]
    async fn a_runner_back_after_the_end_does_not_say_running() {
        let relay = Relay::new();
        let mut link = relay.attach_browser("s", viewer(true));
        relay.end("s");
        let _runner = relay.attach_runner("s");
        let mut seen = Vec::new();
        while let Ok(frame) = link.live.try_recv() {
            seen.push(frame);
        }
        assert!(
            seen.iter().any(|f| matches!(f, Frame::Exit { .. })),
            "{seen:?}"
        );
        assert!(
            !seen
                .iter()
                .any(|f| matches!(f, Frame::State { state, .. } if state == "running")),
            "{seen:?}"
        );
    }
}
