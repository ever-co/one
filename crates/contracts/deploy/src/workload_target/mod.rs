//! The workload target seam (spec 024 / H03): how a workload of the resource model reaches a place
//! that runs it, next to [`crate::DeployTarget`] (which this module does not change).
//!
//! A [`WorkloadTarget`] is one adapter for one [`TargetKind`]: a server running the node agent, a
//! Kubernetes cluster, a `GitOps` repository, the Zero runtime, a VM host, or the in-memory fake.
//! Every adapter takes the same target-neutral [`Workload`] and answers the same verbs:
//!
//! - [`WorkloadTarget::plan`] compares the desired workload with what [`WorkloadTarget::observe`]
//!   reported and returns a [`Plan`]: data, shown to a person before a risky apply. Planning may
//!   read the target; it never writes.
//! - [`WorkloadTarget::apply`] carries a plan out, idempotent by its [`IdempotencyKey`]: the same
//!   key applied again has no second effect and answers [`Applied::replayed`].
//! - [`WorkloadTarget::observe`] reports what runs, per process. Only an observation says a
//!   workload is running; the platform never invents a status.
//! - [`WorkloadTarget::logs`], [`WorkloadTarget::exec`] and [`WorkloadTarget::metrics`] read a
//!   running workload over bounded channels.
//! - [`WorkloadTarget::destroy`] removes the workload and [`WorkloadTarget::export`] hands its
//!   portable artefacts back (constitution III).
//!
//! **What a kind cannot do it says twice:** the verb answers [`TargetError::Unsupported`] and the
//! matching key of [`Capabilities`] is false. The conformance suite (`ever-one-compute-conformance`)
//! checks both, on every adapter.
//!
//! **Growing the seam (decisions 1a, 7a, 7b).** Verbs later specs add ([`WorkloadTarget::run`] and
//! its companions for spec H19, [`WorkloadTarget::http_call`] for spec H21) have default bodies
//! answering `Unsupported`, and capability keys added later are optional and skipped when absent,
//! so an adapter written against the base set keeps compiling and serialising unchanged. Their
//! request and answer types are the smallest shape that compiles today; the owning spec grows them.
//!
//! **Errors are typed** ([`TargetError`]) because the caller acts differently on each: a transient
//! failure is retried with the same key, an unreachable target is waited for (its workloads keep
//! running), a full target may be re-placed, and an invalid request is permanent.

mod capabilities;
mod directory;
mod io;
mod plan;
mod requirements;
mod server_task;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

pub use capabilities::{BuildCapability, Capabilities, Protocols, VolumeSupport};
pub use directory::{
    AgentCallError, AgentChannel, AgentLink, AgentRole, CallContext, ListedTarget,
    MAX_LISTED_TARGETS, SingleUseToken, TargetDirectory, TargetDraft, TargetRegistrar,
    TargetReport, TargetUsage, TargetUser,
};
pub use io::{
    Artifact, ArtifactContent, ArtifactKind, DEFAULT_RUN_DEADLINE_S, ExecInput, ExecMode,
    ExecOutput, ExecPeer, ExecRequest, ExecSession, ExportArtifacts, HttpRequest, HttpResponse,
    LogLine, LogOutput, LogQuery, LogSender, LogStream, MAX_RUN_DEADLINE_S, MAX_RUN_STDIN_BYTES,
    MetricPoint, MetricSeries, MetricsQuery, Rendezvous, RunHandle, RunKind, RunNetwork, RunReason,
    RunRequest, RunState, RunStatus, RunStdin, Series,
};
pub use plan::{
    Applied, Change, Condition, DELIVERED, ExitInfo, Observed, PROPOSED, PartObserved, Plan,
    PlanAction, PreviousDefinition, ProcessObserved, ProcessPlan, ProcessState, ROLLOUT_FAILED,
    template_hash,
};

pub use io::{MAX_HOST_COMMAND_BYTES, is_host_user};
pub use requirements::{Requirements, Unmet};
pub use server_task::{ServerTask, ServerTaskOutcome};

use crate::workload::Workload;

/// The event the registry publishes when a target is made, changed or removed, on the topic of
/// each workspace it is for (`compute:<workspace>`): `{ "id": <target> }`. Its state is read back
/// from the registry ([`TargetDirectory::resolve`]): a removed target resolves to nothing.
pub const TARGETS_CHANGED: &str = "compute.targets_changed";

/// The conformance image contract: what a process started by the conformance suite does, on every
/// adapter. A real adapter runs the conformance image, which reads these; the fake reads them
/// itself.
pub mod conformance {
    /// The environment variable naming how the process behaves.
    pub const BEHAVIOR_ENV: &str = "EVER_CONFORMANCE_BEHAVIOR";
    /// Starts, answers its probes and stays up (the default when the variable is absent).
    pub const HEALTHY: &str = "healthy";
    /// Starts and stays up, but its readiness probe never passes.
    pub const PROBE_FAILS: &str = "probe-fails";
    /// A second variable the suite changes for a configuration-only update; `printenv` inside
    /// the process shows its value.
    pub const SETTING_ENV: &str = "EVER_CONFORMANCE_SETTING";
    /// Exits with a non-zero code right after starting, every time.
    pub const CRASH_LOOP: &str = "crash-loop";
    /// Starts and never exits on its own (a one-shot process that outlives its time limit).
    pub const RUNS_FOREVER: &str = "runs-forever";
    /// Starts and is ready, but answers every HTTP request with `500` (a failing smoke check).
    pub const SMOKE_FAILS: &str = "smoke-fails";
    /// The metric every adapter that claims `metrics` reports per process: CPU in thousandths of a
    /// core.
    pub const METRIC_CPU: &str = "cpu_millis";
    /// The second such metric: resident memory in bytes.
    pub const METRIC_MEMORY: &str = "memory_bytes";
}

/// The kinds of place a workload runs (spec 024 decision 4).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum TargetKind {
    /// One server running the node agent (specs H04, H05).
    Node,
    /// Several nodes scheduled together (spec H26).
    NodePool,
    /// An attached cluster, apply mode (spec H07).
    Kubernetes,
    /// A Git repository a `GitOps` controller applies (spec H07).
    Gitops,
    /// The Zero managed runtime (today's `hosting`; spec H21).
    ZeroRuntime,
    /// The bare-metal hosts running VMs in one scope and location (spec H31).
    VmHost,
    /// The in-memory target with fault injection (`deploy-fake`).
    Fake,
}

impl TargetKind {
    /// Every kind, in the order the schema lists them.
    pub const ALL: [Self; 7] = [
        Self::Node,
        Self::NodePool,
        Self::Kubernetes,
        Self::Gitops,
        Self::ZeroRuntime,
        Self::VmHost,
        Self::Fake,
    ];

    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::NodePool => "node-pool",
            Self::Kubernetes => "kubernetes",
            Self::Gitops => "gitops",
            Self::ZeroRuntime => "zero-runtime",
            Self::VmHost => "vm-host",
            Self::Fake => "fake",
        }
    }

    /// Parses a wire name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

impl std::fmt::Display for TargetKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A target's health, as its adapter last reported it (decision 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TargetHealth {
    /// Reachable and working.
    Healthy,
    /// Reachable, with a problem.
    Degraded,
    /// Not reachable: its workloads keep running what was last applied, new applies wait.
    Unreachable,
    /// Nothing has reported yet (also what a value a newer release stored reads as).
    #[default]
    #[serde(other)]
    Unknown,
}

impl TargetHealth {
    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Unreachable => "unreachable",
        }
    }

    /// Parses a wire name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "unknown" => Some(Self::Unknown),
            "healthy" => Some(Self::Healthy),
            "degraded" => Some(Self::Degraded),
            "unreachable" => Some(Self::Unreachable),
            _ => None,
        }
    }
}

/// One target, as the registry holds it (decision 4): the facts an adapter works from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetRow {
    /// `tgt_<ULID>`.
    pub id: String,
    /// The owning workspace; `None` for a platform target (offered to workspaces, decision 6).
    pub workspace: Option<WorkspaceId>,
    /// The kind, which names the adapter.
    pub kind: TargetKind,
    /// The name, unique in its scope.
    pub name: String,
    /// `key=value` labels.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// The kind's own settings (a node's `server_id`, a cluster's connection reference). Never a
    /// secret value.
    #[serde(default)]
    pub config: Value,
    /// What the target can do, as last computed (read leniently: see
    /// [`Capabilities::parse_stored`]).
    #[serde(default, deserialize_with = "stored_capabilities")]
    pub capabilities: Capabilities,
    /// What the target has room for (the kind's own shape).
    #[serde(default)]
    pub capacity: Value,
    /// Its health, as last reported.
    #[serde(default)]
    pub health: TargetHealth,
    /// The public addresses its agent reported (a node's; empty for other kinds): what DNS points
    /// the hosts it serves at (spec 027 / H06 decision 12a).
    #[serde(default, skip_serializing_if = "PublicAddresses::is_empty")]
    pub addresses: PublicAddresses,
}

/// A target's public addresses, by family. A node with only `v6` is IPv6-only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicAddresses {
    /// Public IPv4 addresses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub v4: Vec<String>,
    /// Public IPv6 addresses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub v6: Vec<String>,
}

impl PublicAddresses {
    /// Whether it holds no address.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.v4.is_empty() && self.v6.is_empty()
    }
}

fn stored_capabilities<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Capabilities, D::Error> {
    Ok(Capabilities::parse_stored(&Value::deserialize(d)?))
}

impl TargetRow {
    /// A row with empty labels, settings and capacity, and unknown health.
    #[must_use]
    pub fn new(id: impl Into<String>, kind: TargetKind, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            workspace: None,
            kind,
            name: name.into(),
            labels: BTreeMap::new(),
            config: Value::Object(serde_json::Map::new()),
            capabilities: Capabilities::default(),
            capacity: Value::Object(serde_json::Map::new()),
            health: TargetHealth::Unknown,
            addresses: PublicAddresses::default(),
        }
    }

    /// The staff scope a placement onto this platform target needs, when its settings name one
    /// ([`STAFF_SCOPE_KEY`]). A workspace's own target never needs one.
    #[must_use]
    pub fn staff_scope(&self) -> Option<&str> {
        if self.workspace.is_some() {
            return None;
        }
        self.config
            .get(STAFF_SCOPE_KEY)
            .and_then(Value::as_str)
            .filter(|scope| !scope.is_empty())
    }

    /// The staff workspace that attached this platform target, when its settings record one
    /// ([`STAFF_WORKSPACE_KEY`]). A workspace's own target has none.
    #[must_use]
    pub fn staff_workspace(&self) -> Option<WorkspaceId> {
        if self.workspace.is_some() {
            return None;
        }
        self.config
            .get(STAFF_WORKSPACE_KEY)
            .and_then(Value::as_str)
            .and_then(|ws| ws.parse().ok())
    }

    /// Whether this `GitOps` target writes spec 021's fleet layout ([`LAYOUT_KEY`] is
    /// [`FLEET_LAYOUT`], or it is the platform's staff-scoped target): the fleet's databases join
    /// its shared cluster (spec 035 / H14).
    #[must_use]
    pub fn fleet_layout(&self) -> bool {
        self.kind == TargetKind::Gitops
            && (self.config.get(LAYOUT_KEY).and_then(Value::as_str) == Some(FLEET_LAYOUT)
                || self.staff_scope().is_some())
    }
}

/// The key of a `GitOps` target's `config` that names the layout its files are written in (spec 035
/// / H14); a target attached before it was recorded has none.
pub const LAYOUT_KEY: &str = "layout";

/// Spec 021's fleet layout.
pub const FLEET_LAYOUT: &str = "fleet-v1";

/// The key of a platform target's `config` that names the staff workspace that attached it
/// (spec 028 decision 30: its connection writes the fleet's repository). Spec 035 decision 12:
/// the fleet's shared database cluster takes `attach` only from that workspace.
pub const STAFF_WORKSPACE_KEY: &str = "staff_workspace";

/// The key of a platform target's `config` that names the staff scope a placement onto it needs
/// (spec 028 decision 30: the fleet target is offered only to `admin:apps` staff). Placement
/// refuses anyone else, whatever the target's offers say.
pub const STAFF_SCOPE_KEY: &str = "staff_scope";

/// What a call to a target runs under: who asked and how long the call may take. Later specs add
/// fields; build one with [`TargetCx::new`] and the `with_*` methods.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct TargetCx {
    /// The person the call is made for, when there is one (a program's own call has none).
    pub actor: Option<AccountId>,
    /// How long the call may take: an adapter gives its outbound calls at most this.
    pub budget: Option<Duration>,
    /// A correlation id for the adapter's own logs.
    pub trace: Option<String>,
    /// The release (`rel_…`) being applied, awaited or withdrawn. A node names it when asking
    /// for secrets (spec 025 / H04). A `GitOps` target checks which proposal the rollout awaits.
    pub release: Option<String>,
}

impl TargetCx {
    /// A context with no actor and no budget.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Names the person asking.
    #[must_use]
    pub const fn with_actor(mut self, actor: AccountId) -> Self {
        self.actor = Some(actor);
        self
    }

    /// Bounds the call.
    #[must_use]
    pub const fn with_budget(mut self, budget: Duration) -> Self {
        self.budget = Some(budget);
        self
    }

    /// Names the call in the adapter's logs.
    #[must_use]
    pub fn with_trace(mut self, trace: impl Into<String>) -> Self {
        self.trace = Some(trace.into());
        self
    }

    /// Names the release the call applies, awaits or withdraws.
    #[must_use]
    pub fn with_release(mut self, release: impl Into<String>) -> Self {
        self.release = Some(release.into());
        self
    }
}

/// Which workload on a target: one resource (or one per-ref instance of it) in one environment.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct Subject {
    /// The workspace that owns the workload (on a platform target it is not the target's own).
    #[schema(value_type = String)]
    pub workspace: WorkspaceId,
    /// The project's id.
    pub project: String,
    /// The environment's id (`env_<ULID>`).
    pub environment: String,
    /// The resource's id (`res_<ULID>`).
    pub resource: String,
    /// A per-ref instance of the resource (a preview ref's key), when it is not the environment's
    /// own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
}

impl Subject {
    /// The environment's own instance of `resource`.
    #[must_use]
    pub fn new(
        workspace: WorkspaceId,
        project: impl Into<String>,
        environment: impl Into<String>,
        resource: impl Into<String>,
    ) -> Self {
        Self {
            workspace,
            project: project.into(),
            environment: environment.into(),
            resource: resource.into(),
            instance: None,
        }
    }

    /// The same resource's instance for one ref.
    #[must_use]
    pub fn with_instance(mut self, instance: impl Into<String>) -> Self {
        self.instance = Some(instance.into());
        self
    }

    /// A stable key for the workload on its target: the resource id, with the instance after `@`.
    #[must_use]
    pub fn key(&self) -> String {
        match &self.instance {
            Some(i) => format!("{}@{i}", self.resource),
            None => self.resource.clone(),
        }
    }
}

/// What makes an `apply`, a `destroy` or a `run` happen once (spec 023 decision 3): a program's
/// step key. The same key sent again has no second effect.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct IdempotencyKey(String);

impl TryFrom<String> for IdempotencyKey {
    type Error = String;

    fn try_from(key: String) -> Result<Self, Self::Error> {
        Self::new(key).ok_or_else(|| {
            format!(
                "an idempotency key is 1 to {} printable characters without spaces",
                Self::MAX_LEN
            )
        })
    }
}

impl From<IdempotencyKey> for String {
    fn from(key: IdempotencyKey) -> Self {
        key.0
    }
}

impl IdempotencyKey {
    /// The longest key an adapter must keep.
    pub const MAX_LEN: usize = 200;

    /// A key: 1 to [`IdempotencyKey::MAX_LEN`] printable ASCII characters without spaces.
    #[must_use]
    pub fn new(key: impl Into<String>) -> Option<Self> {
        let key = key.into();
        (!key.is_empty() && key.len() <= Self::MAX_LEN && key.bytes().all(|b| b.is_ascii_graphic()))
            .then_some(Self(key))
    }

    /// A key for any text: the text itself when it is a valid key, else `h:` and the SHA-256 of
    /// it. The same text always gives the same key.
    #[must_use]
    pub fn derived(text: &str) -> Self {
        Self::new(text).unwrap_or_else(|| Self(format!("h:{}", crate::workload::sha256(text))))
    }

    /// The key's text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for IdempotencyKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a target refused or failed (decision 3). The caller acts on the variant.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TargetError {
    /// A failure that may pass: retry with the same key.
    #[error("transient: {0}")]
    Transient(String),
    /// The target (its agent, its API) cannot be reached: wait, do not fail. Its workloads keep
    /// running what was last applied.
    #[error("unreachable: {0}")]
    Unreachable(String),
    /// No room: the scheduler may place the workload elsewhere (spec H26).
    #[error("no capacity: {0}")]
    Capacity(String),
    /// The request can never succeed as it is.
    #[error("invalid: {0}")]
    Invalid(String),
    /// This kind of target does not have the verb (its capability key is false too).
    #[error("unsupported: {0}")]
    Unsupported(String),
}

impl TargetError {
    /// The refusal of a verb this kind does not have.
    #[must_use]
    pub fn unsupported(verb: &str) -> Self {
        Self::Unsupported(verb.to_owned())
    }

    /// Whether the same call, with the same key, may succeed later ([`TargetError::Transient`] and
    /// [`TargetError::Unreachable`]).
    #[must_use]
    pub const fn may_pass(&self) -> bool {
        matches!(self, Self::Transient(_) | Self::Unreachable(_))
    }

    /// The variant's wire name, for problem documents and events.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Transient(_) => "transient",
            Self::Unreachable(_) => "unreachable",
            Self::Capacity(_) => "capacity",
            Self::Invalid(_) => "invalid",
            Self::Unsupported(_) => "unsupported",
        }
    }
}

impl From<TargetError> for OneError {
    fn from(e: TargetError) -> Self {
        match e {
            TargetError::Invalid(m) => Self::Invalid(m),
            TargetError::Unsupported(m) => Self::Invalid(format!("unsupported: {m}")),
            TargetError::Capacity(m) => Self::Conflict(format!("no capacity: {m}")),
            TargetError::Transient(m) | TargetError::Unreachable(m) => Self::Upstream {
                service: "target".into(),
                message: m,
            },
        }
    }
}

/// One adapter: everything the platform asks of a place that runs workloads.
///
/// The base verbs have no default body, so an adapter that lacks one does not compile; an adapter
/// whose target cannot do one answers [`TargetError::Unsupported`] and says so in
/// [`WorkloadTarget::capabilities`].
#[async_trait]
pub trait WorkloadTarget: Send + Sync {
    /// The kind this adapter serves.
    fn kind(&self) -> TargetKind;

    /// What `target` can do, computed from its facts (a node's heartbeat, a cluster's discovery).
    fn capabilities(&self, target: &TargetRow) -> Capabilities;

    /// What applying `desired` would change, given `observed`. May read the target; never writes.
    ///
    /// # Errors
    /// [`TargetError::Invalid`] when the target can never run `desired`; reachability failures.
    async fn plan(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        desired: &Workload,
        observed: &Observed,
    ) -> Result<Plan, TargetError>;

    /// Makes the target hold `plan.desired`. Idempotent by `key`: a call with a key the target
    /// has seen changes nothing and answers [`Applied::replayed`], whatever plan it carries and
    /// however many other keys were applied since.
    ///
    /// **An apply reconciles.** The plan's lines are what a person was shown; what is carried
    /// out is whatever takes the target from what it holds now to `plan.desired`. A plan made
    /// from an older observation is therefore safe to apply, and a caller that needs "exactly
    /// what was approved" checks [`Plan::is_based_on`] first.
    ///
    /// # Errors
    /// Any [`TargetError`]; after [`TargetError::Transient`] the caller retries with the same key.
    async fn apply(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        plan: &Plan,
        key: IdempotencyKey,
    ) -> Result<Applied, TargetError>;

    /// What runs for `subject`, per process, and the routes and volumes held for it. An absent
    /// workload is an empty [`Observed`], not an error. During a replace a process is reported
    /// with its new definition and that definition's ready replicas; what still runs of the old
    /// one is its [`ProcessObserved::previous`].
    ///
    /// # Errors
    /// Reachability failures.
    async fn observe(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<Observed, TargetError>;

    /// A bounded stream of the workload's log lines, resumable from [`LogQuery::after`].
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] without the `logs` capability; reachability failures.
    async fn logs(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        query: LogQuery,
    ) -> Result<LogStream, TargetError>;

    /// Opens a command in a running process: an ordered, lossless, bounded session that never
    /// goes through the outbox (the console channel rules, constitution IV).
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] without the `exec` capability; [`TargetError::Invalid`] for a
    /// process that does not run.
    async fn exec(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        request: ExecRequest,
    ) -> Result<ExecSession, TargetError>;

    /// The workload's measurements.
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] without the `metrics` capability; reachability failures.
    async fn metrics(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        query: MetricsQuery,
    ) -> Result<MetricSeries, TargetError>;

    /// Removes everything of `subject` from the target. Idempotent by `key` (a key the target
    /// has seen destroys nothing, even if the workload was created again since), and a workload
    /// that is already gone is a success.
    ///
    /// # Errors
    /// Reachability failures.
    async fn destroy(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        key: IdempotencyKey,
    ) -> Result<(), TargetError>;

    /// The workload's portable artefacts (manifests, a Compose file, volume archives).
    ///
    /// # Errors
    /// [`TargetError::Invalid`] when nothing runs for `subject`; reachability failures.
    async fn export(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<ExportArtifacts, TargetError>;

    /// Drops what a rollout handed to the target that the target has not delivered yet (a
    /// change request nobody merged), because the rollout ended before going live: canceled or
    /// failed (spec 028 decision 28). `why` is said where people see it (the change request's
    /// comment). `true` when something was dropped: nothing reached the target, so the rollout
    /// has nothing to put back. A target that acts at once holds nothing back and answers
    /// `false`, the default; the rollout then puts back what ran before as it always did.
    ///
    /// # Errors
    /// Reachability failures.
    async fn withdraw(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        why: &str,
    ) -> Result<bool, TargetError> {
        let _ = (cx, target, subject, why);
        Ok(false)
    }

    /// Pulls `desired`'s images onto the target ahead of its rollout (spec 026 / H05 decision
    /// 19: a platform target pre-pulls the next release's images, so the rollout does not wait
    /// on them). Best effort: it starts the pulls and answers, and changes nothing that runs;
    /// calling it again is harmless. A target that pulls only when it applies does nothing (the
    /// default).
    ///
    /// # Errors
    /// Reachability failures; the caller goes on without the pre-pull.
    async fn prepull(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        desired: &Workload,
    ) -> Result<(), TargetError> {
        let _ = (cx, target, subject, desired);
        Ok(())
    }

    /// The namespace `subject`'s Services answer in on `target`, as the cluster's own pods reach
    /// them (`<service>.<namespace>.svc`; spec 035 / H14); `None` for a target without cluster DNS
    /// (the default). Reads no cluster: what an apply would use. The same for every resource of one
    /// project environment and instance on a target, so a caller may ask once.
    ///
    /// # Errors
    /// [`TargetError::Invalid`] when the target cannot say (a cluster with several prepared
    /// namespaces); storage failures.
    async fn service_namespace(
        &self,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<Option<String>, TargetError> {
        let _ = (target, subject);
        Ok(None)
    }

    /// Starts a one-off or scheduled run (spec H19). Idempotent by `key`.
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter implements runs.
    async fn run(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        request: RunRequest,
        key: IdempotencyKey,
    ) -> Result<RunHandle, TargetError> {
        let _ = (cx, target, subject, request, key);
        Err(TargetError::unsupported("run"))
    }

    /// Where a run stands (spec H19).
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter implements runs.
    async fn run_status(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        run: &RunHandle,
    ) -> Result<RunStatus, TargetError> {
        let _ = (cx, target, subject, run);
        Err(TargetError::unsupported("run_status"))
    }

    /// Stops a run (spec H19). Idempotent by `key`.
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter implements runs.
    async fn run_cancel(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        run: &RunHandle,
        key: IdempotencyKey,
    ) -> Result<(), TargetError> {
        let _ = (cx, target, subject, run, key);
        Err(TargetError::unsupported("run_cancel"))
    }

    /// Sets which of `subject`'s scheduled jobs are suspended (spec 040 decision 24): those in
    /// `suspended` fire nothing, the others fire again. The whole set each time, so a call sent
    /// again or late changes nothing a newer one set. A target reads the same set when it
    /// compiles the workload ([`crate::job_reports::JobReports::suspended`]), so an apply carries
    /// it too.
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter fires scheduled jobs itself.
    async fn suspend_jobs(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        suspended: &[String],
    ) -> Result<(), TargetError> {
        let _ = (cx, target, subject, suspended);
        Err(TargetError::unsupported("suspend_jobs"))
    }

    /// Runs the built-in maintenance task `task` on the server `target` once (spec 040 decision
    /// 26), under `key`: the same key runs it once. A task that fails answers its outcome
    /// (`succeeded: false`), not an error; an error is the target's (unreachable, refused).
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the target runs server tasks (a server's agent).
    async fn server_task(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        task: ServerTask,
        key: IdempotencyKey,
    ) -> Result<ServerTaskOutcome, TargetError> {
        let _ = (cx, target, task, key);
        Err(TargetError::unsupported("server_task"))
    }

    /// Attaches to an interactive run (specs H19 and H18).
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter implements runs.
    async fn run_attach(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        run: &RunHandle,
        request: ExecRequest,
    ) -> Result<ExecSession, TargetError> {
        let _ = (cx, target, subject, run, request);
        Err(TargetError::unsupported("run_attach"))
    }

    /// Calls a process at its own address, through the target and never a public route (spec
    /// H21).
    ///
    /// # Errors
    /// [`TargetError::Unsupported`] unless the adapter implements runtime calls.
    async fn http_call(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        process: &str,
        port: &str,
        request: HttpRequest,
    ) -> Result<HttpResponse, TargetError> {
        let _ = (cx, target, subject, process, port, request);
        Err(TargetError::unsupported("http_call"))
    }
}

/// The registry of adapters, one per [`TargetKind`].
#[derive(Clone, Default)]
pub struct WorkloadTargets {
    inner: Arc<RwLock<BTreeMap<TargetKind, Arc<dyn WorkloadTarget>>>>,
}

impl std::fmt::Debug for WorkloadTargets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkloadTargets")
            .field("kinds", &self.kinds())
            .finish()
    }
}

impl WorkloadTargets {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an adapter (replacing the one registered for the same kind).
    pub fn register(&self, adapter: Arc<dyn WorkloadTarget>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(adapter.kind(), adapter);
    }

    /// The adapter for `kind`.
    #[must_use]
    pub fn get(&self, kind: TargetKind) -> Option<Arc<dyn WorkloadTarget>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&kind)
            .cloned()
    }

    /// The adapter for `kind`, or the refusal a caller answers with.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] when no adapter serves `kind` in this installation.
    pub fn require(&self, kind: TargetKind) -> Result<Arc<dyn WorkloadTarget>, OneError> {
        self.get(kind).ok_or_else(|| {
            OneError::NotConfigured(format!("no adapter serves `{kind}` targets here"))
        })
    }

    /// Every kind with an adapter.
    #[must_use]
    pub fn kinds(&self) -> Vec<TargetKind> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests;
