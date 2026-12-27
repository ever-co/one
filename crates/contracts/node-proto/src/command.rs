//! Commands: what One asks a node agent to do, and what the agent answers (decisions 13, 13a, 14).
//!
//! A command is a **name** and a JSON **payload**. The name is the unit of growth: a later spec
//! adds a row to the catalogue and a handler in the agent; nothing else changes. An agent
//! advertises the names it handles in its `hello`; One sends only those, and an agent asked for a
//! name it does not handle answers [`ErrorCode::UNSUPPORTED`].

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::task::TaskStatus;

/// The longest command name.
pub const MAX_NAME: usize = 64;

/// The longest idempotency key (the same bound as the workload target's key).
pub const MAX_KEY: usize = 200;

/// Whether `name` is a well-formed command name: lower-case words of letters, digits and `_`,
/// joined by dots (`facts`, `logs.tail`, `db.postgres.backup`).
#[must_use]
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name.split('.').all(|word| {
            let mut chars = word.chars();
            chars.next().is_some_and(|c| c.is_ascii_lowercase())
                && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
}

/// Whether `key` is a well-formed idempotency key: 1 to [`MAX_KEY`] printable ASCII characters.
#[must_use]
pub fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_KEY && key.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// One command of the catalogue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    /// The name on the wire.
    pub name: &'static str,
    /// The spec that defines its payload and its answer.
    pub owner: &'static str,
    /// It may outlive one round trip: it runs as a task (decision 13a).
    pub task: bool,
}

const fn spec(name: &'static str, owner: &'static str, task: bool) -> CommandSpec {
    CommandSpec { name, owner, task }
}

/// `doctor`: validate the host (decision 3).
pub const DOCTOR: &str = "doctor";
/// `facts`: the node's facts now.
pub const FACTS: &str = "facts";
/// `engine.info`: the container engine and its version.
pub const ENGINE_INFO: &str = "engine.info";
/// `apply`: a node-level desired state (spec H05 defines the content).
pub const APPLY: &str = "apply";
/// `observe`: what runs on the node (spec H05).
pub const OBSERVE: &str = "observe";
/// `logs.tail`: follow a process's log.
pub const LOGS_TAIL: &str = "logs.tail";
/// `logs.range`: a stretch of a process's log.
pub const LOGS_RANGE: &str = "logs.range";
/// `metrics.ring`: the node's last hour of 10-s points (spec 037 / H16), payload `{ "name"?,
/// "subject"?, "since_ms"? }`, answer `{ "points": [Sample] }`.
pub const METRICS_RING: &str = "metrics.ring";
/// `probe.run`: one run of an uptime check from the node, inside the workspace's own network (spec
/// 037 / H16, decision 30), payload `{ "check": { "kind", "config" }, "timeout_s" }`, answer the
/// run's outcome (`{ "ok", "latency_ms", "error"?, "warning"?, "status"? }`). The payload never
/// carries a secret.
pub const PROBE_RUN: &str = "probe.run";
/// The node's images, with what uses and keeps each (spec 026 / H05: the inventory).
pub const IMAGES_LIST: &str = "images.list";
/// `images.prepull`: pull a release's images before its rollout (spec 026 / H05, decision 19).
pub const IMAGES_PREPULL: &str = "images.prepull";
/// `policy.apply`: the node's effective agent policy (spec 025 / H04).
pub const POLICY_APPLY: &str = "policy.apply";
/// `exec.open`: open an interactive session; the agent dials the console relay (decision 9).
pub const EXEC_OPEN: &str = "exec.open";
/// `exec.close`: end an interactive session.
pub const EXEC_CLOSE: &str = "exec.close";
/// `files.list`: list a directory of a volume or a declared path.
pub const FILES_LIST: &str = "files.list";
/// `files.read`: read a file.
pub const FILES_READ: &str = "files.read";
/// `files.write`: write a file.
pub const FILES_WRITE: &str = "files.write";
/// `edge.apply`: the edge proxy's configuration (spec H06).
pub const EDGE_APPLY: &str = "edge.apply";
/// `edge.tunnel`: dial One's relay back for one client connection to the node's edge (spec H06
/// decision 17; the payload is the edge contract's `TunnelOpen`).
pub const EDGE_TUNNEL: &str = "edge.tunnel";
/// `mesh.apply`: the mesh peers (spec H26).
pub const MESH_APPLY: &str = "mesh.apply";
/// `task.status`: where a task stands (decision 13a).
pub const TASK_STATUS: &str = "task.status";
/// `task.clean`: remove a finished task's leftovers.
pub const TASK_CLEAN: &str = "task.clean";
/// `agent.update`: update the agent to a signed release (decision 15).
pub const AGENT_UPDATE: &str = "agent.update";
/// `agent.uninstall`: remove the agent (decision 16).
pub const AGENT_UNINSTALL: &str = "agent.uninstall";

/// **The v1 command set** (decision 13).
pub const V1: &[CommandSpec] = &[
    spec(DOCTOR, "H04", false),
    spec(FACTS, "H04", false),
    spec(ENGINE_INFO, "H04", false),
    spec(APPLY, "H05", true),
    spec(OBSERVE, "H05", false),
    spec(LOGS_TAIL, "H05", false),
    spec(LOGS_RANGE, "H05", false),
    spec(IMAGES_LIST, "H05", false),
    spec(IMAGES_PREPULL, "H05", false),
    spec(POLICY_APPLY, "H04", false),
    spec(EXEC_OPEN, "H18", false),
    spec(EXEC_CLOSE, "H18", false),
    spec(FILES_LIST, "H18", false),
    spec(FILES_READ, "H18", false),
    spec(FILES_WRITE, "H18", false),
    spec(EDGE_APPLY, "H06", true),
    spec(EDGE_TUNNEL, "H06", false),
    spec(MESH_APPLY, "H26", false),
    spec(crate::run::RUN_START, "H19", false),
    spec(crate::run::RUN_STATUS, "H19", false),
    spec(crate::run::RUN_CANCEL, "H19", false),
    spec(crate::job::JOBS_SUSPEND, "H19", false),
    spec(crate::job::SERVER_TASK, "H19", false),
    spec(TASK_STATUS, "H04", false),
    spec(TASK_CLEAN, "H04", false),
    spec(AGENT_UPDATE, "H04", true),
    spec(AGENT_UNINSTALL, "H04", true),
    spec(crate::gateway::APP_GATEWAY_APPLY, "H67", true),
    spec(crate::gateway::APP_GATEWAY_LOOK, "H67", false),
];

/// **Names later specs reserved** (decision 13): a name, or a prefix ending in `.` that reserves
/// every name under it, with the spec that owns it. The owner moves its rows into a command set of
/// its own when it builds them; until then no other spec may use the name.
pub const EXTENSIONS: &[(&str, &str)] = &[
    ("config.lease", "H09"),
    ("probe.http", "H10"),
    ("build.", "H11"),
    ("volume.", "H13"),
    ("transfer.", "H13"),
    ("metrics.ring", "H16"),
    ("probe.run", "H16"),
    ("tcp.open", "H18"),
    ("files.", "H18"),
    ("http.call", "H21"),
    ("kube.", "H07"),
    ("services.apply", "H26"),
    ("k8s.", "H28"),
    ("db.postgres.", "H29"),
    ("posture", "H30"),
    ("harden.apply", "H30"),
    ("firewall.apply", "H30"),
    ("guard.bans", "H30"),
    ("host.patch", "H30"),
    ("runtime.install", "H30"),
    ("host.", "H31"),
    ("vm.", "H31"),
    ("image.ensure", "H31"),
    ("net.apply", "H32"),
    ("objects.apply", "H34"),
    ("system.", "H35"),
    ("agent.reenroll", "H37"),
    ("aliases.set", "H37"),
    ("adopt.", "H37"),
    ("runtime.suspend", "H38"),
    ("runtime.resume", "H38"),
    ("cache.", "H39"),
    ("director.apply", "H40"),
    ("edge.status", "H40"),
    ("edge.upgrade", "H40"),
    ("functions.", "H43"),
    ("bindings.", "H44"),
    ("egress.", "H45"),
    ("connector.", "H47"),
    ("gateway.", "H47"),
    ("inventory.scan", "H59"),
    ("adopted.", "H59"),
    ("support.collect", "H48"),
    ("namespaces.", "H51"),
    ("lan.apply", "H55"),
    ("machines.", "H58"),
    ("app_gateway.", "H67"),
];

/// The spec that owns `name`: its row in [`V1`], or the longest entry of [`EXTENSIONS`] that
/// names it or is a prefix of it. `None` for a name nobody reserved.
#[must_use]
pub fn owner_of(name: &str) -> Option<&'static str> {
    if let Some(found) = V1.iter().find(|c| c.name == name) {
        return Some(found.owner);
    }
    EXTENSIONS
        .iter()
        .filter(|(reserved, _)| {
            *reserved == name || (reserved.ends_with('.') && name.starts_with(reserved))
        })
        .max_by_key(|(reserved, _)| reserved.len())
        .map(|(_, owner)| *owner)
}

/// Whether a v1 command may run as a task.
#[must_use]
pub fn is_task(name: &str) -> bool {
    V1.iter().any(|c| c.name == name && c.task)
}

/// One command, One → agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Command {
    /// This send's id (`cmd_<ULID>`); the result names it.
    pub id: String,
    /// The idempotency key (spec H02's step key): the same key never runs twice.
    pub key: String,
    /// The command's name.
    pub name: String,
    /// Its payload, the command's own shape. Never a secret value: references only.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub payload: Value,
    /// The agent refuses the command after this moment (milliseconds since the Unix epoch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    /// Who asked, for the audit trail the agent echoes back (decision 14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// The confirmed plan a command acting outside managed objects belongs to (decision 14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// One's Ed25519 signature (base64) over [`crate::identity::command_message`]: an agent that
    /// pinned One's key runs no command without a valid one (decision 14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sig: Option<String>,
}

impl Command {
    /// Whether the command's expiry has passed at `now_ms`. A command without one never expires.
    #[must_use]
    pub fn expired_at(&self, now_ms: u64) -> bool {
        self.expires_at_ms.is_some_and(|at| now_ms >= at)
    }
}

/// An error code of a refused or failed command. An open set: a code this build does not know
/// is kept as it is.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ErrorCode(pub String);

impl ErrorCode {
    /// The agent does not handle this command.
    pub const UNSUPPORTED: &'static str = "unsupported";
    /// The command arrived after its expiry.
    pub const EXPIRED: &'static str = "expired";
    /// The payload is not what the command takes.
    pub const INVALID: &'static str = "invalid";
    /// The agent refuses to do it (outside managed objects, not allowed here).
    pub const FORBIDDEN: &'static str = "forbidden";
    /// What the command names does not exist on the node.
    pub const NOT_FOUND: &'static str = "not_found";
    /// The agent is at its limit of commands in flight; send it again.
    pub const BUSY: &'static str = "busy";
    /// It was tried and failed.
    pub const FAILED: &'static str = "failed";
    /// It cannot be done now (`task.clean` of a task that still runs).
    pub const CONFLICT: &'static str = "conflict";

    /// A code.
    #[must_use]
    pub fn new(code: impl Into<String>) -> Self {
        Self(code.into())
    }

    /// The code's text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether sending the same command again may succeed.
    #[must_use]
    pub fn retryable(&self) -> bool {
        self.0 == Self::BUSY
    }
}

/// How a command ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    /// It was done; `value` is the command's answer.
    Ok {
        /// The answer.
        #[serde(default)]
        value: Value,
    },
    /// It runs as a task (decision 13a): progress follows as events, `task.status` asks.
    Accepted {
        /// The task.
        task: TaskStatus,
    },
    /// It was refused or it failed.
    Error {
        /// Why, for code.
        code: ErrorCode,
        /// Why, for a person.
        #[serde(default)]
        message: String,
        /// Where it failed and what to do next, when the agent knows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<Failure>,
    },
}

impl Outcome {
    /// A refusal.
    #[must_use]
    pub fn error(code: &str, message: impl Into<String>) -> Self {
        Self::Error {
            code: ErrorCode::new(code),
            message: message.into(),
            failure: None,
        }
    }

    /// A failure with what it knows: the phase, the output's tail, the next step.
    #[must_use]
    pub fn failed(message: impl Into<String>, failure: Failure) -> Self {
        Self::Error {
            code: ErrorCode::new(ErrorCode::FAILED),
            message: message.into(),
            failure: Some(failure),
        }
    }
}

/// What a failure says beyond its code and message: the step that failed, the end of its output,
/// and what the caller or a person does next. A new meaning is a new command name, never a new
/// reading of these fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Failure {
    /// The step that failed (`pull`, `start`, `run`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phase: String,
    /// The last lines of the output, at most [`Failure::TAIL_MAX`] bytes.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_tail: String,
    /// What to do next, for a person (and the caller's retry logic: `send the key again`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub next_step: String,
    /// Why a replica cannot start, typed (spec 026 decision 16a: `ImagePull`, `PortInUse`,
    /// `Insufficient`, `Mount`, `Policy`); absent for any other failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    /// What the node is short of, for `Insufficient`: `memory`, `cpu`, `disk` or `gpu`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
}

impl Failure {
    /// The longest output tail kept.
    pub const TAIL_MAX: usize = 4096;

    /// A failure in `phase` with `next_step`.
    #[must_use]
    pub fn new(phase: impl Into<String>, next_step: impl Into<String>) -> Self {
        Self {
            phase: phase.into(),
            output_tail: String::new(),
            next_step: next_step.into(),
            cause: None,
            resource: None,
        }
    }

    /// With the last [`Failure::TAIL_MAX`] bytes of `output` (cut at a character boundary).
    #[must_use]
    pub fn with_output(mut self, output: &str) -> Self {
        let mut start = output.len().saturating_sub(Self::TAIL_MAX);
        while !output.is_char_boundary(start) {
            start += 1;
        }
        output[start..].clone_into(&mut self.output_tail);
        self
    }
}

/// A command's result, agent → One.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandResult {
    /// The command's id.
    pub id: String,
    /// The command's idempotency key.
    pub key: String,
    /// How it ended.
    pub outcome: Outcome,
    /// The requesting principal, echoed (decision 14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// The agent answered from its record of the key: the command did not run again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replayed: bool,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{
        Command, EXTENSIONS, ErrorCode, Outcome, V1, is_task, owner_of, valid_key, valid_name,
    };

    #[test]
    fn the_catalogue_is_well_formed() {
        let mut seen = BTreeSet::new();
        for command in V1 {
            assert!(valid_name(command.name), "{}", command.name);
            assert!(
                seen.insert(command.name),
                "{} is listed twice",
                command.name
            );
            assert!(command.owner.starts_with('H'));
        }
        let mut reserved = BTreeSet::new();
        for (name, owner) in EXTENSIONS {
            assert!(
                valid_name(name.trim_end_matches('.')),
                "{name} is not a name or a prefix"
            );
            assert!(reserved.insert(*name), "{name} is reserved twice");
            assert!(owner.starts_with('H'));
        }
        // Decision 13's whole v1 set, by name.
        for name in [
            "doctor",
            "facts",
            "engine.info",
            "apply",
            "observe",
            "logs.tail",
            "logs.range",
            "exec.open",
            "exec.close",
            "files.list",
            "files.read",
            "files.write",
            "edge.apply",
            "edge.tunnel",
            "mesh.apply",
            "task.status",
            "task.clean",
            "agent.update",
            "agent.uninstall",
        ] {
            assert!(seen.contains(name), "{name} is missing from v1");
        }
    }

    #[test]
    fn a_name_has_one_owner() {
        assert_eq!(owner_of("facts"), Some("H04"));
        assert_eq!(owner_of("apply"), Some("H05"));
        // A v1 row wins over a later spec's prefix.
        assert_eq!(owner_of("files.read"), Some("H18"));
        assert_eq!(owner_of("files.stat"), Some("H18"));
        assert_eq!(owner_of("functions.invoke"), Some("H43"));
        assert_eq!(owner_of("bindings.apply"), Some("H44"));
        assert_eq!(owner_of("egress.lease"), Some("H45"));
        assert_eq!(owner_of("cache.purge"), Some("H39"));
        assert_eq!(owner_of("lan.apply"), Some("H55"));
        assert_eq!(owner_of("app_gateway.apply"), Some("H67"));
        assert_eq!(owner_of("app_gateway.shadow"), Some("H67"));
        assert!(is_task("app_gateway.apply"));
        assert_eq!(owner_of("app_gateway.look"), Some("H67"));
        assert!(!is_task("app_gateway.look"));
        // Spec 068 (H47) keeps `gateway.` for its own gateways.
        assert_eq!(owner_of("gateway.apply"), Some("H47"));
        assert_eq!(owner_of("gateway.status"), Some("H47"));
        // The longest reservation wins: `host.patch` is H30's, the rest of `host.` is H31's.
        assert_eq!(owner_of("host.patch"), Some("H30"));
        assert_eq!(owner_of("host.reboot"), Some("H31"));
        // Known-good control: a name nobody reserved has no owner.
        assert_eq!(owner_of("teleport.now"), None);
        assert!(is_task("apply") && !is_task("facts") && !is_task("teleport.now"));
    }

    #[test]
    fn names_and_keys_are_checked() {
        for good in ["facts", "logs.tail", "db.postgres.backup", "a1.b_2"] {
            assert!(valid_name(good), "{good}");
        }
        for bad in [
            "",
            "Facts",
            ".facts",
            "facts.",
            "logs..tail",
            "1st",
            "a b",
            "a;b",
            "$(x)",
        ] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(!valid_name(&"a".repeat(65)));
        assert!(valid_key("prg_01J:install_engine:3"));
        assert!(!valid_key("") && !valid_key("a b") && !valid_key("a\nb"));
        assert!(!valid_key(&"k".repeat(201)));
    }

    #[test]
    fn a_command_expires_at_its_moment_and_not_before() {
        let mut command = Command {
            id: "cmd_1".into(),
            key: "k".into(),
            name: "facts".into(),
            payload: serde_json::Value::Null,
            expires_at_ms: Some(1_000),
            principal: None,
            plan: None,
            sig: None,
        };
        assert!(!command.expired_at(999));
        assert!(command.expired_at(1_000) && command.expired_at(5_000));
        command.expires_at_ms = None;
        assert!(!command.expired_at(u64::MAX));
    }

    #[test]
    fn outcomes_have_one_wire_shape_and_unknown_codes_survive() {
        assert_eq!(
            serde_json::to_value(Outcome::Ok {
                value: serde_json::json!({ "n": 1 })
            })
            .unwrap(),
            serde_json::json!({ "status": "ok", "value": { "n": 1 } })
        );
        let refused: Outcome = serde_json::from_value(serde_json::json!({
            "status": "error", "code": "a_code_of_a_newer_agent", "message": "no"
        }))
        .unwrap();
        let Outcome::Error { code, .. } = refused else {
            panic!("an error outcome");
        };
        assert_eq!(code.as_str(), "a_code_of_a_newer_agent");
        assert!(!code.retryable() && ErrorCode::new(ErrorCode::BUSY).retryable());
    }
}
