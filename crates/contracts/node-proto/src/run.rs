//! One-off and system runs on a node (spec 040 / H19 decisions 8 and 18): `run.start` starts a
//! container that runs a command to its end, `run.status` says where it stands, `run.cancel`
//! stops it.
//!
//! A run's template is a process the node already runs (its image, variables, secrets, files,
//! volumes, network, user and limits, as the last `apply` gave them), or an image of its own. A
//! system run may also get the agent's tools read-only at [`HELPER_BIN_TARGET`] and a scratch
//! directory at [`SCRATCH_TARGET`], emptied in every outcome. Its standard input carries what the
//! caller must not put in its arguments or environment; it is never written to disk, logged or
//! kept once given.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// `run.start`: start a run; the same key starts it once.
pub const RUN_START: &str = "run.start";
/// `run.status`: where a run stands.
pub const RUN_STATUS: &str = "run.status";
/// `run.cancel`: stop a run; an ended one stays as it ended.
pub const RUN_CANCEL: &str = "run.cancel";

/// The label a run's container carries: its run key's digest.
pub const LABEL_RUN: &str = "ever.run";
/// Where the agent's tools live on the node.
pub const HELPER_BIN_SOURCE: &str = "/var/lib/ever-one/bin";
/// Where a system run sees them, read-only.
pub const HELPER_BIN_TARGET: &str = "/ever/bin";
/// Where a system run's scratch directory is.
pub const SCRATCH_TARGET: &str = "/ever/scratch";
/// The most lines of a run's output its status keeps.
pub const TAIL_LINES: usize = 20;
/// The most bytes of a run's output its status keeps.
pub const TAIL_BYTES: usize = 4 * 1024;

/// What a run starts from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunTemplate {
    /// A process the node runs for the run's resource, by name.
    Process(String),
    /// An image by digest; the run joins the environment's network (or none).
    Image(String),
    /// A host task (spec 040 decision 27): on the server itself, outside every container, as
    /// this user of the host. An agent older than it does not read the payload, and refuses it.
    Host(String),
}

/// A variable of a run beside its template's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEnv {
    /// Its name.
    pub name: String,
    /// A plain value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// A secret by reference, fetched just in time like a process's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_from: Option<crate::runtime::SecretOnNode>,
}

/// The payload of `run.start`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStart {
    /// The run's key (the workload target's idempotency key).
    pub key: String,
    /// `user` or `system`.
    pub kind: String,
    /// The workspace, project, environment and resource the run belongs to.
    pub workspace: String,
    /// See [`RunStart::workspace`].
    pub project: String,
    /// See [`RunStart::workspace`].
    pub environment: String,
    /// The resource's key on the target (`res_…`, or `res_…@ref`).
    pub resource: String,
    /// What it starts from.
    pub template: RunTemplate,
    /// The command and its arguments.
    pub command: Vec<String>,
    /// Variables set or replaced.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<RunEnv>,
    /// The template's volumes it gets, by mount target path's volume name; absent: all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volumes: Option<Vec<String>>,
    /// System runs only: the agent's tools at [`HELPER_BIN_TARGET`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub helper_bin: bool,
    /// System runs only: a scratch directory of this many MiB at [`SCRATCH_TARGET`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch_mib: Option<u32>,
    /// No network at all.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_network: bool,
    /// CPU in thousandths of a core and memory in MiB (0: the template's, else the engine's).
    #[serde(default)]
    pub cpu_millis: u32,
    /// See [`RunStart::cpu_millis`].
    #[serde(default)]
    pub memory_mib: u32,
    /// Seconds it may take before it is stopped.
    pub deadline_s: u32,
    /// Labels beside the agent's own.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Its standard input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    /// Inside a ready replica of the template process instead of a container of its own (spec
    /// 040 decision 16): its command and variables only. Sent only to an agent that says it runs
    /// them (`extra.jobs.exec` in its facts); an older one would start a container.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exec: bool,
}

impl std::fmt::Debug for RunStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunStart")
            .field("key", &self.key)
            .field("kind", &self.kind)
            .field("resource", &self.resource)
            .field("template", &self.template)
            .field("command", &self.command)
            .field("env", &self.env.iter().map(|e| &e.name).collect::<Vec<_>>())
            .field("helper_bin", &self.helper_bin)
            .field("scratch_mib", &self.scratch_mib)
            .field("no_network", &self.no_network)
            .field("deadline_s", &self.deadline_s)
            .field("stdin_bytes", &self.stdin.as_ref().map(String::len))
            .field("exec", &self.exec)
            .finish_non_exhaustive()
    }
}

/// The payload of `run.status` and `run.cancel`: the run's key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunAsk {
    /// The key it was started with.
    pub key: String,
}

/// Where a run stands: the answer of every `run.*` command.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RunReport {
    /// The key it was started with.
    pub key: String,
    /// `pending`, `running`, `succeeded`, `failed`, `timed_out`, `canceled` or `unknown`.
    pub state: String,
    /// Its exit code, once it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Why it ended: `completed`, `failed`, `oom`, `timeout`, `killed`, `start_error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When it started and ended, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    /// See [`RunReport::started_at_ms`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<i64>,
    /// The container's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// The last lines of its output (at most [`TAIL_LINES`] lines and [`TAIL_BYTES`] bytes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<String>,
    /// Why it could not start, when it could not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The last [`TAIL_LINES`] lines of `output`, at most [`TAIL_BYTES`] bytes (cut at a character).
#[must_use]
pub fn tail(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let kept = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
    if kept.len() <= TAIL_BYTES {
        return kept;
    }
    let mut start = kept.len() - TAIL_BYTES;
    while !kept.is_char_boundary(start) {
        start += 1;
    }
    kept[start..].to_owned()
}

/// The name of a run's container: `ever-run-` and the first 16 hex digits of its key's SHA-256.
#[must_use]
pub fn container_name(key_digest: &str) -> String {
    format!("ever-run-{}", &key_digest[..key_digest.len().min(16)])
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        reason = "a test: a failed assertion is the failure"
    )]

    use super::{RunStart, RunTemplate, TAIL_BYTES, tail};

    #[test]
    fn the_tail_keeps_the_last_twenty_lines_and_four_kib() {
        let many = (0..30).fold(String::new(), |mut out, i| {
            use std::fmt::Write as _;
            let _ = writeln!(out, "line {i}");
            out
        });
        let t = tail(&many);
        assert!(t.starts_with("line 10") && t.ends_with("line 29"), "{t}");
        let long = "é".repeat(5_000);
        let t = tail(&long);
        assert!(t.len() <= TAIL_BYTES && t.chars().all(|c| c == 'é'));
    }

    #[test]
    fn a_start_never_prints_its_input_nor_a_variable() {
        let start: RunStart = serde_json::from_value(serde_json::json!({
            "key": "k", "kind": "system", "workspace": "ws", "project": "p", "environment": "e",
            "resource": "res_1", "template": { "image": "r/x@sha256:1" },
            "command": ["dump"], "env": [{ "name": "TOKEN", "value": "v4lue" }],
            "deadline_s": 60, "stdin": "https://bucket/part?sig=s3cr3t"
        }))
        .unwrap();
        assert_eq!(start.template, RunTemplate::Image("r/x@sha256:1".into()));
        let printed = format!("{start:?}");
        assert!(
            !printed.contains("s3cr3t") && !printed.contains("v4lue"),
            "{printed}"
        );
        assert!(
            printed.contains("TOKEN") && printed.contains("stdin_bytes"),
            "{printed}"
        );
    }

    /// Spec 040 decision 16: `exec` is sent only when set, so a container run's payload is the
    /// one an older agent reads; one that says it reads back.
    #[test]
    fn exec_is_written_only_when_set() {
        let mut start: RunStart = serde_json::from_value(serde_json::json!({
            "key": "k", "kind": "user", "workspace": "ws", "project": "p", "environment": "e",
            "resource": "res_1", "template": { "process": "web" }, "command": ["report"],
            "deadline_s": 60
        }))
        .unwrap();
        assert!(!start.exec);
        assert!(serde_json::to_value(&start).unwrap().get("exec").is_none());
        start.exec = true;
        let sent = serde_json::to_value(&start).unwrap();
        assert_eq!(sent["exec"], true);
        assert!(serde_json::from_value::<RunStart>(sent).unwrap().exec);
    }

    /// Spec 040 decision 27: a host task's template names the host user it runs as.
    #[test]
    fn a_host_tasks_template_is_its_host_user() {
        let template: RunTemplate =
            serde_json::from_value(serde_json::json!({ "host": "root" })).unwrap();
        assert_eq!(template, RunTemplate::Host("root".into()));
        assert_eq!(
            serde_json::to_value(RunTemplate::Host("backup".into())).unwrap(),
            serde_json::json!({ "host": "backup" })
        );
    }
}
