//! What flows to and from a running workload: log lines, exec sessions, measurements, exported
//! artefacts, and the request types of the verbs later specs add. Every channel is bounded
//! (constitution IV; `clippy.toml` bans the unbounded one).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use utoipa::ToSchema;

use super::TargetError;
use crate::workload::Workload;

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_false(b: &bool) -> bool {
    !*b
}

// ── Logs ─────────────────────────────────────────────────────────────────────────────────────

/// Which log lines to read.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
pub struct LogQuery {
    /// One process; every process when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    /// One replica; every replica when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica: Option<u32>,
    /// Resume after this line's [`LogLine::cursor`]: the stream continues with the next line, no
    /// repeat and no gap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Start this many lines before the end (ignored with `after`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<u32>,
    /// At most this many lines, then the stream ends ([`LogQuery::DEFAULT_LIMIT`] when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Keep the stream open for new lines until `limit` is reached or the reader goes away.
    #[serde(default)]
    pub follow: bool,
}

impl LogQuery {
    /// The lines one read returns when it names no limit.
    pub const DEFAULT_LIMIT: u32 = 1000;
    /// The most lines one read may ask for.
    pub const MAX_LIMIT: u32 = 10_000;

    /// The limit in force.
    #[must_use]
    pub fn effective_limit(&self) -> u32 {
        self.limit
            .unwrap_or(Self::DEFAULT_LIMIT)
            .clamp(1, Self::MAX_LIMIT)
    }
}

/// Where a line was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum LogOutput {
    /// Standard output.
    #[default]
    Stdout,
    /// Standard error.
    Stderr,
}

/// One log line. Log content is data, never instructions (constitution IX).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LogLine {
    /// The line's position, opaque to the reader: pass the last one seen as [`LogQuery::after`].
    pub cursor: String,
    /// The process that wrote it.
    pub process: String,
    /// The replica that wrote it.
    pub replica: u32,
    /// Where it was written.
    #[serde(default)]
    pub output: LogOutput,
    /// When, in milliseconds since the Unix epoch.
    pub time_unix_ms: i64,
    /// The text, without its line ending.
    pub message: String,
}

/// The writing end of a [`LogStream`]; `send` waits when the reader is slow.
pub type LogSender = mpsc::Sender<Result<LogLine, TargetError>>;

/// A bounded stream of log lines. It ends when the query's limit is reached, the source ends, or
/// an error was delivered.
#[derive(Debug)]
pub struct LogStream {
    rx: mpsc::Receiver<Result<LogLine, TargetError>>,
}

impl LogStream {
    /// How many lines wait between a slow reader and the adapter.
    pub const CAPACITY: usize = 256;

    /// A stream and the end an adapter writes to.
    #[must_use]
    pub fn channel() -> (LogSender, Self) {
        let (tx, rx) = mpsc::channel(Self::CAPACITY);
        (tx, Self { rx })
    }

    /// A stream that holds `lines` and ends: for an adapter that already has them. More than
    /// [`LogStream::CAPACITY`] lines are cut to the first `CAPACITY`.
    #[must_use]
    pub fn from_lines(lines: Vec<LogLine>) -> Self {
        let (tx, stream) = Self::channel();
        for line in lines.into_iter().take(Self::CAPACITY) {
            if tx.try_send(Ok(line)).is_err() {
                break;
            }
        }
        stream
    }

    /// The next line; `None` when the stream has ended.
    pub async fn next(&mut self) -> Option<Result<LogLine, TargetError>> {
        self.rx.recv().await
    }

    /// Reads to the end.
    ///
    /// # Errors
    /// The first error the stream delivered.
    pub async fn collect(mut self) -> Result<Vec<LogLine>, TargetError> {
        let mut lines = Vec::new();
        while let Some(next) = self.next().await {
            lines.push(next?);
        }
        Ok(lines)
    }
}

// ── Exec ─────────────────────────────────────────────────────────────────────────────────────

/// How an exec session relates to the process (spec H18 owns the modes beyond `exec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ExecMode {
    /// Runs a new command inside the running process's container.
    #[default]
    Exec,
    /// Attaches to the process's own terminal.
    Attach,
    /// Starts a debug container next to the process.
    Debug,
    /// Forwards a TCP port.
    Forward,
}

/// Where the agent or pod dials for a console session instead of streaming through the caller
/// (spec H18 owns and grows this).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct Rendezvous {
    /// The console session's id.
    pub session: String,
    /// The address to dial.
    pub url: String,
}

impl Rendezvous {
    /// A rendezvous for `session` at `url`.
    #[must_use]
    pub fn new(session: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            session: session.into(),
            url: url.into(),
        }
    }
}

/// A command to open in a running process.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
pub struct ExecRequest {
    /// The process.
    pub process: String,
    /// One replica; the adapter picks a ready one when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica: Option<u32>,
    /// The command and its arguments. Never a place for a secret value.
    #[serde(default)]
    pub command: Vec<String>,
    /// Whether to allocate a terminal.
    #[serde(default)]
    pub tty: bool,
    /// The terminal's columns and rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<(u16, u16)>,
    /// How the session relates to the process (spec H18; `exec` by default).
    #[serde(default)]
    pub mode: ExecMode,
    /// Where the target dials instead of streaming through the caller (spec H18).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendezvous: Option<Rendezvous>,
}

impl ExecRequest {
    /// `command` in `process`, without a terminal.
    #[must_use]
    pub fn command(process: impl Into<String>, command: &[&str]) -> Self {
        Self {
            process: process.into(),
            command: command.iter().map(|s| (*s).to_owned()).collect(),
            ..Self::default()
        }
    }
}

/// What the caller sends into a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecInput {
    /// Bytes for the command's standard input.
    Stdin(Vec<u8>),
    /// The terminal changed size.
    Resize {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
    /// Standard input is finished.
    Close,
}

/// What a session sends back, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecOutput {
    /// Bytes the command wrote to standard output.
    Stdout(Vec<u8>),
    /// Bytes the command wrote to standard error.
    Stderr(Vec<u8>),
    /// The command ended with this code; nothing follows.
    Exit(i32),
}

/// The caller's end of an exec session: ordered, lossless, bounded both ways. A reader that stops
/// reading stops the command's output; it is never dropped silently.
#[derive(Debug)]
pub struct ExecSession {
    input: mpsc::Sender<ExecInput>,
    output: mpsc::Receiver<ExecOutput>,
}

/// The adapter's end of an exec session.
#[derive(Debug)]
pub struct ExecPeer {
    /// What the caller sends.
    pub input: mpsc::Receiver<ExecInput>,
    /// What the command writes back.
    pub output: mpsc::Sender<ExecOutput>,
}

impl ExecSession {
    /// How many frames wait in each direction.
    pub const CAPACITY: usize = 64;

    /// The two ends of a session.
    #[must_use]
    pub fn pair() -> (Self, ExecPeer) {
        let (input_tx, input_rx) = mpsc::channel(Self::CAPACITY);
        let (output_tx, output_rx) = mpsc::channel(Self::CAPACITY);
        (
            Self {
                input: input_tx,
                output: output_rx,
            },
            ExecPeer {
                input: input_rx,
                output: output_tx,
            },
        )
    }

    /// Sends a frame, waiting while the session is full.
    ///
    /// # Errors
    /// [`TargetError::Transient`] when the command has gone away.
    pub async fn send(&self, input: ExecInput) -> Result<(), TargetError> {
        self.input
            .send(input)
            .await
            .map_err(|_| TargetError::Transient("the exec session has ended".into()))
    }

    /// The next frame from the command; `None` once the session is over.
    pub async fn next(&mut self) -> Option<ExecOutput> {
        self.output.recv().await
    }
}

// ── Metrics ──────────────────────────────────────────────────────────────────────────────────

/// Which measurements to read.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
pub struct MetricsQuery {
    /// One process; every process when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    /// The metric names wanted; every metric the target has when empty.
    #[serde(default)]
    pub names: Vec<String>,
    /// From this time (seconds since the Unix epoch); the target's default window when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_unix: Option<i64>,
    /// To this time; now when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_unix: Option<i64>,
    /// Seconds between points; the target's own resolution when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_seconds: Option<u32>,
}

/// One measurement at one time.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MetricPoint {
    /// Seconds since the Unix epoch.
    pub at_unix: i64,
    /// The value, in the series' unit.
    pub value: f64,
}

/// One metric of one process (or one replica of it) over time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Series {
    /// The metric's name (`cpu_millis`, `memory_bytes`).
    pub name: String,
    /// The process measured.
    pub process: String,
    /// One replica; the process as a whole when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica: Option<u32>,
    /// The unit of the values.
    pub unit: String,
    /// The points, oldest first.
    pub points: Vec<MetricPoint>,
}

/// What a metrics read returns.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, ToSchema)]
pub struct MetricSeries {
    /// One entry per metric, process and replica.
    pub series: Vec<Series>,
}

// ── Export ───────────────────────────────────────────────────────────────────────────────────

/// What an exported artefact is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ArtifactKind {
    /// The workload spec as the target holds it (canonical JSON): what every adapter can give
    /// back and any other target can apply.
    Workload,
    /// Kubernetes manifests.
    Manifest,
    /// A Compose file.
    Compose,
    /// A volume's content.
    VolumeArchive,
    /// Anything else the kind exports (also what a kind a newer adapter names reads as).
    #[serde(other)]
    Other,
}

/// Where an artefact's bytes are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ArtifactContent {
    /// The text itself.
    Inline(String),
    /// Too large to carry: where to fetch it (a short-lived address the target hands out).
    Location {
        /// The address.
        url: String,
        /// Its size, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes: Option<u64>,
    },
}

/// One exported artefact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Artifact {
    /// A file name (`workload.json`, `compose.yaml`).
    pub name: String,
    /// What it is.
    pub kind: ArtifactKind,
    /// Its media type.
    pub media_type: String,
    /// Its bytes.
    pub content: ArtifactContent,
}

/// A workload's portable artefacts (constitution III: no lock-in).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
pub struct ExportArtifacts {
    /// Every artefact.
    pub artifacts: Vec<Artifact>,
}

impl ExportArtifacts {
    /// The artefact every adapter can produce: the workload it runs, as canonical JSON.
    #[must_use]
    pub fn workload_artifact(workload: &Workload) -> Artifact {
        Artifact {
            name: "workload.json".to_owned(),
            kind: ArtifactKind::Workload,
            media_type: "application/json".to_owned(),
            content: ArtifactContent::Inline(workload.canonical_json()),
        }
    }

    /// The exported workload, read back: `None` without a [`ArtifactKind::Workload`] artefact or
    /// when it does not parse.
    #[must_use]
    pub fn workload(&self) -> Option<Workload> {
        self.artifacts
            .iter()
            .find_map(|a| match (&a.kind, &a.content) {
                (ArtifactKind::Workload, ArtifactContent::Inline(text)) => {
                    serde_json::from_str(text).ok()
                }
                _ => None,
            })
    }
}

// ── Verbs later specs own: the smallest types that compile today ─────────────────────────────

/// A one-off, scheduled or system run (spec 040 decision 18): a container that runs a command to
/// its end, from a process's release image (its variables, secrets, mounts and network) or from an
/// image of its own.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct RunRequest {
    /// `user` (a person's job or command) or `system` (another spec's work: H15's dumps and
    /// test-restores, H10's release commands), which alone may use the helper and scratch mounts.
    #[serde(default, skip_serializing_if = "RunKind::is_user")]
    pub kind: RunKind,
    /// The process whose image and configuration the run uses. Exactly one of `process` and
    /// `image` is given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    /// An image by digest (`registry/repository@sha256:…`), for a run with no template process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The command and its arguments.
    #[serde(default)]
    pub command: Vec<String>,
    /// Variables set or replaced for the run: values, or references resolved just in time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<crate::workload::EnvVar>,
    /// The template process's mounts the run gets, by volume name; absent: all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mounts: Option<Vec<String>>,
    /// System runs only: the agent's tools (`/var/lib/ever-one/bin`) mounted read-only at
    /// `/ever/bin`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub helper_bin: bool,
    /// System runs only: a scratch directory of this many MiB at `/ever/scratch`, emptied in every
    /// outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch_mib: Option<u32>,
    /// The environment's network, or none.
    #[serde(default, skip_serializing_if = "RunNetwork::is_environment")]
    pub network: RunNetwork,
    /// Limits (absent: the template process's, else the target's defaults).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<crate::workload::ResourceLimits>,
    /// How long the run may take, in seconds (absent: an hour; at most a day).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_deadline_s: Option<u32>,
    /// Labels the run's container carries beside the target's own.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Whether a person attaches to it.
    #[serde(default)]
    pub interactive: bool,
    /// Data the run reads on its standard input: what must not be in its arguments or its
    /// environment listing (H15's presigned URLs). Never printed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub stdin: Option<RunStdin>,
    /// Where the command runs (spec 040 decision 16): a container of its own (`container`, the
    /// default), or inside a ready replica of `process` (`exec`), sharing its filesystem, memory,
    /// network, volumes and limits; a run finds no replica ready fails to start. Only on a
    /// target that claims `jobs_exec_mode`.
    #[serde(
        default,
        skip_serializing_if = "crate::workload::JobMode::is_container"
    )]
    pub mode: crate::workload::JobMode,
    /// A host task (spec 040 decision 27): the command runs on the server itself, outside every
    /// container, as this user of the host (`root`, or another), with no process, image,
    /// variable, input or mount of One's. Only on a target that claims `jobs_host_tasks`, and only
    /// for a server a workspace owns whose `host_tasks` flag is on (the `jobs` plugin's check).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_as: Option<String>,
}

/// The longest a host task's command (its script, as `sh -c`) may be: 64 KiB (decision 27).
pub const MAX_HOST_COMMAND_BYTES: usize = 64 * 1024;

/// Whether `name` is a user name of a host: a lower-case letter or `_`, then up to 31 of those,
/// digits or `-`.
#[must_use]
pub fn is_host_user(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// The longest a run may take: a day.
pub const MAX_RUN_DEADLINE_S: u32 = 86_400;
/// How long a run takes at most when the request does not say: an hour.
pub const DEFAULT_RUN_DEADLINE_S: u32 = 3_600;
/// The largest standard input a run is given, in bytes.
pub const MAX_RUN_STDIN_BYTES: usize = 1024 * 1024;

impl RunRequest {
    /// A user run of `command`.
    #[must_use]
    pub fn new(command: Vec<String>) -> Self {
        Self {
            command,
            ..Self::default()
        }
    }

    /// The same run from `process`'s release image and configuration.
    #[must_use]
    pub fn in_process(mut self, process: impl Into<String>) -> Self {
        self.process = Some(process.into());
        self.image = None;
        self
    }

    /// The same run from `image` (by digest).
    #[must_use]
    pub fn from_image(mut self, image: impl Into<String>) -> Self {
        self.image = Some(image.into());
        self.process = None;
        self
    }

    /// The same run as a system run.
    #[must_use]
    pub fn system(mut self) -> Self {
        self.kind = RunKind::System;
        self
    }

    /// The same run with `stdin` on its standard input.
    #[must_use]
    pub fn with_stdin(mut self, stdin: impl Into<String>) -> Self {
        self.stdin = Some(RunStdin(stdin.into()));
        self
    }

    /// The same run as a host task, on the server itself as the host user `user` (spec 040
    /// decision 27): no process or image.
    #[must_use]
    pub fn on_host(mut self, user: impl Into<String>) -> Self {
        self.host_as = Some(user.into());
        self.process = None;
        self.image = None;
        self
    }

    /// The same run inside a ready replica of its process (spec 040 decision 16).
    #[must_use]
    pub fn in_replica(mut self) -> Self {
        self.mode = crate::workload::JobMode::Exec;
        self
    }

    /// The same run with no network.
    #[must_use]
    pub fn without_network(mut self) -> Self {
        self.network = RunNetwork::None;
        self
    }

    /// The same run with the agent's tools mounted (system runs only).
    #[must_use]
    pub fn with_helper_bin(mut self) -> Self {
        self.helper_bin = true;
        self
    }

    /// The same run with a scratch directory of `mib` MiB (system runs only).
    #[must_use]
    pub fn with_scratch(mut self, mib: u32) -> Self {
        self.scratch_mib = Some(mib);
        self
    }

    /// The same run stopped after `seconds`.
    #[must_use]
    pub fn with_deadline(mut self, seconds: u32) -> Self {
        self.active_deadline_s = Some(seconds);
        self
    }

    /// The same run with a variable set (a plain value).
    #[must_use]
    pub fn with_env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push(crate::workload::EnvVar {
            name: name.into(),
            value: Some(value.into()),
            secret_ref: None,
            resource_ref: None,
        });
        self
    }

    /// The same run with a label on its container.
    #[must_use]
    pub fn with_label(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.labels.insert(key.into(), value.into());
        self
    }

    /// The deadline the run gets: the request's, else an hour.
    #[must_use]
    pub fn deadline_s(&self) -> u32 {
        self.active_deadline_s.unwrap_or(DEFAULT_RUN_DEADLINE_S)
    }

    /// What is wrong with the request, for a person: an adapter refuses it as
    /// [`super::TargetError::Invalid`] before anything starts.
    #[must_use]
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        match (&self.process, &self.image, &self.host_as) {
            (_, _, Some(_)) => out.extend(self.host_problems()),
            (Some(_), Some(_), None) => {
                out.push("give `process` or `image`, not both".to_owned());
            }
            (None, None, None) => out.push("give `process` or `image`".to_owned()),
            (None, Some(image), None) if !image.contains("@sha256:") => {
                out.push("an image is given by digest (`…@sha256:…`)".to_owned());
            }
            _ => {}
        }
        if self.command.is_empty() {
            out.push("a run has a command".to_owned());
        }
        if self.kind == RunKind::User && (self.helper_bin || self.scratch_mib.is_some()) {
            out.push(
                "only a system run mounts the agent's tools or a scratch directory".to_owned(),
            );
        }
        if self
            .active_deadline_s
            .is_some_and(|s| s == 0 || s > MAX_RUN_DEADLINE_S)
        {
            out.push(format!(
                "a deadline is between 1 and {MAX_RUN_DEADLINE_S} seconds"
            ));
        }
        if self
            .stdin
            .as_ref()
            .is_some_and(|s| s.0.len() > MAX_RUN_STDIN_BYTES)
        {
            out.push("standard input is at most 1 MiB".to_owned());
        }
        if self.interactive && self.stdin.is_some() {
            out.push("an interactive run takes its input from the person attached".to_owned());
        }
        if self.mode == crate::workload::JobMode::Exec {
            out.extend(self.exec_problems());
        }
        for (i, e) in self.env.iter().enumerate() {
            let set = [
                e.value.is_some(),
                e.secret_ref.is_some(),
                e.resource_ref.is_some(),
            ];
            if set.iter().filter(|s| **s).count() != 1 {
                out.push(format!(
                    "env {i} (`{}`) has exactly one of a value and a reference",
                    e.name
                ));
            }
        }
        out
    }
}

impl RunRequest {
    /// What a host task cannot have: it runs on the server itself, with nothing of One's.
    fn host_problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.process.is_some() || self.image.is_some() {
            out.push("a host task runs on the server itself: no `process` or `image`".to_owned());
        }
        if let Some(user) = &self.host_as
            && !is_host_user(user)
        {
            out.push(format!("`{user}` is not a user name of a host"));
        }
        if self.command.iter().map(String::len).sum::<usize>() > MAX_HOST_COMMAND_BYTES {
            out.push("a host task's command or script is at most 64 KiB".to_owned());
        }
        if !self.env.is_empty()
            || self.stdin.is_some()
            || self.mounts.is_some()
            || self.helper_bin
            || self.scratch_mib.is_some()
            || self.resources.is_some()
            || self.mode == crate::workload::JobMode::Exec
        {
            out.push(
                "a host task takes no variables, input, mounts, limits or mode of One's".to_owned(),
            );
        }
        out
    }

    /// What an `exec` run cannot have: it runs in a replica of its process, as the replica is.
    fn exec_problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.process.is_none() {
            out.push("an `exec` run runs in a replica of a process: give `process`".to_owned());
        }
        if self.helper_bin || self.scratch_mib.is_some() || self.mounts.is_some() {
            out.push("an `exec` run has its replica's mounts, and no others".to_owned());
        }
        if self.network != RunNetwork::Environment {
            out.push("an `exec` run has its replica's network".to_owned());
        }
        if self.resources.is_some() {
            out.push("an `exec` run counts against its replica's limits".to_owned());
        }
        if self.stdin.is_some() {
            out.push("an `exec` run takes no standard input".to_owned());
        }
        if self.env.iter().any(|e| e.value.is_none()) {
            out.push(
                "an `exec` run's own variables are plain values; the replica has its secrets"
                    .to_owned(),
            );
        }
        out
    }
}

/// Whose run it is (spec 040 decision 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum RunKind {
    /// A person's job or command.
    #[default]
    User,
    /// Another spec's work, its permission checked by its caller; hidden from job lists.
    System,
}

impl RunKind {
    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's skip_serializing_if passes a reference"
    )]
    fn is_user(&self) -> bool {
        *self == Self::User
    }
}

/// The network a run joins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum RunNetwork {
    /// The environment's, like its processes.
    #[default]
    Environment,
    /// None at all (a test-restore).
    None,
}

impl RunNetwork {
    #[allow(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's skip_serializing_if passes a reference"
    )]
    fn is_environment(&self) -> bool {
        *self == Self::Environment
    }
}

/// A run's standard input: carried to the target, never printed (its `Debug` says how long it is).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunStdin(pub String);

impl std::fmt::Debug for RunStdin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RunStdin({} bytes)", self.0.len())
    }
}

/// A started run (spec H19).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RunHandle {
    /// The key the run was started with.
    pub run_key: String,
    /// The target's own reference for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<String>,
}

/// Where a run stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// Accepted, not started.
    Pending,
    /// Running.
    Running,
    /// Ended with code zero.
    Succeeded,
    /// Ended with another code, or could not start.
    Failed,
    /// Stopped at its deadline.
    TimedOut,
    /// Stopped on request.
    Canceled,
    /// The target cannot tell (also what a state a newer agent reports reads as).
    #[default]
    #[serde(other)]
    Unknown,
}

impl RunState {
    /// It has ended: nothing about it changes any more.
    #[must_use]
    pub fn ended(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::TimedOut | Self::Canceled
        )
    }
}

/// Why a run ended (spec 040 decision 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunReason {
    /// Its command ended with code zero.
    Completed,
    /// Its command ended with another code.
    Failed,
    /// The engine killed it for its memory.
    Oom,
    /// It ran past its deadline.
    Timeout,
    /// A newer occurrence replaced it (`concurrency: replace`).
    Replaced,
    /// It was stopped on request, or the node killed it.
    Killed,
    /// It never started (its image, a mount, the engine).
    StartError,
    /// A reason a newer agent reports.
    #[serde(other)]
    Other,
}

/// A run's status (spec H19).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
pub struct RunStatus {
    /// Where it stands.
    pub state: RunState,
    /// Its exit code, once it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Why it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RunReason>,
    /// When it started, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    /// When it ended, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    /// Where it ran: a node, or a pod.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<String>,
    /// The last lines of its output (at most 20 lines and 4 KiB), as the target's redaction left
    /// them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<String>,
}

/// A call to a process's own address (spec H21).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HttpRequest {
    /// The method.
    pub method: String,
    /// The path and query.
    pub path: String,
    /// The headers.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: Vec<u8>,
}

/// The process's answer (spec H21).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HttpResponse {
    /// The status code.
    pub status: u16,
    /// The headers.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: Vec<u8>,
}
