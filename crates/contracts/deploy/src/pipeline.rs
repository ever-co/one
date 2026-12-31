//! Deploy requests, approvals and builds (spec 031 / H10 decisions 1, 22, 23): the slots the
//! deployment pipeline of the `deployments` plugin is reached through and reaches out through.
//!
//! - [`DeployRequests`]: the single entry other plugins use to deploy a resource (H09's drift
//!   policy, H12's previews, H20's tenant waves, H21's Zero sites). Filled by `deployments`.
//! - [`DeployApprovals`]: whether a deployment needs approvals, and how many (filled by H23).
//!   Empty, nothing needs approval.
//! - [`Builds`]: turns a commit into image digests (filled by H11's builders; `deploy-fake`
//!   fills it in tests). Empty, a deployment whose source needs a build fails at `build`.
//!
//! **One deliberate difference from the plan's sketch** (as with `Releases`): `request` takes no
//! database connection. Under per-plugin database roles (spec 010) a caller's connection cannot
//! write `p_deployments`, so the provider writes in its own transaction and answers with the ids.
//! A caller that needs "exactly once" passes an idempotency key ([`DeployOrder::key`]).

mod signers;
pub mod stages;
pub use signers::{AppSigner, AppSigners};

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, Principal, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What started a deployment (decision 3's `trigger`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeployTrigger {
    /// A push to a watched branch (H08 `source.changed`).
    Push,
    /// A tag (H08 `source.changed`).
    Tag,
    /// A person, from the console or the CLI.
    Manual,
    /// The API (a key, the assistant).
    Api,
    /// A deploy hook URL (decision 7).
    Hook,
    /// A new image in the resource's repository (H08 `source.image_updated`).
    Image,
    /// Configuration that changed (H09's drift policy).
    Config,
    /// A promotion from another environment (decision 19).
    Promote,
    /// A person's rollback (decision 18).
    Rollback,
    /// The pipeline's own rollback after a failed verification (decision 17).
    AutoRollback,
    /// A rolling restart of the current release (decision 8).
    Restart,
    /// A preview of a ref (H12).
    Preview,
    /// A tenant wave (H20).
    Tenant,
}

impl DeployTrigger {
    /// Every trigger, in the order the spec lists them.
    pub const ALL: [Self; 13] = [
        Self::Push,
        Self::Tag,
        Self::Manual,
        Self::Api,
        Self::Hook,
        Self::Image,
        Self::Config,
        Self::Promote,
        Self::Rollback,
        Self::AutoRollback,
        Self::Restart,
        Self::Preview,
        Self::Tenant,
    ];

    /// The wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::Tag => "tag",
            Self::Manual => "manual",
            Self::Api => "api",
            Self::Hook => "hook",
            Self::Image => "image",
            Self::Config => "config",
            Self::Promote => "promote",
            Self::Rollback => "rollback",
            Self::AutoRollback => "auto-rollback",
            Self::Restart => "restart",
            Self::Preview => "preview",
            Self::Tenant => "tenant",
        }
    }

    /// Parses a wire name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == s)
    }

    /// Whether a person (or their key) asked, rather than an event: a manual deploy outside a
    /// deploy window needs `outside_window` (decision 11) and is audited.
    #[must_use]
    pub const fn is_asked(self) -> bool {
        matches!(
            self,
            Self::Manual | Self::Api | Self::Hook | Self::Promote | Self::Rollback | Self::Restart
        )
    }

    /// Whether the deployment rolls out an existing release, with no source, build or new
    /// release (rollbacks and restarts; decision 8: they are never held by a window or a gate).
    #[must_use]
    pub const fn reuses_a_release(self) -> bool {
        matches!(self, Self::Rollback | Self::AutoRollback | Self::Restart)
    }

    /// Whether a deploy window holds it in `admit` until a window opens (decision 11): the
    /// events, and deploy hooks (a CI job cannot answer a refusal with `outside_window`).
    #[must_use]
    pub const fn waits_for_a_window(self) -> bool {
        !self.reuses_a_release() && (!self.is_asked() || matches!(self, Self::Hook))
    }

    /// Whether a deploy outside every window needs `outside_window` (decision 11): what a person
    /// or a key asks for that makes a new release.
    #[must_use]
    pub const fn needs_outside_window(self) -> bool {
        matches!(self, Self::Manual | Self::Api | Self::Promote)
    }
}

/// What to deploy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum DeploySource {
    /// The newest commit of the resource's source (H08), or its image as the spec names it.
    Head,
    /// One commit.
    Commit {
        /// The full SHA.
        sha: String,
    },
    /// An image built elsewhere: `registry/repository@sha256:…` (a tag is resolved first).
    Image {
        /// The reference.
        reference: String,
    },
    /// An uploaded archive (H11).
    Upload {
        /// The upload's id.
        id: String,
        /// The resource generation holding the reviewed upload. Legacy unpinned requests fail closed.
        #[serde(default)]
        generation: i64,
    },
    /// An existing release of the resource (a rollback, a promotion's copy, a restart).
    Release {
        /// `rel_<ULID>`.
        id: String,
    },
    /// Another resource's release, promoted (decision 19): its image digests, cut into a new
    /// release with this resource's own configuration.
    Promoted {
        /// The source release (`rel_<ULID>`, of the same-named resource in another environment).
        from: String,
        /// Its digests by process (`""`: the resource's one image).
        images: BTreeMap<String, String>,
    },
}

/// How to deploy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeployOptions {
    /// Build even when a build of the same inputs exists (decision 6).
    pub force_rebuild: bool,
    /// Build without the cache.
    pub no_cache: bool,
    /// A person deploys outside the environment's deploy window (audited, decision 11).
    pub outside_window: bool,
    /// The preview ref the deployment is for (H12).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_ref: Option<String>,
    /// A note for the history.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// How a rollback deploys (decision 18).
    #[serde(skip_serializing_if = "RollbackOptions::is_plain")]
    pub rollback: RollbackOptions,
    /// A lifecycle action over the current release (decision 8): a restart, a stop, a start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<Lifecycle>,
}

/// A lifecycle action over a resource's current release (decision 8): no build, no new release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Lifecycle {
    /// A rolling restart: every replica is replaced.
    Restart,
    /// Every process to 0 replicas; the release and the routes stay.
    Stop,
    /// The release's replicas again.
    Start,
}

impl Lifecycle {
    /// Its name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Restart => "restart",
            Self::Stop => "stop",
            Self::Start => "start",
        }
    }
}

/// How a rollback deploys (decision 18); all off by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RollbackOptions {
    /// Cut a new release from the old digests and the current configuration instead of
    /// deploying the old release as it was.
    pub keep_config: bool,
    /// Run the release commands too.
    pub run_release_commands: bool,
    /// Restore the pre-deploy snapshots of the deployment it rolls back from.
    pub with_data: bool,
}

impl RollbackOptions {
    /// Whether nothing is asked beyond deploying the old release as it was.
    #[must_use]
    pub const fn is_plain(&self) -> bool {
        !self.keep_config && !self.run_release_commands && !self.with_data
    }
}

/// One deployment to start. Named so because [`crate::DeployRequest`] is a Zero site's.
#[derive(Debug, Clone, PartialEq)]
pub struct DeployOrder {
    /// The workspace that owns the resource.
    pub workspace: WorkspaceId,
    /// The resource (`res_<ULID>`).
    pub resource: String,
    /// What started it.
    pub trigger: DeployTrigger,
    /// What the history says about the trigger: commit, message head, author, ref, digest, hook.
    pub trigger_detail: Value,
    /// What to deploy.
    pub source: DeploySource,
    /// Who asked; `None` for the platform's own triggers.
    pub actor: Option<AccountId>,
    /// How.
    pub options: DeployOptions,
    /// Makes the request happen once: the same key answers the deployment it started (an event
    /// delivered twice starts one pipeline, A-H10-13). `None`: every request starts one.
    pub key: Option<String>,
}

/// A started deployment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Requested {
    /// `dpl_<ULID>`.
    pub deployment: String,
    /// The pipeline program carrying it out.
    pub program: String,
    /// Another deployment of the resource runs: this one waits behind it.
    pub queued: bool,
    /// The key was seen before: this is the deployment it started, and nothing new began.
    pub replayed: bool,
}

/// A resource's workload to remove from its target (spec 033 / H12: a preview's instances go
/// before their rows do). Removing twice is harmless: a target's destroy is idempotent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeardownOrder {
    /// The workspace that owns the resource.
    pub workspace: WorkspaceId,
    /// The resource (`res_<ULID>`).
    pub resource: String,
}

/// What the `deployments` plugin provides behind [`DeployRequests`].
#[async_trait]
pub trait DeployRequester: Send + Sync {
    /// Starts a deployment of `order.resource`.
    ///
    /// # Errors
    /// An unknown resource (`NotFound`), a refusal of the billing gate, a source the resource
    /// cannot use (`Invalid`), storage failures.
    async fn request(&self, order: DeployOrder) -> Result<Requested, OneError>;

    /// Starts removing `order.resource`'s workload from the target it runs on, queued behind any
    /// rollout of the resource; the program's id (`prg_…`). A resource that runs nowhere ends at
    /// once.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] by default; the requester's: an unknown resource
    /// (`NotFound`), storage failures.
    async fn teardown(&self, order: TeardownOrder) -> Result<String, OneError> {
        let _ = order;
        Err(OneError::NotConfigured(
            "this deployment pipeline cannot remove workloads".into(),
        ))
    }
}

/// The deploy-requests slot.
#[derive(Clone, Default)]
pub struct DeployRequests {
    inner: ever_one_core::BoundSlot<dyn DeployRequester>,
}

ever_one_core::single_provider_slot!(DeployRequests, inner, dyn DeployRequester);

impl std::fmt::Debug for DeployRequests {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeployRequests").finish_non_exhaustive()
    }
}

impl DeployRequests {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the requester.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(
        &self,
        requester: Arc<dyn DeployRequester>,
    ) -> Result<(), ever_one_core::OneError> {
        self.inner.install(requester)
    }

    /// Whether a requester is installed.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// See [`DeployRequester::request`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a requester; the requester's.
    pub async fn request(&self, order: DeployOrder) -> Result<Requested, OneError> {
        let requester = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no deployment pipeline is installed".into()))?;
        requester.request(order).await
    }

    /// See [`DeployRequester::teardown`].
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without a requester; the requester's.
    pub async fn teardown(&self, order: TeardownOrder) -> Result<String, OneError> {
        let requester = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no deployment pipeline is installed".into()))?;
        requester.teardown(order).await
    }
}

// ── approvals (decision 22) ─────────────────────────────────────────────────

/// What an approval rule is asked about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalQuery {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The project.
    pub project: String,
    /// The environment (`env_<ULID>`).
    pub environment: String,
    /// The environment's name.
    pub environment_name: String,
    /// The resource.
    pub resource: String,
    /// What started the deployment.
    pub trigger: DeployTrigger,
    /// Who asked.
    pub actor: Option<AccountId>,
}

/// What a deployment needs before it rolls out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApprovalRequirement {
    /// How many distinct approvals (never the requester's own). 0: none.
    pub approvals: u8,
    /// Who may approve: the provider's selector (roles, accounts), shown to people.
    pub eligible: Value,
    /// How long the deployment waits before it ends `canceled` (72 h when `None`, Q-H10-6).
    pub timeout: Option<Duration>,
    /// A refusal: the deployment ends `rejected` with this problem before anyone is asked
    /// (decision 22a).
    pub deny: Option<String>,
    /// An approval counts only from a session signed in or re-proved this recently.
    pub recent_auth_minutes: Option<u32>,
    /// How long to wait after the last required approval (a wait timer).
    pub wait_minutes: Option<u32>,
}

impl ApprovalRequirement {
    /// Nothing is needed.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }
}

/// Someone who asks to approve or reject a deployment that waits for approval (H23 decision 18),
/// as the deployments plugin knows them. Whether they asked for it themselves is the deployments
/// plugin's own check.
#[derive(Debug, Clone)]
pub struct DeciderQuery {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The deployment's environment (`env_<ULID>`), when it has one.
    pub environment: Option<String>,
    /// Who decides.
    pub principal: Principal,
    /// They hold `deployments:approve` on the deployment.
    pub holds_approve: bool,
    /// [`ApprovalRequirement::eligible`] as the deployment stored it when it began waiting.
    pub eligible: Value,
    /// [`ApprovalRequirement::recent_auth_minutes`], likewise.
    pub recent_auth_minutes: Option<u32>,
}

/// The answer without a policy: only a holder of `deployments:approve` on the deployment decides.
#[must_use]
pub fn holder_only(query: &DeciderQuery) -> Option<String> {
    (!query.holds_approve).then(|| {
        "not-an-approver: deciding on this deployment needs `deployments:approve` on it".to_owned()
    })
}

/// What H23 provides behind [`DeployApprovals`].
#[async_trait]
pub trait ApprovalPolicy: Send + Sync {
    /// What `query`'s deployment needs.
    ///
    /// # Errors
    /// Storage failures.
    async fn requirement(&self, query: &ApprovalQuery) -> Result<ApprovalRequirement, OneError>;

    /// Why `query`'s principal may not decide on the deployment, or `None` when they may.
    /// Default: [`holder_only`].
    ///
    /// # Errors
    /// Storage failures.
    async fn refusal(&self, query: &DeciderQuery) -> Result<Option<String>, OneError> {
        Ok(holder_only(query))
    }
}

/// The approvals slot. Empty, nothing needs approval.
#[derive(Clone, Default)]
pub struct DeployApprovals {
    inner: ever_one_core::BoundSlot<dyn ApprovalPolicy>,
}

ever_one_core::single_provider_slot!(DeployApprovals, inner, dyn ApprovalPolicy);

impl std::fmt::Debug for DeployApprovals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeployApprovals").finish_non_exhaustive()
    }
}

impl DeployApprovals {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the policy.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, policy: Arc<dyn ApprovalPolicy>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(policy)
    }

    /// See [`ApprovalPolicy::requirement`]; nothing without a policy.
    ///
    /// # Errors
    /// The policy's.
    pub async fn requirement(
        &self,
        query: &ApprovalQuery,
    ) -> Result<ApprovalRequirement, OneError> {
        let policy = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match policy {
            Some(p) => p.requirement(query).await,
            None => Ok(ApprovalRequirement::none()),
        }
    }

    /// See [`ApprovalPolicy::refusal`]; [`holder_only`] without a policy.
    ///
    /// # Errors
    /// The policy's.
    pub async fn refusal(&self, query: &DeciderQuery) -> Result<Option<String>, OneError> {
        let policy = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match policy {
            Some(p) => p.refusal(query).await,
            None => Ok(holder_only(query)),
        }
    }
}

// ── builds (H11 fills; decision 1's `build` step) ───────────────────────────

/// Whether `reference` names an image by digest (`…@sha256:<64 hex>`).
#[must_use]
pub fn is_digest(reference: &str) -> bool {
    reference
        .rsplit_once("@sha256:")
        .is_some_and(|(name, hex)| {
            !name.is_empty() && hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

/// Whether a resource's `spec` builds from its source when it is deployed: it has a source, and no
/// image named by digest stands in for it, its own or every one of its processes'. The pipeline's
/// `build` step decides by it, and so do previews, which refuse an untrusted head up front on a
/// push registry whose grants do not narrow (spec 033): one copy, so the two never drift apart.
#[must_use]
pub fn builds_from_source(spec: &Value) -> bool {
    let named = spec
        .get("image")
        .and_then(Value::as_str)
        .is_some_and(is_digest);
    let per_process = spec
        .get("processes")
        .and_then(Value::as_array)
        .is_some_and(|ps| {
            !ps.is_empty()
                && ps.iter().all(|p| {
                    p.get("image")
                        .and_then(Value::as_str)
                        .is_some_and(is_digest)
                })
        });
    spec.get("source").is_some_and(|s| !s.is_null()) && !named && !per_process
}

/// The exact source admitted for a pipeline build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildInput {
    /// An immutable Git revision.
    Commit(String),
    /// A normalized upload, pinned to the reviewed resource configuration.
    Upload {
        /// Resource-bound upload identifier.
        id: String,
        /// Expected generation.
        generation: i64,
    },
}

/// A build to start for one resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildOrder {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The resource.
    pub resource: String,
    /// The pinned source to build.
    pub input: BuildInput,
    /// The deployment that asks (the build's logs link back to it).
    pub deployment: String,
    /// Build even when a build of the same inputs exists.
    pub force: bool,
    /// Build without the cache.
    pub no_cache: bool,
    /// Makes the start happen once: the same key answers the same build.
    pub key: String,
}

/// Where a build stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildState {
    /// Still running.
    Running,
    /// Done: the image digest of every process (`registry/repository@sha256:…`, by process name;
    /// the key `""` is the resource's one image).
    Built {
        /// The digests.
        images: BTreeMap<String, String>,
        /// A build of the same inputs was reused.
        reused: bool,
    },
    /// The source has no change the resource watches: the deployment ends `skipped`.
    Skipped,
    /// It failed, in words for a person.
    Failed(String),
}

/// What H11 provides behind [`Builds`].
#[async_trait]
pub trait Builder: Send + Sync {
    /// Starts (or finds, by key) the build; its id.
    ///
    /// # Errors
    /// A source that cannot be built (`Invalid`), storage and backend failures.
    async fn start(&self, order: BuildOrder) -> Result<String, OneError>;

    /// Where the build `id` stands.
    ///
    /// # Errors
    /// An unknown build, storage failures.
    async fn state(&self, id: &str) -> Result<BuildState, OneError>;

    /// Asks the build `id` to stop (best effort).
    ///
    /// # Errors
    /// Storage and backend failures.
    async fn cancel(&self, id: &str) -> Result<(), OneError>;

    /// Why an untrusted build (a fork's change) in `workspace` would be refused before it runs, in
    /// words for a person, or `None` when it would run. Previews ask it before they make an
    /// untrusted head's instances (spec 033), so the answer is the builder's own: one that builds
    /// without a registry refuses nothing there. The default refuses nothing.
    ///
    /// Only the `builds` and `deploy-fake` plugins may hold the [`Builds`] slot (the server's
    /// single providers), so no other plugin answers. `deploy-fake`'s builder keeps the default: it
    /// refuses nothing, but it builds nothing real and hands out no credential, and it starts only
    /// on a loopback installation. The default may answer `None` because a builder that refuses
    /// untrusted builds refuses them again as it builds (the `builds` plugin, at its inputs and
    /// again before it pushes): keeping the default only moves the refusal to the deployment's
    /// build step, after the instances are made.
    ///
    /// # Errors
    /// Storage and backend failures.
    async fn untrusted_refusal(&self, workspace: WorkspaceId) -> Result<Option<String>, OneError> {
        let _ = workspace;
        Ok(None)
    }
}

/// The builds slot. Empty, a deployment that needs a build fails at its `build` step.
#[derive(Clone, Default)]
pub struct Builds {
    inner: ever_one_core::BoundSlot<dyn Builder>,
}

ever_one_core::single_provider_slot!(Builds, inner, dyn Builder);

impl std::fmt::Debug for Builds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Builds").finish_non_exhaustive()
    }
}

impl Builds {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the builder.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, builder: Arc<dyn Builder>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(builder)
    }

    /// The builder.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without one.
    pub fn builder(&self) -> Result<Arc<dyn Builder>, OneError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| {
                OneError::NotConfigured(
                    "no builder is installed: deploy an image by digest, or install one".into(),
                )
            })
    }
}

/// What a deployment asks to be snapshotted before it touches the target (spec 031): the resource's
/// volumes, the database its connection variables name, or both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRequest {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The resource.
    pub resource: String,
    /// The deployment the snapshot is taken for.
    pub deployment: String,
    /// The resource's volumes.
    pub volumes: bool,
    /// The database its connection variables name.
    pub database: bool,
    /// Makes the request happen once: the same key answers the snapshots it took.
    pub key: String,
}

/// A commit about to start a release (spec 089 decision 6): a push (`source.changed` of a
/// resource) or a deploy that names the commit. The gate only checks: what is in force follows
/// the release that runs, not the gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushQuery {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The resource.
    pub resource: String,
    /// The branch or tag pushed (`refs/heads/main`); empty for a deploy that names the commit only.
    pub git_ref: String,
    /// The commit.
    pub commit: String,
}

/// Whether a commit starts a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", content = "reason", rename_all = "lowercase")]
pub enum PushVerdict {
    /// It does, as without a gate.
    Release,
    /// It does not: the running release stays, for the reason given (for an App document with
    /// errors, the first error's code and place). A deploy that asked is refused as invalid.
    Hold(String),
    /// Not until a person accepts its App document, which states a newer version than this
    /// reader knows (`app-document.accept`). A deploy that asked is refused as a conflict.
    Waits(String),
}

/// What decides it behind [`PushGates`]: the commit's App document (H68).
#[async_trait]
pub trait PushGate: Send + Sync {
    /// The verdict on `push`.
    ///
    /// # Errors
    /// Storage and host failures (the push is tried again).
    async fn admit(&self, push: &PushQuery) -> Result<PushVerdict, OneError>;
}

/// The push gate slot. Empty, every commit releases.
#[derive(Clone, Default)]
pub struct PushGates {
    inner: ever_one_core::BoundSlot<dyn PushGate>,
}

ever_one_core::single_provider_slot!(PushGates, inner, dyn PushGate);

impl std::fmt::Debug for PushGates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushGates").finish_non_exhaustive()
    }
}

impl PushGates {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the gate.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the gate is unchanged.
    pub fn install(&self, gate: Arc<dyn PushGate>) -> Result<(), OneError> {
        self.inner.install(gate)
    }

    /// The verdict on `push` (a release with no gate installed).
    ///
    /// # Errors
    /// The gate's.
    pub async fn admit(&self, push: &PushQuery) -> Result<PushVerdict, OneError> {
        let gate = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match gate {
            Some(g) => g.admit(push).await,
            None => Ok(PushVerdict::Release),
        }
    }
}

/// What H30's artefact checks look at (spec 031 decision 22b): a new release before it is
/// approved and rolled out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtefactQuery {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The resource.
    pub resource: String,
    /// The deployment.
    pub deployment: String,
    /// The release.
    pub release: String,
    /// Its image digests by process.
    pub images: BTreeMap<String, String>,
}

/// What the checks found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", content = "findings", rename_all = "lowercase")]
pub enum ArtefactVerdict {
    /// Nothing to say.
    Pass,
    /// Findings a person should see; the deployment goes on (they go to its notes).
    Warn(Vec<String>),
    /// Findings that stop the deployment before it is approved or touches the target.
    Block(Vec<String>),
}

/// What H30 provides behind [`ArtefactChecks`].
#[async_trait]
pub trait ArtefactChecker: Send + Sync {
    /// The verdict on `query`'s release.
    ///
    /// # Errors
    /// Storage and scanner failures (retried).
    async fn check(&self, query: &ArtefactQuery) -> Result<ArtefactVerdict, OneError>;
}

/// The artefact checks slot. Empty, every release passes.
#[derive(Clone, Default)]
pub struct ArtefactChecks {
    inner: ever_one_core::BoundSlot<dyn ArtefactChecker>,
}

ever_one_core::single_provider_slot!(ArtefactChecks, inner, dyn ArtefactChecker);

impl std::fmt::Debug for ArtefactChecks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArtefactChecks").finish_non_exhaustive()
    }
}

impl ArtefactChecks {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the checker.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(
        &self,
        checker: Arc<dyn ArtefactChecker>,
    ) -> Result<(), ever_one_core::OneError> {
        self.inner.install(checker)
    }

    /// The verdict on `query` (a pass with no checker installed).
    ///
    /// # Errors
    /// The checker's.
    pub async fn check(&self, query: &ArtefactQuery) -> Result<ArtefactVerdict, OneError> {
        let checker = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match checker {
            Some(c) => c.check(query).await,
            None => Ok(ArtefactVerdict::Pass),
        }
    }
}

/// Restores the pre-deploy snapshots a deployment took: what a rollback "with data" asks. Each
/// restore is preceded by a safety snapshot of what it replaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreRequest {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The resource.
    pub resource: String,
    /// The rollback's deployment.
    pub deployment: String,
    /// The snapshots to restore (their ids).
    pub snapshots: Vec<String>,
    /// Makes the request happen once: the same key answers the same safety snapshots.
    pub key: String,
}

/// One snapshot taken.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotTaken {
    /// The provider's id for it.
    pub id: String,
    /// What it holds (`volume:<name>`, `database:<resource>`).
    pub of: String,
}

/// What takes pre-deploy snapshots (H15 fills the slot).
#[async_trait]
pub trait Snapshotter: Send + Sync {
    /// Takes the snapshots `request` asks for and answers once they are taken; the same key
    /// answers the same snapshots.
    ///
    /// # Errors
    /// A snapshot that cannot be taken; storage and backend failures.
    async fn take(&self, request: SnapshotRequest) -> Result<Vec<SnapshotTaken>, OneError>;

    /// Restores the snapshots `request` names, each after a safety snapshot of what it
    /// replaces; the safety snapshots. The same key restores nothing twice.
    ///
    /// # Errors
    /// An unknown snapshot, a restore that cannot run; storage and backend failures.
    async fn restore(&self, request: RestoreRequest) -> Result<Vec<SnapshotTaken>, OneError>;
}

/// The snapshots slot. Empty, a deployment that asks for a snapshot fails before it touches the
/// target.
#[derive(Clone, Default)]
pub struct Snapshots {
    inner: ever_one_core::BoundSlot<dyn Snapshotter>,
}

ever_one_core::single_provider_slot!(Snapshots, inner, dyn Snapshotter);

impl std::fmt::Debug for Snapshots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshots").finish_non_exhaustive()
    }
}

impl Snapshots {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the provider.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, provider: Arc<dyn Snapshotter>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(provider)
    }

    /// The provider.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] without one.
    pub fn provider(&self) -> Result<Arc<dyn Snapshotter>, OneError> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::NotConfigured("no snapshot provider is installed".into()))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{builds_from_source, is_digest};

    #[test]
    fn a_digest_is_sha256_with_64_hex_digits() {
        let hex = "a".repeat(64);
        assert!(is_digest(&format!("ghcr.io/acme/web@sha256:{hex}")));
        assert!(!is_digest("ghcr.io/acme/web:1.4"));
        assert!(!is_digest(&format!("@sha256:{hex}")));
        assert!(!is_digest("ghcr.io/acme/web@sha256:abc"));
        assert!(!is_digest(&format!(
            "ghcr.io/acme/web@sha256:{}",
            "g".repeat(64)
        )));
    }

    /// A template builds from its source unless an image pinned by digest stands in for it, its own
    /// or every process's: the pipeline builds only those, and previews ask for the push registry
    /// only for those.
    #[test]
    fn a_template_builds_from_its_source_unless_an_image_is_pinned() {
        let pinned = format!("registry.example.com/acme/web@sha256:{}", "a".repeat(64));
        let git = json!({ "kind": "git", "repo": "acme/shop" });
        let seen: Vec<bool> = [
            json!({ "source": git }),
            json!({ "source": git, "image": "registry.example.com/acme/web:1" }),
            json!({ "source": git, "image": pinned }),
            json!({ "source": git, "processes": [{ "image": pinned }, { "image": pinned }] }),
            json!({ "source": git, "processes": [{ "image": pinned }, { "name": "worker" }] }),
            json!({ "source": null }),
            json!({ "image": pinned }),
        ]
        .iter()
        .map(builds_from_source)
        .collect();
        assert_eq!(seen, [true, true, false, false, true, false, false]);
    }

    #[test]
    fn every_trigger_is_held_by_a_window_or_asks_past_it_or_neither() {
        use super::DeployTrigger as T;
        for t in T::ALL {
            assert!(
                !(t.waits_for_a_window() && t.needs_outside_window()),
                "{t:?} is both held and asked"
            );
            if t.reuses_a_release() {
                assert!(
                    !t.waits_for_a_window() && !t.needs_outside_window(),
                    "{t:?}"
                );
            }
        }
        assert!(T::Push.waits_for_a_window() && T::Hook.waits_for_a_window());
        assert!(T::Manual.needs_outside_window() && T::Api.needs_outside_window());
    }

    use super::{ApprovalRequirement, DeploySource, DeployTrigger};

    #[test]
    fn triggers_round_trip_and_say_what_they_are() {
        for t in DeployTrigger::ALL {
            assert_eq!(DeployTrigger::parse(t.as_str()), Some(t));
            assert_eq!(
                serde_json::to_value(t).unwrap(),
                serde_json::Value::String(t.as_str().to_owned())
            );
        }
        assert_eq!(DeployTrigger::parse("nightly"), None);
        assert!(DeployTrigger::Manual.is_asked() && !DeployTrigger::Push.is_asked());
        assert!(DeployTrigger::Rollback.reuses_a_release());
        assert!(!DeployTrigger::Promote.reuses_a_release());
    }

    #[test]
    fn sources_are_tagged_and_closed() {
        let s: DeploySource =
            serde_json::from_value(serde_json::json!({ "kind": "commit", "sha": "abc" })).unwrap();
        assert_eq!(s, DeploySource::Commit { sha: "abc".into() });
        assert!(
            serde_json::from_value::<DeploySource>(
                serde_json::json!({ "kind": "commit", "sha": "a", "extra": 1 })
            )
            .is_err()
        );
        assert_eq!(
            serde_json::to_value(DeploySource::Head).unwrap(),
            serde_json::json!({ "kind": "head" })
        );
    }

    #[test]
    fn no_requirement_is_the_default() {
        let none = ApprovalRequirement::none();
        assert_eq!(none.approvals, 0);
        assert!(none.deny.is_none());
    }
}
