//! The console v2 control channel (spec 008; rules R65, R66).
//!
//! Structured side-channels travel on the console relay, under the console's own authorization:
//! [`Control`] messages from the runner to the browsers (a plan proposal, a worker, a hook
//! decision, the active profile, the MCP prompts, a checkpoint, a validate report, an op notice),
//! and typed [`Op`]s from a writable browser to the runner.
//!
//! The boundary is strict, so no project content can cross it (027 FR-021–FR-023):
//! - every op and payload shape refuses unknown fields (a control envelope's extra top-level
//!   keys are dropped when it is re-serialized, never forwarded);
//! - a deep key scan refuses a denylisted content key anywhere in a message
//!   ([`CONTENT_DENYLIST`]), before the typed parse;
//! - each kind has one direction: a `hook` decision is computed by `0` and only ever flows to
//!   the browsers;
//! - an op carries the browser's own content-free id, keyed `v2op:<session>:<kind>:<opId>`, so a
//!   redelivered op takes effect once and two different ops never merge.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Keys no control message or op may carry, at any depth (027 `CONTROL_MESSAGE_CONTENT_DENYLIST`):
/// project content lives in the person's Git and on the render store, never on this channel.
pub const CONTENT_DENYLIST: &[&str] = &[
    "body",
    "content",
    "html",
    "facts",
    "everYml",
    "overlay",
    "secret",
    "secrets",
    "rendered",
    "output",
    "agentDef",
    "journal",
    "diff",
    "fileContents",
];

/// Whether `value` carries a denylisted key anywhere (keys only; values are never inspected).
#[must_use]
pub fn carries_content(value: &Value) -> bool {
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| CONTENT_DENYLIST.contains(&k.as_str()) || carries_content(v)),
        Value::Array(items) => items.iter().any(carries_content),
        _ => false,
    }
}

fn non_empty(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 512
}

fn profile_name(name: Option<&str>) -> bool {
    name.is_none_or(|n| {
        !n.is_empty()
            && n.len() <= 64
            && !n.starts_with('-')
            && n.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

/// A handle that is typed or passed on as one word: a checkpoint, a deployment, an op id.
fn handle(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b':'))
}

/// An MCP server or prompt name that is safe to type as part of a slash command.
fn mcp_name(s: &str, underscore: bool) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-') || (underscore && b == b'_')
        })
}

/// An op id the browser chooses (content-free), so distinct ops are never merged.
#[must_use]
pub fn valid_op_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A typed op from a writable browser (027 `V2JobOp`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Op {
    /// A teaching verb run in the session's checkout.
    Teach {
        /// `init`, `memory` or `validate`.
        verb: TeachVerb,
        /// `memory` only: the guidance to add.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edit: Option<String>,
    },
    /// `/plan <intent>`: propose only.
    Plan {
        /// What to plan.
        intent: String,
    },
    /// Dispatch a specialist sub-agent (`.ever/agents/<name>.md`).
    Worker {
        /// The agent.
        #[serde(rename = "agentName")]
        agent_name: String,
    },
    /// Mark a checkpoint.
    Checkpoint {
        /// A label.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// `/rewind <id>`: the data repo and the conversation, together.
    Rewind {
        /// The checkpoint.
        #[serde(rename = "checkpointId")]
        checkpoint_id: String,
    },
    /// Select a named profile (`null` for none).
    Profile {
        /// `[a-z0-9-]+`.
        #[serde(rename = "profileName")]
        profile_name: Option<String>,
    },
    /// Promote a deployment (a distinct operation from `/rewind`, 027 FR-013).
    Promote {
        /// The deployment.
        #[serde(rename = "deploymentId")]
        deployment_id: String,
    },
    /// Roll production back.
    Rollback {
        /// The deployment, or the previous one.
        #[serde(
            rename = "deploymentId",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        deployment_id: Option<String>,
    },
}

/// The teaching verbs (027 FR-014).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TeachVerb {
    /// Scaffold `.ever/instructions.md` and the journal.
    Init,
    /// Append to `.ever/instructions.md`.
    Memory,
    /// Check the data repo, read-only.
    Validate,
}

impl Op {
    /// Parses an op from a browser: denylist first, then the strict shape and its rules.
    #[must_use]
    pub fn parse(value: &Value) -> Option<Self> {
        if carries_content(value) {
            return None;
        }
        let op: Self = serde_json::from_value(value.clone()).ok()?;
        op.valid().then_some(op)
    }

    fn valid(&self) -> bool {
        match self {
            Self::Teach { verb, edit } => match verb {
                TeachVerb::Memory => edit
                    .as_deref()
                    .is_some_and(|e| !e.trim().is_empty() && e.len() <= 4096),
                _ => edit.is_none(),
            },
            Self::Plan { intent } => non_empty(intent),
            Self::Worker { agent_name } => {
                non_empty(agent_name)
                    && agent_name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            }
            Self::Checkpoint { label } => label.as_deref().is_none_or(non_empty),
            Self::Rewind { checkpoint_id } => handle(checkpoint_id),
            Self::Profile { profile_name: p } => profile_name(p.as_deref()),
            Self::Promote { deployment_id } => handle(deployment_id),
            Self::Rollback { deployment_id } => deployment_id.as_deref().is_none_or(handle),
        }
    }

    /// The op's kind.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Teach { .. } => "teach",
            Self::Plan { .. } => "plan",
            Self::Worker { .. } => "worker",
            Self::Checkpoint { .. } => "checkpoint",
            Self::Rewind { .. } => "rewind",
            Self::Profile { .. } => "profile",
            Self::Promote { .. } => "promote",
            Self::Rollback { .. } => "rollback",
        }
    }

    /// The idempotency key (027 FR-025). With the browser's own op id it is
    /// `v2op:<session>:<kind>:<id>`: a redelivery of that op collapses, and two different ops
    /// (a second memory edit, a new plan) never do. Without one it is
    /// `v2op:<session>:<tag>`, where the tag leaves out free text.
    #[must_use]
    pub fn idempotency_key_for(&self, session: &str, id: Option<&str>) -> String {
        match id.filter(|i| valid_op_id(i)) {
            Some(id) => format!("v2op:{session}:{}:{id}", self.kind()),
            None => self.idempotency_key(session),
        }
    }

    /// The content-free key, `v2op:<session>:<tag>`: at most one plan and one checkpoint in
    /// flight per session.
    #[must_use]
    pub fn idempotency_key(&self, session: &str) -> String {
        let tag = match self {
            Self::Teach { verb, .. } => format!("teach:{verb:?}").to_lowercase(),
            Self::Plan { .. } => "plan".into(),
            Self::Worker { agent_name } => format!("worker:{agent_name}"),
            Self::Checkpoint { .. } => "checkpoint".into(),
            Self::Rewind { checkpoint_id } => format!("rewind:{checkpoint_id}"),
            Self::Profile { profile_name } => {
                format!("profile:{}", profile_name.as_deref().unwrap_or("-"))
            }
            Self::Promote { deployment_id } => format!("promote:{deployment_id}"),
            Self::Rollback { deployment_id } => {
                format!(
                    "rollback:{}",
                    deployment_id.as_deref().unwrap_or("previous")
                )
            }
        };
        format!("v2op:{session}:{tag}")
    }
}

/// The op kinds a notice may name (027 `HostedOpNotice.op`, plus `teach` and `profile`).
const OP_KINDS: &[&str] = &[
    "teach",
    "plan",
    "worker",
    "checkpoint",
    "rewind",
    "profile",
    "promote",
    "rollback",
];

/// A hook event (027).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HookEvent {
    /// The session started.
    SessionStart,
    /// A prompt was submitted.
    UserPromptSubmit,
    /// Before a tool runs.
    PreToolUse,
    /// After a tool ran.
    PostToolUse,
    /// The turn stopped.
    Stop,
    /// Before compaction.
    PreCompact,
}

/// A hook's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookDecision {
    /// Go ahead.
    Allow,
    /// Refused.
    Deny,
    /// Ask the person.
    Ask,
    /// Decide later.
    Defer,
}

/// A `/plan` proposal: a summary and a preview link; nothing applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PlanProposal {
    /// The session.
    pub session_id: String,
    /// The project.
    pub project_ref: String,
    /// A summary only: the full diff is in the person's Git.
    pub data_diff_summary: String,
    /// Opened as a link, never an iframe.
    pub preview_render_url: String,
    /// Always false: plan mode applies nothing.
    pub applied: bool,
}

/// A background sub-agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Worker {
    /// The worker.
    pub worker_id: String,
    /// The session.
    pub session_id: String,
    /// `.ever/agents/<name>.md` in the person's Git.
    pub agent_name: String,
    /// `running`, `done` or `error`.
    pub status: String,
}

/// A hook decision, for display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct HookNote {
    /// The session.
    pub session_id: String,
    /// The event.
    pub event: HookEvent,
    /// The tool, for tool events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// What the hook decided (in the job, authoritative).
    pub decision: HookDecision,
}

/// The active profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ProfileSelection {
    /// The session.
    pub session_id: String,
    /// The profile name, or none.
    pub profile_name: Option<String>,
}

/// One connected MCP server's prompt, as a slash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct McpPrompt {
    /// The server.
    pub server: String,
    /// The prompt.
    pub prompt: String,
    /// `/mcp__<server>__<prompt>`.
    pub slash: String,
    /// Always `connected-mcp-server`.
    pub source: String,
}

/// A checkpoint: Git refs in the person's repository, never a copy here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Checkpoint {
    /// The checkpoint.
    pub checkpoint_id: String,
    /// The session.
    pub session_id: String,
    /// A Git ref or commit in the person's repository.
    pub data_repo_ref: String,
    /// The conversation's position.
    pub conversation_ref: String,
}

/// `0 validate`'s report: read-only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ValidateReport {
    /// Schema errors.
    pub schema_errors: Vec<String>,
    /// Stale facts.
    pub stale_facts: Vec<String>,
    /// Contradictions.
    pub contradictions: Vec<String>,
    /// Always false: validation mutates nothing.
    pub mutated: bool,
}

/// A short, content-free acknowledgement of an op.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct OpNotice {
    /// The session.
    pub session_id: String,
    /// The op's kind.
    pub op: String,
    /// One human line, never content.
    pub text: String,
}

/// A control message from the runner to the browsers (027 `V2ControlMessage`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "lowercase")]
pub enum Control {
    /// A plan proposal.
    Plan(PlanProposal),
    /// A worker's status.
    Worker(Worker),
    /// A hook decision (display only; never accepted from a browser).
    Hook(HookNote),
    /// The active profile.
    Profile(ProfileSelection),
    /// The session's MCP prompts.
    Mcp(Vec<McpPrompt>),
    /// A checkpoint.
    Checkpoint(Checkpoint),
    /// A validate report.
    Validate(ValidateReport),
    /// An op's notice.
    Notice(OpNotice),
}

/// A preview link: https, or http on this machine only.
fn preview_url(s: &str) -> bool {
    url::Url::parse(s).is_ok_and(|u| match u.scheme() {
        "https" => true,
        "http" => matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    })
}

fn bounded(items: &[String]) -> bool {
    items.len() <= 200 && items.iter().all(|i| i.len() <= 512)
}

impl Control {
    /// Parses a message from the runner: denylist first, then the strict shape and its rules.
    #[must_use]
    pub fn parse(value: &Value) -> Option<Self> {
        if carries_content(value) {
            return None;
        }
        let message: Self = serde_json::from_value(value.clone()).ok()?;
        message.valid().then_some(message)
    }

    fn valid(&self) -> bool {
        match self {
            Self::Plan(p) => {
                non_empty(&p.session_id)
                    && non_empty(&p.project_ref)
                    && p.data_diff_summary.len() <= 2048
                    && preview_url(&p.preview_render_url)
                    && !p.applied
            }
            Self::Worker(w) => {
                non_empty(&w.worker_id)
                    && non_empty(&w.agent_name)
                    && matches!(w.status.as_str(), "running" | "done" | "error")
            }
            Self::Hook(h) => {
                non_empty(&h.session_id) && h.tool.as_deref().is_none_or(|t| t.len() <= 128)
            }
            Self::Profile(p) => profile_name(p.profile_name.as_deref()),
            Self::Mcp(prompts) => {
                prompts.len() <= 256
                    && prompts.iter().all(|p| {
                        mcp_name(&p.server, false)
                            && mcp_name(&p.prompt, true)
                            && p.source == "connected-mcp-server"
                            && p.slash == format!("/mcp__{}__{}", p.server, p.prompt)
                    })
            }
            Self::Checkpoint(c) => {
                handle(&c.checkpoint_id)
                    && handle(&c.data_repo_ref)
                    && non_empty(&c.conversation_ref)
            }
            Self::Validate(r) => {
                !r.mutated
                    && bounded(&r.schema_errors)
                    && bounded(&r.stale_facts)
                    && bounded(&r.contradictions)
            }
            Self::Notice(n) => {
                OP_KINDS.contains(&n.op.as_str()) && non_empty(&n.text) && n.text.len() <= 200
            }
        }
    }

    /// The message's kind.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Plan(_) => "plan",
            Self::Worker(_) => "worker",
            Self::Hook(_) => "hook",
            Self::Profile(_) => "profile",
            Self::Mcp(_) => "mcp",
            Self::Checkpoint(_) => "checkpoint",
            Self::Validate(_) => "validate",
            Self::Notice(_) => "notice",
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use serde_json::json;

    use super::{Control, Op, carries_content};

    #[test]
    fn ops_are_strict_and_content_free() {
        let plan = Op::parse(&json!({ "kind": "plan", "intent": "add a careers page" })).unwrap();
        assert_eq!(plan.kind(), "plan");
        assert_eq!(
            plan.idempotency_key("s1"),
            "v2op:s1:plan",
            "the intent is not in the key"
        );
        assert!(
            Op::parse(&json!({ "kind": "plan", "intent": "x", "content": "<p>" })).is_none(),
            "unknown or content fields refused"
        );
        assert!(
            Op::parse(&json!({ "kind": "teach", "verb": "memory" })).is_none(),
            "memory needs an edit"
        );
        assert!(Op::parse(&json!({ "kind": "teach", "verb": "init" })).is_some());
        assert!(Op::parse(&json!({ "kind": "profile", "profileName": "Staging!" })).is_none());
        assert!(Op::parse(&json!({ "kind": "profile", "profileName": null })).is_some());
        assert!(Op::parse(&json!({ "kind": "worker", "agentName": "../etc" })).is_none());
        let rewind = Op::parse(&json!({ "kind": "rewind", "checkpointId": "c3" })).unwrap();
        assert_eq!(rewind.idempotency_key("s1"), "v2op:s1:rewind:c3");
        assert!(
            Op::parse(&json!({ "kind": "rewind", "checkpointId": "c3 --hard" })).is_none(),
            "a handle is one word"
        );
        assert!(Op::parse(&json!({ "kind": "profile", "profileName": "-x" })).is_none());
        assert_eq!(
            plan.idempotency_key_for("s1", Some("01JABC")),
            "v2op:s1:plan:01JABC",
            "the browser's op id keeps distinct ops apart"
        );
        assert_eq!(
            plan.idempotency_key_for("s1", Some("bad id!")),
            "v2op:s1:plan"
        );
    }

    #[test]
    fn control_messages_carry_no_content() {
        let plan = json!({ "kind": "plan", "payload": {
            "sessionId": "s1", "projectRef": "p1", "dataDiffSummary": "2 facts changed",
            "previewRenderUrl": "https://one-preview.ever.app/p1", "applied": false } });
        assert_eq!(Control::parse(&plan).unwrap().kind(), "plan");
        let mut leaky = plan.clone();
        leaky["payload"]["diff"] = json!("--- a/x");
        assert!(
            Control::parse(&leaky).is_none(),
            "a diff body never crosses"
        );
        let mut applied = plan;
        applied["payload"]["applied"] = json!(true);
        assert!(
            Control::parse(&applied).is_none(),
            "plan mode applies nothing"
        );
        let report = json!({ "kind": "validate", "payload": {
            "schemaErrors": [], "staleFacts": ["jobs/3"], "contradictions": [], "mutated": false } });
        assert!(Control::parse(&report).is_some());
        let mcp = json!({ "kind": "mcp", "payload": [{ "server": "github", "prompt": "triage",
            "slash": "/mcp__github__triage", "source": "connected-mcp-server" }] });
        assert!(Control::parse(&mcp).is_some());
        let forged = json!({ "kind": "mcp", "payload": [{ "server": "github", "prompt": "triage",
            "slash": "/deploy", "source": "connected-mcp-server" }] });
        assert!(
            Control::parse(&forged).is_none(),
            "the slash is the server's prompt"
        );
        let typed = json!({ "kind": "mcp", "payload": [{ "server": "github", "prompt": "x\r/deploy",
            "slash": "/mcp__github__x\r/deploy", "source": "connected-mcp-server" }] });
        assert!(
            Control::parse(&typed).is_none(),
            "a prompt name is one safe word"
        );
        let insecure = json!({ "kind": "plan", "payload": {
            "sessionId": "s1", "projectRef": "p1", "dataDiffSummary": "",
            "previewRenderUrl": "http://evil.example/x", "applied": false } });
        assert!(
            Control::parse(&insecure).is_none(),
            "a preview link is https"
        );
        assert!(carries_content(&json!([{ "a": { "secrets": 1 } }])));
        assert!(
            !carries_content(&json!({ "a": "secret" })),
            "values are not inspected"
        );
    }
}
