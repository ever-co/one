//! The frames of the link (decision 9).
//!
//! A frame is an envelope `{ "t": <type>, "d": <payload> }`. On the WebSocket it is one binary
//! message of `MessagePack` (maps with field names, so fields can be added); over the long-poll
//! fallback and in tests it is the same envelope as JSON. Both encodings carry the same value.
//!
//! | type | direction | what |
//! |---|---|---|
//! | `hello` | agent → One | versions, boot id, role, the advertised command set, facts |
//! | `welcome` | One → agent | the version chosen, the liveness intervals |
//! | `command` | One → agent | one command |
//! | `result` | agent → One | one command's result |
//! | `event` | agent → One | something happened on the node |
//! | `logs` | agent → One | a batch of log lines |
//! | `metrics` | agent → One | a batch of samples |
//! | `ping` | both | sent when a side has been idle, at least every 5 s |
//! | `bye` | both | a clean close, with the reason |
//!
//! The type `pty` is **reserved and never sent**: interactive sessions open with the command
//! `exec.open` and run through the console relay. A peer that sends it breaks the protocol.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::command::{Command, CommandResult, Outcome};
use crate::facts::Facts;

/// Frame types that are reserved: never sent, refused when received.
pub const RESERVED: &[&str] = &["pty"];

/// The agent of one server (the default role).
pub const ROLE_NODE: &str = "node";
/// The agent inside an attached cluster (spec H07).
pub const ROLE_CLUSTER: &str = "cluster";
/// The agent of a VM host (spec H31).
pub const ROLE_VM_HOST: &str = "vm-host";

/// The link is a WebSocket.
pub const MODE_WS: &str = "ws";
/// The link is the long-poll fallback (decision 10).
pub const MODE_LONG_POLL: &str = "long-poll";
/// No link.
pub const MODE_OFFLINE: &str = "offline";

/// Which way a frame travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// One → agent.
    Down,
    /// Agent → One.
    Up,
}

/// A frame that cannot be encoded or decoded.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtoError {
    /// The bytes are not a frame envelope.
    #[error("not a node-proto frame: {0}")]
    Malformed(String),
    /// A known frame type whose payload does not parse.
    #[error("frame `{kind}` has a bad payload: {reason}")]
    Payload {
        /// The frame type.
        kind: String,
        /// What is wrong with it.
        reason: String,
    },
    /// A reserved frame type (`pty`).
    #[error("frame type `{0}` is reserved and never sent")]
    Reserved(String),
    /// The encoded frame is larger than [`crate::MAX_FRAME_BYTES`].
    #[error("a frame of {0} bytes is over the limit")]
    TooLarge(usize),
    /// A frame this build cannot send (one it does not know).
    #[error("frame type `{0}` cannot be sent by this build")]
    Unsendable(String),
}

/// How many batches a side dropped because its buffer was full (decision 9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Drops {
    /// Log batches dropped since the agent started.
    #[serde(default)]
    pub logs: u64,
    /// Metric batches dropped since the agent started.
    #[serde(default)]
    pub metrics: u64,
}

impl Drops {
    /// Whether nothing was dropped.
    #[must_use]
    pub const fn is_zero(&self) -> bool {
        self.logs == 0 && self.metrics == 0
    }
}

fn node() -> String {
    ROLE_NODE.to_owned()
}

/// The handshake, agent first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    /// The protocol versions the agent speaks.
    pub protocols: Vec<u16>,
    /// The agent's version.
    pub agent_version: String,
    /// This agent process's boot id: a second process on the same server is refused while the
    /// first is alive (decision 11), and a new one means a restart.
    pub boot: String,
    /// What the agent is: [`ROLE_NODE`] (the default), [`ROLE_CLUSTER`], [`ROLE_VM_HOST`], or a
    /// role a later spec adds.
    #[serde(default = "node")]
    pub role: String,
    /// The commands the agent handles. One sends no other.
    #[serde(default)]
    pub commands: Vec<String>,
    /// Capability keys the agent reports beyond its facts, by name (an open set).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub capabilities: BTreeMap<String, Value>,
    /// The node's facts.
    #[serde(default)]
    pub facts: Facts,
    /// Batches dropped so far.
    #[serde(default, skip_serializing_if = "Drops::is_zero")]
    pub dropped: Drops,
    /// The node's certificate (PEM) from the installation's node CA (decision 8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<String>,
    /// The certificate key's signature (base64, ECDSA P-256) over
    /// [`crate::identity::hello_message`] at [`Hello::proof_at_ms`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<String>,
    /// When the proof was made (milliseconds since the Unix epoch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof_at_ms: Option<u64>,
}

/// One's answer to `hello`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Welcome {
    /// The protocol version chosen.
    pub protocol: u16,
    /// The server the agent is (`srv_<ULID>`).
    pub server: String,
    /// The One replica that holds the link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica: Option<String>,
    /// Send a frame at least this often.
    pub ping_every_ms: u64,
    /// A side that hears nothing for this long takes the link as lost.
    pub silent_after_ms: u64,
    /// One's clock, in milliseconds since the Unix epoch (the agent reports its offset).
    #[serde(default)]
    pub now_ms: u64,
    /// How One knows the agent: [`IDENTITY_CERTIFICATE`] or [`IDENTITY_TOKEN`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// The kinds of [`Ask`] this One answers (absent from a One that answers none: the agent
    /// asks nothing then).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asks: Vec<String>,
}

/// `ask`: the agent asks One for what only One holds, just in time (spec 025: registry
/// credentials, secret values; spec 025 decision 12, spec 026 decision 19). It travels only on
/// the agent's own live link, so it is never relayed between replicas nor kept in a table, and
/// the answer is held in memory only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ask {
    /// The agent's id for it; the reply names it.
    pub id: String,
    /// What is asked (`registry.pull`, …): one of the kinds `welcome.asks` lists.
    pub kind: String,
    /// The question.
    #[serde(default)]
    pub payload: Value,
}

/// `reply`: One's answer to an [`Ask`], as a command's outcome. Its value may hold a credential:
/// it is never logged (its `Debug` leaves the value out).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    /// The ask it answers.
    pub id: String,
    /// The answer.
    pub outcome: Outcome,
}

impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let outcome = match &self.outcome {
            Outcome::Ok { .. } => "ok",
            Outcome::Accepted { .. } => "accepted",
            Outcome::Error { .. } => "error",
        };
        f.debug_struct("Reply")
            .field("id", &self.id)
            .field("outcome", &outcome)
            .finish_non_exhaustive()
    }
}

/// The agent proved its node certificate's key in `hello`.
pub const IDENTITY_CERTIFICATE: &str = "certificate";
/// The agent presented its server token only (it has no certificate yet).
pub const IDENTITY_TOKEN: &str = "token";

/// Something that happened on the node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// What happened (`container.died`, `disk.pressure`, `oom`, `task.progress`, `drops`).
    pub kind: String,
    /// When, in milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// The task it belongs to, when it reports a task's progress (decision 13a).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// The event's own data.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub data: Value,
}

impl Event {
    /// A task's progress (`data`: the progress, `task`: its key).
    pub const TASK_PROGRESS: &'static str = "task.progress";
    /// A task ended (`data`: its [`crate::task::TaskStatus`]).
    pub const TASK_ENDED: &'static str = "task.ended";
    /// The node's facts changed while linked (`data`: the [`crate::Facts`]).
    pub const FACTS: &'static str = "facts";
    /// A replica showed more series of its own than it keeps (spec 037 / H16 decision 16;
    /// `data`: `scope`, `process`, `replica`, `release`, `dropped`, `kept`).
    pub const APP_SERIES_DROPPED: &'static str = "metrics.app_dropped";
}

/// Which stream a log line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
    /// Standard output.
    #[default]
    Stdout,
    /// Standard error.
    Stderr,
}

/// One log line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    /// When it was written.
    pub at_ms: u64,
    /// What wrote it (a container or process id).
    pub source: String,
    /// The stream.
    #[serde(default)]
    pub stream: Stream,
    /// The line.
    pub text: String,
    /// The workload that wrote it (spec 037 / H16); absent on lines that are not a workload's
    /// output, such as the edge's access lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<LineWorkload>,
}

/// Which workload wrote a log line: the labels of the container it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LineWorkload {
    /// `<environment>/<resource>`, the workload's scope key.
    pub scope: String,
    /// The process key.
    #[serde(default)]
    pub process: String,
    /// The replica.
    #[serde(default)]
    pub replica: u32,
    /// The release it runs, when its container says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
}

/// A batch of log lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LogBatch {
    /// The batch's number, counted from the agent's start.
    pub seq: u64,
    /// Batches dropped before this one since the last batch that was sent.
    #[serde(default)]
    pub dropped: u64,
    /// The lines.
    pub lines: Vec<LogLine>,
}

/// One sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    /// When it was taken.
    pub at_ms: u64,
    /// The metric (`cpu_millis`, `memory_bytes`).
    pub name: String,
    /// What it measures (a container id; empty for the host).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subject: String,
    /// The value (a minute's mean when [`Sample::minute`] is set).
    pub value: f64,
    /// Its labels (spec 037 / H16): the workload's (`scope`, `process`, `replica`, `release`) and
    /// the series' own (`mount`, `iface`). Empty for older agents.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub labels: std::collections::BTreeMap<String, String>,
    /// The minute this sample sums up, from the agent's 10-s points (`at_ms` is the minute's
    /// start). Absent on a single reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minute: Option<Minute>,
}

/// A minute of 10-s points, as the agent sums it up.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Minute {
    /// The lowest point.
    pub min: f64,
    /// The highest point.
    pub max: f64,
    /// The last point.
    pub last: f64,
    /// How many points (6 for a full minute).
    pub count: u16,
}

/// A batch of samples.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MetricBatch {
    /// The batch's number, counted from the agent's start.
    pub seq: u64,
    /// Batches dropped before this one since the last batch that was sent.
    #[serde(default)]
    pub dropped: u64,
    /// The samples.
    pub samples: Vec<Sample>,
    /// Finished minutes' top counts from the edge's access log (spec 037 / H16 decision 21). Empty
    /// for older agents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub traffic: Vec<TrafficCount>,
}

/// How often a key came up in a host's minute at the node's edge (spec 037 / H16 decision 21):
/// one of the minute's most asked paths, most frequent referrer hosts or countries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrafficCount {
    /// The minute's start (ms since the Unix epoch).
    pub at_ms: u64,
    /// The workload whose route answered (`<environment>/<resource>`).
    pub scope: String,
    /// The host asked for.
    pub host: String,
    /// `path`, `referrer` or `country`.
    pub kind: String,
    /// The normalised path, the referrer's host or the country's code.
    pub key: String,
    /// How many requests.
    pub count: u64,
}

/// The liveness frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Ping {
    /// The sender's count of pings.
    #[serde(default)]
    pub seq: u64,
    /// The sender's clock.
    #[serde(default)]
    pub at_ms: u64,
}

/// A clean close.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bye {
    /// Why, for code (`shutdown`, `replaced`, `revoked`, `token_replaced`, `protocol`, `version`).
    pub code: String,
    /// Why, for a person.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// The other side may come back after this long (absent: at once, with its usual back-off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl Bye {
    /// The process is stopping.
    pub const SHUTDOWN: &'static str = "shutdown";
    /// Another agent process holds this server's link (decision 11).
    pub const REPLACED: &'static str = "replaced";
    /// The node was revoked (decision 8a).
    pub const REVOKED: &'static str = "revoked";
    /// The server's token was replaced (a new one was issued): the link opened with the old one is
    /// closed, and the old token opens none again.
    pub const TOKEN_REPLACED: &'static str = "token_replaced";
    /// The node's certificate was refused (absent, expired, not its own, or superseded): the
    /// agent asks for a new one with its token.
    pub const IDENTITY: &'static str = "identity";
    /// The peer broke the protocol.
    pub const PROTOCOL: &'static str = "protocol";
    /// The two ends share no protocol version.
    pub const VERSION: &'static str = "version";

    /// A close with a code and a message.
    #[must_use]
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            retry_after_ms: None,
        }
    }
}

/// One frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    /// `hello`.
    Hello(Box<Hello>),
    /// `welcome`.
    Welcome(Welcome),
    /// `command`.
    Command(Command),
    /// `result`.
    Result(CommandResult),
    /// `event`.
    Event(Event),
    /// `logs`.
    Logs(LogBatch),
    /// `metrics`.
    Metrics(MetricBatch),
    /// `ping`.
    Ping(Ping),
    /// `bye`.
    Bye(Bye),
    /// `ask` (spec 025).
    Ask(Ask),
    /// `reply` (spec 025).
    Reply(Reply),
    /// A frame type this build does not know, sent by a newer peer: ignored, never an error.
    Unknown(String),
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    t: String,
    #[serde(default)]
    d: Value,
}

fn payload<T: Serialize>(kind: &str, body: &T) -> Result<Value, ProtoError> {
    serde_json::to_value(body).map_err(|e| ProtoError::Payload {
        kind: kind.to_owned(),
        reason: e.to_string(),
    })
}

fn parse<T: serde::de::DeserializeOwned>(kind: &str, d: Value) -> Result<T, ProtoError> {
    serde_json::from_value(d).map_err(|e| ProtoError::Payload {
        kind: kind.to_owned(),
        reason: e.to_string(),
    })
}

impl Frame {
    /// Every frame type this build sends.
    pub const KINDS: &'static [&'static str] = &[
        "hello", "welcome", "command", "result", "event", "logs", "metrics", "ping", "bye", "ask",
        "reply",
    ];

    /// The frame's type on the wire.
    #[must_use]
    pub fn kind(&self) -> &str {
        match self {
            Self::Hello(_) => "hello",
            Self::Welcome(_) => "welcome",
            Self::Command(_) => "command",
            Self::Result(_) => "result",
            Self::Event(_) => "event",
            Self::Logs(_) => "logs",
            Self::Metrics(_) => "metrics",
            Self::Ping(_) => "ping",
            Self::Bye(_) => "bye",
            Self::Ask(_) => "ask",
            Self::Reply(_) => "reply",
            Self::Unknown(kind) => kind,
        }
    }

    /// Whether this frame may travel `direction`. A receiver closes the link on a frame that may
    /// not: an agent never takes a `result` for a command, One never takes a `command`.
    #[must_use]
    pub const fn may_travel(&self, direction: Direction) -> bool {
        match self {
            Self::Welcome(_) | Self::Command(_) | Self::Reply(_) => {
                matches!(direction, Direction::Down)
            }
            Self::Hello(_)
            | Self::Ask(_)
            | Self::Result(_)
            | Self::Event(_)
            | Self::Logs(_)
            | Self::Metrics(_) => matches!(direction, Direction::Up),
            Self::Ping(_) | Self::Bye(_) | Self::Unknown(_) => true,
        }
    }

    fn envelope(&self) -> Result<Envelope, ProtoError> {
        let kind = self.kind();
        if let Self::Metrics(batch) = self
            && let Some(bad) = batch.samples.iter().find(|s| !s.value.is_finite())
        {
            // JSON has no such number: the peer could not read the batch.
            return Err(ProtoError::Payload {
                kind: kind.to_owned(),
                reason: format!(
                    "sample `{}` is not a finite number",
                    bad.name.escape_debug()
                ),
            });
        }
        let d = match self {
            Self::Hello(b) => payload(kind, b)?,
            Self::Welcome(b) => payload(kind, b)?,
            Self::Command(b) => payload(kind, b)?,
            Self::Result(b) => payload(kind, b)?,
            Self::Event(b) => payload(kind, b)?,
            Self::Logs(b) => payload(kind, b)?,
            Self::Metrics(b) => payload(kind, b)?,
            Self::Ping(b) => payload(kind, b)?,
            Self::Bye(b) => payload(kind, b)?,
            Self::Ask(b) => payload(kind, b)?,
            Self::Reply(b) => payload(kind, b)?,
            Self::Unknown(kind) => return Err(ProtoError::Unsendable(kind.clone())),
        };
        Ok(Envelope {
            t: kind.to_owned(),
            d,
        })
    }

    fn from_envelope(envelope: Envelope) -> Result<Self, ProtoError> {
        let Envelope { t, d } = envelope;
        if RESERVED.contains(&t.as_str()) {
            return Err(ProtoError::Reserved(t));
        }
        Ok(match t.as_str() {
            "hello" => Self::Hello(Box::new(parse(&t, d)?)),
            "welcome" => Self::Welcome(parse(&t, d)?),
            "command" => Self::Command(parse(&t, d)?),
            "result" => Self::Result(parse(&t, d)?),
            "event" => Self::Event(parse(&t, d)?),
            "logs" => Self::Logs(parse(&t, d)?),
            "metrics" => Self::Metrics(parse(&t, d)?),
            "ping" => Self::Ping(parse(&t, d)?),
            "bye" => Self::Bye(parse(&t, d)?),
            "ask" => Self::Ask(parse(&t, d)?),
            "reply" => Self::Reply(parse(&t, d)?),
            _ => Self::Unknown(t),
        })
    }

    /// The frame as `MessagePack`, for the WebSocket.
    ///
    /// # Errors
    /// [`ProtoError::TooLarge`] over the frame limit; [`ProtoError::Unsendable`] for
    /// [`Frame::Unknown`]; [`ProtoError::Payload`] for a value that has no encoding (a sample
    /// that is not a finite number).
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let bytes =
            rmp_serde::to_vec_named(&self.envelope()?).map_err(|e| ProtoError::Payload {
                kind: self.kind().to_owned(),
                reason: e.to_string(),
            })?;
        if bytes.len() > crate::MAX_FRAME_BYTES {
            return Err(ProtoError::TooLarge(bytes.len()));
        }
        Ok(bytes)
    }

    /// A frame from `MessagePack`.
    ///
    /// # Errors
    /// [`ProtoError::TooLarge`], [`ProtoError::Malformed`], [`ProtoError::Payload`], or
    /// [`ProtoError::Reserved`] for a `pty` frame.
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        if bytes.len() > crate::MAX_FRAME_BYTES {
            return Err(ProtoError::TooLarge(bytes.len()));
        }
        let envelope: Envelope =
            rmp_serde::from_slice(bytes).map_err(|e| ProtoError::Malformed(e.to_string()))?;
        Self::from_envelope(envelope)
    }

    /// The frame as a JSON value, for the long-poll fallback and for tests.
    ///
    /// # Errors
    /// As [`Frame::encode`], without the size limit (the fallback bounds a whole request).
    pub fn to_json(&self) -> Result<Value, ProtoError> {
        let envelope = self.envelope()?;
        Ok(serde_json::json!({ "t": envelope.t, "d": envelope.d }))
    }

    /// A frame from a JSON value.
    ///
    /// # Errors
    /// As [`Frame::decode`].
    pub fn from_json(value: Value) -> Result<Self, ProtoError> {
        let envelope: Envelope =
            serde_json::from_value(value).map_err(|e| ProtoError::Malformed(e.to_string()))?;
        Self::from_envelope(envelope)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Bye, Direction, Frame, Ping, ProtoError, RESERVED};
    use crate::command::{Command, CommandResult, Outcome};

    fn command() -> Frame {
        Frame::Command(Command {
            id: "cmd_1".into(),
            key: "k1".into(),
            name: "facts".into(),
            payload: json!({}),
            expires_at_ms: None,
            principal: None,
            plan: None,
            sig: None,
        })
    }

    #[test]
    fn pty_is_reserved_never_sent_and_refused() {
        // No frame this build can build has a reserved type.
        for kind in Frame::KINDS {
            assert!(!RESERVED.contains(kind), "{kind} is reserved");
        }
        // Receiving one is a protocol error, in both encodings…
        let wire =
            rmp_serde::to_vec_named(&json!({ "t": "pty", "d": { "bytes": "aGk=" } })).unwrap();
        assert_eq!(
            Frame::decode(&wire),
            Err(ProtoError::Reserved("pty".into()))
        );
        assert_eq!(
            Frame::from_json(json!({ "t": "pty", "d": {} })),
            Err(ProtoError::Reserved("pty".into()))
        );
        // …while (known-good control) an ordinary frame built the same way decodes.
        let wire = rmp_serde::to_vec_named(&json!({ "t": "ping", "d": { "seq": 7 } })).unwrap();
        assert_eq!(
            Frame::decode(&wire),
            Ok(Frame::Ping(Ping { seq: 7, at_ms: 0 }))
        );
    }

    #[test]
    fn a_frame_type_of_a_newer_peer_is_ignored_not_refused() {
        let frame = Frame::from_json(json!({ "t": "trust.bundle", "d": { "v": 3 } })).unwrap();
        assert_eq!(frame, Frame::Unknown("trust.bundle".into()));
        assert!(frame.may_travel(Direction::Up) && frame.may_travel(Direction::Down));
        // It cannot be sent back.
        assert_eq!(
            frame.encode(),
            Err(ProtoError::Unsendable("trust.bundle".into()))
        );
    }

    #[test]
    fn frames_travel_one_way() {
        let result = Frame::Result(CommandResult {
            id: "cmd_1".into(),
            key: "k1".into(),
            outcome: Outcome::Ok { value: json!(1) },
            principal: None,
            replayed: false,
        });
        assert!(command().may_travel(Direction::Down) && !command().may_travel(Direction::Up));
        assert!(result.may_travel(Direction::Up) && !result.may_travel(Direction::Down));
        let ping = Frame::Ping(Ping::default());
        assert!(ping.may_travel(Direction::Up) && ping.may_travel(Direction::Down));
        let bye = Frame::Bye(Bye::new(Bye::SHUTDOWN, ""));
        assert!(bye.may_travel(Direction::Up) && bye.may_travel(Direction::Down));
        // The agent asks, One replies; never the other way round.
        let ask = Frame::Ask(super::Ask {
            id: "ask_1".into(),
            kind: "registry.pull".into(),
            payload: json!({}),
        });
        assert!(ask.may_travel(Direction::Up) && !ask.may_travel(Direction::Down));
        let reply = Frame::Reply(super::Reply {
            id: "ask_1".into(),
            outcome: Outcome::Ok {
                value: json!({ "secret": "s3cret" }),
            },
        });
        assert!(reply.may_travel(Direction::Down) && !reply.may_travel(Direction::Up));
        // A reply's value may be a credential: it is never in its debug form.
        let shown = format!("{reply:?}");
        assert!(
            shown.contains("ask_1") && !shown.contains("s3cret"),
            "{shown}"
        );
    }

    #[test]
    fn fields_added_later_do_not_break_an_older_reader_and_missing_ones_default() {
        // A newer One adds a field to `command` and to `welcome`: this build still reads both.
        let frame = Frame::from_json(json!({ "t": "command", "d": {
            "id": "cmd_2", "key": "k2", "name": "observe", "trace": "00-abc", "payload": { "x": 1 }
        }}))
        .unwrap();
        let Frame::Command(command) = frame else {
            panic!("a command");
        };
        assert_eq!(
            (command.name.as_str(), &command.payload),
            ("observe", &json!({ "x": 1 }))
        );
        // An older agent's `hello` without role, commands or facts reads with the defaults.
        let frame = Frame::from_json(json!({ "t": "hello", "d": {
            "protocols": [1], "agent_version": "0.1.0", "boot": "b1"
        }}))
        .unwrap();
        let Frame::Hello(hello) = frame else {
            panic!("a hello");
        };
        assert_eq!(hello.role, "node");
        assert!(hello.commands.is_empty() && hello.capabilities.is_empty());
    }

    #[test]
    fn bad_input_is_an_error_not_a_panic() {
        assert!(matches!(
            Frame::decode(b"\xc1\xc1\xc1"),
            Err(ProtoError::Malformed(_))
        ));
        assert!(matches!(
            Frame::from_json(json!({ "d": {} })),
            Err(ProtoError::Malformed(_))
        ));
        assert!(matches!(
            Frame::from_json(json!({ "t": "command", "d": { "id": 5 } })),
            Err(ProtoError::Payload { .. })
        ));
        let big = vec![0u8; crate::MAX_FRAME_BYTES + 1];
        assert_eq!(Frame::decode(&big), Err(ProtoError::TooLarge(big.len())));
    }

    /// An agent from before H16 sends lines without a workload; they still read, and a labelled
    /// line keeps its labels on the wire.
    #[test]
    fn a_log_line_reads_with_or_without_its_workload() {
        let old: super::LogLine =
            serde_json::from_str(r#"{"at_ms":1,"source":"edge","stream":"stdout","text":"x"}"#)
                .unwrap();
        assert_eq!(old.workload, None);
        assert!(!serde_json::to_string(&old).unwrap().contains("workload"));
        let labelled = super::LogLine {
            workload: Some(super::LineWorkload {
                scope: "env_1/res_1".into(),
                process: "web".into(),
                replica: 2,
                release: Some("rel_1".into()),
            }),
            ..old
        };
        let text = serde_json::to_string(&labelled).unwrap();
        assert_eq!(
            serde_json::from_str::<super::LogLine>(&text).unwrap(),
            labelled
        );
    }
}
